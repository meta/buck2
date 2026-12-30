/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::BTreeMap;
use std::sync::Arc;

use allocative::Allocative;
use buck2_artifact::artifact::artifact_dyn::ArtifactDyn;
use buck2_artifact::artifact::artifact_type::Artifact;
use buck2_artifact::artifact::artifact_type::BaseArtifactKind;
use buck2_common::file_ops::metadata::TrackedFileDigest;
use buck2_core::fs::artifact_path_resolver::ArtifactFs;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_directory::directory::dashmap_directory_interner::DashMapDirectoryInterner;
use buck2_error::ErrorTag;
use buck2_error::buck2_error;
use buck2_fs::paths::file_name::FileName;
use buck2_fs::paths::forward_rel_path::ForwardRelativePathIter;
use dupe::Dupe;
use smallvec::SmallVec;

use crate::artifact_value::ArtifactValue;
use crate::digest_config::DigestConfig;
use crate::directory::ActionDirectoryMember;
use crate::directory::ActionSharedDirectory;
use crate::directory::LazyActionDirectoryBuilder;
use crate::execute::request::mapped::MappedCommandInput;
use crate::execute::request::mapped::has_forbidden_mapped_path_chars;
use crate::execute::request::mapped::resolve_mapped_input_source;
use crate::execute::request::mapped::validate_mapped_entry;

pub type MappedDirectoryInterner =
    DashMapDirectoryInterner<ActionDirectoryMember, TrackedFileDigest>;

/// The exact artifact and staged value placed at one action-relative path.
#[derive(Allocative, PartialEq, Eq)]
pub struct MappedInputBinding {
    path: ProjectRelativePathBuf,
    artifact: Artifact,
    value: ArtifactValue,
}

impl MappedInputBinding {
    pub fn path(&self) -> &ProjectRelativePath {
        &self.path
    }

    pub fn artifact(&self) -> &Artifact {
        &self.artifact
    }

    pub fn value(&self) -> &ArtifactValue {
        &self.value
    }

    fn source(&self, fs: &ArtifactFs) -> buck2_error::Result<ProjectRelativePathBuf> {
        resolve_mapped_input_source(fs, self.artifact(), self.value())
    }
}

/// A reusable, validated input fragment rooted at the action's working directory.
#[derive(Allocative)]
pub struct MappedInputTree {
    directory: ActionSharedDirectory,
    forward: Arc<BindingTrie>,
    reverse: Arc<BindingTrie>,
}

impl MappedInputTree {
    pub fn directory(&self) -> &ActionSharedDirectory {
        &self.directory
    }

    pub fn binding(&self, artifact: &Artifact) -> buck2_error::Result<Option<&MappedInputBinding>> {
        with_reverse_components(artifact, |parts| {
            match self.reverse.get(parts.iter().copied()) {
                Some(binding) if binding.artifact() != artifact => {
                    Err(reverse_conflict(binding.artifact(), artifact))
                }
                binding => Ok(binding),
            }
        })
    }

    /// True for a binding at, above, or below this path, including directory artifacts.
    pub fn overlaps_path(&self, path: &ProjectRelativePath) -> bool {
        self.forward
            .walk_to_owner(&mut path.iter())
            .is_some_and(|node| !node.is_empty())
    }

    /// Resolve only the owning artifact, then append the descendant path within it.
    pub fn find_source(
        &self,
        fs: &ArtifactFs,
        path: &ProjectRelativePath,
    ) -> buck2_error::Result<Option<ProjectRelativePathBuf>> {
        let mut suffix = path.iter();
        let Some(binding) = self
            .forward
            .walk_to_owner(&mut suffix)
            .and_then(|node| node.terminal.as_deref())
        else {
            return Ok(None);
        };
        let suffix = suffix.as_path();
        if !suffix.is_empty() && !binding.value().is_dir() {
            return Ok(None);
        }
        let mut source = binding.source(fs)?;
        source.push(suffix);
        Ok(Some(source))
    }

