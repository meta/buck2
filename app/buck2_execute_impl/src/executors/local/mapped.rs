/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::fs::DirBuilder;
use std::fs::File;
use std::fs::Metadata;
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
#[cfg(windows)]
use std::os::windows::fs::FileTypeExt;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

#[cfg(unix)]
use buck2_common::io::fs::is_executable;
use buck2_common::temp_path::TempPath;
use buck2_core::fs::artifact_path_resolver::ArtifactFs;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_core::tag_result;
use buck2_directory::directory::directory::Directory;
use buck2_directory::directory::entry::DirectoryEntry;
use buck2_error::BuckErrorContext;
use buck2_error::BuckErrorOptionContext;
use buck2_error::buck2_error;
use buck2_execute::artifact_value::ArtifactValue;
use buck2_execute::directory::ActionDirectoryMember;
use buck2_execute::directory::ActionDirectoryRef;
use buck2_execute::execute::request::CommandExecutionRequest;
use buck2_fs::IoResultExt;
use buck2_fs::fs_util;
use buck2_fs::paths::abs_norm_path::AbsNormPath;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
#[cfg(unix)]
use buck2_fs::symlink;
use buck2_hash::BuckMutSet;

pub(super) struct MappedAttempt {
    root: TempPath,
    working_directory: ProjectRelativePathBuf,
}

impl MappedAttempt {
    pub(super) fn prepare(
        artifact_fs: &ArtifactFs,
        request: &CommandExecutionRequest,
    ) -> buck2_error::Result<Self> {
        let paths = request.paths();
        let fs = artifact_fs.fs();
        let scratch_root = fs.resolve(
            artifact_fs
                .buck_out_path_resolver()
                .root()
                .join(ForwardRelativePath::unchecked_new("tmp")),
        );
        let root = claim_fresh_attempt_root(&scratch_root)?;
        let cwd = root.path().join(request.working_directory());
        fs_util::create_dir_all(&cwd)?;
        let mut directories = BuckMutSet::default();
        for (path, _) in paths.output_paths() {
            if let Some(parent) = path.parent() {
                create_parent(&cwd, parent, &mut directories)?;
            }
        }
        paths.visit_mapped_input_paths(&mut |path| {
            if let Some(parent) = path.parent() {
                create_parent(&cwd, parent, &mut directories)?;
            }
            Ok(())
        })?;
        paths.visit_mapped_inputs(&mut |input| {
            let mut source = fs.resolve(&input.source);
            let mut dest = cwd.join(&input.path);
            stage_entry(
                input.value.entry().as_ref().map_dir(Directory::as_ref),
                &mut source,
                &mut dest,
                input.requires_materialization,
            )
            .with_buck_error_context(|| format!("Staging `{}` at `{}`", input.source, input.path))
        })?;
        check_output_slots(&cwd, paths.output_paths().map(|(path, _)| path))?;
        Ok(Self {
            root,
            working_directory: fs.relativize(&cwd)?.into_owned(),
        })
    }

    pub(super) fn working_directory(&self) -> &ProjectRelativePath {
        &self.working_directory
    }

    pub(super) fn output_path(
        &self,
        working_directory: &ProjectRelativePath,
        path: &ProjectRelativePath,
    ) -> buck2_error::Result<Option<AbsNormPathBuf>> {
        if !is_directory_or_reject_symlink(self.root.path())? {
            return Ok(None);
        }
        output_below(
            self.root.path(),
            working_directory.as_forward_relative_path(),
            path.as_forward_relative_path(),
        )
    }
}

fn create_parent<'a>(
    cwd: &AbsNormPath,
    path: &'a ProjectRelativePath,
    directories: &mut BuckMutSet<&'a ProjectRelativePath>,
) -> buck2_error::Result<()> {
    if let Some(parent) = path.parent()
        && directories.insert(path)
    {
        create_parent(cwd, parent, directories)?;
        fs_util::create_dir(cwd.join(path)).categorize_internal()?;
    }
    Ok(())
}

fn check_output_slots<'a>(
    cwd: &AbsNormPath,
    paths: impl Iterator<Item = &'a ProjectRelativePath> + Clone,
) -> buck2_error::Result<()> {
    // Keep each slot occupied until every other output has been checked. Otherwise two
    // different paths could name the same output on a case-insensitive filesystem.
    for path in paths.clone() {
        File::create_new(cwd.join(path).as_path()).with_buck_error_context(|| {
            format!("Reserving mapped output `{path}` in the action directory")
        })?;
    }
    for path in paths {
        fs_util::remove_file(cwd.join(path)).categorize_internal()?;
    }
    Ok(())
}

