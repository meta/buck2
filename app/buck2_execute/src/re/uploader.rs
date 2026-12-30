/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;
use std::time::Instant;

use buck2_common::file_ops::metadata::FileDigest;
use buck2_common::file_ops::metadata::TrackedFileDigest;
use buck2_core::buck2_env;
use buck2_core::execution_types::executor_config::RemoteExecutorUseCase;
use buck2_core::fs::project::ProjectRoot;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_data::ReUploadMetrics;
use buck2_data::timing::Micros;
use buck2_directory::directory::directory::Directory;
use buck2_directory::directory::directory_iterator::DirectoryIterator;
use buck2_directory::directory::directory_iterator::DirectoryIteratorPathStack;
use buck2_directory::directory::directory_ref::FingerprintedDirectoryRef;
use buck2_directory::directory::entry::DirectoryEntry;
use buck2_directory::directory::fingerprinted_directory::FingerprintedDirectory;
use buck2_error::BuckErrorContext;
use buck2_error::conversion::from_any_with_tag;
use buck2_fs::paths::forward_rel_path::ForwardRelativePathBuf;
use buck2_hash::BuckMutSet;
use buck2_hash::IntentionallyStdHashMap;
use dupe::Dupe;
use itertools::Itertools;
use remote_execution::InlinedBlobWithDigest;
use remote_execution::NamedDigest;
use remote_execution::TDigest;
use remote_execution::UploadRequest;

use crate::artifact_value::ArtifactValue;
use crate::digest::CasDigestFromReExt;
use crate::digest::CasDigestToReExt;
use crate::digest_config::DigestConfig;
use crate::directory::ActionDirectoryMember;
use crate::directory::ActionFingerprintedDirectoryRef;
use crate::directory::ActionImmutableDirectory;
use crate::directory::ReDirectorySerializer;
use crate::execute::blobs::ActionBlobs;
use crate::execute::request::CommandExecutionPaths;
use crate::materialize::materializer::ArtifactNotMaterializedReason;
use crate::materialize::materializer::MaterializationPurpose;
use crate::materialize::materializer::MaterializeRequest;
use crate::materialize::materializer::Materializer;
use crate::re::action_identity::ReActionIdentity;
use crate::re::client::RemoteExecutionClient;
use crate::re::error::with_error_handler;
use crate::re::metadata::RemoteExecutionMetadataExt;
use crate::re::presence::NegativeCache;

#[derive(Clone, Debug, Default)]
pub struct UploadStats {
    pub total: ReUploadMetrics,
    pub by_extension: IntentionallyStdHashMap<String, ReUploadMetrics>,
    pub(crate) phases: UploadPhases,
}

/// Where a successful upload's time went, and what the presence check reported about its input
/// digests.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UploadPhases {
    pub(crate) slot_wait: Duration,
    pub(crate) find_missing: Duration,
    pub(crate) materializer_query: Duration,
    pub(crate) materialize: Duration,
    pub(crate) cas_write: Duration,
    pub(crate) digests_queried: u64,
    pub(crate) digests_missing: u64,
}

impl UploadStats {
    pub fn to_proto(self) -> buck2_data::ReUploadEnd {
        buck2_data::ReUploadEnd {
            digests_uploaded: Some(self.total.digests_uploaded),
            bytes_uploaded: Some(self.total.bytes_uploaded),
            stats_by_extension: self.by_extension,
            stats: Some(self.phases.to_proto()),
        }
    }
}

impl UploadPhases {
    fn to_proto(self) -> buck2_data::ReUploadStats {
        buck2_data::ReUploadStats {
            slot_wait_us: Micros::from(self.slot_wait).into(),
            find_missing_us: Micros::from(self.find_missing).into(),
            materializer_query_us: Micros::from(self.materializer_query).into(),
            materialize_us: Micros::from(self.materialize).into(),
            cas_write_us: Micros::from(self.cas_write).into(),
            digests_queried: self.digests_queried,
            digests_missing: self.digests_missing,
        }
    }
}