    pub(super) fn visit_paths<'a>(
        &'a self,
        visitor: &mut dyn FnMut(&'a ProjectRelativePath) -> buck2_error::Result<()>,
    ) -> buck2_error::Result<()> {
        self.forward
            .visit_bindings(&mut |binding| visitor(binding.path()))
    }

    /// Local execution needs original paths for all bindings, in mapped path order.
    pub fn visit_inputs(
        &self,
        fs: &ArtifactFs,
        visitor: &mut dyn FnMut(MappedCommandInput) -> buck2_error::Result<()>,
    ) -> buck2_error::Result<()> {
        self.forward.visit_bindings(&mut |binding| {
            visitor(MappedCommandInput {
                path: binding.path().to_owned(),
                source: binding.source(fs)?,
                value: binding.value().dupe(),
                requires_materialization: binding.artifact().requires_materialization(fs),
            })
        })
    }
}

/// The terminal is stored separately from component keys. The reverse index can
/// hold both `pkg/dir` and `pkg/dir/file` (or a component named `=`) without any
/// escaping. The forward index forbids terminals with children.
#[derive(Allocative, Clone, Default)]
struct BindingTrie {
    terminal: Option<Arc<MappedInputBinding>>,
    children: BTreeMap<Arc<str>, Arc<BindingTrie>>,
}

impl BindingTrie {
    fn is_empty(&self) -> bool {
        self.terminal.is_none() && self.children.is_empty()
    }

    fn get<'a>(&self, path: impl Iterator<Item = &'a str>) -> Option<&MappedInputBinding> {
        let mut node = self;
        for name in path {
            node = node.children.get(name)?;
        }
        node.terminal.as_deref()
    }

    fn walk_to_owner(&self, path: &mut ForwardRelativePathIter<'_>) -> Option<&Self> {
        let mut node = self;
        while node.terminal.is_none() {
            let Some(name) = path.next() else {
                break;
            };
            node = node.children.get(name.as_str())?;
        }
        Some(node)
    }

    fn visit_bindings<'a>(
        &'a self,
        visitor: &mut impl FnMut(&'a MappedInputBinding) -> buck2_error::Result<()>,
    ) -> buck2_error::Result<()> {
        if let Some(binding) = &self.terminal {
            visitor(binding)?;
        }
        if self.children.len() <= 1 {
            for child in self.children.values() {
                child.visit_bindings(visitor)?;
            }
        } else {
            // Preserve the flat request's full-path ordering: for example
            // `a-b` precedes `a/b`, not the other way around. Only a local
            // walk sorts these borrowed siblings; it never flattens the tree.
            let mut children: SmallVec<[_; 8]> = self.children.iter().collect();
            children.sort_unstable_by(|(left, left_node), (right, right_node)| {
                left.bytes()
                    .chain(left_node.terminal.is_none().then_some(b'/'))
                    .cmp(
                        right
                            .bytes()
                            .chain(right_node.terminal.is_none().then_some(b'/')),
                    )
            });
            for (_, child) in children {
                child.visit_bindings(visitor)?;
            }
        }
        Ok(())
    }

    // Called only after both indexes and the artifact entry have been checked.
    fn insert_at<'a>(
        root: &mut Arc<Self>,
        mut path: impl Iterator<Item = &'a str>,
        binding: Arc<MappedInputBinding>,
    ) {
        let node = Arc::make_mut(root);
        match path.next() {
            Some(name) => {
                if let Some(child) = node.children.get_mut(name) {
                    Self::insert_at(child, path, binding);
                } else {
                    let mut child = Arc::default();
                    Self::insert_at(&mut child, path, binding);
                    node.children.insert(Arc::from(name), child);
                }
            }
            None => node.terminal = Some(binding),
        }
    }

    /// `None` means the right subtree is already a subset of the left. Build a
    /// new branch only at the first actual addition; failed unions never modify
    /// the old root, and shared nodes need no revalidation.
    fn union(
        left: &Arc<Self>,
        right: &Arc<Self>,
        forward: bool,
    ) -> buck2_error::Result<Option<Arc<Self>>> {
        if Arc::ptr_eq(left, right) || right.is_empty() {
            return Ok(None);
        }
        if left.is_empty() {
            return Ok(Some(right.dupe()));
        }

        if forward
            && ((left.terminal.is_some() && !right.children.is_empty())
                || (right.terminal.is_some() && !left.children.is_empty()))
        {
            let binding = left.terminal.as_ref().or(right.terminal.as_ref()).unwrap();
            return Err(ancestor_conflict(binding.path()));
        }

        if left.children.len() < right.children.len() {
            // The wider side must contribute a new name. Traverse the smaller
            // side and keep the wider node whole if it contains it.
            return Ok(Some(
                Self::union(right, left, forward)?.unwrap_or_else(|| right.dupe()),
            ));
        }

        let mut changed = None;
        if let Some(right) = &right.terminal {
            match &left.terminal {
                Some(left) if !Arc::ptr_eq(left, right) && left != right => {
                    return Err(if forward {
                        duplicate_path(left.path())
                    } else {
                        reverse_conflict(left.artifact(), right.artifact())
                    });
                }
                Some(_) => {}
                None => {
                    let mut node = (**left).clone();
                    node.terminal = Some(right.dupe());
                    changed = Some(node);
                }
            }
        }
        for (name, right) in &right.children {
            let new_child = match left.children.get(name) {
                Some(left) => Self::union(left, right, forward)?,
                None => Some(right.dupe()),
            };
            if let Some(new_child) = new_child {
                changed
                    .get_or_insert_with(|| (**left).clone())
                    .children
                    .insert(name.dupe(), new_child);
            }
        }
        Ok(changed.map(Arc::new))
    }
}

