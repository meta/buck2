/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use buck2_common::cas_digest::CasDigestConfig;
use buck2_common::cas_digest::file_digest_interner;
use buck2_common::file_ops::metadata::FileDigest;
use buck2_common::file_ops::metadata::FileMetadata;
use buck2_common::file_ops::metadata::TrackedFileDigest;
use buck2_core::execution_types::executor_config::RemoteExecutorUseCase;
use buck2_core::fs::buck_out_path::BuckOutPathKind;
use buck2_core::fs::project::ProjectRoot;
use buck2_core::fs::project::ProjectRootTemp;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_directory::directory::entry::DirectoryEntry;
use buck2_events::dispatch::EventDispatcher;
use buck2_execute::artifact_value::ArtifactValue;
use buck2_execute::blob_store::BlobStore;
use buck2_execute::blob_store::FileToLink;
use buck2_execute::digest_config::DigestConfig;
use buck2_execute::directory::ActionDirectoryBuilder;
use buck2_execute::directory::ActionDirectoryMember;
use buck2_execute::directory::INTERNER;
use buck2_execute::directory::new_symlink;
use buck2_execute::execute::blocking::testing::DummyBlockingExecutor;
use buck2_execute::materialize::materializer::CleanStaleArtifactsArgs;
use buck2_execute::materialize::materializer::CleanStaleArtifactsPolicy;
use buck2_execute::materialize::materializer::DeclareArtifactPayload;
use buck2_execute::materialize::materializer::MaterializationPurpose;
use buck2_execute::materialize::materializer::MaterializeRequest;
use buck2_execute::materialize::materializer::MaterializeResponse;
use buck2_execute::materialize::materializer::Materializer;
use buck2_execute::materialize::materializer::WriteLease;
use buck2_execute::materialize::materializer::WriteRequest;
use buck2_execute::materialize::produce::Produced;
use buck2_execute::materialize::produce::produce_locally;
use buck2_execute::materialize::produce::write_locally;
use buck2_fs::fs_util::DiskSpaceStats;
use buck2_fs::paths::abs_norm_path::AbsNormPath;
use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
use buck2_hash::BuckMutMap;
use buck2_hash::IntentionallyStdHashMap;
use buck2_util::threads::ignore_stack_overflow_checks_for_future;
use dice_futures::cancellation::CancellationContext;
use dupe::Dupe;
use jiff::SignedDuration;
use jiff::Timestamp;
use tokio::time::sleep;
use tokio::time::timeout;

use crate::materializers::v2::clean_stale_policy::CleanStaleConfig;
use crate::materializers::v2::config::AccessTimesUpdates;
use crate::materializers::v2::config::MaterializerConfigs;
use crate::materializers::v2::core::DiskStateMaterializer;
use crate::materializers::v2::entry::ArtifactClassification;
use crate::materializers::v2::io_stub::Op;
use crate::materializers::v2::io_stub::StubIoHandler;
use crate::sqlite::materializer_db::MaterializerStateSqliteDb;
use crate::sqlite::materializer_db::testing_materializer_state_sqlite_db;

fn path(s: &str) -> ProjectRelativePathBuf {
    ProjectRelativePathBuf::unchecked_new(s.to_owned())
}

fn file(content: &str) -> ArtifactValue {
    ArtifactValue::file(FileMetadata {
        digest: TrackedFileDigest::from_content(
            content.as_bytes(),
            DigestConfig::testing_default().cas_digest_config(),
        ),
        is_executable: false,
    })
}

fn file_exec(content: &str) -> ArtifactValue {
    ArtifactValue::file(FileMetadata {
        digest: TrackedFileDigest::from_content(
            content.as_bytes(),
            DigestConfig::testing_default().cas_digest_config(),
        ),
        is_executable: true,
    })
}

/// An exhaustive directory of `(relative path, content)` files.
fn dir(files: &[(&str, &str)]) -> ArtifactValue {
    let mut builder = ActionDirectoryBuilder::empty_exhaustive();
    for (p, content) in files {
        builder
            .insert(
                ForwardRelativePath::unchecked_new(p),
                file(content).entry().dupe().map_dir(|d| d.into_builder()),
            )
            .unwrap();
    }
    builder.mark_uniformly_exhaustive();
    ArtifactValue::dir(
        builder
            .fingerprint(DigestConfig::testing_default().as_directory_serializer())
            .shared(&*INTERNER),
    )
}

/// An exhaustive directory holding `link`, a symlink to `target`.
fn dir_with_link(target: &str) -> buck2_error::Result<ArtifactValue> {
    let mut builder = ActionDirectoryBuilder::empty_exhaustive();
    builder
        .insert(
            ForwardRelativePath::unchecked_new("link"),
            DirectoryEntry::Leaf(new_symlink(target)?),
        )
        .unwrap();
    builder.mark_uniformly_exhaustive();
    Ok(ArtifactValue::dir(
        builder
            .fingerprint(DigestConfig::testing_default().as_directory_serializer())
            .shared(&*INTERNER),
    ))
}

/// `value`, with a dep region: `dep_path` holding `dep`, under a non-exhaustive scaffold from the
/// project root, which is how symlink targets travel with a value.
fn with_dep(value: &ArtifactValue, dep_path: &str, dep: &ArtifactValue) -> ArtifactValue {
    let mut deps = ActionDirectoryBuilder::empty_non_exhaustive();
    deps.insert(
        ForwardRelativePath::unchecked_new(dep_path),
        dep.entry().dupe().map_dir(|d| d.into_builder()),
    )
    .unwrap();
    let deps = deps
        .fingerprint(DigestConfig::testing_default().as_directory_serializer())
        .shared(&*INTERNER);
    ArtifactValue::new(value.entry().dupe(), Some(deps))
}

fn configs() -> MaterializerConfigs {
    MaterializerConfigs {
        materialize_final_artifacts: true,
        ttl_refresh_frequency: std::time::Duration::default(),
        update_access_times: AccessTimesUpdates::Disabled,
        clean_stale_config: CleanStaleConfig::default(),
        readonly_outputs: false,
        strict_leases: false,
    }
}

/// A materializer under `strict_leases`, with or without a stash to put released roots back
/// from.
fn make_strict(
    fs: &ProjectRoot,
    with_stash: bool,
) -> (
    Arc<DiskStateMaterializer<StubIoHandler>>,
    Arc<StubIoHandler>,
) {
    let mut configs = configs();
    configs.strict_leases = true;
    make_with_configs_and_stash(
        fs,
        StubIoHandler::new(fs.dupe()),
        None,
        None,
        configs,
        with_stash,
    )
}

fn make(
    fs: &ProjectRoot,
    db: Option<MaterializerStateSqliteDb>,
    state: Option<crate::sqlite::materializer_db::MaterializerState>,
) -> (
    Arc<DiskStateMaterializer<StubIoHandler>>,
    Arc<StubIoHandler>,
) {
    make_with_io(fs, StubIoHandler::new(fs.dupe()), db, state)
}

/// A materializer whose downloads of the given paths take the given time.
fn make_slow(
    fs: &ProjectRoot,
    slow: &[(&ProjectRelativePathBuf, Duration)],
) -> (
    Arc<DiskStateMaterializer<StubIoHandler>>,
    Arc<StubIoHandler>,
) {
    let mut config = BuckMutMap::default();
    for (path, duration) in slow {
        config.insert((*path).clone(), *duration);
    }
    make_with_io(
        fs,
        StubIoHandler::new(fs.dupe()).with_materialization_config(config),
        None,
        None,
    )
}

/// `made`, with links typed as on Windows or not, whatever the platform.
fn typing_links(
    made: (
        Arc<DiskStateMaterializer<StubIoHandler>>,
        Arc<StubIoHandler>,
    ),
    typed_links: bool,
) -> (
    Arc<DiskStateMaterializer<StubIoHandler>>,
    Arc<StubIoHandler>,
) {
    let (mut dm, io) = made;
    Arc::get_mut(&mut dm)
        .expect("not shared yet")
        .type_links(typed_links);
    (dm, io)
}

/// `make_slow`, with links typed as on Windows or not, whatever the platform.
fn make_slow_typing_links(
    fs: &ProjectRoot,
    slow: &[(&ProjectRelativePathBuf, Duration)],
    typed_links: bool,
) -> (
    Arc<DiskStateMaterializer<StubIoHandler>>,
    Arc<StubIoHandler>,
) {
    typing_links(make_slow(fs, slow), typed_links)
}

fn make_with_io(
    fs: &ProjectRoot,
    io: StubIoHandler,
    db: Option<MaterializerStateSqliteDb>,
    state: Option<crate::sqlite::materializer_db::MaterializerState>,
) -> (
    Arc<DiskStateMaterializer<StubIoHandler>>,
    Arc<StubIoHandler>,
) {
    make_with_configs(fs, io, db, state, configs())
}

fn make_with_configs(
    fs: &ProjectRoot,
    io: StubIoHandler,
    db: Option<MaterializerStateSqliteDb>,
    state: Option<crate::sqlite::materializer_db::MaterializerState>,
    configs: MaterializerConfigs,
) -> (
    Arc<DiskStateMaterializer<StubIoHandler>>,
    Arc<StubIoHandler>,
) {
    make_with_configs_and_stash(fs, io, db, state, configs, true)
}

fn make_with_configs_and_stash(
    fs: &ProjectRoot,
    io: StubIoHandler,
    db: Option<MaterializerStateSqliteDb>,
    state: Option<crate::sqlite::materializer_db::MaterializerState>,
    configs: MaterializerConfigs,
    with_stash: bool,
) -> (
    Arc<DiskStateMaterializer<StubIoHandler>>,
    Arc<StubIoHandler>,
) {
    let io = Arc::new(io);
    // A store of this materializer's own, over the process's table as in the daemon, with its
    // stash under this test's buck-out. Every test in the process shares the table, and so sees
    // the records every other test's stash makes: a test whose outcome rests on whether the
    // stash holds its content stashes bytes no other test does.
    let store: &'static BlobStore = Box::leak(Box::new(BlobStore::new(file_digest_interner())));
    if with_stash {
        assert!(
            store.attach_stash(
                fs.root()
                    .join(ForwardRelativePath::unchecked_new("buck-out/v2/stash")),
                CasDigestConfig::testing_default(),
                Arc::new(DummyBlockingExecutor { fs: fs.dupe() }),
            )
        );
    }
    let dm = DiskStateMaterializer::new_with_io(
        io.dupe(),
        store,
        Arc::new(DummyBlockingExecutor { fs: fs.dupe() }),
        configs,
        db,
        state,
        EventDispatcher::null(),
    )
    .unwrap();
    (Arc::new(dm), io)
}

