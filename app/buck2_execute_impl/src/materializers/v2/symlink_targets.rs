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

use allocative::Allocative;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_directory::directory::directory::Directory;
use buck2_directory::directory::directory_iterator::DirectoryIterator;
use buck2_directory::directory::directory_iterator::DirectoryIteratorPathStack;
use buck2_directory::directory::entry::DirectoryEntry;
use buck2_directory::directory::find::find;
use buck2_directory::directory::walk::ordered_entry_walk;
use buck2_execute::directory::ActionDirectoryMember;
use buck2_fs::paths::RelativePath;
use buck2_fs::paths::file_name::FileName;
use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
use buck2_fs::paths::forward_rel_path::ForwardRelativePathBuf;
use buck2_hash::BuckMutMap;
use buck2_hash::BuckMutSet;
use dupe::Dupe;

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
pub struct PlannedRoots(Vec<Root>);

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
    pub(crate) fn link_type(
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

    /// The types this plan gives the symlinks of `entry` at `root`, or `Untyped` when `entry`
    /// contains no symlinks.
    pub(crate) fn link_types(
        &self,
        root: &ProjectRelativePath,
        entry: &ArtifactMetadata,
    ) -> LinkTypes {
        let mut has_symlink = false;
        let mut typed = Vec::new();
        let mut walk = ordered_entry_walk(entry.as_ref().map_dir(Directory::as_ref));
        while let Some((path, entry)) = walk.next() {
            if let DirectoryEntry::Leaf(ActionDirectoryMember::Symlink(link)) = entry {
                has_symlink = true;
                let path = path.get();
                let at = root.join(&path);
                if let Some(link_type) =
                    self.link_type(at.as_forward_relative_path(), link.target())
                {
                    typed.push((path, link_type));
                }
            }
        }
        if has_symlink {
            LinkTypes::Typed(typed.into())
        } else {
            LinkTypes::Untyped
        }
    }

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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Allocative)]
pub(crate) enum LinkType {
    Directory,
    File,
}

/// The types a root's symlinks are made with. Windows alone tells the two apart, and fixes a
/// link's type when the link is made: there, a link made for a directory does not serve a file,
/// nor the other way round.
#[derive(Clone, Dupe, Debug, PartialEq, Eq, Allocative)]
pub(crate) enum LinkTypes {
    /// No type chosen for any link, as where links have none.
    Untyped,
    /// The types the plan gives the root's symlinks, by path relative to the root, in walk order.
    /// A symlink the plan gives no type is made as the disk has its target at the time.
    Typed(Arc<[(ForwardRelativePathBuf, LinkType)]>),
}

impl LinkTypes {
    /// Whether links made with these types serve a want that types them as `want` does: each link
    /// `want` types was made with that type. A link `want` leaves to the disk serves as it is, and
    /// so do links made without types.
    pub(crate) fn serves(&self, want: &LinkTypes) -> bool {
        let (Self::Typed(made), Self::Typed(want)) = (self, want) else {
            return true;
        };
        let made: BuckMutSet<_> = made.iter().collect();
        want.iter().all(|link| made.contains(link))
    }

    /// Whether a tracked child with these link types may be excluded under a write whose plan
    /// gives the child's links `want`: the child must serve `want`, and an untyped child is not
    /// excluded under a typed write so reporting the parent never narrows what the child serves.
    pub(crate) fn excludable_by(&self, want: &LinkTypes) -> bool {
        match (self, want) {
            (Self::Untyped, Self::Typed(_)) => false,
            _ => self.serves(want),
        }
    }

    /// Combines these link types with those of tracked children excluded under this root, so
    /// reporting the parent preserves link types already recorded in children it did not rewrite.
    pub(crate) fn with_excluded(
        &self,
        excluded: &[(&ForwardRelativePath, &LinkTypes)],
    ) -> LinkTypes {
        let Self::Typed(parent) = self else {
            return Self::Untyped;
        };
        let mut extra = Vec::new();
        for (below, child) in excluded {
            if let Self::Typed(links) = child {
                for (link, link_type) in links.iter() {
                    let full = below.join(link);
                    if !parent.iter().any(|(existing, _)| *existing == full) {
                        extra.push((full, *link_type));
                    }
                }
            }
        }
        if extra.is_empty() {
            return self.dupe();
        }
        let mut merged: Vec<(ForwardRelativePathBuf, LinkType)> =
            Vec::with_capacity(parent.len() + extra.len());
        merged.extend(parent.iter().cloned());
        merged.extend(extra);
        merged.sort_by(|a, b| {
            a.0.iter()
                .map(FileName::as_str)
                .cmp(b.0.iter().map(FileName::as_str))
        });
        merged.dedup();
        Self::Typed(merged.into())
    }

    /// The types of the links at or below `path`, by path relative to it.
    pub(crate) fn below(&self, path: &ForwardRelativePath) -> LinkTypes {
        match self {
            Self::Untyped => Self::Untyped,
            Self::Typed(links) => Self::Typed(
                links
                    .iter()
                    .filter_map(|(link, link_type)| {
                        Some((link.strip_prefix_opt(path)?.to_buf(), *link_type))
                    })
                    .collect(),
            ),
        }
    }

    /// The type of each link that has one, by path relative to the root.
    pub(crate) fn by_link(&self) -> BuckMutMap<&ForwardRelativePath, LinkType> {
        match self {
            Self::Untyped => BuckMutMap::default(),
            Self::Typed(links) => links
                .iter()
                .map(|(link, link_type)| (&**link, *link_type))
                .collect(),
        }
    }

    /// The types of `entry`'s links as `link_type` recorded them, by path relative to `entry`.
    /// Untyped when none of them has a recorded type: the rows of a root whose links were all
    /// made as the disk had their targets are those of a root whose links have no types.
    pub(crate) fn from_recorded(
        entry: &ArtifactMetadata,
        link_type: impl Fn(&ForwardRelativePath) -> Option<LinkType>,
    ) -> LinkTypes {
        let mut typed = Vec::new();
        let mut walk = ordered_entry_walk(entry.as_ref().map_dir(Directory::as_ref));
        while let Some((path, entry)) = walk.next() {
            if let DirectoryEntry::Leaf(ActionDirectoryMember::Symlink(_)) = entry {
                let path = path.get();
                if let Some(link_type) = link_type(&path) {
                    typed.push((path, link_type));
                }
            }
        }
        if typed.is_empty() {
            LinkTypes::Untyped
        } else {
            LinkTypes::Typed(typed.into())
        }
    }
}