/// Use logical original-path locality without resolving a materialization path.
/// These components select a candidate, never stand for an artifact identity.
/// Some unequal artifacts share all components (e.g. different producing actions
/// for the same path); comparing the full artifact makes those cases replay.
fn with_reverse_components<T>(artifact: &Artifact, f: impl FnOnce(&[&str]) -> T) -> T {
    let (base, projected) = artifact.as_parts();
    let source_path;
    let mut components = SmallVec::<[&str; 16]>::new();
    match base {
        BaseArtifactKind::Source(source) => {
            source_path = source.get_path();
            let pkg = source_path.package();
            components.extend(["source", pkg.cell_name().as_str()]);
            components.extend(
                pkg.cell_relative_path()
                    .as_forward_relative_path()
                    .iter()
                    .map(FileName::as_str),
            );
            components.extend(
                source_path
                    .path()
                    .as_forward_rel_path()
                    .iter()
                    .map(FileName::as_str),
            );
        }
        BaseArtifactKind::Build(build) => {
            let build = build.get_path();
            if let Some(target) = build.owner().owner().unpack_target_label() {
                let pkg = target.pkg();
                components.extend(["build", pkg.cell_name().as_str()]);
                components.extend(
                    pkg.cell_relative_path()
                        .as_forward_relative_path()
                        .iter()
                        .map(FileName::as_str),
                );
                components.extend([
                    target.name().as_str(),
                    target.cfg().output_hash().as_str(),
                    target
                        .exec_cfg()
                        .map_or("", |cfg| cfg.output_hash().as_str()),
                ]);
            } else {
                components.push("other-build");
            }
            components.extend(build.path().iter().map(FileName::as_str));
        }
    }
    components.extend(projected.iter().map(FileName::as_str));
    f(&components)
}

fn duplicate_path(path: &ProjectRelativePath) -> buck2_error::Error {
    buck2_error!(ErrorTag::Input, "Duplicate or empty action path `{path}`")
}

fn ancestor_conflict(path: &ProjectRelativePath) -> buck2_error::Error {
    buck2_error!(ErrorTag::Input, "Overlapping mapped input at `{path}`")
}

fn reverse_conflict(left: &Artifact, right: &Artifact) -> buck2_error::Error {
    buck2_error!(
        ErrorTag::Input,
        "Conflicting mapped bindings for artifacts `{left}` and `{right}`"
    )
}