pub(super) fn publish_output(
    value: &ArtifactValue,
    mut source: AbsNormPathBuf,
    dest: &AbsNormPath,
) -> buck2_error::Result<()> {
    match fs_util::rename(&source, dest) {
        Ok(()) => Ok(()),
        Err(error) if error.io_error_kind() == Some(ErrorKind::CrossesDevices) => {
            // Publish by rename on the destination filesystem even when it differs from
            // the attempt's. The output lease is held through both steps.
            let temporary = TempPath::new_in(dest.parent().internal_error("No output parent")?)?;
            let mut temp_path = temporary.path().to_buf();
            stage_entry(
                value.entry().as_ref().map_dir(Directory::as_ref),
                &mut source,
                &mut temp_path,
                false,
            )?;
            fs_util::rename(&temp_path, dest).categorize_internal()
        }
        Err(error) => Err(error).categorize_internal(),
    }
}

fn source_metadata(path: &AbsNormPath, materialized: bool) -> buck2_error::Result<Metadata> {
    let metadata = fs_util::symlink_metadata(path);
    if materialized
        && metadata
            .as_ref()
            .is_err_and(|e| e.io_error_kind() == Some(ErrorKind::NotFound))
    {
        return tag_result!(
            "missing_local_inputs",
            metadata.categorize_internal().buck_error_context("Missing input"),
            task: false,
            daemon_materializer_state_is_corrupted: true
        );
    }
    metadata.categorize_internal()
}

fn claim_fresh_attempt_root(scratch_root: &AbsNormPath) -> buck2_error::Result<TempPath> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    fs_util::create_dir_all(scratch_root)?;
    let builder = DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    loop {
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!(".local-action-{}-{sequence}", std::process::id());
        let path = scratch_root.join(ForwardRelativePath::unchecked_new(&name));
        match builder.create(path.as_path()) {
            Ok(()) => return Ok(TempPath::new_path(path)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(buck2_error::Error::from(error)
                    .context(format!("Creating mapped action directory `{path}`")));
            }
        }
    }
}

fn stage_entry<'a>(
    entry: DirectoryEntry<impl ActionDirectoryRef<'a>, &'a ActionDirectoryMember>,
    source: &mut AbsNormPathBuf,
    dest: &mut AbsNormPathBuf,
    materialized: bool,
) -> buck2_error::Result<()> {
    match entry {
        DirectoryEntry::Dir(dir) => {
            if !source_metadata(source, materialized)?.is_dir() {
                return Err(buck2_error!(
                    buck2_error::ErrorTag::Input,
                    "Mapped input `{source}` is not a directory"
                ));
            }
            fs_util::create_dir(&*dest).categorize_internal()?;
            for (name, entry) in dir.entries() {
                source.push(name);
                dest.push(name);
                stage_entry(entry, source, dest, materialized)?;
                source.pop();
                dest.pop();
            }
        }
        DirectoryEntry::Leaf(ActionDirectoryMember::File(file)) => {
            let metadata = source_metadata(source, materialized)?;
            if !metadata.is_file() {
                return Err(buck2_error!(
                    buck2_error::ErrorTag::Input,
                    "Mapped input `{source}` is not a regular file"
                ));
            }
            if fs_util::symlink_metadata_if_exists(&*dest)?.is_some() {
                return Err(buck2_error!(
                    buck2_error::ErrorTag::Input,
                    "Conflicting staged input path `{dest}`"
                ));
            }
            // A hardlink would let an action overwrite the materialized input.
            fs_util::reflink_or_copy(&*source, &*dest).categorize_internal()?;
            #[cfg(unix)]
            if is_executable(&metadata) != file.is_executable {
                fs_util::set_executable(&*dest, file.is_executable).categorize_internal()?;
            }
            #[cfg(not(unix))]
            let _ = file;
        }
        DirectoryEntry::Leaf(ActionDirectoryMember::Symlink(link)) => {
            let target = match link.target().as_str() {
                "" => ".",
                target => target,
            };
            #[cfg(unix)]
            symlink::symlink_inferring_kind(target, &*dest).categorize_internal()?;
            #[cfg(windows)]
            {
                // The generic symlink helper makes Windows links absolute. These links must
                // remain relative, and the source already records whether they are directory links.
                let file_type = source_metadata(source, materialized)?.file_type();
                if file_type.is_symlink_dir() {
                    std::os::windows::fs::symlink_dir(target, dest.as_path())?;
                } else {
                    std::os::windows::fs::symlink_file(target, dest.as_path())?;
                }
            }
        }
        DirectoryEntry::Leaf(ActionDirectoryMember::ExternalSymlink(_)) => {
            return Err(buck2_error::internal_error!(
                "External symlink `{source}` in validated mapped inputs"
            ));
        }
    }
    Ok(())
}

