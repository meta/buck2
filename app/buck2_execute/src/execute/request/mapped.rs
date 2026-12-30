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

use buck2_artifact::artifact::artifact_dyn::ArtifactDyn;
use buck2_artifact::artifact::artifact_type::Artifact;
use buck2_core::fs::artifact_path_resolver::ArtifactFs;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_directory::directory::directory::Directory;
use buck2_directory::directory::directory_iterator::DirectoryIterator;
use buck2_directory::directory::directory_iterator::DirectoryIteratorPathStack;
use buck2_directory::directory::entry::DirectoryEntry;
use buck2_directory::directory::find::find;
use buck2_error::buck2_error;
use buck2_error::internal_error;
use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
use buck2_fs::paths::forward_rel_path::ForwardRelativePathBuf;
use buck2_hash::BuckMutSet;
use dupe::Dupe;

use super::CommandExecutionOutput;
use super::CommandExecutionPaths;
use super::CommandOutputPath;
use super::MappedDirectoryInterner;
use super::MappedInputTree;
use super::OutputCreationBehavior;
use super::ResolvedCommandExecutionOutput;
use crate::artifact_value::ArtifactValue;
use crate::digest_config::DigestConfig;
use crate::directory::ActionDirectory;
use crate::directory::ActionDirectoryBuilder;
use crate::directory::ActionDirectoryEntry;
use crate::directory::ActionDirectoryMember;

pub struct MappedCommandInput {
    /// Relative to the action's working directory.
    pub path: ProjectRelativePathBuf,
    /// Where the unrelocated artifact can be read.
    pub source: ProjectRelativePathBuf,
    pub value: ArtifactValue,
    pub requires_materialization: bool,
}

pub fn resolve_mapped_input_source(
    fs: &ArtifactFs,
    artifact: &Artifact,
    value: &ArtifactValue,
) -> buck2_error::Result<ProjectRelativePathBuf> {
    let hash = artifact
        .path_resolution_requires_artifact_value()
        .then(|| value.content_based_path_hash());
    artifact.resolve_path(fs, hash.as_ref())
}

pub(super) struct MappedCommandLayout {
    inputs: MappedInputs,
    working_directory: ProjectRelativePathBuf,
}

enum MappedInputs {
    Flat(Vec<MappedCommandInput>),
    Shared {
        tree: Arc<MappedInputTree>,
        fs: ArtifactFs,
    },
}

impl CommandExecutionPaths {
    /// Builds an input tree at action paths while retaining the original paths for disk I/O.
    pub fn new_mapped(
        mut inputs: Vec<MappedCommandInput>,
        outputs: Vec<(CommandExecutionOutput, ProjectRelativePathBuf)>,
        working_directory: ProjectRelativePathBuf,
        digest_config: DigestConfig,
        interner: Option<&MappedDirectoryInterner>,
    ) -> buck2_error::Result<Self> {
        validate_mapped_paths(
            inputs
                .iter()
                .map(|input| &*input.path)
                .chain(outputs.iter().map(|(_, path)| &**path)),
        )?;

        let mut builder = ActionDirectoryBuilder::empty_non_exhaustive();
        for input in &inputs {
            validate_mapped_entry(&input.path, input.value.entry())?;
            builder.insert(
                &input.path,
                input.value.entry().dupe().map_dir(|dir| dir.into_builder()),
            )?;
        }
        inputs.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Self::finish_mapped(
            MappedInputs::Flat(inputs),
            outputs,
            working_directory,
            builder,
            digest_config,
            interner,
        )
    }

    /// Constructs the request from validated bindings without walking them or resolving sources.
    pub fn new_shared_mapped(
        tree: Arc<MappedInputTree>,
        fs: &ArtifactFs,
        outputs: Vec<(CommandExecutionOutput, ProjectRelativePathBuf)>,
        working_directory: ProjectRelativePathBuf,
        digest_config: DigestConfig,
        interner: Option<&MappedDirectoryInterner>,
    ) -> buck2_error::Result<Self> {
        validate_mapped_paths(outputs.iter().map(|(_, path)| &**path))?;
        for (_, path) in &outputs {
            if tree.overlaps_path(path) {
                return Err(buck2_error!(
                    buck2_error::ErrorTag::Input,
                    "Conflicting action paths: output `{path}` overlaps a mapped input"
                ));
            }
        }

        let builder = tree.directory().dupe().into_builder();
        Self::finish_mapped(
            MappedInputs::Shared {
                tree,
                fs: fs.dupe(),
            },
            outputs,
            working_directory,
            builder,
            digest_config,
            interner,
        )
    }