/// Whether the store has `content`, by asking it to put the content at `dest`.
async fn in_store(
    dm: &DiskStateMaterializer<StubIoHandler>,
    content: &[u8],
    dest: &AbsNormPath,
) -> buck2_error::Result<bool> {
    let digest = TrackedFileDigest::from_content(content, CasDigestConfig::testing_default());
    Ok(dm
        .store()
        .materialize(vec![FileToLink {
            digest,
            executable: false,
            read_only: false,
            dest: dest.to_owned(),
        }])
        .await?[0])
}

/// The inode of the file at `path`: the same before and after only if nothing replaced it.
#[cfg(unix)]
fn inode_of(path: &AbsNormPath) -> buck2_error::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(std::fs::metadata(path)?.ino())
}

/// Returns the mode as an octal string, so that a failed assertion shows it in the form that
/// `chmod` takes.
#[cfg(unix)]
fn mode_of(path: &AbsNormPath) -> buck2_error::Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)?.permissions().mode();
    Ok(format!("{:o}", mode & 0o7777))
}

#[cfg(unix)]
fn write_with_mode(
    fs: &ProjectRoot,
    p: &ProjectRelativePathBuf,
    content: &str,
    mode: u32,
) -> buck2_error::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let on_disk = fs.resolve(p);
    std::fs::create_dir_all(on_disk.parent().unwrap())?;
    std::fs::write(&on_disk, content)?;
    std::fs::set_permissions(&on_disk, std::fs::Permissions::from_mode(mode))?;
    assert_eq!(
        mode_of(&on_disk)?,
        format!("{mode:o}"),
        "the test can set the mode it needs"
    );
    Ok(())
}

/// Returns a file value whose digest says that the CAS holds the content, so that a report puts
/// nothing in the stash.
#[cfg(unix)]
fn file_in_the_cas(content: &str, is_executable: bool) -> ArtifactValue {
    let config = CasDigestConfig::testing_default();
    ArtifactValue::file(FileMetadata {
        digest: TrackedFileDigest::new_expires(
            FileDigest::from_content(content.as_bytes(), config),
            Timestamp::now() + SignedDuration::from_hours(4),
            config,
        ),
        is_executable,
    })
}

/// Clean-stale arguments under which everything this daemon has not used is stale.
fn clean_unused() -> CleanStaleArtifactsArgs {
    CleanStaleArtifactsArgs {
        policy: CleanStaleArtifactsPolicy::Explicit {
            keep_since_time: Timestamp::now() + SignedDuration::from_secs(3600),
            adaptive_low_disk_threshold: None,
            adaptive_min_ttl: None,
            adaptive_unmaterialize_active: false,
        },
        dry_run: false,
        tracked_only: false,
        origin: buck2_data::clean_stale_result::Origin::CleanCommand,
    }
}

/// A materializer that loaded `roots` from a previous instance's sqlite state, with the content
/// on disk: what a daemon finds after a restart. Nothing loaded counts as used by this instance.
async fn restarted_with(
    fs: &ProjectRoot,
    roots: Vec<(ProjectRelativePathBuf, ArtifactValue)>,
) -> buck2_error::Result<(
    Arc<DiskStateMaterializer<StubIoHandler>>,
    Arc<StubIoHandler>,
)> {
    let (db, _) = testing_materializer_state_sqlite_db(fs, versions(), metadata(), None)?;
    let (dm, _io) = make(fs, Some(db), None);
    for (path, value) in &roots {
        drop(report(&dm, path, value.dupe()).await?);
        // The content on disk, as the rows will say it is.
        let size = match value.entry() {
            DirectoryEntry::Leaf(ActionDirectoryMember::File(file)) => file.digest.size(),
            _ => panic!("restarted_with takes file values"),
        };
        fs.write_file(path, "x".repeat(size as usize), false)?;
    }
    abort(dm);
    let (db, state) = testing_materializer_state_sqlite_db(fs, versions(), metadata(), None)?;
    Ok(make(fs, Some(db), Some(state?)))
}

fn abort(dm: Arc<DiskStateMaterializer<StubIoHandler>>) {
    Arc::into_inner(dm)
        .expect("every clone of the materializer is gone by the end of a test")
        .abort();
}

fn versions() -> IntentionallyStdHashMap<String, String> {
    IntentionallyStdHashMap::from([("version".to_owned(), "0".to_owned())])
}

fn metadata() -> IntentionallyStdHashMap<String, String> {
    IntentionallyStdHashMap::new()
}

fn request(artifacts: Vec<(ProjectRelativePathBuf, ArtifactValue)>) -> MaterializeRequest {
    MaterializeRequest {
        artifacts,
        outputs: Vec::new(),
        purpose: MaterializationPurpose::IntermediateOnly,
        re_use_case: RemoteExecutorUseCase::buck2_default(),
    }
}

/// Materializes and drops the lease at once.
async fn materialize_ok(
    dm: &DiskStateMaterializer<StubIoHandler>,
    artifacts: Vec<(ProjectRelativePathBuf, ArtifactValue)>,
) -> buck2_error::Result<()> {
    drop(materialize_held(dm, artifacts).await?);
    Ok(())
}

/// Materializes and returns the response, whose lease the caller holds.
async fn materialize_held(
    dm: &DiskStateMaterializer<StubIoHandler>,
    artifacts: Vec<(ProjectRelativePathBuf, ArtifactValue)>,
) -> buck2_error::Result<MaterializeResponse> {
    let mut response = dm.materialize(request(artifacts)).await?;
    for result in std::mem::take(&mut response.results) {
        result?;
    }
    Ok(response)
}

/// Reports `value` at `path` as a producer would, and returns its lease.
async fn report(
    dm: &DiskStateMaterializer<StubIoHandler>,
    path: &ProjectRelativePathBuf,
    value: ArtifactValue,
) -> buck2_error::Result<WriteLease> {
    let lease = dm.prepare_outputs(vec![path.clone()]).await?;
    dm.declare_existing(
        &lease,
        vec![DeclareArtifactPayload {
            path: path.clone(),
            artifact: value,
        }],
    )
    .await?;
    Ok(lease)
}

fn sorted(mut log: Vec<(Op, ProjectRelativePathBuf)>) -> Vec<(Op, ProjectRelativePathBuf)> {
    log.sort_by(|a, b| a.1.cmp(&b.1));
    log
}

const SLOW: Duration = Duration::from_millis(300);
const A_BIT: Duration = Duration::from_millis(50);