struct FindMissing<'a> {
    upload_blobs: Vec<InlinedBlobWithDigest>,
    missing_digests: BuckMutSet<&'a TrackedFileDigest>,
    digests_queried: u64,
    digests_missing: u64,
}

pub struct Uploader {}

pub(crate) enum UploadDirectory<'a> {
    Action(&'a CommandExecutionPaths),
    Project(&'a ProjectRelativePath, &'a ActionImmutableDirectory),
}

impl<'a> UploadDirectory<'a> {
    fn directory(&self) -> &'a ActionImmutableDirectory {
        match self {
            Self::Action(paths) => paths.input_directory(),
            Self::Project(_, directory) => directory,
        }
    }

    fn source(&self, path: ForwardRelativePathBuf) -> buck2_error::Result<ProjectRelativePathBuf> {
        match self {
            Self::Action(paths) => paths.map_input_source(path),
            Self::Project(dir_path, _) => Ok(dir_path.join(path)),
        }
    }
}

impl Uploader {
    async fn find_missing<'a>(
        client: &RemoteExecutionClient,
        input_dir: &'a ActionImmutableDirectory,
        blobs: &'a ActionBlobs,
        use_case: RemoteExecutorUseCase,
    ) -> buck2_error::Result<FindMissing<'a>> {
        // Everything the action refers to; the presence check answers from the digest for
        // whatever is known to be in the CAS with time to spare.
        let mut input_digests = blobs.keys().collect::<BuckMutSet<_>>();
        for entry in input_dir.unordered_walk().without_paths() {
            let digest = match entry {
                DirectoryEntry::Dir(d) => d.as_fingerprinted_dyn().fingerprint(),
                DirectoryEntry::Leaf(ActionDirectoryMember::File(f)) => &f.digest,
                DirectoryEntry::Leaf(..) => continue,
            };
            input_digests.insert(digest);
        }
        input_digests.insert(input_dir.fingerprint());

        let mut upload_blobs = Vec::new();
        let mut missing_digests = BuckMutSet::default();
        add_injected_missing_digests(&input_digests, &mut missing_digests)?;
        let input_digests = input_digests.into_iter().collect::<Vec<_>>();
        let digests_queried = input_digests.len() as u64;
        let mut digests_missing = 0;

        // Whatever is missing gets uploaded below, so a stale miss costs one redundant upload.
        let presence = client
            .check_presence(
                use_case,
                input_digests
                    .iter()
                    .map(|digest| (*digest).dupe())
                    .collect(),
                NegativeCache::Allowed,
            )
            .await?;

        tracing::debug!("Got digests for {}", input_dir.fingerprint());

        // Now find the blobs that need to be uploaded
        for (digest, presence) in input_digests.into_iter().zip_eq(presence) {
            match presence {
                Some(expiration) => {
                    tracing::debug!(digest=%digest, %expiration, "Not uploading");
                }
                _ => {
                    tracing::debug!(digest=%digest, "Mark for upload");
                    digests_missing += 1;

                    match blobs.get(digest) {
                        Some(blob) => {
                            upload_blobs.push(InlinedBlobWithDigest {
                                blob: blob.clone().0,
                                digest: digest.to_re(),
                                ..Default::default()
                            });
                        }
                        None => {
                            missing_digests.insert(digest);
                        }
                    }
                }
            }
        }

        Ok(FindMissing {
            upload_blobs,
            missing_digests,
            digests_queried,
            digests_missing,
        })
    }

    pub(crate) async fn upload(
        fs: &ProjectRoot,
        client: &RemoteExecutionClient,
        materializer: &dyn Materializer,
        directory: UploadDirectory<'_>,
        blobs: &ActionBlobs,
        use_case: RemoteExecutorUseCase,
        identity: Option<&ReActionIdentity<'_>>,
    ) -> buck2_error::Result<UploadStats> {
        let input_dir = directory.directory();
        let mut start = Instant::now();
        let FindMissing {
            mut upload_blobs,
            mut missing_digests,
            digests_queried,
            digests_missing,
        } = Self::find_missing(client, input_dir, blobs, use_case).await?;
        let mut phases = UploadPhases {
            find_missing: Instant::now() - start,
            digests_queried,
            digests_missing,
            ..Default::default()
        };

        if upload_blobs.is_empty() && missing_digests.is_empty() {
            return Ok(UploadStats {
                phases,
                ..Default::default()
            });
        }

        // Find the file paths and directory blobs that need to be uploaded
        let mut upload_files = Vec::new();

        // Track what files should be materialized before we upload.
        let mut artifacts_to_materialize = Vec::new();

        if !missing_digests.is_empty() {
            let mut upload_file_paths = Vec::new();
            let mut upload_file_digests = Vec::new();
            let mut upload_file_metadata = Vec::new();

            {
                let mut walk = input_dir.unordered_walk();
                while let Some((path, entry)) = walk.next() {
                    let digest = match entry {
                        DirectoryEntry::Dir(d) => d.as_fingerprinted_dyn().fingerprint(),
                        DirectoryEntry::Leaf(ActionDirectoryMember::File(f)) => &f.digest,
                        DirectoryEntry::Leaf(..) => continue,
                    };

                    if !missing_digests.remove(digest) {
                        continue;
                    }

                    match entry {
                        DirectoryEntry::Dir(d) => {
                            upload_blobs.push(directory_to_blob(d));
                        }
                        DirectoryEntry::Leaf(ActionDirectoryMember::File(f)) => {
                            upload_file_paths
                                .push((directory.source(path.get())?, f.digest.data().dupe()));
                            upload_file_digests.push(digest.to_re());
                            upload_file_metadata.push(f.dupe());
                        }
                        DirectoryEntry::Leaf(..) => unreachable!(), // TODO: Better representation of this.
                    };
                }
            }

            if missing_digests.remove(input_dir.fingerprint()) {
                upload_blobs.push(directory_to_blob(input_dir.as_fingerprinted_ref()));
            }

            assert!(
                missing_digests.is_empty(),
                "Expected a path to be found for every digest, traversal code is inconsistent. Left with {missing_digests:?}."
            );

            // The files that are not on disk yet are materialized below.
            start = Instant::now();
            let upload_file_paths = materializer
                .get_materialized_file_paths(upload_file_paths)
                .await?;
            phases.materializer_query = Instant::now() - start;

            for ((name, digest), metadata) in upload_file_paths
                .into_iter()
                .zip(upload_file_digests)
                .zip(upload_file_metadata)
            {
                match name {
                    Ok(name) => {
                        upload_files.push(NamedDigest {
                            name: fs.resolve(&name).as_maybe_relativized_str()?.to_owned(),
                            digest,
                            ..Default::default()
                        });
                    }
                    Err(ArtifactNotMaterializedReason::RequiresMaterialization { path }) => {
                        upload_files.push(NamedDigest {
                            name: fs.resolve(&path).as_maybe_relativized_str()?.to_owned(),
                            digest,
                            ..Default::default()
                        });
                        artifacts_to_materialize.push((path, ArtifactValue::file(metadata)));
                    }
                };
            }
        }

        // The upload reads these files; the lease covers it.
        start = Instant::now();
        let _materialized_lease = if artifacts_to_materialize.is_empty() {
            None
        } else {
            let response = materializer
                .materialize(MaterializeRequest {
                    artifacts: artifacts_to_materialize,
                    outputs: Vec::new(),
                    purpose: MaterializationPurpose::IntermediateOnly,
                    re_use_case: use_case,
                })
                .await
                .buck_error_context("Error materializing paths for upload")?;
            for result in response.results {
                result.buck_error_context("Error materializing paths for upload")?;
            }
            Some(response.lease)
        };
        phases.materialize = Instant::now() - start;

        // Compute stats of digests we're about to upload so we can report them
        // to the span end event of this stage of execution.
        let stats = {
            let mut stats_by_extension = IntentionallyStdHashMap::new();
            let mut named_digest_byte_count: u64 = 0;
            for nd in &upload_files {
                // Aggregate metrics by file extension.
                let byte_count: u64 = nd.digest.size_in_bytes.try_into().unwrap_or_default();
                let extension = extract_file_extension(&nd.name);
                let ext_stats: &mut ReUploadMetrics =
                    stats_by_extension.entry(extension).or_default();
                ext_stats.digests_uploaded += 1;
                ext_stats.bytes_uploaded += byte_count;
                named_digest_byte_count += byte_count;
            }
            let blob_byte_count: u64 = upload_blobs
                .iter()
                .map(|blob| {
                    let byte_count: u64 = blob.digest.size_in_bytes.try_into().unwrap_or_default();
                    byte_count
                })
                .sum();

            UploadStats {
                total: ReUploadMetrics {
                    digests_uploaded: (upload_files.len() + upload_blobs.len()) as u64,
                    bytes_uploaded: named_digest_byte_count + blob_byte_count,
                },
                by_extension: stats_by_extension,
                phases: UploadPhases::default(),
            }
        };

        // Upload
        start = Instant::now();
        if !upload_files.is_empty() || !upload_blobs.is_empty() {
            Self::send(client, use_case, identity, upload_files, upload_blobs).await?;
        };
        phases.cas_write = Instant::now() - start;

        Ok(UploadStats { phases, ..stats })
    }

    /// Uploads whichever of `blobs` the CAS does not hold: the check and the upload `upload`
    /// makes, for content that is in memory and under no directory.
    pub async fn upload_blobs(
        client: &RemoteExecutionClient,
        blobs: &ActionBlobs,
        use_case: RemoteExecutorUseCase,
    ) -> buck2_error::Result<UploadStats> {
        let digests: Vec<TrackedFileDigest> = blobs.keys().map(|digest| digest.dupe()).collect();
        // Whatever is missing gets uploaded below, so a stale miss costs one redundant upload.
        let presence = client
            .check_presence(use_case, digests.clone(), NegativeCache::Allowed)
            .await?;
        let upload_blobs: Vec<InlinedBlobWithDigest> = digests
            .iter()
            .zip_eq(presence)
            .filter(|(_, presence)| presence.is_none())
            .map(|(digest, _)| InlinedBlobWithDigest {
                blob: blobs
                    .get(digest)
                    .expect("the digests are the blobs' keys")
                    .0
                    .clone(),
                digest: digest.to_re(),
                ..Default::default()
            })
            .collect();
        if upload_blobs.is_empty() {
            return Ok(UploadStats::default());
        }
        let stats = UploadStats {
            total: ReUploadMetrics {
                digests_uploaded: upload_blobs.len() as u64,
                bytes_uploaded: upload_blobs
                    .iter()
                    .map(|blob| u64::try_from(blob.digest.size_in_bytes).unwrap_or_default())
                    .sum(),
            },
            by_extension: IntentionallyStdHashMap::new(),
            phases: UploadPhases::default(),
        };
        Self::send(client, use_case, None, Vec::new(), upload_blobs).await?;
        Ok(stats)
    }

    /// Uploads `files` and `blobs`, every one of them: the caller has asked the CAS what it
    /// holds already.
    async fn send(
        client: &RemoteExecutionClient,
        use_case: RemoteExecutorUseCase,
        identity: Option<&ReActionIdentity<'_>>,
        files: Vec<NamedDigest>,
        blobs: Vec<InlinedBlobWithDigest>,
    ) -> buck2_error::Result<()> {
        with_error_handler(
            "upload",
            client.get_session_id(),
            client
                .get_raw_re_client()
                .upload(
                    &use_case.metadata(identity),
                    UploadRequest {
                        files_with_digest: Some(files),
                        inlined_blobs_with_digest: Some(blobs),
                        upload_only_missing: false,
                        ..Default::default()
                    },
                )
                .await,
        )
        .map_err(|e| {
            if e.tags().contains(&buck2_error::ErrorTag::ReInvalidArgument) {
                buck2_error::buck2_error!(
                    buck2_error::ErrorTag::ReInvalidArgument,
                    "RE Upload failed. It looks like you might have modified files while the build \
                    was in progress. Retry your build to proceed. Debug information: {:#}",
                    e
                )
            } else {
                e
            }
        })?;
        Ok(())
    }
}