    fn finish_mapped(
        inputs: MappedInputs,
        mut outputs: Vec<(CommandExecutionOutput, ProjectRelativePathBuf)>,
        working_directory: ProjectRelativePathBuf,
        mut builder: ActionDirectoryBuilder,
        digest_config: DigestConfig,
        interner: Option<&MappedDirectoryInterner>,
    ) -> buck2_error::Result<Self> {
        let shared = matches!(&inputs, MappedInputs::Shared { .. });
        outputs.sort_unstable_by(|(_, a), (_, b)| a.cmp(b));
        let outputs = outputs
            .into_iter()
            .map(|(output, path)| {
                let CommandExecutionOutput::BuildArtifact { output_type, .. } = &output else {
                    return Err(internal_error!(
                        "Non-artifact output at mapped path `{path}`"
                    ));
                };
                let resolved = ResolvedCommandExecutionOutput {
                    path,
                    output_type: *output_type,
                    create: OutputCreationBehavior::Parent,
                };
                // Do not make a shared directory mutable just to create a parent it has.
                if let Some(parent) = resolved.path_to_create()
                    && (!shared
                        || !matches!(
                            find(
                                Directory::as_ref(&builder),
                                parent.as_forward_relative_path(),
                            )?,
                            Some(DirectoryEntry::Dir(_))
                        ))
                {
                    builder.mkdir(parent)?;
                }
                Ok(CommandOutputPath { output, resolved })
            })
            .collect::<buck2_error::Result<Vec<_>>>()?;
        {
            let mut seen = BuckMutSet::with_capacity_and_hasher(outputs.len(), Default::default());
            for output in &outputs {
                if !seen.insert(&output.output) {
                    return Err(internal_error!("Multiple paths for the same action output"));
                }
            }
        }
        if !working_directory.is_empty() {
            let mut root = ActionDirectoryBuilder::empty_non_exhaustive();
            root.insert(&working_directory, DirectoryEntry::Dir(builder))?;
            builder = root;
        }

        Ok(Self::finish(
            Vec::new(),
            outputs,
            builder,
            Some(Box::new(MappedCommandLayout {
                inputs,
                working_directory,
            })),
            digest_config,
            interner,
        ))
    }

    pub fn is_mapped(&self) -> bool {
        self.mapped_layout.is_some()
    }

    pub fn contains_mapped_output(&self, path: &ForwardRelativePath) -> bool {
        self.is_mapped()
            && self
                .outputs
                .binary_search_by(|output| output.resolved.path.as_str().cmp(path.as_str()))
                .is_ok()
    }

    /// Visits mapped bindings for local materialization and staging, in deterministic order.
    pub fn visit_mapped_inputs(
        &self,
        visitor: &mut dyn FnMut(&MappedCommandInput) -> buck2_error::Result<()>,
    ) -> buck2_error::Result<()> {
        match self.mapped_layout.as_deref().map(|layout| &layout.inputs) {
            Some(MappedInputs::Flat(inputs)) => inputs.iter().try_for_each(visitor),
            Some(MappedInputs::Shared { tree, fs }) => {
                tree.visit_inputs(fs, &mut |input| visitor(&input))
            }
            None => Ok(()),
        }
    }

    /// Visits destinations only, without resolving any input source.
    pub fn visit_mapped_input_paths<'a>(
        &'a self,
        visitor: &mut dyn FnMut(&'a ProjectRelativePath) -> buck2_error::Result<()>,
    ) -> buck2_error::Result<()> {
        match self.mapped_layout.as_deref().map(|layout| &layout.inputs) {
            Some(MappedInputs::Flat(inputs)) => {
                inputs.iter().try_for_each(|input| visitor(&input.path))
            }
            Some(MappedInputs::Shared { tree, .. }) => tree.visit_paths(visitor),
            None => Ok(()),
        }
    }

    pub fn mapped_working_directory(&self) -> Option<&ProjectRelativePath> {
        self.mapped_layout
            .as_ref()
            .map(|layout| &*layout.working_directory)
    }