pub(super) fn output_below(
    trusted_root: &AbsNormPath,
    prefix: &ForwardRelativePath,
    path: &ForwardRelativePath,
) -> buck2_error::Result<Option<AbsNormPathBuf>> {
    let mut current = trusted_root.to_buf();
    for name in prefix
        .iter()
        .chain(path.parent().into_iter().flat_map(|parent| parent.iter()))
    {
        current.push(name);
        if !is_directory_or_reject_symlink(&current)? {
            return Ok(None);
        }
    }
    current.push(path.file_name().expect("Mapped output path is nonempty"));
    Ok(Some(current))
}

fn is_directory_or_reject_symlink(path: &AbsNormPath) -> buck2_error::Result<bool> {
    match fs_util::symlink_metadata_if_exists(path)? {
        None => Ok(false),
        Some(metadata) if metadata.is_symlink() => Err(buck2_error!(
            buck2_error::ErrorTag::Input,
            "Symlink `{path}` in parent directories of a mapped action output"
        )),
        Some(metadata) => Ok(metadata.is_dir()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use buck2_common::file_ops::metadata::FileDigestConfig;
    use buck2_core::fs::project::ProjectRootTemp;
    use buck2_execute::digest_config::DigestConfig;
    use buck2_execute::entry::build_entry_from_disk;
    use buck2_execute::execute::blocking::testing::DummyBlockingExecutor;
    use dupe::Dupe;

    use super::*;

    #[tokio::test]
    async fn stages_only_entries_in_the_input_value() -> buck2_error::Result<()> {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path();
        let mut source = fs.root().join(ForwardRelativePath::unchecked_new("source"));
        let mut dest = fs.root().join(ForwardRelativePath::unchecked_new("dest"));
        let file = ProjectRelativePath::unchecked_new("source/file");
        fs.write_file(file, "declared", true)?;
        symlink::symlink_file(
            "file",
            source.join(ForwardRelativePath::unchecked_new("link")),
        )
        .categorize_internal()?;
        let (entry, _) = build_entry_from_disk(
            source.clone(),
            FileDigestConfig::build(DigestConfig::testing_default().cas_digest_config()),
            &DummyBlockingExecutor { fs: fs.dupe() },
            fs.root(),
        )
        .await?;
        // This file arrived after the input tree was read and is not in the action.
        temp.write_file("source/extra", "not declared");
        fs_util::set_executable(fs.resolve(file), false).categorize_internal()?;

        stage_entry(
            entry.unwrap().as_ref().map_dir(Directory::as_ref),
            &mut source,
            &mut dest,
            false,
        )?;

        assert!(
            !fs.resolve(ProjectRelativePath::unchecked_new("dest/extra"))
                .exists()
        );
        let file = fs.resolve(ProjectRelativePath::unchecked_new("dest/file"));
        assert_ne!(
            fs_util::metadata(&file)
                .categorize_internal()?
                .permissions()
                .mode()
                & 0o111,
            0
        );
        let link = fs.resolve(ProjectRelativePath::unchecked_new("dest/link"));
        assert_eq!(
            fs_util::read_link(&link).categorize_internal()?,
            Path::new("file")
        );
        assert_eq!(
            fs_util::read_to_string(&link).categorize_internal()?,
            "declared"
        );
        Ok(())
    }

    #[test]
    fn refuses_a_symlink_in_output_parents() -> buck2_error::Result<()> {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path();
        temp.write_file("real/file", "declared");
        assert!(
            output_below(
                fs.root(),
                ForwardRelativePath::empty(),
                ForwardRelativePath::unchecked_new("real/file"),
            )?
            .unwrap()
            .exists()
        );

        let link = fs.resolve(ProjectRelativePath::unchecked_new("link"));
        symlink::symlink_dir("real", &link).categorize_internal()?;
        assert!(
            output_below(
                fs.root(),
                ForwardRelativePath::empty(),
                ForwardRelativePath::unchecked_new("link/file"),
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn refuses_to_collect_an_existing_input_as_an_output() -> buck2_error::Result<()> {
        let temp = ProjectRootTemp::new()?;
        temp.write_file("input", "data");
        let input = ProjectRelativePath::unchecked_new("input");
        let output = ProjectRelativePath::unchecked_new("output");
        assert!(check_output_slots(temp.path().root(), [input].into_iter()).is_err());
        assert!(check_output_slots(temp.path().root(), [output, output].into_iter()).is_err());
        fs_util::remove_file(temp.path().resolve(output)).categorize_internal()?;
        check_output_slots(temp.path().root(), [output].into_iter())?;
        assert!(!temp.path().resolve(output).exists());
        assert_eq!(
            fs_util::read_to_string(temp.path().resolve(input)).categorize_internal()?,
            "data"
        );
        Ok(())
    }
}
