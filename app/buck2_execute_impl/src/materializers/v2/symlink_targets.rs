/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_directory::directory::directory::Directory;
use buck2_directory::directory::entry::DirectoryEntry;
use buck2_directory::directory::find::find;
use buck2_execute::directory::ActionDirectoryMember;
use buck2_fs::paths::RelativePath;
use buck2_fs::paths::file_name::FileName;
use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
use buck2_hash::BuckMutSet;

use crate::materializers::deferred::artifact_tree::ArtifactMetadata;

/// One path with the entry that is, or is to be, there. Never a non-exhaustive directory: those
/// are scaffolding around the roots inside them and are split up front.
#[derive(Debug)]
pub(super) struct Root {
    pub(super) path: ProjectRelativePathBuf,
    pub(super) entry: ArtifactMetadata,
}

/// The disjoint roots of a request, sorted component by component.
#[derive(Default)]
pub(super) struct PlannedRoots(Vec<Root>);

impl PlannedRoots {
    pub(super) fn new(roots: Vec<Root>) -> Self {
        Self(roots)
    }

    pub(super) fn as_slice(&self) -> &[Root] {
        &self.0
    }

    /// The Windows type of a link at `path` to `target`, following the plan through any chain of
    /// links even if no part of it is on disk yet. `None` where the plan does not say what the
    /// chain ends at: the chain leaves the plan, loops, or ends at an external link or at a path
    /// the plan holds nothing at.
    #[cfg_attr(not(test), expect(dead_code, reason = "no caller yet"))]
    pub(super) fn link_type(
        &self,
        path: &ForwardRelativePath,
        target: &RelativePath,
    ) -> Option<LinkType> {
        let mut target = path
            .parent()?
            .join_system_normalized(&target.to_path(""))
            .ok()?;
        // Follow the chain to infer the link type, not to change the path the link stores.
        let mut visited = BuckMutSet::default();
        loop {
            match self.entry_at(&target)? {
                DirectoryEntry::Dir(()) => return Some(LinkType::Directory),
                DirectoryEntry::Leaf(ActionDirectoryMember::File(_)) => {
                    return Some(LinkType::File);
                }
                DirectoryEntry::Leaf(ActionDirectoryMember::Symlink(link)) => {
                    let next = target
                        .parent()?
                        .join_system_normalized(&link.target().to_path(""))
                        .ok()?;
                    if !visited.insert(target) {
                        return None;
                    }
                    target = next;
                }
                DirectoryEntry::Leaf(ActionDirectoryMember::ExternalSymlink(_)) => return None,
            }
        }
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "no caller yet"))]
    fn entry_at(
        &self,
        path: &ForwardRelativePath,
    ) -> Option<DirectoryEntry<(), &ActionDirectoryMember>> {
        // A containing root is the last root at or before `path`. Otherwise, a root
        // below `path` implies a directory.
        let after = self.0.partition_point(|root| {
            root.path
                .iter()
                .map(FileName::as_str)
                .cmp(path.iter().map(FileName::as_str))
                != std::cmp::Ordering::Greater
        });
        if let Some(root) = self.0[..after].last()
            && let Some(relative) = path.strip_prefix_opt(root.path.as_forward_relative_path())
        {
            return match root.entry.as_ref() {
                DirectoryEntry::Dir(dir) => find(Directory::as_ref(dir), relative)
                    .ok()
                    .flatten()
                    .map(|entry| entry.map_dir(|_| ())),
                DirectoryEntry::Leaf(leaf) if relative.is_empty() => {
                    Some(DirectoryEntry::Leaf(leaf))
                }
                DirectoryEntry::Leaf(_) => None,
            };
        }
        self.0
            .get(after)
            .filter(|root| root.path.as_forward_relative_path().starts_with(path))
            .map(|_| DirectoryEntry::Dir(()))
    }
}

/// The type Windows fixes for a link when the link is made.
#[cfg_attr(not(test), expect(dead_code, reason = "no caller yet"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LinkType {
    Directory,
    File,
}