/// Builds both exact indexes first. The lazy directory builder may assume
/// compatible leaves only for inserts and merges accepted by these indexes.
pub struct MappedInputTreeBuilder {
    directory: LazyActionDirectoryBuilder,
    indexes: Option<(Arc<BindingTrie>, Arc<BindingTrie>)>,
}

impl Default for MappedInputTreeBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl MappedInputTreeBuilder {
    pub fn new() -> Self {
        Self {
            directory: LazyActionDirectoryBuilder::empty(),
            indexes: None,
        }
    }

    pub fn merge(&mut self, tree: &MappedInputTree) -> buck2_error::Result<()> {
        if tree.forward.is_empty() {
            return Ok(());
        }
        let indexes = if let Some((forward, reverse)) = &self.indexes {
            let Some(forward) = BindingTrie::union(forward, &tree.forward, true)? else {
                // Every right binding, including the artifact and alias, was
                // already proved by the forward index; neither reverse index
                // nor content directory gains anything.
                return Ok(());
            };
            let reverse = BindingTrie::union(reverse, &tree.reverse, false)?
                .unwrap_or_else(|| reverse.dupe());
            (forward, reverse)
        } else {
            (tree.forward.dupe(), tree.reverse.dupe())
        };
        self.directory.merge(tree.directory().dupe())?;
        self.indexes = Some(indexes);
        Ok(())
    }

    pub fn insert(
        &mut self,
        artifact: &Artifact,
        path: &ProjectRelativePath,
        value: &ArtifactValue,
    ) -> buck2_error::Result<()> {
        if path.is_empty() {
            return Err(duplicate_path(path));
        }
        if has_forbidden_mapped_path_chars(path.as_str()) {
            return Err(buck2_error!(
                ErrorTag::Input,
                "Invalid mapped input path `{path}`"
            ));
        }
        let mut suffix = path.iter();
        if let Some((forward, _)) = &self.indexes
            && let Some(node) = forward.walk_to_owner(&mut suffix)
        {
            if let Some(binding) = &node.terminal
                && suffix.as_path().is_empty()
            {
                if binding.artifact() == artifact && binding.value() == value {
                    return Ok(());
                }
                return Err(duplicate_path(path));
            }
            return Err(ancestor_conflict(path));
        }
        with_reverse_components(artifact, |reverse_path| {
            if let Some((_, reverse)) = &self.indexes
                && let Some(binding) = reverse.get(reverse_path.iter().copied())
            {
                return Err(reverse_conflict(binding.artifact(), artifact));
            }
            validate_mapped_entry(path, value.entry())?;

            // Like new_mapped, relocate the entry only, not its project-root deps.
            let alias = path.to_owned();
            self.directory
                .insert(alias.clone().into(), value.entry().dupe())?;
            let binding = Arc::new(MappedInputBinding {
                path: alias,
                artifact: artifact.dupe(),
                value: value.dupe(),
            });
            let (forward, reverse) = self.indexes.get_or_insert_with(Default::default);
            BindingTrie::insert_at(forward, path.iter().map(FileName::as_str), binding.dupe());
            BindingTrie::insert_at(reverse, reverse_path.iter().copied(), binding);
            Ok(())
        })
    }

    pub fn finish(
        self,
        digest: DigestConfig,
        interner: &MappedDirectoryInterner,
    ) -> buck2_error::Result<MappedInputTree> {
        let directory = self
            .directory
            .finalize()?
            .fingerprint(digest.as_directory_serializer())
            .shared(interner);
        let (forward, reverse) = self.indexes.unwrap_or_else(|| {
            let empty: Arc<BindingTrie> = Arc::default();
            (empty.dupe(), empty)
        });
        Ok(MappedInputTree {
            directory,
            forward,
            reverse,
        })
    }
}

