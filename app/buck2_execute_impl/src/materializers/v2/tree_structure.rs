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

use buck2_core::fs::project::ProjectRoot;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_directory::directory::directory::Directory;
use buck2_directory::directory::entry::DirectoryEntry;
use buck2_execute::directory::ActionDirectory;
use buck2_execute::directory::ActionDirectoryEntry;
use buck2_execute::directory::ActionDirectoryMember;
use buck2_execute::directory::ActionDirectoryRef;
use buck2_execute::directory::ActionSharedDirectory;
use buck2_execute::execute::blocking::IoRequest;
use buck2_fs::error::IoResultExt;
use buck2_fs::fs_util;
use buck2_fs::paths::abs_norm_path::AbsNormPath;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::symlink;

use crate::materializers::v2::symlink_targets::LinkType;
use crate::materializers::v2::symlink_targets::PlannedRoots;

pub struct MaterializeTreeStructure {
    pub path: ProjectRelativePathBuf,
    pub entry: ActionDirectoryEntry<ActionSharedDirectory>,
    pub plan: Option<Arc<PlannedRoots>>,
}

impl IoRequest for MaterializeTreeStructure {
    fn execute(self: Box<Self>, project_fs: &ProjectRoot) -> buck2_error::Result<()> {
        materialize_dirs_and_syms(
            self.entry.as_ref(),
            project_fs.root().join(&self.path),
            self.plan.as_deref().map(|roots| (project_fs, roots)),
        )?;

        Ok(())
    }
}

/// Materializes the directories and symlinks of an entry at `dest`. Files
/// are not materialized.
///
/// With a `plan`, a symlink's type resolves from the request plan, whose paths
/// are relative to the given project root, wherever the plan types its target.
pub(crate) fn materialize_dirs_and_syms<P, D>(
    entry: DirectoryEntry<&D, &ActionDirectoryMember>,
    dest: P,
    plan: Option<(&ProjectRoot, &PlannedRoots)>,
) -> buck2_error::Result<()>
where
    P: AsRef<AbsNormPath>,
    D: ActionDirectory,
{
    let mut dest = dest.as_ref().to_owned();
    if let Some(parent) = dest.parent() {
        fs_util::create_dir_all(parent)?;
    }
    materialize_recursively(entry.map_dir(|d| Directory::as_ref(d)), &mut dest, plan)
}

fn materialize_recursively<'a, D>(
    entry: DirectoryEntry<D, &ActionDirectoryMember>,
    dest: &mut AbsNormPathBuf,
    plan: Option<(&ProjectRoot, &PlannedRoots)>,
) -> buck2_error::Result<()>
where
    D: ActionDirectoryRef<'a>,
{
    match entry {
        DirectoryEntry::Dir(d) => {
            fs_util::create_dir_all(&dest)?;
            for (name, entry) in d.entries() {
                dest.push(name);
                materialize_recursively(entry, dest, plan)?;
                dest.pop();
            }
            Ok(())
        }
        DirectoryEntry::Leaf(ActionDirectoryMember::File(_)) => Ok(()),
        DirectoryEntry::Leaf(ActionDirectoryMember::Symlink(s)) => {
            if fs_util::symlink_metadata(&dest)
                .categorize_internal()
                .is_err()
            {
                // A relative path normalizes `.` away, so a link to its own directory has an
                // empty target, which the filesystem refuses.
                let target = match s.target().as_str() {
                    "" => ".",
                    target => target,
                };
                // The plan's type holds even when the target is not on disk yet, or when what is
                // there is about to be replaced. The filesystem is probed only for a target the
                // plan does not type.
                let link_type = plan.and_then(|(fs, roots)| {
                    let path = fs.relativize(&*dest).ok()?;
                    roots.link_type(path.as_forward_relative_path(), s.target())
                });
                match link_type {
                    Some(LinkType::Directory) => {
                        symlink::symlink_dir(target, &*dest).categorize_internal()?
                    }
                    Some(LinkType::File) => {
                        symlink::symlink_file(target, &*dest).categorize_internal()?
                    }
                    None => symlink::symlink_inferring_kind(target, dest).categorize_internal()?,
                }
            }
            Ok(())
        }
        DirectoryEntry::Leaf(ActionDirectoryMember::ExternalSymlink(s)) => {
            if fs_util::symlink_metadata(&dest)
                .categorize_internal()
                .is_err()
            {
                if plan.is_some() {
                    symlink::symlink_to_external_target(s.target(), &*dest)
                        .categorize_internal()?;
                } else {
                    symlink::symlink_inferring_kind(s.target(), dest).categorize_internal()?;
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use buck2_common::file_ops::metadata::FileMetadata;
    use buck2_common::file_ops::metadata::TrackedFileDigest;
    use buck2_core::fs::project::ProjectRootTemp;
    use buck2_execute::digest_config::DigestConfig;
    use buck2_execute::directory::ActionDirectoryBuilder;
    use buck2_execute::directory::INTERNER;
    use buck2_execute::directory::new_symlink;
    use buck2_fs::paths::forward_rel_path::ForwardRelativePath;

    use super::*;
    use crate::materializers::v2::entry::ArtifactMetadata;

    fn file(content: &str) -> ArtifactMetadata {
        DirectoryEntry::Leaf(ActionDirectoryMember::File(FileMetadata {
            digest: TrackedFileDigest::from_content(
                content.as_bytes(),
                DigestConfig::testing_default().cas_digest_config(),
            ),
            is_executable: false,
        }))
    }

    fn tree_with_links() -> ArtifactMetadata {
        let mut builder = ActionDirectoryBuilder::empty_exhaustive();
        for (path, entry) in [
            ("out/child", file("content")),
            ("payload.txt", file("payload")),
            ("link", DirectoryEntry::Leaf(new_symlink("out").unwrap())),
            (
                "file_link",
                DirectoryEntry::Leaf(new_symlink("payload.txt").unwrap()),
            ),
        ] {
            builder
                .insert(
                    ForwardRelativePath::unchecked_new(path),
                    entry.map_dir(|d| d.into_builder()),
                )
                .unwrap();
        }
        builder.mark_uniformly_exhaustive();
        DirectoryEntry::Dir(
            builder
                .fingerprint(DigestConfig::testing_default().as_directory_serializer())
                .shared(&*INTERNER),
        )
    }

    #[test]
    fn probes_the_disk_without_a_plan() -> buck2_error::Result<()> {
        let temp = ProjectRootTemp::new()?;
        let fs = temp.path();
        let rel = ProjectRelativePathBuf::unchecked_new("buck-out/x".to_owned());
        let dest = fs.root().join(&rel);
        let entry = tree_with_links();

        materialize_dirs_and_syms(entry.as_ref(), &dest, None)?;

        // Without plan knowledge both links are created by probing the disk.
        assert!(
            fs_util::symlink_metadata(dest.join(ForwardRelativePath::unchecked_new("link")))
                .categorize_internal()?
                .is_symlink()
        );
        assert!(
            fs_util::symlink_metadata(dest.join(ForwardRelativePath::unchecked_new("file_link")))
                .categorize_internal()?
                .is_symlink()
        );
        Ok(())
    }
}