    /// Finds the original project path of a file in the action's input root.
    pub fn map_input_source(
        &self,
        path: ForwardRelativePathBuf,
    ) -> buck2_error::Result<ProjectRelativePathBuf> {
        let Some(layout) = &self.mapped_layout else {
            return Ok(path.into());
        };
        let path = <&ProjectRelativePath>::from(&*path).strip_prefix(&layout.working_directory)?;
        let path = <&ProjectRelativePath>::from(path);
        match &layout.inputs {
            MappedInputs::Flat(inputs) => {
                for candidate in std::iter::successors(Some(path), |&path| path.parent()) {
                    if let Ok(index) =
                        inputs.binary_search_by(|input| input.path.as_str().cmp(candidate.as_str()))
                    {
                        return Ok(inputs[index].source.join(path.strip_prefix(candidate)?));
                    }
                }
            }
            MappedInputs::Shared { tree, fs } => {
                if let Some(source) = tree.find_source(fs, path)? {
                    return Ok(source);
                }
            }
        }
        Err(internal_error!(
            "No original artifact for action input `{path}`"
        ))
    }
}

pub(super) fn has_forbidden_mapped_path_chars(path: &str) -> bool {
    // Drive prefixes and alternate data streams must not become filesystem paths on Windows.
    path.contains([':', '\0'])
}

pub fn parse_mapped_path(path: &str) -> Option<&ProjectRelativePath> {
    if has_forbidden_mapped_path_chars(path) {
        return None;
    }
    ProjectRelativePath::new(path).ok()
}

/// Reject empty, duplicate, and overlapping mapped paths without inspecting artifacts.
pub fn validate_mapped_paths<'a>(
    paths: impl Iterator<Item = &'a ProjectRelativePath>,
) -> buck2_error::Result<()> {
    let mut occupied =
        BuckMutSet::with_capacity_and_hasher(paths.size_hint().0, Default::default());
    for path in paths {
        if path.is_empty() || !occupied.insert(path) {
            return Err(buck2_error!(
                buck2_error::ErrorTag::Input,
                "Duplicate or empty action path `{path}`"
            ));
        }
    }
    for path in &occupied {
        let mut parent = path.parent();
        while let Some(prefix) = parent {
            if occupied.contains(prefix) {
                return Err(buck2_error!(
                    buck2_error::ErrorTag::Input,
                    "Conflicting action paths `{prefix}` and `{path}`"
                ));
            }
            parent = prefix.parent();
        }
    }
    Ok(())
}