#[cfg(test)]
mod tests {
    use buck2_artifact::actions::key::ActionIndex;
    use buck2_artifact::artifact::artifact_type::testing::BuildArtifactTestingExt;
    use buck2_artifact::artifact::build_artifact::BuildArtifact;
    use buck2_artifact::artifact::source_artifact::SourceArtifact;
    use buck2_common::file_ops::metadata::Symlink;
    use buck2_core::cells::CellResolver;
    use buck2_core::cells::cell_root_path::CellRootPathBuf;
    use buck2_core::cells::name::CellName;
    use buck2_core::configuration::data::ConfigurationData;
    use buck2_core::fs::buck_out_path::BuckOutPathResolver;
    use buck2_core::fs::project::ProjectRootTemp;
    use buck2_core::package::source_path::SourcePath;
    use buck2_core::target::configured_target_label::ConfiguredTargetLabel;

    use super::*;
    use crate::directory::ActionDirectoryBuilder;
    use crate::directory::insert_file;
    use crate::directory::insert_symlink;

    fn path(s: &str) -> &ProjectRelativePath {
        ProjectRelativePath::new(s).unwrap()
    }

    fn fs_for_cell(root: &ProjectRootTemp, cell: &str) -> ArtifactFs {
        ArtifactFs::new(
            CellResolver::testing_with_name_and_path(
                CellName::testing_new(cell),
                CellRootPathBuf::new(path("checkout").to_owned()),
            ),
            BuckOutPathResolver::new(path("buck-out").to_owned()),
            root.path().dupe(),
        )
    }

    fn fs_at(root: &ProjectRootTemp) -> ArtifactFs {
        fs_for_cell(root, "cell")
    }

    fn build_artifact(index: u32) -> Artifact {
        let target = ConfiguredTargetLabel::testing_parse(
            "cell//pkg:target",
            ConfigurationData::testing_new(),
        );
        BuildArtifact::testing_new(target, "out", ActionIndex::new(index)).into()
    }

    fn source(name: &str) -> Artifact {
        SourceArtifact::new(SourcePath::testing_new("cell//pkg", name)).into()
    }

    fn fragment(
        i: &MappedDirectoryInterner,
        artifact: &Artifact,
        alias: &str,
        value: &ArtifactValue,
    ) -> MappedInputTree {
        let mut builder = MappedInputTreeBuilder::new();
        builder.insert(artifact, path(alias), value).unwrap();
        builder.finish(DigestConfig::testing_default(), i).unwrap()
    }

    #[test]
    fn rejects_distinct_artifacts_with_equal_bytes_at_the_same_alias() {
        let i = MappedDirectoryInterner::new();
        let value = ArtifactValue::file(DigestConfig::testing_default().empty_file());
        let a = source("first");
        let b = source("second");
        assert_ne!(a, b);
        let left = fragment(&i, &a, "inputs/file", &value);
        let right = fragment(&i, &b, "inputs/file", &value);
        assert!(left.directory().ptr_eq(right.directory()));

        let mut union = MappedInputTreeBuilder::new();
        union.merge(&left).unwrap();
        let merge_error = union.merge(&right).unwrap_err();
        let insert_error = union.insert(&b, path("inputs/file"), &value).unwrap_err();
        for error in [merge_error, insert_error] {
            assert!(
                error
                    .to_string()
                    .contains("Duplicate or empty action path `inputs/file`"),
                "{error:#}",
            );
        }
        let unchanged = union.finish(DigestConfig::testing_default(), &i).unwrap();
        assert_eq!(unchanged.binding(&a).unwrap().unwrap().artifact(), &a);
        assert!(unchanged.binding(&b).unwrap().is_none());
    }

    #[test]
    fn rejects_reverse_alias_conflicts_and_ambiguous_logical_paths() {
        let i = MappedDirectoryInterner::new();
        let value = ArtifactValue::file(DigestConfig::testing_default().empty_file());
        let a = build_artifact(0);
        let b = build_artifact(1);
        let left = fragment(&i, &a, "first", &value);
        let mut union = MappedInputTreeBuilder::new();
        union.merge(&left).unwrap();
        for other in [&a, &b] {
            assert!(union.merge(&fragment(&i, other, "second", &value)).is_err());
            assert!(union.insert(other, path("second"), &value).is_err());
        }
        let unchanged = union.finish(DigestConfig::testing_default(), &i).unwrap();
        assert!(!unchanged.overlaps_path(path("second")));
        assert_eq!(
            unchanged.binding(&a).unwrap().unwrap().path(),
            path("first")
        );
        assert!(unchanged.binding(&b).is_err());
    }