#[tokio::test]
async fn test_materialize_downloads_once_and_then_matches() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, io) = make(temp.path(), None, None);
        let p = path("buck-out/v2/gen/out");

        materialize_ok(&dm, vec![(p.clone(), file("A"))]).await?;
        assert_eq!(io.take_log(), vec![(Op::Materialize, p.clone())]);

        // The same content again is already there; other content is not.
        materialize_ok(&dm, vec![(p.clone(), file("A"))]).await?;
        assert_eq!(io.take_log(), vec![]);
        assert!(dm.has_artifact_at(p.clone()).await?);
        assert!(dm.tracks(&p, &file("A")).await?);
        assert!(!dm.tracks(&p, &file("B")).await?);
        materialize_ok(&dm, vec![(p.clone(), file("B"))]).await?;
        assert_eq!(io.take_log(), vec![(Op::Materialize, p.clone())]);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_reported_content_is_not_fetched() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, io) = make(temp.path(), None, None);
        let p = path("buck-out/v2/gen/out");

        drop(report(&dm, &p, file("A")).await?);
        materialize_ok(&dm, vec![(p.clone(), file("A"))]).await?;
        assert_eq!(io.take_log(), vec![]);

        // Preparing the path for a new output forgets it.
        drop(dm.prepare_outputs(vec![p.clone()]).await?);
        assert!(!dm.has_artifact_at(p.clone()).await?);
        materialize_ok(&dm, vec![(p.clone(), file("A"))]).await?;
        assert_eq!(io.take_log(), vec![(Op::Materialize, p.clone())]);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_a_report_outside_the_lease_is_refused() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, _io) = make(temp.path(), None, None);
        let (a, b) = (path("buck-out/v2/gen/a"), path("buck-out/v2/gen/b"));

        let lease = dm.prepare_outputs(vec![a.clone()]).await?;
        let err = dm
            .declare_existing(
                &lease,
                vec![DeclareArtifactPayload {
                    path: b.clone(),
                    artifact: file("B"),
                }],
            )
            .await
            .expect_err("`b` is not under the lease");
        assert!(format!("{err:#}").contains("outside the write roots"));
        // A lease this materializer did not grant is refused too.
        let err = dm
            .declare_existing(
                &WriteLease::empty(),
                vec![DeclareArtifactPayload {
                    path: a.clone(),
                    artifact: file("A"),
                }],
            )
            .await
            .expect_err("a no-op lease grants nothing");
        assert!(format!("{err:#}").contains("did not grant"));
        assert!(!dm.has_artifact_at(a).await?);
        assert!(!dm.has_artifact_at(b).await?);
        drop(lease);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_a_path_inside_a_tracked_directory() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, io) = make(temp.path(), None, None);
        let d = path("buck-out/v2/gen/d");

        drop(report(&dm, &d, dir(&[("a", "A"), ("b", "B")])).await?);
        // A projection with the directory's own content is free.
        materialize_ok(
            &dm,
            vec![(d.join(ForwardRelativePath::unchecked_new("a")), file("A"))],
        )
        .await?;
        assert_eq!(io.take_log(), vec![]);
        assert!(
            dm.has_artifact_at(d.join(ForwardRelativePath::unchecked_new("b")))
                .await?
        );
        assert_eq!(
            dm.get_artifact_entries_for_materialized_paths(
                vec![d.join(ForwardRelativePath::unchecked_new("a"))],
                false
            )
            .await?
            .len(),
            1
        );

        // Other content at one file inside it writes that file and keeps the rest tracked.
        let a = d.join(ForwardRelativePath::unchecked_new("a"));
        materialize_ok(&dm, vec![(a.clone(), file("A2"))]).await?;
        assert_eq!(io.take_log(), vec![(Op::Materialize, a.clone())]);
        assert!(
            dm.has_artifact_at(d.join(ForwardRelativePath::unchecked_new("b")))
                .await?
        );
        assert!(dm.tracks(&a, &file("A2")).await?);
        assert!(!dm.tracks(&d, &dir(&[("a", "A"), ("b", "B")])).await?);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_a_directory_around_a_read_held_file_does_not_wait_for_it() -> buck2_error::Result<()>
{
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, io) = make(temp.path(), None, None);
        let d = path("buck-out/v2/gen/d");
        let b = d.join(ForwardRelativePath::unchecked_new("b"));

        // One action reads the projection `d/b` and keeps reading it.
        let reading = materialize_held(&dm, vec![(b.clone(), file("B"))]).await?;
        assert_eq!(io.take_log(), vec![(Op::Materialize, b.clone())]);

        // Another wants all of `d`, of which `b` is already there: it goes ahead without waiting
        // for the reader, and afterwards `d` is tracked whole.
        let whole = dir(&[("a", "A"), ("b", "B")]);
        timeout(SLOW, materialize_ok(&dm, vec![(d.clone(), whole.dupe())]))
            .await
            .expect("the write on `d` excludes `d/b` and waits for nobody")?;
        assert_eq!(io.take_log(), vec![(Op::Materialize, d.clone())]);
        assert!(dm.tracks(&d, &whole).await?);
        drop(reading);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_dep_regions_are_roots_of_their_own() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, io) = make(temp.path(), None, None);
        let p = path("buck-out/v2/gen/link");
        let target = path("buck-out/v2/gen/target");

        let value = with_dep(&file("L"), "buck-out/v2/gen/target", &file("T"));
        materialize_ok(&dm, vec![(p.clone(), value.dupe())]).await?;
        assert_eq!(
            sorted(io.take_log()),
            vec![
                (Op::Materialize, p.clone()),
                (Op::Materialize, target.clone())
            ]
        );
        assert!(dm.has_artifact_at(target.clone()).await?);

        // A dep outside buck-out is not the materializer's to write.
        let value = with_dep(&file("L2"), "source/file", &file("S"));
        materialize_ok(&dm, vec![(p.clone(), value)]).await?;
        assert_eq!(io.take_log(), vec![(Op::Materialize, p.clone())]);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_each_pair_gets_its_own_result() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, io) = make(temp.path(), None, None);
        let (good, bad) = (path("buck-out/v2/gen/good"), path("buck-out/v2/gen/bad"));
        io.set_fail_on(vec![bad.clone()]);

        let response = dm
            .materialize(request(vec![
                (good.clone(), file("G")),
                (bad.clone(), file("B")),
            ]))
            .await?;
        assert!(response.results[0].is_ok());
        assert!(response.results[1].is_err());
        assert!(dm.has_artifact_at(good).await?);
        assert!(!dm.has_artifact_at(bad.clone()).await?);
        drop(response);

        // The failed root was released with the response; the next request writes it itself.
        io.set_fail_on(vec![]);
        materialize_ok(&dm, vec![(bad.clone(), file("B"))]).await?;
        assert!(dm.has_artifact_at(bad).await?);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_a_second_request_waits_for_the_writer_and_then_shares() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let p = path("buck-out/v2/gen/out");
        let (dm, io) = make_slow(temp.path(), &[(&p, SLOW)]);

        let first = tokio::spawn({
            let dm = dm.dupe();
            let p = p.clone();
            async move { materialize_held(&dm, vec![(p, file("A"))]).await }
        });
        sleep(A_BIT).await;
        let second = materialize_held(&dm, vec![(p.clone(), file("A"))]).await?;
        let first = first.await.unwrap()?;
        // One download, shared: the second was granted read once the first had reported.
        assert_eq!(io.take_log(), vec![(Op::Materialize, p.clone())]);
        drop((first, second));
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_a_root_waiting_for_a_writer_holds_up_no_other_root() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (p, q) = (path("buck-out/v2/gen/p"), path("buck-out/v2/gen/q"));
        let (dm, io) = make_slow(temp.path(), &[(&p, SLOW)]);

        let first = tokio::spawn({
            let dm = dm.dupe();
            let p = p.clone();
            async move { materialize_held(&dm, vec![(p, file("P"))]).await }
        });
        sleep(A_BIT).await;
        // `p` is being written by the first request; `q` is not on disk. The second request
        // waits for `p` but downloads `q` in the meantime.
        let second = tokio::spawn({
            let dm = dm.dupe();
            let (p, q) = (p.clone(), q.clone());
            async move { materialize_held(&dm, vec![(p, file("P")), (q, file("Q"))]).await }
        });
        sleep(A_BIT).await;
        assert!(!second.is_finished(), "`p` is still being written");
        assert_eq!(io.take_log(), vec![(Op::Materialize, q.clone())]);
        let first = first.await.unwrap()?;
        let second = second.await.unwrap()?;
        assert_eq!(
            io.take_log(),
            vec![(Op::Materialize, p.clone())],
            "`p` was shared, not downloaded again"
        );
        drop((first, second));
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_a_prepared_output_blocks_readers_until_it_is_reported() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, io) = make(temp.path(), None, None);
        let p = path("buck-out/v2/gen/out");

        let lease = dm.prepare_outputs(vec![p.clone()]).await?;
        let reader = tokio::spawn({
            let dm = dm.dupe();
            let p = p.clone();
            async move { materialize_held(&dm, vec![(p, file("A"))]).await }
        });
        sleep(A_BIT).await;
        assert!(!reader.is_finished(), "the producer still holds `out`");

        // Once the producer has reported, the reader finds the content there and shares it,
        // while the producer still holds its lease.
        dm.declare_existing(
            &lease,
            vec![DeclareArtifactPayload {
                path: p.clone(),
                artifact: file("A"),
            }],
        )
        .await?;
        let held = timeout(SLOW, reader)
            .await
            .expect("reported content is readable at once")
            .unwrap()?;
        assert_eq!(io.take_log(), vec![], "nothing was downloaded");
        drop((held, lease));
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_a_dropped_request_hands_its_download_to_the_next() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let p = path("buck-out/v2/gen/out");
        let (dm, io) = make_slow(temp.path(), &[(&p, SLOW)]);

        let first = tokio::spawn({
            let dm = dm.dupe();
            let p = p.clone();
            async move { materialize_held(&dm, vec![(p, file("A"))]).await }
        });
        sleep(A_BIT).await;
        let second = tokio::spawn({
            let dm = dm.dupe();
            let p = p.clone();
            async move { materialize_held(&dm, vec![(p, file("A"))]).await }
        });
        sleep(A_BIT).await;
        // The first requester goes away while its download runs and someone waits for the same
        // content: the download is handed over, not restarted.
        first.abort();
        let second = second.await.unwrap()?;
        assert_eq!(io.take_log(), vec![(Op::Materialize, p.clone())]);
        assert!(dm.has_artifact_at(p).await?);
        drop(second);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_a_handed_over_download_restarts_when_the_plans_type_its_links_differently()
-> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        // `pkg/link` points at `payload`.
        let (pkg, payload) = (path("buck-out/v2/gen/pkg"), path("buck-out/v2/gen/payload"));
        let links = dir_with_link("../payload")?;
        let directory = || dir(&[("child", "C")]);
        for (typed_links, case, wanted_first, wanted_second, downloads) in [
            // The first request's directory link suits the second.
            (
                true,
                "a directory, then another",
                Some(directory()),
                Some(dir(&[("other", "O")])),
                1,
            ),
            // The first request's directory link would not suit the second.
            (
                true,
                "a directory, then a file",
                Some(directory()),
                Some(file("P")),
                2,
            ),
            // The second request leaves the link to the disk, so the first request's typed
            // download is adopted.
            (true, "a file, then nothing", Some(file("P")), None, 1),
            // The first request left the link to the disk, so it does not serve a typed plan.
            (
                true,
                "nothing, then a directory",
                None,
                Some(directory()),
                2,
            ),
            // A link without a type suits any target.
            (
                false,
                "a directory, then a file",
                Some(directory()),
                Some(file("P")),
                1,
            ),
        ] {
            let temp = ProjectRootTemp::new()?;
            let (dm, io) = make_slow_typing_links(temp.path(), &[(&pkg, SLOW)], typed_links);

            let first = tokio::spawn({
                let dm = dm.dupe();
                let mut wants = vec![(pkg.clone(), links.dupe())];
                wants.extend(wanted_first.map(|wanted| (payload.clone(), wanted)));
                async move { materialize_held(&dm, wants).await }
            });
            sleep(A_BIT).await;
            let second = tokio::spawn({
                let dm = dm.dupe();
                let mut wants = vec![(pkg.clone(), links.dupe())];
                wants.extend(wanted_second.map(|wanted| (payload.clone(), wanted)));
                async move { materialize_held(&dm, wants).await }
            });
            sleep(A_BIT).await;
            first.abort();
            let second = second.await.unwrap()?;
            assert_eq!(
                io.take_log()
                    .into_iter()
                    .filter(|entry| *entry == (Op::Materialize, pkg.clone()))
                    .count(),
                downloads,
                "`pkg` downloads when the requests want {case} at `payload`, links typed: {typed_links}"
            );
            drop(second);
            // Adopting a typed task under an untyped-target plan must still record the task's
            // actual link type so a later request with the opposite type re-downloads.
            if case == "a file, then nothing" {
                let third = materialize_held(
                    &dm,
                    vec![(pkg.clone(), links.dupe()), (payload.clone(), directory())],
                )
                .await?;
                assert_eq!(
                    io.take_log()
                        .into_iter()
                        .filter(|entry| *entry == (Op::Materialize, pkg.clone()))
                        .count(),
                    1,
                    "adopted file link should re-download when a later request wants a directory"
                );
                drop(third);
            }
            abort(dm);
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_a_finished_download_is_read_only_by_requests_that_type_its_links_alike()
-> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        // `pkg/link` points at `payload`, which the first request wants as a directory.
        let (pkg, payload) = (path("buck-out/v2/gen/pkg"), path("buck-out/v2/gen/payload"));
        let links = dir_with_link("../payload")?;
        for (typed_links, case, wanted_second, downloads) in [
            // The first request's directory link suits the second.
            (true, "another directory", Some(dir(&[("other", "O")])), 1),
            // The first request's directory link would not suit the second.
            (true, "a file", Some(file("P")), 2),
            // The second request leaves the link's type to the disk, so any link suits it.
            (true, "nothing", None, 1),
            // A link without a type suits any target.
            (false, "a file", Some(file("P")), 1),
        ] {
            let temp = ProjectRootTemp::new()?;
            let (dm, io) = make_slow_typing_links(temp.path(), &[], typed_links);
            for wanted in [Some(dir(&[("child", "C")])), wanted_second] {
                let mut wants = vec![(pkg.clone(), links.dupe())];
                wants.extend(wanted.map(|wanted| (payload.clone(), wanted)));
                drop(materialize_held(&dm, wants).await?);
            }
            assert_eq!(
                io.take_log()
                    .into_iter()
                    .filter(|entry| *entry == (Op::Materialize, pkg.clone()))
                    .count(),
                downloads,
                "`pkg` downloads when the second request wants {case} at `payload`, links typed: {typed_links}"
            );
            abort(dm);
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_a_restart_keeps_the_types_of_a_downloads_links() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        // `pkg/link` points at `payload`, which the first daemon's request wants as a directory.
        let (pkg, payload) = (path("buck-out/v2/gen/pkg"), path("buck-out/v2/gen/payload"));
        let links = dir_with_link("../payload")?;
        for (typed_links, case, wanted_second, downloads) in [
            // The directory link from before the restart suits the second request.
            (true, "another directory", Some(dir(&[("other", "O")])), 0),
            // The directory link from before the restart would not suit the second request.
            (true, "a file", Some(file("P")), 1),
            // The second request leaves the link's type to the disk, so any link suits it.
            (true, "nothing", None, 0),
            // A link without a type suits any target.
            (false, "a file", Some(file("P")), 0),
        ] {
            let temp = ProjectRootTemp::new()?;
            let fs = temp.path().dupe();
            let (db, _) = testing_materializer_state_sqlite_db(&fs, versions(), metadata(), None)?;
            let (dm, _io) = typing_links(make(&fs, Some(db), None), typed_links);
            let wants = vec![
                (pkg.clone(), links.dupe()),
                (payload.clone(), dir(&[("child", "C")])),
            ];
            drop(materialize_held(&dm, wants).await?);
            abort(dm);

            let (db, state) =
                testing_materializer_state_sqlite_db(&fs, versions(), metadata(), None)?;
            let (dm, io) = typing_links(make(&fs, Some(db), Some(state?)), typed_links);
            let mut wants = vec![(pkg.clone(), links.dupe())];
            wants.extend(wanted_second.map(|wanted| (payload.clone(), wanted)));
            drop(materialize_held(&dm, wants).await?);
            assert_eq!(
                io.take_log()
                    .into_iter()
                    .filter(|entry| *entry == (Op::Materialize, pkg.clone()))
                    .count(),
                downloads,
                "`pkg` downloads after a restart when the request wants {case} at `payload`, links typed: {typed_links}"
            );
            abort(dm);
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_a_dropped_request_with_no_one_waiting_parks_its_download() -> buck2_error::Result<()>
{
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let p = path("buck-out/v2/gen/out");
        let (dm, io) = make_slow(temp.path(), &[(&p, SLOW)]);

        let first = tokio::spawn({
            let dm = dm.dupe();
            let p = p.clone();
            async move { materialize_held(&dm, vec![(p, file("A"))]).await }
        });
        sleep(A_BIT).await;
        first.abort();
        sleep(A_BIT).await;
        // Nobody wanted it, so it was cancelled and parked; the next request drains it and,
        // since it cannot have been adopted, writes the content itself.
        materialize_ok(&dm, vec![(p.clone(), file("A"))]).await?;
        assert_eq!(
            io.take_log(),
            vec![(Op::Materialize, p.clone()), (Op::Materialize, p.clone())]
        );
        assert!(dm.has_artifact_at(p).await?);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_a_request_holds_its_outputs_for_writing() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, _io) = make(temp.path(), None, None);
        let (input, output) = (path("buck-out/v2/gen/in"), path("buck-out/v2/gen/out"));
        drop(report(&dm, &output, file("old")).await?);

        let response = dm
            .materialize(MaterializeRequest {
                artifacts: vec![(input.clone(), file("I"))],
                outputs: vec![output.clone()],
                purpose: MaterializationPurpose::IntermediateOnly,
                re_use_case: RemoteExecutorUseCase::buck2_default(),
            })
            .await?;
        assert!(response.results[0].is_ok());
        assert!(!dm.has_artifact_at(output.clone()).await?, "untracked");
        // Another producer of the same output waits for this one.
        assert!(
            timeout(A_BIT, dm.prepare_outputs(vec![output.clone()]))
                .await
                .is_err()
        );
        let (read, outputs) = response.into_leases()?;
        let outputs = outputs.expect("the request had outputs");
        dm.declare_existing(
            &outputs,
            vec![DeclareArtifactPayload {
                path: output.clone(),
                artifact: file("new"),
            }],
        )
        .await?;
        drop((read, outputs));
        drop(
            timeout(SLOW, dm.prepare_outputs(vec![output]))
                .await
                .unwrap()?,
        );
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_fill_keeps_a_matching_root_and_remakes_any_other() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path().dupe();
        let (dm, io) = make(&fs, None, None);
        let output = path("buck-out/v2/gen/out");
        let cancellations = CancellationContext::testing();
        let fill = async |lease: &WriteLease, value: ArtifactValue| {
            dm.fill(
                lease,
                output.clone(),
                value,
                RemoteExecutorUseCase::buck2_default(),
                &cancellations,
            )
            .await
        };

        // Tracked with the wanted content: kept, nothing fetched; the run reports it again.
        fs.write_file(&output, "old", false)?;
        drop(report(&dm, &output, file("old")).await?);
        io.take_log();
        let lease = dm.prepare_outputs(vec![output.clone()]).await?;
        fill(&lease, file("old")).await?;
        assert_eq!(io.take_log(), vec![]);
        assert_eq!(std::fs::read_to_string(fs.resolve(&output))?, "old");
        dm.declare_existing(
            &lease,
            vec![DeclareArtifactPayload {
                path: output.clone(),
                artifact: file("old"),
            }],
        )
        .await?;
        drop(lease);

        // Tracked with other content: replaced.
        let lease = dm.prepare_outputs(vec![output.clone()]).await?;
        fill(&lease, file("new")).await?;
        assert_eq!(io.take_log(), vec![(Op::Materialize, output.clone())]);
        drop(lease);

        // Untracked, whatever is there: replaced, what was there gone first.
        let lease = dm.prepare_outputs(vec![output.clone()]).await?;
        fs.write_file(&output, "left behind", false)?;
        fill(&lease, file("new")).await?;
        assert_eq!(io.take_log(), vec![(Op::Materialize, output.clone())]);
        assert!(!fs.resolve(&output).exists());
        drop(lease);
        abort(dm);
        Ok(())
    })
    .await
}

/// A materializer over a sqlite db, persisting access times as `updates` says.
fn make_persisting(
    fs: &ProjectRoot,
    updates: AccessTimesUpdates,
) -> buck2_error::Result<Arc<DiskStateMaterializer<StubIoHandler>>> {
    let (db, _) = testing_materializer_state_sqlite_db(fs, versions(), metadata(), None)?;
    let mut configs = configs();
    configs.update_access_times = updates;
    let (dm, _io) = make_with_configs(fs, StubIoHandler::new(fs.dupe()), Some(db), None, configs);
    Ok(dm)
}

/// A read of a tracked root bumps its access time, which waits for a flush to sqlite.
#[tokio::test]
async fn test_a_read_buffers_an_access_time_bump() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let dm = make_persisting(temp.path(), AccessTimesUpdates::Partial)?;
        let p = path("buck-out/v2/gen/read");
        drop(report(&dm, &p, file("read")).await?);
        assert_eq!(dm.pending_access_times().await?, 0);
        materialize_ok(&dm, vec![(p.clone(), file("read"))]).await?;
        assert_eq!(dm.pending_access_times().await?, 1);
        dm.flush_all_access_times().await?;
        assert_eq!(dm.pending_access_times().await?, 0);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn test_access_times_are_flushed_on_the_period() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let dm = make_persisting(temp.path(), AccessTimesUpdates::Full)?;
        let p = path("buck-out/v2/gen/read");
        drop(report(&dm, &p, file("read")).await?);
        materialize_ok(&dm, vec![(p.clone(), file("read"))]).await?;
        // Paused time passes as the test waits; the flush comes on its period.
        let mut pending = usize::MAX;
        for _ in 0..30 {
            pending = dm.pending_access_times().await?;
            if pending == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert_eq!(pending, 0);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_access_times_are_not_kept_when_disabled() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let dm = make_persisting(temp.path(), AccessTimesUpdates::Disabled)?;
        let p = path("buck-out/v2/gen/read");
        drop(report(&dm, &p, file("read")).await?);
        materialize_ok(&dm, vec![(p.clone(), file("read"))]).await?;
        assert_eq!(dm.pending_access_times().await?, 0);
        abort(dm);
        Ok(())
    })
    .await
}

/// A final-output materialization of a root tracked as an intermediate makes it a final output,
/// which a restart sees.
#[tokio::test]
async fn test_a_final_output_materialization_promotes_a_tracked_root() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path().dupe();
        let (db, _) = testing_materializer_state_sqlite_db(&fs, versions(), metadata(), None)?;
        let (dm, _io) = make(&fs, Some(db), None);
        let p = path("buck-out/v2/gen/promoted");
        drop(report(&dm, &p, file("promoted")).await?);
        let mut final_output = request(vec![(p.clone(), file("promoted"))]);
        final_output.purpose = MaterializationPurpose::FinalOutput { required: true };
        let mut response = dm.materialize(final_output).await?;
        for result in std::mem::take(&mut response.results) {
            result?;
        }
        drop(response);
        abort(dm);
        let (_, state) = testing_materializer_state_sqlite_db(&fs, versions(), metadata(), None)?;
        let entry = state?
            .into_iter()
            .find(|entry| entry.path == p)
            .expect("the root is persisted");
        assert_eq!(entry.classification, ArtifactClassification::FinalOutput);
        Ok(())
    })
    .await
}

/// The store finds content a tracked path holds out of that path, and content no tracked path
/// holds not at all.
#[tokio::test]
async fn test_the_store_finds_content_out_of_a_tracked_path() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path().dupe();
        let (dm, _io) = make(&fs, None, None);
        let digest = |content: &str| {
            FileDigest::from_content(
                content.as_bytes(),
                DigestConfig::testing_default().cas_digest_config(),
            )
        };
        let p = path("buck-out/v2/gen/out");
        fs.write_file(&p, "on disk", false)?;
        // Tracked, with nothing holding its digest: the store let go of the report's copy.
        drop(report(&dm, &p, file("on disk")).await?);
        dm.store().flush_collector().await;
        let copy = fs.resolve(path("buck-out/v2/gen/copy"));
        assert!(!in_store(&dm, b"on disk", &copy).await?);

        let found = dm.store().find(&digest("on disk"), false, &*dm).await?;
        assert!(found.is_some());
        assert!(in_store(&dm, b"on disk", &copy).await?);
        assert!(
            dm.store()
                .find(&digest("nowhere"), false, &*dm)
                .await?
                .is_none()
        );
        // Held by the store already: nothing to do, and no path needed.
        std::fs::remove_file(fs.resolve(&p))?;
        assert!(
            dm.store()
                .find(&digest("on disk"), false, &*dm)
                .await?
                .is_some()
        );
        drop(found);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_tracked_state_survives_a_restart() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path().dupe();
        let (db, _) = testing_materializer_state_sqlite_db(&fs, versions(), metadata(), None)?;
        let (dm, io) = make(&fs, Some(db), None);
        let (p, d) = (path("buck-out/v2/gen/out"), path("buck-out/v2/gen/d"));
        materialize_ok(
            &dm,
            vec![
                (p.clone(), file("A")),
                (d.clone(), dir(&[("a", "A"), ("b", "B")])),
            ],
        )
        .await?;
        io.take_log();
        // Expanding a directory rewrites its rows too.
        let a = d.join(ForwardRelativePath::unchecked_new("a"));
        materialize_ok(&dm, vec![(a.clone(), file("A2"))]).await?;
        io.take_log();
        abort(dm);
        // The stub downloads nothing; what the rows say is on disk has to be there for the next
        // daemon's check of them.
        let b = d.join(ForwardRelativePath::unchecked_new("b"));
        fs.write_file(&p, "A", false)?;
        fs.write_file(&a, "A2", false)?;
        fs.write_file(&b, "B", false)?;

        let (db, state) = testing_materializer_state_sqlite_db(&fs, versions(), metadata(), None)?;
        let state = state?;
        let (dm, io) = make(&fs, Some(db), Some(state));
        materialize_ok(
            &dm,
            vec![
                (p.clone(), file("A")),
                (a.clone(), file("A2")),
                (b, file("B")),
            ],
        )
        .await?;
        assert_eq!(io.take_log(), vec![], "everything came back from sqlite");
        abort(dm);
        Ok(())
    })
    .await
}