/// A mapped artifact can move only with the links contained in its own tree.
pub fn validate_mapped_entry(
    mapped_path: &ProjectRelativePath,
    entry: &ActionDirectoryEntry<impl ActionDirectory>,
) -> buck2_error::Result<()> {
    let dir = match entry {
        DirectoryEntry::Dir(dir) => dir,
        DirectoryEntry::Leaf(ActionDirectoryMember::File(_)) => return Ok(()),
        DirectoryEntry::Leaf(_) => {
            return Err(buck2_error!(
                buck2_error::ErrorTag::Input,
                "Cannot relocate standalone symlink at `{mapped_path}`"
            ));
        }
    };

    let mut walk = dir.unordered_walk().leaves();
    while let Some((path, leaf)) = walk.next() {
        let internal = match leaf {
            ActionDirectoryMember::File(_) => continue,
            ActionDirectoryMember::ExternalSymlink(_) => false,
            ActionDirectoryMember::Symlink(link) => {
                let path = path.get();
                let target = link.target();
                if target
                    .iter()
                    .filter(|part| *part != ".")
                    .skip_while(|part| *part == "..")
                    .any(|part| part == "..")
                {
                    return Err(buck2_error!(
                        buck2_error::ErrorTag::Input,
                        "Symlink `{path}` in mapped artifact `{mapped_path}` traverses a named component before `..`"
                    ));
                }
                !target.as_str().starts_with('/')
                    && !target.as_str().contains(['\\', ':'])
                    && path
                        .parent()
                        .unwrap_or(ForwardRelativePath::empty())
                        .join_system_normalized(&target.to_path(""))
                        .is_ok()
            }
        };
        if !internal {
            return Err(buck2_error!(
                buck2_error::ErrorTag::Input,
                "Symlink `{}` escapes its mapped artifact `{mapped_path}`",
                path.get()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use buck2_artifact::artifact::output_type::OutputType;
    use buck2_artifact::artifact::source_artifact::SourceArtifact;
    use buck2_common::external_symlink::ExternalSymlink;
    use buck2_common::file_ops::metadata::FileMetadata;
    use buck2_common::file_ops::metadata::Symlink;
    use buck2_core::cells::CellResolver;
    use buck2_core::cells::cell_root_path::CellRootPathBuf;
    use buck2_core::cells::name::CellName;
    use buck2_core::deferred::key::DeferredHolderKey;
    use buck2_core::fs::buck_out_path::BuckOutPathKind;
    use buck2_core::fs::buck_out_path::BuckOutPathResolver;
    use buck2_core::fs::buck_out_path::BuildArtifactPath;
    use buck2_core::fs::project::ProjectRootTemp;
    use buck2_core::package::source_path::SourcePath;
    use buck2_directory::directory::directory::Directory;
    use buck2_directory::directory::find::find;
    use buck2_directory::directory::fingerprinted_directory::FingerprintedDirectory;

    use super::*;
    use crate::directory::INTERNER;
    use crate::directory::insert_file;
    use crate::directory::insert_symlink;
    use crate::execute::request::CommandExecutionOutputRef;
    use crate::execute::request::MappedInputTreeBuilder;

    fn path(s: &str) -> ProjectRelativePathBuf {
        ProjectRelativePath::new(s).unwrap().to_buf()
    }

    fn validate_symlink(link: &str, target: &str) -> buck2_error::Result<()> {
        let mut dir = ActionDirectoryBuilder::empty_non_exhaustive();
        insert_symlink(&mut dir, path(link), Arc::new(Symlink::new(target.into()))).unwrap();
        let mapped = ProjectRelativePath::new("mapped").unwrap();
        validate_mapped_entry(mapped, &DirectoryEntry::Dir(dir))
    }

    fn external_symlink() -> ActionDirectoryMember {
        let target = if cfg!(windows) {
            "C:/absolute"
        } else {
            "/absolute"
        };
        ActionDirectoryMember::ExternalSymlink(Arc::new(
            ExternalSymlink::new(target.into(), ForwardRelativePathBuf::default()).unwrap(),
        ))
    }

    fn directory_input(
        mapped: &str,
        source: &str,
        digest_config: DigestConfig,
    ) -> buck2_error::Result<MappedCommandInput> {
        let mut dir = ActionDirectoryBuilder::empty_non_exhaustive();
        insert_file(
            &mut dir,
            path("sub/deeper/file"),
            FileMetadata::empty(digest_config.cas_digest_config()),
        )?;
        let value = ArtifactValue::dir(
            dir.fingerprint(digest_config.as_directory_serializer())
                .shared(&*INTERNER),
        );
        Ok(MappedCommandInput {
            path: path(mapped),
            source: path(source),
            value,
            requires_materialization: true,
        })
    }

    fn artifact_path(name: &str) -> BuildArtifactPath {
        BuildArtifactPath::with_dynamic_actions_action_key(
            DeferredHolderKey::testing_new("root//pkg:target"),
            ForwardRelativePath::new(name).unwrap().to_buf(),
            BuckOutPathKind::Configuration,
        )
    }

    #[test]
    fn test_validate_mapped_entry_accepts_internal_symlinks() {
        for target in ["../b", ".."] {
            let result = validate_symlink("a/l", target);
            assert!(result.is_ok(), "a/l -> {target}: {result:?}");
        }
    }

    #[test]
    fn test_validate_mapped_entry_rejects_escaping_symlinks() {
        for (link, target) in [("l", ".."), ("a/l", "../../x")] {
            assert!(
                validate_symlink(link, target).is_err(),
                "accepted {link} -> {target}",
            );
        }
    }

    #[test]
    fn test_validate_mapped_entry_rejects_parent_after_named_component() {
        assert!(validate_symlink("a/l", "b/../c").is_err());
    }

    #[test]
    fn test_validate_mapped_entry_rejects_absolute_symlinks() {
        assert!(validate_symlink("a/l", "/absolute").is_err());
    }

    #[test]
    fn test_validate_mapped_entry_rejects_external_symlinks() -> buck2_error::Result<()> {
        let mut dir = ActionDirectoryBuilder::empty_non_exhaustive();
        dir.insert(
            ForwardRelativePath::new("a/l").unwrap(),
            DirectoryEntry::Leaf(external_symlink()),
        )?;
        let entry = DirectoryEntry::Dir(dir);
        assert!(validate_mapped_entry(&path("mapped"), &entry).is_err());
        Ok(())
    }

    #[test]
    fn test_validate_mapped_entry_rejects_standalone_symlinks() {
        for link in [
            ActionDirectoryMember::Symlink(Arc::new(Symlink::new("target".into()))),
            external_symlink(),
        ] {
            let entry: ActionDirectoryEntry<ActionDirectoryBuilder> = DirectoryEntry::Leaf(link);
            assert!(
                validate_mapped_entry(ProjectRelativePath::new("mapped").unwrap(), &entry).is_err(),
                "accepted {entry:?}",
            );
        }
    }

    fn assert_input_output_conflict(output: &str) -> buck2_error::Result<()> {
        let digest_config = DigestConfig::testing_default();
        let input = directory_input("layout/input", "original/tree", digest_config)?;
        let result = CommandExecutionPaths::new_mapped(
            vec![input],
            vec![(
                CommandExecutionOutput::BuildArtifact {
                    path: artifact_path("original-out"),
                    output_type: OutputType::File,
                },
                path(output),
            )],
            path(""),
            digest_config,
            None,
        );
        let Err(error) = result else {
            panic!("accepted input layout/input and output {output}");
        };
        assert!(error.has_tag(buck2_error::ErrorTag::Input), "{error:#}");
        Ok(())
    }

    #[test]
    fn test_new_mapped_rejects_duplicate_paths() -> buck2_error::Result<()> {
        assert_input_output_conflict("layout/input")
    }

    #[test]
    fn test_new_mapped_rejects_nested_paths() -> buck2_error::Result<()> {
        assert_input_output_conflict("layout/input/sub/out")
    }

    #[test]
    fn test_map_input_source_uses_working_directory_and_original_path() -> buck2_error::Result<()> {
        let digest_config = DigestConfig::testing_default();
        let input = directory_input("mapped", "original/tree", digest_config)?;
        let paths = CommandExecutionPaths::new_mapped(
            vec![input],
            Vec::new(),
            path("w"),
            digest_config,
            None,
        )?;

        let file = ForwardRelativePath::new("w/mapped/sub/deeper/file").unwrap();
        let tree = Directory::as_ref(paths.input_directory());
        assert!(matches!(
            find(tree, file)?,
            Some(DirectoryEntry::Leaf(ActionDirectoryMember::File(_)))
        ));
        assert!(
            find(
                tree,
                ForwardRelativePath::new("mapped/sub/deeper/file").unwrap()
            )?
            .is_none()
        );
        assert_eq!(
            "original/tree/sub/deeper/file",
            paths.map_input_source(file.to_buf())?.as_str(),
        );
        let unknown = ForwardRelativePath::new("w/unknown/file").unwrap();
        assert!(paths.map_input_source(unknown.to_buf()).is_err());
        Ok(())
    }

    #[test]
    fn test_new_mapped_sorts_outputs_with_original_artifacts_and_types() -> buck2_error::Result<()>
    {
        let file = artifact_path("a-original-file");
        let dir = artifact_path("z-original-dir");
        let paths = CommandExecutionPaths::new_mapped(
            Vec::new(),
            vec![
                (
                    CommandExecutionOutput::BuildArtifact {
                        path: file.dupe(),
                        output_type: OutputType::File,
                    },
                    path("z-out"),
                ),
                (
                    CommandExecutionOutput::BuildArtifact {
                        path: dir.dupe(),
                        output_type: OutputType::Directory,
                    },
                    path("a-out"),
                ),
            ],
            path(""),
            DigestConfig::testing_default(),
            None,
        )?;

        assert_eq!(
            paths
                .outputs_with_paths()
                .map(|(output, path)| (path.as_str(), output))
                .collect::<Vec<_>>(),
            [
                (
                    "a-out",
                    CommandExecutionOutputRef::BuildArtifact {
                        path: &dir,
                        output_type: OutputType::Directory,
                    },
                ),
                (
                    "z-out",
                    CommandExecutionOutputRef::BuildArtifact {
                        path: &file,
                        output_type: OutputType::File,
                    },
                ),
            ],
        );
        assert_eq!(
            paths
                .output_paths()
                .map(|(path, output_type)| (path.as_str(), output_type))
                .collect::<Vec<_>>(),
            [
                ("a-out", OutputType::Directory),
                ("z-out", OutputType::File)
            ],
        );
        Ok(())
    }

    #[test]
    fn test_shared_mapped_preserves_input_root_and_output_paths() -> buck2_error::Result<()> {
        let temp = ProjectRootTemp::new()?;
        let fs = test_artifact_fs(&temp);
        let digest = DigestConfig::testing_default();
        let input = directory_input("layout/input", "cell_path/pkg/tree", digest)?;
        let tree = shared_directory_input(&input, digest)?;
        let outputs = || {
            vec![
                (
                    artifact_output("file-output", OutputType::File),
                    path("new/file"),
                ),
                (
                    artifact_output("dir-output", OutputType::Directory),
                    path("layout/out"),
                ),
            ]
        };
        let flat =
            CommandExecutionPaths::new_mapped(vec![input], outputs(), path("w"), digest, None)?;
        let shared = CommandExecutionPaths::new_shared_mapped(
            tree,
            &fs,
            outputs(),
            path("w"),
            digest,
            Some(&INTERNER),
        )?;
        assert!(flat.is_mapped());
        assert!(shared.is_mapped());
        assert_eq!(
            shared.mapped_working_directory(),
            flat.mapped_working_directory(),
        );
        assert_eq!(
            shared.output_paths().collect::<Vec<_>>(),
            flat.output_paths().collect::<Vec<_>>(),
        );
        assert_eq!(
            shared.input_directory().fingerprint(),
            flat.input_directory().fingerprint(),
        );
        assert_eq!(
            shared.input_directory().exhaustiveness_hash(),
            flat.input_directory().exhaustiveness_hash(),
        );
        let output = ForwardRelativePath::new("layout/out").unwrap();
        assert!(shared.contains_mapped_output(output));
        Ok(())
    }

    #[test]
    fn test_shared_mapped_rejects_output_path_conflicts() -> buck2_error::Result<()> {
        let temp = ProjectRootTemp::new()?;
        let fs = test_artifact_fs(&temp);
        let digest = DigestConfig::testing_default();
        let input = directory_input("layout/input", "cell_path/pkg/tree", digest)?;
        let tree = shared_directory_input(&input, digest)?;
        for conflicts in [
            &[""][..],
            &["layout"],
            &["layout/input"],
            &["layout/input/undeclared"],
            &["a", "a"],
            &["a", "a-b", "a/b"],
        ] {
            let outputs = conflicts
                .iter()
                .enumerate()
                .map(|(i, output)| {
                    (
                        artifact_output(&format!("out-{i}"), OutputType::File),
                        path(output),
                    )
                })
                .collect();
            let Err(error) = CommandExecutionPaths::new_shared_mapped(
                tree.dupe(),
                &fs,
                outputs,
                path(""),
                digest,
                None,
            ) else {
                panic!("Accepted conflicting outputs {conflicts:?}");
            };
            assert!(error.has_tag(buck2_error::ErrorTag::Input), "{error:#}");
        }
        Ok(())
    }

    #[test]
    fn test_shared_mapped_defers_source_resolution() -> buck2_error::Result<()> {
        let temp = ProjectRootTemp::new()?;
        let digest = DigestConfig::testing_default();
        let input = directory_input("mapped", "cell_path/pkg/tree", digest)?;
        let tree = shared_directory_input(&input, digest)?;
        let fs = ArtifactFs::new(
            CellResolver::testing_with_name_and_path(
                CellName::testing_new("unrelated"),
                CellRootPathBuf::new(path("other_cell")),
            ),
            BuckOutPathResolver::new(path("buck-out")),
            temp.path().dupe(),
        );
        let paths = CommandExecutionPaths::new_shared_mapped(
            tree,
            &fs,
            Vec::new(),
            path("work"),
            digest,
            None,
        )?;
        let file = ForwardRelativePath::new("work/mapped/sub/deeper/file").unwrap();
        assert!(find(Directory::as_ref(paths.input_directory()), file)?.is_some());
        assert!(paths.map_input_source(file.to_buf()).is_err());
        Ok(())
    }

    fn test_artifact_fs(temp: &ProjectRootTemp) -> ArtifactFs {
        ArtifactFs::new(
            CellResolver::testing_with_name_and_path(
                CellName::testing_new("cell"),
                CellRootPathBuf::new(path("cell_path")),
            ),
            BuckOutPathResolver::new(path("buck-out")),
            temp.path().dupe(),
        )
    }

    fn shared_directory_input(
        input: &MappedCommandInput,
        digest: DigestConfig,
    ) -> buck2_error::Result<Arc<MappedInputTree>> {
        let artifact = Artifact::from(SourceArtifact::new(SourcePath::testing_new(
            "cell//pkg",
            "tree",
        )));
        let mut builder = MappedInputTreeBuilder::new();
        builder.insert(&artifact, &input.path, &input.value)?;
        Ok(Arc::new(builder.finish(digest, &INTERNER)?))
    }

    fn artifact_output(name: &str, output_type: OutputType) -> CommandExecutionOutput {
        CommandExecutionOutput::BuildArtifact {
            path: artifact_path(name),
            output_type,
        }
    }
}