#[cfg(fbcode_build)] // Relies on fbcode future sizes
buck2_util::size_assert::words_of_async_fn_future!(
    Uploader::upload,
    (_, _, _, _, _, _, _, _),
    ~324
);
#[cfg(fbcode_build)] // Relies on fbcode future sizes
buck2_util::size_assert::words_of_async_fn_future!(
    Uploader::find_missing,
    (_, _, _, _),
    ~65
);

fn directory_to_blob<'a, D>(d: D) -> InlinedBlobWithDigest
where
    D: ActionFingerprintedDirectoryRef<'a>,
{
    InlinedBlobWithDigest {
        digest: d.as_fingerprinted_dyn().fingerprint().to_re(),
        blob: ReDirectorySerializer::serialize_entries(d.entries()),
        ..Default::default()
    }
}

/// This is used for tests. We allow an environment variable to be set to report that some digests
/// are _always_ missing if they are required. This lets us test our upload paths more easily.
fn add_injected_missing_digests<'a>(
    input_digests: &BuckMutSet<&'a TrackedFileDigest>,
    missing_digests: &mut BuckMutSet<&'a TrackedFileDigest>,
) -> buck2_error::Result<()> {
    fn convert_digests(val: &str) -> buck2_error::Result<Vec<FileDigest>> {
        val.split(' ')
            .map(|digest| {
                let digest = TDigest::from_str(digest)
                    .map_err(|e| from_any_with_tag(e, buck2_error::ErrorTag::InvalidDigest))
                    .with_buck_error_context(|| format!("Invalid digest: `{digest}`"))?;
                // This code does not run in a test but it is only used for testing.
                let digest = FileDigest::from_re(&digest, DigestConfig::testing_default())?;
                buck2_error::Ok(digest)
            })
            .collect()
    }

    let ingested_digests = buck2_env!(
        "BUCK2_TEST_INJECTED_MISSING_DIGESTS",
        type=Vec<FileDigest>,
        converter=convert_digests,
        applicability=testing
    )?;
    if let Some(digests) = ingested_digests {
        for d in digests {
            if let Some(i) = input_digests.get(d) {
                missing_digests.insert(i);
            }
        }
    }

    Ok(())
}