/// A root loaded from sqlite is checked against disk, kind and size, the first time it is read:
/// one that is not there as the rows said is forgotten and put there again, and its rows with it.
#[tokio::test]
async fn test_a_loaded_root_is_trusted_as_the_rows_say() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path().dupe();
        let (db, _) = testing_materializer_state_sqlite_db(&fs, versions(), metadata(), None)?;
        let (dm, io) = make(&fs, Some(db), None);
        let (gone, changed, d) = (
            path("buck-out/v2/gen/gone"),
            path("buck-out/v2/gen/changed"),
            path("buck-out/v2/gen/dir"),
        );
        materialize_ok(
            &dm,
            vec![
                (gone.clone(), file("A")),
                (changed.clone(), file("A")),
                (d.clone(), dir(&[("a", "A"), ("b", "B")])),
            ],
        )
        .await?;
        io.take_log();
        abort(dm);
        // Disk disagrees with the rows: one file gone, one of another size, one directory with a
        // directory where a file was. The rows are trusted all the same: nothing is checked,
        // nothing is put there again.
        fs.write_file(&changed, "longer", false)?;
        fs.write_file(d.join(ForwardRelativePath::unchecked_new("a")), "A", false)?;
        std::fs::create_dir_all(fs.resolve(d.join(ForwardRelativePath::unchecked_new("b"))))?;

        let (db, state) = testing_materializer_state_sqlite_db(&fs, versions(), metadata(), None)?;
        let (dm, io) = make(&fs, Some(db), Some(state?));
        materialize_ok(
            &dm,
            vec![
                (gone.clone(), file("A")),
                (changed.clone(), file("A")),
                (d.clone(), dir(&[("a", "A"), ("b", "B")])),
            ],
        )
        .await?;
        assert_eq!(io.take_log(), vec![]);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_clean_stale_deletes_what_this_daemon_has_not_used() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path().dupe();
        let (p, d) = (path("buck-out/v2/gen/p"), path("buck-out/v2/gen/d"));
        let (dm, _io) =
            restarted_with(&fs, vec![(p.clone(), file("P")), (d.clone(), file("D"))]).await?;
        fs.write_file(path("buck-out/v2/gen/junk"), "J", false)?;
        // Using `p` makes it this daemon's; `d` is only what a previous one left.
        materialize_ok(&dm, vec![(p.clone(), file("P"))]).await?;

        let stats = dm
            .clean_stale_artifacts(clean_unused())
            .await?
            .stats
            .expect("stats");
        assert!(stats.used_disk_space_bytes_start.is_some());
        assert!(stats.used_disk_space_bytes_end.is_some());
        assert_eq!(
            (
                stats.stale_artifact_count,
                stats.retained_artifact_count,
                stats.untracked_artifact_count,
                stats.cleaned_artifact_count,
            ),
            (1, 1, 1, 2)
        );
        assert!(dm.has_artifact_at(p).await?);
        assert!(!dm.has_artifact_at(d).await?);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_clean_stale_leaves_what_someone_holds() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path().dupe();
        let (dm, _io) = make(&fs, None, None);
        // An output being produced is untracked on disk and held for writing.
        let out = path("buck-out/v2/gen/out");
        let lease = dm.prepare_outputs(vec![out.clone()]).await?;
        fs.write_file(&out, "half", false)?;

        let stats = dm
            .clean_stale_artifacts(clean_unused())
            .await?
            .stats
            .expect("stats");
        assert_eq!(
            (stats.untracked_artifact_count, stats.cleaned_artifact_count),
            (1, 0)
        );
        drop(lease);
        let stats = dm
            .clean_stale_artifacts(clean_unused())
            .await?
            .stats
            .expect("stats");
        assert_eq!(
            (stats.untracked_artifact_count, stats.cleaned_artifact_count),
            (1, 1)
        );
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_clean_stale_dry_run_deletes_nothing() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path().dupe();
        let d = path("buck-out/v2/gen/d");
        let (dm, _io) = restarted_with(&fs, vec![(d.clone(), file("D"))]).await?;
        let stats = dm
            .clean_stale_artifacts(CleanStaleArtifactsArgs {
                dry_run: true,
                ..clean_unused()
            })
            .await?
            .stats
            .expect("stats");
        assert!(stats.used_disk_space_bytes_start.is_some());
        assert!(stats.used_disk_space_bytes_end.is_some());
        assert_eq!(
            (stats.stale_artifact_count, stats.cleaned_artifact_count),
            (1, 0)
        );
        assert!(dm.has_artifact_at(d).await?);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_an_active_root_stays_when_its_upload_fails() -> buck2_error::Result<()> {
    use crate::materializers::v2::clean_stale_policy::DEFAULT_MAX_ADAPTIVE_ROUNDS;
    use crate::materializers::v2::clean_stale_policy::LowDiskCleanConfig;
    use crate::materializers::v2::clean_stale_policy::LowDiskCleanMode;
    use crate::materializers::v2::clean_stale_policy::UnmaterializationUploadConfig;

    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path().dupe();
        // The configured low-disk policy at a threshold nothing is above: every retained root
        // is promoted, and active intermediates are unmaterialized, uploaded first when the CAS
        // is not known to hold them. The stub cannot upload.
        let mut configs = configs();
        configs.ttl_refresh_frequency = Duration::from_secs(3600);
        configs.clean_stale_config = CleanStaleConfig {
            low_disk: Some(LowDiskCleanConfig {
                threshold_percent: 100.0,
                mode: LowDiskCleanMode::Adaptive {
                    min_ttl: Duration::ZERO,
                    delete_intermediate_within_min_ttl: true,
                    unmaterialize_active: true,
                    unmaterialization_threshold_percent: 100.0,
                    max_rounds: DEFAULT_MAX_ADAPTIVE_ROUNDS,
                },
            }),
            unmaterialize_upload: Some(UnmaterializationUploadConfig {
                re_use_case: RemoteExecutorUseCase::buck2_default(),
                max_bytes: 1 << 30,
            }),
            ..CleanStaleConfig::default()
        };
        let (dm, _io) = make_with_configs(&fs, StubIoHandler::new(fs.dupe()), None, None, configs);
        let p = path("buck-out/v2/gen/p");
        drop(report(&dm, &p, file("P")).await?);
        fs.write_file(&p, "P", false)?;

        let stats = dm
            .clean_stale_artifacts(CleanStaleArtifactsArgs {
                policy: CleanStaleArtifactsPolicy::Configured,
                dry_run: false,
                tracked_only: false,
                origin: buck2_data::clean_stale_result::Origin::CleanCommand,
            })
            .await?
            .stats
            .expect("stats");
        // Promoted by the policy, so counted as selected rather than as active retained.
        assert_eq!(stats.retained_artifact_count, 1);
        assert_eq!(stats.adaptive_unmaterialization_selected_artifact_count, 1);
        assert_eq!(stats.unmaterialization_upload_attempted_artifact_count, 1);
        assert_eq!(stats.unmaterialization_upload_failed_artifact_count, 1);
        assert_eq!(stats.cleaned_artifact_count, 0);
        assert!(dm.has_artifact_at(p).await?, "still tracked, still there");
        abort(dm);
        Ok(())
    })
    .await
}

/// An interrupt in a later adaptive round ends the clean on that round's outcome: the disk
/// re-measured before the round only feeds `finish` when no round follows, so the stale
/// measurement must not rewrite the outcome and shortfall.
#[tokio::test]
async fn test_interrupted_second_round_skips_finish() -> buck2_error::Result<()> {
    use crate::materializers::v2::clean_stale_policy::LowDiskCleanConfig;
    use crate::materializers::v2::clean_stale_policy::LowDiskCleanMode;

    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path().dupe();
        // Three 300-byte retained artifacts. The scripted disk reports 100 bytes free of 1000
        // before the clean and 300 after the first round, against a 35% threshold that needs
        // 250 then 50 more: the first round promotes `a`, the second `b`, and the interrupt
        // lands in the second round's sweep.
        let contents = "x".repeat(300);
        let (a, b, c) = (
            path("buck-out/v2/gen/a"),
            path("buck-out/v2/gen/b"),
            path("buck-out/v2/gen/c"),
        );
        let (db, _) = testing_materializer_state_sqlite_db(&fs, versions(), metadata(), None)?;
        let (dm, _) = make(&fs, Some(db), None);
        for p in [&a, &b, &c] {
            drop(report(&dm, p, file(&contents)).await?);
            fs.write_file(p, contents.clone(), false)?;
        }
        abort(dm);

        let (deletions_tx, mut deletions_rx) = tokio::sync::mpsc::unbounded_channel();
        let io = StubIoHandler::new(fs.dupe())
            .with_clean_rendezvous(deletions_tx)
            .with_synced_disk_space_stats(vec![
                DiskSpaceStats {
                    free_space: 100,
                    total_space: 1000,
                },
                DiskSpaceStats {
                    free_space: 300,
                    total_space: 1000,
                },
            ]);
        let mut configs = configs();
        configs.clean_stale_config = CleanStaleConfig {
            low_disk: Some(LowDiskCleanConfig {
                threshold_percent: 35.0,
                mode: LowDiskCleanMode::Adaptive {
                    min_ttl: Duration::ZERO,
                    delete_intermediate_within_min_ttl: true,
                    unmaterialize_active: false,
                    unmaterialization_threshold_percent: 35.0,
                    max_rounds: 8,
                },
            }),
            ..CleanStaleConfig::default()
        };
        let (db, state) = testing_materializer_state_sqlite_db(&fs, versions(), metadata(), None)?;
        let (dm, _) = make_with_configs(&fs, io, Some(db), Some(state?), configs);

        let args = CleanStaleArtifactsArgs {
            policy: CleanStaleArtifactsPolicy::Configured,
            dry_run: false,
            tracked_only: false,
            origin: buck2_data::clean_stale_result::Origin::CleanCommand,
        };
        // Drives the deletions the sweeps hand over: the first round deletes `a` and goes
        // through, the second round reaches `b` and waits while the clean is interrupted.
        // Everything here is async, so this works on any executor.
        let driver = tokio::spawn({
            let dm = dm.dupe();
            async move {
                deletions_rx
                    .recv()
                    .await
                    .expect("the first round should delete")
                    .send(())
                    .expect("the first deletion should release");
                let release = deletions_rx
                    .recv()
                    .await
                    .expect("the second round should delete");
                let _guard = dm.prevent_background_cleanup().await;
                release
                    .send(())
                    .expect("the second deletion should release");
            }
        });
        let stats = dm
            .clean_stale_artifacts(args)
            .await?
            .stats
            .expect("clean-stale should return stats");
        driver.await.expect("the rendezvous driver should finish");
        // The interrupt ends the clean on the second round's `Satisfied` outcome: no `finish`
        // from the 300-byte measurement the round started at, which is still 50 bytes short.
        assert_eq!(
            stats.adaptive_shortfall_bytes, 0,
            "the stale pre-round measurement must not become the shortfall"
        );
        assert_eq!(stats.adaptive_stale_artifact_count, 2);
        assert_eq!(stats.retained_artifact_count, 1);
        abort(dm);
        Ok(())
    })
    .await
}