    #[test]
    fn rejects_directory_ancestor_conflicts_in_both_directions() {
        let i = MappedDirectoryInterner::new();
        let digest = DigestConfig::testing_default();
        let dir = ArtifactValue::dir(
            ActionDirectoryBuilder::empty_non_exhaustive()
                .fingerprint(digest.as_directory_serializer())
                .shared(&i),
        );
        let file = ArtifactValue::file(digest.empty_file());
        let a = source("dir");
        let b = source("dir/file");
        for (first, second) in [
            ((&a, "inputs/dir", &dir), (&b, "inputs/dir/file", &file)),
            ((&b, "inputs/dir/file", &file), (&a, "inputs/dir", &dir)),
        ] {
            let first_tree = fragment(&i, first.0, first.1, first.2);
            let assert_unchanged = |builder: MappedInputTreeBuilder| {
                let unchanged = builder.finish(digest, &i).unwrap();
                assert!(unchanged.overlaps_path(path(second.1)));
                assert!(!unchanged.overlaps_path(path("inputs/directory")));
                let binding = unchanged.binding(first.0).unwrap().unwrap();
                assert_eq!(binding.path(), path(first.1));
                assert_eq!(binding.value(), first.2);
                assert!(unchanged.binding(second.0).unwrap().is_none());
            };

            let mut merged = MappedInputTreeBuilder::new();
            merged.merge(&first_tree).unwrap();
            assert!(
                merged
                    .merge(&fragment(&i, second.0, second.1, second.2))
                    .is_err()
            );
            assert_unchanged(merged);

            let mut inserted = MappedInputTreeBuilder::new();
            inserted.merge(&first_tree).unwrap();
            assert!(inserted.insert(second.0, path(second.1), second.2).is_err());
            assert_unchanged(inserted);
        }
    }