fn extract_file_extension(path: &str) -> String {
    let path = Path::new(path);
    match path.extension() {
        Some(ext) => ext.to_string_lossy().to_lowercase(),
        None => "<empty>".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use buck2_artifact::artifact::artifact_type::Artifact;
    use buck2_artifact::artifact::source_artifact::SourceArtifact;
    use buck2_common::file_ops::metadata::FileMetadata;
    use buck2_core::cells::CellResolver;
    use buck2_core::cells::cell_root_path::CellRootPathBuf;
    use buck2_core::cells::name::CellName;
    use buck2_core::fs::artifact_path_resolver::ArtifactFs;
    use buck2_core::fs::buck_out_path::BuckOutPathResolver;
    use buck2_core::fs::project::ProjectRootTemp;
    use buck2_core::package::source_path::SourcePath;
    use buck2_directory::directory::find::find;
    use buck2_fs::IoResultExt;
    use buck2_fs::fs_util;
    use buck2_fs::paths::forward_rel_path::ForwardRelativePath;

    use super::*;
    use crate::directory::ActionDirectoryBuilder;
    use crate::directory::INTERNER;
    use crate::directory::insert_file;
    use crate::execute::request::MappedCommandInput;
    use crate::execute::request::MappedInputTreeBuilder;

    #[test]
    fn test_shared_mapped_upload_finds_original_directory_descendant() -> buck2_error::Result<()> {
        let temp = ProjectRootTemp::new()?;
        let path = |s| ProjectRelativePath::unchecked_new(s).to_buf();
        let fs = ArtifactFs::new(
            CellResolver::testing_with_name_and_path(
                CellName::testing_new("cell"),
                CellRootPathBuf::new(path("sources")),
            ),
            BuckOutPathResolver::new(path("buck-out")),
            temp.path().dupe(),
        );
        let contents = "directory descendant";
        temp.write_file("sources/pkg/original/sub/file", contents);
        let digest = DigestConfig::testing_default();
        let file_digest =
            TrackedFileDigest::from_content(contents.as_bytes(), digest.cas_digest_config());
        let mut dir = ActionDirectoryBuilder::empty_non_exhaustive();
        insert_file(
            &mut dir,
            path("sub/file"),
            FileMetadata {
                digest: file_digest.dupe(),
                is_executable: false,
            },
        )?;
        dir.mark_uniformly_exhaustive();
        let value = ArtifactValue::dir(
            dir.fingerprint(digest.as_directory_serializer())
                .shared(&INTERNER),
        );
        let artifact = Artifact::from(SourceArtifact::new(SourcePath::testing_new(
            "cell//pkg",
            "original",
        )));
        let mut builder = MappedInputTreeBuilder::new();
        builder.insert(&artifact, &path("mapped"), &value)?;
        let shared = CommandExecutionPaths::new_shared_mapped(
            Arc::new(builder.finish(digest, &INTERNER)?),
            &fs,
            Vec::new(),
            path("work"),
            digest,
            None,
        )?;
        let explicit = CommandExecutionPaths::new_mapped(
            vec![MappedCommandInput {
                path: path("mapped"),
                source: path("sources/pkg/original"),
                value,
                requires_materialization: false,
            }],
            Vec::new(),
            path("work"),
            digest,
            None,
        )?;
        let ordinary =
            CommandExecutionPaths::new(Vec::new(), Default::default(), &fs, digest, None)?;
        let descendant = ForwardRelativePath::new("work/mapped/sub/file").unwrap();
        for paths in [&shared, &explicit] {
            let dir = UploadDirectory::Action(paths);
            assert!(matches!(
                find(Directory::as_ref(dir.directory()), descendant)?,
                Some(DirectoryEntry::Leaf(ActionDirectoryMember::File(metadata)))
                    if metadata.digest == file_digest
            ));
            let source = dir.source(descendant.to_buf())?;
            assert_eq!(source.as_str(), "sources/pkg/original/sub/file");
            assert_eq!(
                fs_util::read_to_string(temp.path().resolve(&source)).categorize_internal()?,
                contents,
            );
            let unknown = ForwardRelativePath::new("work/unknown/file").unwrap();
            assert!(dir.source(unknown.to_buf()).is_err());
        }
        assert!(!ordinary.is_mapped());
        assert_eq!(
            UploadDirectory::Action(&ordinary)
                .source(descendant.to_buf())?
                .as_str(),
            "work/mapped/sub/file",
        );
        Ok(())
    }

    #[test]
    fn test_upload_stats_to_proto() {
        let stats = UploadStats {
            total: ReUploadMetrics {
                digests_uploaded: 3,
                bytes_uploaded: 300,
            },
            by_extension: IntentionallyStdHashMap::new(),
            phases: UploadPhases {
                slot_wait: Duration::from_micros(1),
                find_missing: Duration::from_micros(2),
                materializer_query: Duration::from_micros(3),
                materialize: Duration::from_micros(4),
                cas_write: Duration::from_micros(5),
                digests_queried: 10,
                digests_missing: 2,
            },
        };
        let event = stats.to_proto();
        assert_eq!(
            event.stats,
            Some(buck2_data::ReUploadStats {
                slot_wait_us: 1,
                find_missing_us: 2,
                materializer_query_us: 3,
                materialize_us: 4,
                cas_write_us: 5,
                digests_queried: 10,
                digests_missing: 2,
            }),
            "each phase goes to its own field"
        );
        assert_eq!(
            (event.digests_uploaded, event.bytes_uploaded),
            (Some(3), Some(300))
        );
    }
}