/// Under `readonly_outputs` a reported root's files lose their write bits, a write's as a local
/// action's, directories keep theirs, and an incremental action's run gets the bits back.
#[tokio::test]
async fn test_tracked_files_are_read_only_under_the_knob() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path().dupe();
        let mut configs = configs();
        configs.readonly_outputs = true;
        let (dm, _io) = make_with_configs(&fs, StubIoHandler::new(fs.dupe()), None, None, configs);
        let readonly = |p: &ProjectRelativePathBuf| -> buck2_error::Result<bool> {
            Ok(std::fs::metadata(fs.resolve(p))?.permissions().readonly())
        };

        let w = path("buck-out/v2/gen/written");
        let blocking = DummyBlockingExecutor { fs: fs.dupe() };
        write_locally(
            &*dm,
            &blocking,
            &fs,
            DigestConfig::testing_default(),
            WriteRequest {
                path: w.clone(),
                content: b"written".to_vec(),
                is_executable: false,
                path_kind: BuckOutPathKind::Configuration,
            },
        )
        .await?;
        assert!(readonly(&w)?, "a write's output");

        // A local action's outputs, with the modes the tool left.
        let d = path("buck-out/v2/gen/out");
        let (a, b) = (
            d.join(ForwardRelativePath::unchecked_new("a")),
            d.join(ForwardRelativePath::unchecked_new("b")),
        );
        fs.write_file(&a, "A", true)?;
        fs.write_file(&b, "B", false)?;
        let lease = report(&dm, &d, dir(&[("a", "A"), ("b", "B")])).await?;
        assert!(readonly(&a)? && readonly(&b)?, "a reported root's files");
        assert!(!readonly(&d)?, "directories stay writable");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(fs.resolve(&a))?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o555, "the executable bits stay");
        }
        drop(lease);

        // The run of an incremental action may write them again.
        let lease = dm.prepare_outputs(vec![d.clone()]).await?;
        dm.make_outputs_writable(&lease, vec![d.clone()]).await?;
        assert!(!readonly(&a)? && !readonly(&b)?);
        drop(lease);
        abort(dm);
        Ok(())
    })
    .await
}

/// Content an action makes goes to disk under `hold_or_take` and a report, as a local action's
/// output does, and the store holds it as it holds theirs; asked for again, the path is found
/// holding it and nothing is made.
#[tokio::test]
async fn test_produced_content_is_tracked_and_enters_the_store() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, io) = make(temp.path(), None, None);
        let blocking = DummyBlockingExecutor {
            fs: temp.path().dupe(),
        };
        let p = path("buck-out/v2/gen/written");
        let request = || WriteRequest {
            path: p.clone(),
            content: b"made under hold_or_take".to_vec(),
            is_executable: true,
            path_kind: BuckOutPathKind::Configuration,
        };
        let (value, produced) = write_locally(
            &*dm,
            &blocking,
            temp.path(),
            DigestConfig::testing_default(),
            request(),
        )
        .await?;
        assert_eq!(
            (value.dupe(), produced),
            (file_exec("made under hold_or_take"), Produced::Made)
        );
        assert_eq!(io.take_log(), vec![]);
        assert_eq!(
            std::fs::read_to_string(temp.path().resolve(&p))?,
            "made under hold_or_take"
        );
        assert!(dm.has_artifact_at(p.clone()).await?);
        let DirectoryEntry::Leaf(ActionDirectoryMember::File(file)) = value.entry() else {
            panic!("a write's value is a file");
        };
        assert!(
            file.digest.stash().is_some(),
            "the store holds what the CAS is not known to"
        );

        // Made again, the path is found holding it: nothing is written.
        #[cfg(unix)]
        let inode = inode_of(&temp.path().resolve(&p))?;
        let (_, produced) = write_locally(
            &*dm,
            &blocking,
            temp.path(),
            DigestConfig::testing_default(),
            request(),
        )
        .await?;
        assert_eq!(produced, Produced::Found);
        #[cfg(unix)]
        assert_eq!(
            inode_of(&temp.path().resolve(&p))?,
            inode,
            "the file was not replaced"
        );
        // Asked for as a reader, it is found tracked as wanted.
        materialize_ok(&dm, vec![(p.clone(), file_exec("made under hold_or_take"))]).await?;
        assert_eq!(io.take_log(), vec![]);
        abort(dm);
        Ok(())
    })
    .await
}

/// Content a previous daemon left on disk, in the rows and not in this daemon's store, is found
/// under `hold_or_take` and enters the store from its path; nothing is made.
#[tokio::test]
async fn test_content_a_previous_daemon_left_is_found_and_enters_the_store()
-> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let p = path("buck-out/v2/gen/written");
        let (dm, io) = restarted_with(
            temp.path(),
            vec![(p.clone(), file("left by a previous daemon"))],
        )
        .await?;
        temp.path()
            .write_file(&p, "left by a previous daemon", false)?;
        let blocking = DummyBlockingExecutor {
            fs: temp.path().dupe(),
        };
        #[cfg(unix)]
        let inode = inode_of(&temp.path().resolve(&p))?;
        // Held as a value would hold it; the store keeps content only while something does.
        let value = file("left by a previous daemon");
        let produced = produce_locally(&*dm, &blocking, p.clone(), value.dupe(), || {
            unreachable!("the path holds the content")
        })
        .await?;
        assert_eq!(produced, Produced::Found);
        assert_eq!(io.take_log(), vec![]);
        #[cfg(unix)]
        assert_eq!(
            inode_of(&temp.path().resolve(&p))?,
            inode,
            "the file was not replaced"
        );
        let out = temp.path().resolve(path("buck-out/v2/gen/out"));
        assert!(
            in_store(&dm, b"left by a previous daemon", &out).await?,
            "the store took the content from the path"
        );
        abort(dm);
        Ok(())
    })
    .await
}

/// What the store has is linked out of it; only the rest is asked of the CAS.
#[tokio::test]
async fn test_content_the_store_has_is_linked_rather_than_downloaded() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, io) = make(temp.path(), None, None);
        let content = b"from the store";
        // Held, as a value in a build would hold it: the store keeps what something holds.
        let held = TrackedFileDigest::from_content(content, CasDigestConfig::testing_default());
        dm.store()
            .insert_bytes(content.to_vec(), &held, false)
            .await?;

        // A file root the store serves needs nothing from the CAS.
        let p = path("buck-out/v2/gen/whole");
        materialize_ok(&dm, vec![(p.clone(), file("from the store"))]).await?;
        assert_eq!(io.take_log(), vec![]);
        assert_eq!(
            std::fs::read_to_string(temp.path().resolve(&p))?,
            "from the store"
        );
        assert!(dm.has_artifact_at(p).await?);

        // A directory with one file the store has and one it lacks: the served file is linked,
        // and the structure and the other file are the CAS's. Content of its own, which no
        // tracked path holds.
        let in_dir = b"from the store, in a directory";
        let held_in_dir =
            TrackedFileDigest::from_content(in_dir, CasDigestConfig::testing_default());
        dm.store()
            .insert_bytes(in_dir.to_vec(), &held_in_dir, false)
            .await?;
        let d = path("buck-out/v2/gen/dir");
        materialize_ok(
            &dm,
            vec![(
                d.clone(),
                dir(&[("a", "from the store, in a directory"), ("b", "not")]),
            )],
        )
        .await?;
        assert_eq!(io.take_log(), vec![(Op::Materialize, d.clone())]);
        assert_eq!(
            std::fs::read_to_string(
                temp.path()
                    .resolve(d.join(ForwardRelativePath::unchecked_new("a")))
            )?,
            "from the store, in a directory"
        );
        assert_eq!(dm.store().stats().served, 2);
        assert!(
            !temp
                .path()
                .resolve(d.join(ForwardRelativePath::unchecked_new("b")))
                .exists()
        );
        abort(dm);
        Ok(())
    })
    .await
}