    #[test]
    fn coalesces_bindings_and_reuses_unchanged_indexes_and_directory() {
        let root = ProjectRootTemp::new().unwrap();
        let fs = fs_at(&root);
        let i = MappedDirectoryInterner::new();
        let digest = DigestConfig::testing_default();
        let a = source("files");
        let b = source("files/=");
        let file = ArtifactValue::file(digest.empty_file());
        let left = fragment(&i, &a, "alias/z", &file);
        let right = fragment(&i, &b, "alias-a", &file);
        let mut union = MappedInputTreeBuilder::new();
        union.merge(&left).unwrap();
        union.merge(&right).unwrap();
        let tree = union.finish(digest, &i).unwrap();
        assert!(Arc::ptr_eq(
            tree.forward.children.get("alias").unwrap(),
            left.forward.children.get("alias").unwrap(),
        ));
        assert!(std::ptr::eq(
            tree.binding(&a).unwrap().unwrap(),
            left.binding(&a).unwrap().unwrap(),
        ));

        let mut grows_to_superset = MappedInputTreeBuilder::new();
        grows_to_superset.merge(&left).unwrap();
        grows_to_superset.merge(&tree).unwrap();
        let grows_to_superset = grows_to_superset.finish(digest, &i).unwrap();
        assert!(Arc::ptr_eq(&tree.forward, &grows_to_superset.forward));
        assert!(tree.directory().ptr_eq(grows_to_superset.directory()));

        let mut unchanged = MappedInputTreeBuilder::new();
        unchanged.merge(&tree).unwrap();
        unchanged.merge(&left).unwrap();
        unchanged.merge(&right).unwrap();
        unchanged.insert(&a, path("alias/z"), &file).unwrap();
        let unchanged = unchanged.finish(digest, &i).unwrap();
        assert!(Arc::ptr_eq(&tree.forward, &unchanged.forward));
        assert!(Arc::ptr_eq(&tree.reverse, &unchanged.reverse));
        assert!(tree.directory().ptr_eq(unchanged.directory()));
        let mut walked = Vec::new();
        unchanged
            .visit_inputs(&fs, &mut |input| {
                walked.push((input.path, input.source, input.requires_materialization));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            walked,
            vec![
                (
                    path("alias-a").to_owned(),
                    path("checkout/pkg/files/=").to_owned(),
                    false,
                ),
                (
                    path("alias/z").to_owned(),
                    path("checkout/pkg/files").to_owned(),
                    false,
                ),
            ]
        );
        let mut paths = Vec::new();
        unchanged
            .visit_paths(&mut |path| {
                paths.push(path);
                Ok(())
            })
            .unwrap();
        assert_eq!(paths, [path("alias-a"), path("alias/z")]);
    }

    #[test]
    fn rejects_conflicting_values_for_the_same_binding() {
        let i = MappedDirectoryInterner::new();
        let digest = DigestConfig::testing_default();
        let a = source("tool");
        let plain = ArtifactValue::file(digest.empty_file());
        let mut mode = digest.empty_file();
        mode.is_executable = true;
        let executable = ArtifactValue::file(mode);
        let mut union = MappedInputTreeBuilder::new();
        union.merge(&fragment(&i, &a, "tool", &plain)).unwrap();
        assert!(union.insert(&a, path("tool"), &executable).is_err());
        assert!(union.merge(&fragment(&i, &a, "tool", &executable)).is_err());
        let unchanged = union.finish(digest, &i).unwrap();
        assert_eq!(unchanged.binding(&a).unwrap().unwrap().value(), &plain);
    }

    #[test]
    fn resolves_descendant_provenance_only_when_requested() {
        let root = ProjectRootTemp::new().unwrap();
        let fs = fs_at(&root);
        let i = MappedDirectoryInterner::new();
        let digest = DigestConfig::testing_default();
        let mut directory = ActionDirectoryBuilder::empty_non_exhaustive();
        insert_file(
            &mut directory,
            path("sub/module").to_owned(),
            digest.empty_file(),
        )
        .unwrap();
        insert_symlink(
            &mut directory,
            path("sub/link").to_owned(),
            Arc::new(Symlink::new("module".into())),
        )
        .unwrap();
        let value = ArtifactValue::dir(
            directory
                .fingerprint(digest.as_directory_serializer())
                .shared(&i),
        );
        let a = source("original");
        let tree = fragment(&i, &a, "mapped/tree", &value);
        assert!(tree.binding(&a).unwrap().is_some());
        let unrelated_fs = fs_for_cell(&root, "other");
        assert!(
            tree.find_source(&unrelated_fs, path("mapped/tree/sub/module"))
                .is_err()
        );
        assert_eq!(
            tree.find_source(&fs, path("mapped/tree/sub/module"))
                .unwrap()
                .unwrap(),
            path("checkout/pkg/original/sub/module").to_owned(),
        );
        assert_eq!(tree.find_source(&fs, path("mapped")).unwrap(), None);
        assert_eq!(
            tree.find_source(&fs, path("mapped/tree-other/sub/module"))
                .unwrap(),
            None,
        );
    }

    #[test]
    fn rejects_escaping_relative_symlinks_before_publication() {
        let i = MappedDirectoryInterner::new();
        let digest = DigestConfig::testing_default();
        let mut directory = ActionDirectoryBuilder::empty_non_exhaustive();
        insert_symlink(
            &mut directory,
            path("link").to_owned(),
            Arc::new(Symlink::new("../outside".into())),
        )
        .unwrap();
        let value = ArtifactValue::dir(
            directory
                .fingerprint(digest.as_directory_serializer())
                .shared(&i),
        );
        let a = source("original");
        let mut builder = MappedInputTreeBuilder::new();
        assert!(builder.insert(&a, path("mapped/tree"), &value).is_err());
        let tree = builder.finish(digest, &i).unwrap();
        assert!(tree.binding(&a).unwrap().is_none());
        assert!(!tree.overlaps_path(path("mapped/tree")));
    }
}