/// Content tracked at another path comes from there, and the CAS is not asked.
#[tokio::test]
async fn test_content_tracked_elsewhere_is_copied_rather_than_downloaded() -> buck2_error::Result<()>
{
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, io) = make(temp.path(), None, None);
        let config = CasDigestConfig::testing_default();
        // In the CAS as far as the digest knows, so that the report puts nothing in the stash.
        let digest = TrackedFileDigest::new_expires(
            FileDigest::from_content(b"on disk already", config),
            Timestamp::now() + SignedDuration::from_hours(4),
            config,
        );
        let value = ArtifactValue::file(FileMetadata {
            digest: digest.dupe(),
            is_executable: false,
        });
        let first = path("buck-out/v2/gen/first");
        let on_disk = temp.path().resolve(&first);
        std::fs::create_dir_all(on_disk.parent().unwrap())?;
        std::fs::write(&on_disk, b"on disk already")?;
        drop(report(&dm, &first, value.dupe()).await?);
        let nowhere = temp.path().resolve(path("buck-out/v2/gen/nowhere"));
        assert!(!in_store(&dm, b"on disk already", &nowhere).await?);

        // A file root: copied from the first, nothing from the CAS.
        let second = path("buck-out/v2/gen/second");
        materialize_ok(&dm, vec![(second.clone(), value.dupe())]).await?;
        assert_eq!(io.take_log(), vec![]);
        assert_eq!(
            std::fs::read_to_string(temp.path().resolve(&second))?,
            "on disk already"
        );
        assert!(dm.has_artifact_at(second.clone()).await?);

        // Inside a directory: the copy, with the mode asked for; the rest is the CAS's.
        let d = path("buck-out/v2/gen/dir");
        let mut builder = ActionDirectoryBuilder::empty_exhaustive();
        builder.insert(
            ForwardRelativePath::unchecked_new("a"),
            DirectoryEntry::Leaf(ActionDirectoryMember::File(FileMetadata {
                digest: digest.dupe(),
                is_executable: true,
            })),
        )?;
        builder.insert(
            ForwardRelativePath::unchecked_new("b"),
            file("not").entry().dupe().map_dir(|d| d.into_builder()),
        )?;
        builder.mark_uniformly_exhaustive();
        let with_both = ArtifactValue::dir(
            builder
                .fingerprint(DigestConfig::testing_default().as_directory_serializer())
                .shared(&*INTERNER),
        );
        materialize_ok(&dm, vec![(d.clone(), with_both)]).await?;
        assert_eq!(io.take_log(), vec![(Op::Materialize, d.clone())]);
        let a = temp
            .path()
            .resolve(d.join(ForwardRelativePath::unchecked_new("a")));
        assert_eq!(std::fs::read_to_string(&a)?, "on disk already");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(std::fs::metadata(&a)?.permissions().mode() & 0o111 != 0);
            // The paths it could have come from keep the mode they were tracked with.
            for holder in [&first, &second] {
                let mode = std::fs::metadata(temp.path().resolve(holder))?
                    .permissions()
                    .mode();
                assert!(mode & 0o111 == 0, "`{holder}` became executable");
            }
        }
        assert!(
            !temp
                .path()
                .resolve(d.join(ForwardRelativePath::unchecked_new("b")))
                .exists()
        );
        abort(dm);
        Ok(())
    })
    .await
}

/// An action can leave its output with any mode, and Buck records only whether the output is
/// executable. Report an executable output with mode 04755 and a plain output with mode 0600.
/// Then materialize their content at other paths, where the materializer copies it from the
/// tracked paths. Each copy must have exactly 0755 or 0644 and an inode of its own, whichever
/// of reflink, hardlink and copy the filesystem allows. The tracked files must keep their
/// modes.
#[cfg(unix)]
#[tokio::test]
async fn test_a_copy_from_a_tracked_path_gets_the_canonical_mode() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, io) = make(temp.path(), None, None);
        for (name, mode, executable, expected) in [
            ("setuid", 0o4755, true, "755"),
            ("owner_only", 0o600, false, "644"),
        ] {
            let value = file_in_the_cas(&format!("{name} output, copied"), executable);
            let tracked = path(&format!("buck-out/v2/gen/{name}"));
            write_with_mode(
                temp.path(),
                &tracked,
                &format!("{name} output, copied"),
                mode,
            )?;
            drop(report(&dm, &tracked, value.dupe()).await?);

            let copy = path(&format!("buck-out/v2/art/{name}"));
            materialize_ok(&dm, vec![(copy.clone(), value.dupe())]).await?;
            assert_eq!(io.take_log(), vec![], "`{name}` came from the tracked path");
            let (tracked, copy) = (temp.path().resolve(&tracked), temp.path().resolve(&copy));
            assert_eq!(mode_of(&copy)?, expected, "`{name}`");
            assert_ne!(inode_of(&copy)?, inode_of(&tracked)?, "`{name}`");
            assert_eq!(mode_of(&tracked)?, format!("{mode:o}"), "`{name}`");
        }
        abort(dm);
        Ok(())
    })
    .await
}

/// Under `readonly_outputs`, reporting an output removes the write bits of its files. Report
/// an executable output with mode 0755 and an executable output with mode 04755. The reports
/// change their modes to 0555 and 04555. Then materialize their content at other paths, where
/// the materializer copies it from the tracked paths. Each copy must have exactly 0555. The
/// 04555 file does not have the read-only mode, so its copy must have an inode of its own.
/// The tracked files must keep the modes that the reports gave them.
#[cfg(unix)]
#[tokio::test]
async fn test_a_copy_from_a_sealed_tracked_path_gets_the_sealed_mode() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path().dupe();
        let mut configs = configs();
        configs.readonly_outputs = true;
        let (dm, io) = make_with_configs(&fs, StubIoHandler::new(fs.dupe()), None, None, configs);
        for (name, mode, sealed) in [("sealed", 0o755, "555"), ("sealed_setuid", 0o4755, "4555")] {
            let value = file_in_the_cas(&format!("{name} output, copied"), true);
            let tracked = path(&format!("buck-out/v2/gen/{name}"));
            write_with_mode(&fs, &tracked, &format!("{name} output, copied"), mode)?;
            drop(report(&dm, &tracked, value.dupe()).await?);
            assert_eq!(mode_of(&fs.resolve(&tracked))?, sealed, "`{name}` sealed");

            let copy = path(&format!("buck-out/v2/art/{name}"));
            materialize_ok(&dm, vec![(copy.clone(), value.dupe())]).await?;
            assert_eq!(io.take_log(), vec![], "`{name}` came from the tracked path");
            let (tracked, copy) = (fs.resolve(&tracked), fs.resolve(&copy));
            assert_eq!(mode_of(&copy)?, "555", "`{name}`");
            if sealed != "555" {
                assert_ne!(inode_of(&copy)?, inode_of(&tracked)?, "`{name}`");
            }
            assert_eq!(mode_of(&tracked)?, sealed, "`{name}`");
        }
        abort(dm);
        Ok(())
    })
    .await
}

/// Content a tracked path holds comes from that path even where the store holds it too, and
/// from the store when the path turns out not to have it.
#[tokio::test]
async fn test_a_tracked_path_is_asked_before_the_store() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, io) = make(temp.path(), None, None);
        let out = path("buck-out/v2/gen/out");
        // Held as the action's value holds it, so that the store keeps its copy.
        let built = file("tracked, and in the store too");
        drop(
            write_and_report(
                &dm,
                temp.path(),
                &out,
                "tracked, and in the store too",
                &built,
            )
            .await?,
        );
        let DirectoryEntry::Leaf(ActionDirectoryMember::File(metadata)) = built.entry() else {
            panic!("a file");
        };
        assert!(metadata.digest.stash().is_some());

        let second = path("buck-out/v2/gen/second");
        materialize_ok(&dm, vec![(second.clone(), built.dupe())]).await?;
        assert_eq!(io.take_log(), vec![]);
        assert_eq!(
            std::fs::read_to_string(temp.path().resolve(&second))?,
            "tracked, and in the store too"
        );
        assert_eq!(dm.store().stats().served, 0);

        // The first tracked path loses its file behind the core's back: the copy from it
        // fails, which is a soft error, and the store gives the content.
        std::fs::remove_file(temp.path().resolve(&out))?;
        let third = path("buck-out/v2/gen/third");
        materialize_ok(&dm, vec![(third.clone(), built.dupe())]).await?;
        assert_eq!(io.take_log(), vec![]);
        assert_eq!(
            std::fs::read_to_string(temp.path().resolve(&third))?,
            "tracked, and in the store too"
        );
        assert_eq!(dm.store().stats().served, 1);
        abort(dm);
        Ok(())
    })
    .await
}

/// A digest the CAS has as far as it knows, so that a report of it puts nothing in the stash.
fn in_cas(content: &[u8]) -> TrackedFileDigest {
    let config = CasDigestConfig::testing_default();
    TrackedFileDigest::new_expires(
        FileDigest::from_content(content, config),
        Timestamp::now() + SignedDuration::from_hours(4),
        config,
    )
}

/// The names of the files of `same_files`.
fn file_names(files: usize) -> Vec<String> {
    (0..files).map(|i| format!("pkg{i}/__init__.py")).collect()
}

/// A directory of `files` files of `digest`, as a link tree holds its `__init__.py`s.
fn same_files(digest: &TrackedFileDigest, files: usize) -> ArtifactValue {
    let mut builder = ActionDirectoryBuilder::empty_exhaustive();
    for name in file_names(files) {
        builder
            .insert(
                ForwardRelativePath::unchecked_new(&name),
                DirectoryEntry::Leaf(ActionDirectoryMember::File(FileMetadata {
                    digest: digest.dupe(),
                    is_executable: false,
                })),
            )
            .unwrap();
    }
    builder.mark_uniformly_exhaustive();
    ArtifactValue::dir(
        builder
            .fingerprint(DigestConfig::testing_default().as_directory_serializer())
            .shared(&*INTERNER),
    )
}

/// A directory of many files of one digest, which several tracked directories hold already:
/// every file is copied from a tracked path, and what that costs the index does not grow with
/// the files asked for or with the paths holding the digest.
#[tokio::test]
async fn test_files_of_one_digest_are_copied_from_one_holder() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        const TREES: usize = 3;
        const FILES: usize = 20;
        let temp = ProjectRootTemp::new()?;
        let (dm, io) = make(temp.path(), None, None);
        // Content of this test's own: the digest's record is shared with every other test.
        let content = "many files, copied from one holder";
        let value = same_files(&in_cas(content.as_bytes()), FILES);
        for t in 0..TREES {
            let tree = path(&format!("buck-out/v2/gen/tree{t}"));
            let lease = dm.prepare_outputs(vec![tree.clone()]).await?;
            for name in file_names(FILES) {
                let file = tree.join(ForwardRelativePath::unchecked_new(&name));
                temp.path().write_file(&file, content, false)?;
            }
            dm.declare_existing(
                &lease,
                vec![DeclareArtifactPayload {
                    path: tree,
                    artifact: value.dupe(),
                }],
            )
            .await?;
        }

        let offered = dm.index().offered();
        let wanted = path("buck-out/v2/gen/wanted");
        materialize_ok(&dm, vec![(wanted.clone(), value.dupe())]).await?;
        // The stub puts nothing on disk: what is there was copied.
        assert_eq!(io.take_log(), vec![(Op::Materialize, wanted.clone())]);
        for name in file_names(FILES) {
            let file = wanted.join(ForwardRelativePath::unchecked_new(&name));
            assert_eq!(
                std::fs::read_to_string(temp.path().resolve(&file))?,
                content
            );
        }
        assert_eq!(
            dm.index().offered() - offered,
            1,
            "one path serves every file of the digest"
        );
        abort(dm);
        Ok(())
    })
    .await
}

/// Asked many times for one digest, the processor holds the same path every time: the first
/// tracked one that is free, found by trying the paths before it once.
#[tokio::test]
async fn test_asks_for_one_digest_hold_its_first_free_holder() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        const FILES: usize = 20;
        const ASKS: usize = 50;
        let temp = ProjectRootTemp::new()?;
        let (dm, _io) = make(temp.path(), None, None);
        let digest = in_cas(b"many asks, one holder held");
        let value = same_files(&digest, FILES);
        let (taken, free, last) = (
            path("buck-out/v2/gen/taken"),
            path("buck-out/v2/gen/free"),
            path("buck-out/v2/gen/last"),
        );
        for tree in [&taken, &free, &last] {
            drop(report(&dm, tree, value.dupe()).await?);
        }
        // A writer waits for `taken` behind a reader, so nothing more may hold it.
        let reader = materialize_held(&dm, vec![(taken.clone(), value.dupe())]).await?;
        let writer = tokio::spawn({
            let dm = dm.dupe();
            let taken = taken.clone();
            async move { dm.prepare_outputs(vec![taken]).await }
        });
        eventually(async || {
            let mut source = dm.hold_sources(vec![digest.data().dupe()]).await?;
            Ok(source
                .pop()
                .flatten()
                .is_some_and(|(path, _)| !path.starts_with(&taken)))
        })
        .await?;
        assert!(!writer.is_finished(), "the reader still holds `taken`");

        let offered = dm.index().offered();
        let mut digests = vec![digest.data().dupe(); ASKS];
        digests.push(FileDigest::from_content(
            b"held nowhere",
            CasDigestConfig::testing_default(),
        ));
        let mut sources = dm.hold_sources(digests).await?;
        assert!(
            sources.pop().unwrap().is_none(),
            "no tracked path holds this digest"
        );
        let (first, _) = sources[0].as_ref().expect("`free` holds the digest");
        assert!(first.starts_with(&free), "`{first}` is not under `free`");
        assert!(
            sources
                .iter()
                .all(|source| source.as_ref().is_some_and(|(path, _)| path == first)),
            "every ask holds the same path"
        );
        assert_eq!(
            dm.index().offered() - offered,
            FILES as u64 + 1,
            "each path under `taken` once, then the first under `free`"
        );

        // Every ask holds the path on its own: a writer of `free` waits for the ask that
        // searched, for one that did not, and for the last.
        let second = tokio::spawn({
            let dm = dm.dupe();
            let free = free.clone();
            async move { dm.prepare_outputs(vec![free]).await }
        });
        let mut sources = sources.into_iter();
        let (searched, latest) = (sources.next(), sources.next_back());
        let reused = sources.next();
        drop(sources);
        for held in [latest, reused, searched] {
            sleep(A_BIT).await;
            assert!(!second.is_finished(), "an ask still holds its source");
            drop(held);
        }
        let second = timeout(SLOW, second)
            .await
            .expect("nothing holds `free` any more")
            .unwrap()?;
        drop(reader);
        let writer = timeout(SLOW, writer)
            .await
            .expect("nothing holds `taken` any more")
            .unwrap()?;
        drop((second, writer));
        abort(dm);
        Ok(())
    })
    .await
}

/// A reported output enters the store as it is reported; one that is not on disk, which is a bug
/// upstream, is reported as a soft error and costs the store's copy only.
#[tokio::test]
async fn test_a_reported_output_enters_the_store() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, _io) = make(temp.path(), None, None);
        let out = path("buck-out/v2/gen/out");
        let on_disk = temp.path().resolve(&out);
        std::fs::create_dir_all(on_disk.parent().unwrap())?;
        std::fs::write(&on_disk, b"built here")?;
        // Held as the action's value holds it; the store keeps nothing past the last holder.
        let built = file("built here");
        drop(report(&dm, &out, built.dupe()).await?);

        let copy = temp.path().resolve(path("buck-out/v2/gen/copy"));
        assert!(in_store(&dm, b"built here", &copy).await?);
        assert_eq!(std::fs::read_to_string(&copy)?, "built here");
        drop(built);

        drop(report(&dm, &path("buck-out/v2/gen/missing"), file("never written")).await?);
        let nowhere = temp.path().resolve(path("buck-out/v2/gen/nowhere"));
        assert!(!in_store(&dm, b"never written", &nowhere).await?);
        abort(dm);
        Ok(())
    })
    .await
}

/// What a live value holds stays in the store; what nothing holds leaves as its last handle
/// drops. The tree holds nothing (`entry.rs`), so a tracked root is no holder.
#[tokio::test]
async fn test_what_nothing_holds_leaves_the_store() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let (dm, _io) = make(temp.path(), None, None);
        let out = path("buck-out/v2/gen/out");
        let on_disk = temp.path().resolve(&out);
        std::fs::create_dir_all(on_disk.parent().unwrap())?;
        std::fs::write(&on_disk, b"held by a root")?;
        let held = file("held by a root");
        drop(report(&dm, &out, held.dupe()).await?);
        // Inserted and then held by nothing, as a value DICE has dropped.
        let orphan = TrackedFileDigest::from_content(b"orphan", CasDigestConfig::testing_default());
        dm.store()
            .insert_bytes(b"orphan".to_vec(), &orphan, false)
            .await?;
        drop(orphan);
        dm.store().flush_collector().await;

        let dest = temp.path().resolve(path("buck-out/v2/gen/dest"));
        assert!(in_store(&dm, b"held by a root", &dest).await?);
        let nowhere = temp.path().resolve(path("buck-out/v2/gen/nowhere"));
        assert!(!in_store(&dm, b"orphan", &nowhere).await?);
        drop(held);
        abort(dm);
        Ok(())
    })
    .await
}

/// Polls `check` until it holds. The deadline is far beyond what the remover needs, since a
/// loaded test runner, the OSS cargo test run among them, stretches the handful of thread and
/// task hops a removal takes.
async fn eventually(
    mut check: impl AsyncFnMut() -> buck2_error::Result<bool>,
) -> buck2_error::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if check().await? {
            return Ok(());
        }
        assert!(Instant::now() < deadline, "the condition never held");
        sleep(Duration::from_millis(5)).await;
    }
}

/// Writes `content` at `p` and reports it as `value` under a lease over it, as a producer does.
/// The caller keeps `value`, as the action's dice value would: the stash holds a blob only
/// while some tracked digest of it is held.
async fn write_and_report(
    dm: &DiskStateMaterializer<StubIoHandler>,
    fs: &ProjectRoot,
    p: &ProjectRelativePathBuf,
    content: &str,
    value: &ArtifactValue,
) -> buck2_error::Result<WriteLease> {
    let lease = dm.prepare_outputs(vec![p.clone()]).await?;
    fs.write_file(p, content, false)?;
    dm.declare_existing(
        &lease,
        vec![DeclareArtifactPayload {
            path: p.clone(),
            artifact: value.dupe(),
        }],
    )
    .await?;
    Ok(lease)
}

#[tokio::test]
async fn test_strict_leases_remove_a_released_root_and_serve_it_again() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path();
        let (dm, _io) = make_strict(fs, true);
        let p = path("buck-out/v2/gen/out");
        // Content no other test stashes: the digest table is the process's, and a record another
        // test's stash made for the same bytes would stand in for this one's.
        let value = file("removed and served again");

        let lease = write_and_report(&dm, fs, &p, "removed and served again", &value).await?;
        assert!(dm.has_artifact_at(p.clone()).await?);
        drop(lease);
        // Released: the root goes, from the tree and from disk.
        eventually(async || Ok(!dm.has_artifact_at(p.clone()).await?)).await?;
        assert!(!fs.resolve(&p).exists());

        // And comes back from the stash when asked for.
        let response = dm
            .materialize(request(vec![(p.clone(), value.dupe())]))
            .await?;
        let lease = response.ensure_results_ok()?;
        assert_eq!(
            std::fs::read_to_string(fs.resolve(&p))?,
            "removed and served again"
        );
        drop(lease);
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_strict_leases_keep_final_outputs_and_what_is_read_after_the_command()
-> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path();
        let (dm, _io) = make_strict(fs, true);

        // A final output stays: the user reads it after the command.
        let out = path("buck-out/v2/gen/out");
        let x = file("a final output");
        drop(write_and_report(&dm, fs, &out, "a final output", &x).await?);
        eventually(async || Ok(!dm.has_artifact_at(out.clone()).await?)).await?;
        let mut final_output = request(vec![(out.clone(), x.dupe())]);
        final_output.purpose = MaterializationPurpose::FinalOutput { required: true };
        drop(dm.materialize(final_output).await?.ensure_results_ok()?);

        // So does a test's output, which the runner reads after the command.
        let test_output = path("buck-out/v2/test/execution/out");
        let t = file("a test's output");
        drop(write_and_report(&dm, fs, &test_output, "a test's output", &t).await?);

        sleep(A_BIT).await;
        assert!(dm.has_artifact_at(out.clone()).await?);
        assert!(fs.resolve(&out).exists());
        assert!(dm.has_artifact_at(test_output.clone()).await?);
        assert!(fs.resolve(&test_output).exists());
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_strict_leases_remove_a_released_root_nothing_could_put_back()
-> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path();
        // No stash: a report's content exists nowhere but at its path.
        let (dm, _io) = make_strict(fs, false);
        let p = path("buck-out/v2/gen/out");
        let value = file("nothing could put this back");

        drop(write_and_report(&dm, fs, &p, "nothing could put this back", &value).await?);
        // The root goes all the same: a reader without a lease must not find it, and a request
        // for the content fails at the read instead.
        eventually(async || Ok(!dm.has_artifact_at(p.clone()).await?)).await?;
        assert!(!fs.resolve(&p).exists());
        abort(dm);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_strict_leases_remove_a_released_root_nothing_holds() -> buck2_error::Result<()> {
    ignore_stack_overflow_checks_for_future(async {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path();
        let (dm, _io) = make_strict(fs, true);
        let p = path("buck-out/v2/gen/out");
        let content = "held by its command alone";
        let value = file(content);

        let lease = write_and_report(&dm, fs, &p, content, &value).await?;
        // The last handle to the content goes before the lease, as an action's metadata file's
        // does; the stash drops the blob with it.
        drop(value);
        let digest = FileDigest::from_content(
            content.as_bytes(),
            DigestConfig::testing_default().cas_digest_config(),
        );
        assert!(file_digest_interner().peek(&digest).is_none());
        // The root goes with its lease as any freed root does.
        drop(lease);
        eventually(async || Ok(!dm.has_artifact_at(p.clone()).await?)).await?;
        assert!(!fs.resolve(&p).exists());
        abort(dm);
        Ok(())
    })
    .await
}
