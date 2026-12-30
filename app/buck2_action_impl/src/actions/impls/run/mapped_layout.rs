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
use buck2_artifact::artifact::artifact_dyn::ArtifactDyn;
use buck2_artifact::artifact::artifact_path::BuildArtifactPathRef;
use buck2_artifact::artifact::artifact_type::Artifact;
use buck2_artifact::artifact::artifact_type::BaseArtifactKind;
use buck2_artifact::artifact::artifact_type::OutputArtifact;
use buck2_build_api::actions::ActionExecutionCtx;
use buck2_build_api::artifact_groups::ArtifactGroup;
use buck2_build_api::artifact_groups::ArtifactGroupValues;
use buck2_build_api::interpreter::rule_defs::artifact::starlark_artifact_like::ArtifactOrOutputArtifact;
use buck2_build_api::interpreter::rule_defs::artifact::starlark_artifact_like::StarlarkArtifactView;
use buck2_build_api::interpreter::rule_defs::artifact::starlark_output_artifact::StarlarkOutputArtifactView;
use buck2_build_api::interpreter::rule_defs::artifact_tagging::ArtifactTag;
use buck2_build_api::interpreter::rule_defs::cmd_args::ArtifactPathMapper;
use buck2_build_api::interpreter::rule_defs::cmd_args::CommandLineArtifactVisitor;
use buck2_build_api::interpreter::rule_defs::cmd_args::InputProperties;
use buck2_build_api::interpreter::rule_defs::cmd_args::MappedArtifactPathResolver;
use buck2_build_api::interpreter::rule_defs::cmd_args::Requires;
use buck2_build_api::interpreter::rule_defs::cmd_args::SimpleCommandLineArtifactVisitor;
use buck2_build_api::interpreter::rule_defs::transitive_set::TransitiveSetJsonProjection;
use buck2_core::content_hash::ContentBasedPathHash;
use buck2_core::fs::buck_out_path::BuildArtifactPath;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_error::BuckErrorOptionContext;
use buck2_execute::execute::request::CommandExecutionOutput;
use buck2_execute::execute::request::CommandExecutionPaths;
use buck2_execute::execute::request::MappedCommandInput;
use buck2_execute::execute::request::MappedInputTree;
use buck2_execute::execute::request::MappedInputTreeBuilder;
use buck2_execute::execute::request::parse_mapped_path;
use buck2_execute::execute::request::resolve_mapped_input_source;
use buck2_execute::execute::request::validate_mapped_paths;
use buck2_hash::BuckFixedInsertionMap;
use buck2_hash::BuckMutInsertionMap;
use buck2_hash::BuckMutInsertionSet;
use buck2_hash::index_map::Entry;
use dupe::Dupe;
use pagable::Pagable;
use starlark::values::UnpackValue;
use starlark::values::ValueOf;
use starlark::values::ValueTyped;
use starlark::values::list_or_tuple::StarlarkListOrTuple;
use starlark::values::string::StarlarkStr;

pub(crate) type ArtifactPaths<'v> = ValueOf<
    'v,
    StarlarkListOrTuple<
        'v,
        (
            <ArtifactOrOutputArtifact<'v> as UnpackValue<'v>>::Type,
            StarlarkStr,
        ),
    >,
>;

#[derive(Debug, buck2_error::Error)]
#[buck2(tag = Input)]
pub(crate) enum MappedRunError {
    #[error("`working_directory` requires `artifact_paths`")]
    WorkingDirectoryRequiresMapping,
    #[error("Invalid `{parameter}` path `{path}`: expected a normalized relative path")]
    InvalidPath {
        parameter: &'static str,
        path: String,
    },
    #[error("`artifact_paths` requires a nonempty path for each artifact")]
    EmptyArtifactPath,
    #[error("`artifact_path_projections` requires a nonempty path for each artifact")]
    EmptyProjectedPath,
    #[error(
        "Expected artifact_path_projections node to contain (bound input artifact, path) pairs"
    )]
    InvalidProjectionRows,
    #[error("`artifact_paths` cannot be used with `{0}`")]
    Unsupported(&'static str),
    #[error("Duplicate `artifact_paths` entry for artifact `{0}`")]
    DuplicateArtifact(String),
    #[error("Conflicting mapped paths for artifact `{artifact}`: `{first}` and `{second}`")]
    ConflictingArtifactPaths {
        artifact: String,
        first: ProjectRelativePathBuf,
        second: ProjectRelativePathBuf,
    },
    #[error("`artifact_paths` entry for `{0}` must name an output of this action")]
    NotAnOutput(String),
    #[error(
        "`artifact_paths` cannot map projected output `{0}`; map and use the whole output artifact"
    )]
    ProjectedOutput(String),
    #[error("Missing `artifact_paths` entry for artifact `{0}`")]
    MissingArtifact(String),
    #[error("Unreferenced `artifact_paths` entry for input artifact `{0}`")]
    UnreferencedInput(String),
    #[error(
        "Path-only mapped artifact `{0}` must also be declared as an input (for example in `hidden`)"
    )]
    MappedPathOnlyInput(ArtifactGroup),
}

#[derive(Debug, Allocative, Pagable)]
pub(crate) struct MappedRunLayout {
    pub(crate) working_directory: ProjectRelativePathBuf,
    pub(crate) outputs: BuckFixedInsertionMap<BuildArtifactPath, ProjectRelativePathBuf>,
    inputs: BuckFixedInsertionMap<Artifact, ProjectRelativePathBuf>,
}

impl MappedRunLayout {
    pub(crate) fn new<'v>(
        artifact_paths: Option<ArtifactPaths<'v>>,
        working_directory: &str,
        artifacts: &SimpleCommandLineArtifactVisitor<'v>,
        projected: bool,
    ) -> buck2_error::Result<Self> {
        let working_directory = parse_path("working_directory", working_directory)?;
        let mut inputs =
            BuckMutInsertionMap::with_capacity(if projected { 0 } else { artifacts.inputs.len() });
        let mut outputs = BuckMutInsertionMap::with_capacity(artifacts.declared_outputs.len());

        for entry in artifact_paths
            .into_iter()
            .flat_map(|paths| paths.try_items::<(ArtifactOrOutputArtifact<'v>, &str)>())
        {
            let (artifact, path) = entry?;
            if path.is_empty() {
                return Err(MappedRunError::EmptyArtifactPath.into());
            }
            let path = parse_path("artifact_paths", path)?;
            match artifact {
                ArtifactOrOutputArtifact::Artifact(artifact) => {
                    let artifact = artifact.as_input_artifact_like().get_bound_artifact()?;
                    match inputs.entry(artifact) {
                        Entry::Occupied(entry) => {
                            return Err(
                                MappedRunError::DuplicateArtifact(entry.key().to_string()).into()
                            );
                        }
                        Entry::Vacant(entry) => entry.insert(path),
                    };
                }
                ArtifactOrOutputArtifact::OutputArtifact(artifact) => {
                    let StarlarkOutputArtifactView::Unfrozen(output) = artifact else {
                        return Err(MappedRunError::NotAnOutput(artifact.to_string()).into());
                    };
                    let output = output.artifact();
                    if !artifacts.declared_outputs.contains(&output) {
                        return Err(MappedRunError::NotAnOutput(output.to_string()).into());
                    }
                    match outputs.entry(output_key(&output)?.dupe()) {
                        Entry::Occupied(_) => {
                            return Err(
                                MappedRunError::DuplicateArtifact(output.to_string()).into()
                            );
                        }
                        Entry::Vacant(entry) => entry.insert(path),
                    };
                }
            }
        }

        // Projected bindings declare inputs themselves. Only preparation can check the union.
        if !projected {
            let mut all_inputs_known = true;
            for group in &artifacts.inputs {
                match group {
                    ArtifactGroup::Artifact(artifact) => {
                        if !inputs.contains_key(artifact) {
                            return Err(
                                MappedRunError::MissingArtifact(artifact.to_string()).into()
                            );
                        }
                    }
                    ArtifactGroup::TransitiveSetProjection(_) | ArtifactGroup::Promise(_) => {
                        all_inputs_known = false;
                    }
                }
            }
            if all_inputs_known && inputs.len() != artifacts.inputs.len() {
                for artifact in inputs.keys() {
                    if !artifacts
                        .inputs
                        .contains(&ArtifactGroup::Artifact(artifact.dupe()))
                    {
                        return Err(MappedRunError::UnreferencedInput(artifact.to_string()).into());
                    }
                }
            }
        }
        for output in &artifacts.declared_outputs {
            if !outputs.contains_key(&*output_key(output)?) {
                return Err(MappedRunError::MissingArtifact(output.to_string()).into());
            }
        }
        Ok(Self {
            working_directory,
            inputs: inputs.freeze(),
            outputs: outputs.freeze(),
        })
    }

    pub(crate) fn shared_inputs<'v>(
        &self,
        ctx: &dyn ActionExecutionCtx,
        roots: &[ValueTyped<'v, TransitiveSetJsonProjection<'v>>],
        declarations: &ProjectedRunInputs,
    ) -> Option<Arc<MappedInputTree>> {
        let staged = ctx.staged_mapped_inputs();
        if staged.len() != roots.len() {
            return None;
        }
        let mut builder = MappedInputTreeBuilder::new();
        for root in staged {
            builder.merge(root.as_deref()?).ok()?;
        }

        let mut projected_direct_inputs = Vec::new();
        for (group, values) in ctx.staged_inputs() {
            match group {
                ArtifactGroup::TransitiveSetProjection(projection)
                    if roots
                        .iter()
                        .any(|root| root.as_ref().mapped_projection_key() == projection.key) =>
                {
                    // Staging proved every value in this exact projection has a binding.
                }
                ArtifactGroup::Artifact(artifact) => {
                    let mut values = values.iter();
                    let (staged_artifact, value) = values.next()?;
                    if artifact != staged_artifact || values.next().is_some() {
                        return None;
                    }
                    if let Some(path) = self.inputs.get(artifact) {
                        builder.insert(artifact, path, value).ok()?;
                    } else {
                        projected_direct_inputs.push((artifact, value));
                    }
                }
                // Opaque groups can expose content beyond the proven root set.
                _ => return None,
            }
        }
        let tree = builder
            .finish(
                ctx.digest_config(),
                &ctx.run_action_knobs().action_paths_interner,
            )
            .ok()?;
        for (artifact, value) in projected_direct_inputs {
            if tree.binding(artifact).ok()??.value() != value {
                return None;
            }
        }
        for (artifact, path) in &self.inputs {
            if tree.binding(artifact).ok()??.path() != path {
                return None;
            }
        }
        for group in &declarations.path_only {
            if ctx.has_staged_input(group) {
                continue;
            }
            let artifact = bound_artifact(group)?;
            if tree.binding(artifact).ok()?.is_none() && self.output(artifact).is_none() {
                return None;
            }
        }
        Some(Arc::new(tree))
    }

    fn output(&self, artifact: &Artifact) -> Option<&ProjectRelativePath> {
        match artifact.as_parts() {
            (BaseArtifactKind::Build(build), projected) if projected.is_empty() => {
                self.outputs.get(build.get_path()).map(|path| &**path)
            }
            _ => None,
        }
    }

    pub(crate) fn resolve<'a, 'v>(
        &'a self,
        roots: Option<&[ValueTyped<'v, TransitiveSetJsonProjection<'v>>]>,
    ) -> buck2_error::Result<ResolvedMappedRunLayout<'a, 'v>> {
        let projected = roots
            .map(|roots| {
                type Row<'v> = (
                    <StarlarkArtifactView<'v> as UnpackValue<'v>>::Type,
                    StarlarkStr,
                );
                type Rows<'v> = ValueOf<'v, StarlarkListOrTuple<'v, Row<'v>>>;

                let mut paths: BuckMutInsertionMap<Artifact, &'v ProjectRelativePath> =
                    BuckMutInsertionMap::new();
                let mut explicit_declared = vec![false; self.inputs.len()];
                TransitiveSetJsonProjection::visit_unique_values(roots, |value| {
                    let rows = Rows::unpack_value_err(value)
                        .map_err(|_| MappedRunError::InvalidProjectionRows)?;
                    for row in rows.try_items::<(StarlarkArtifactView<'v>, &str)>() {
                        let (artifact, path) =
                            row.map_err(|_| MappedRunError::InvalidProjectionRows)?;
                        let artifact = artifact.as_input_artifact_like().get_bound_artifact()?;
                        if path.is_empty() {
                            return Err(MappedRunError::EmptyProjectedPath.into());
                        }
                        let path = parse_path_ref("artifact_path_projections", path)?;
                        if let Some((index, _, explicit)) = self.inputs.get_full(&artifact) {
                            check_equal_paths(&artifact, explicit, path)?;
                            explicit_declared[index] = true;
                        } else {
                            match paths.entry(artifact) {
                                Entry::Occupied(entry) => {
                                    check_equal_paths(entry.key(), entry.get(), path)?;
                                }
                                Entry::Vacant(entry) => {
                                    entry.insert(path);
                                }
                            };
                        }
                    }
                    Ok(())
                })?;
                buck2_error::Ok(ProjectedPaths {
                    paths,
                    explicit_declared,
                })
            })
            .transpose()?;
        Ok(ResolvedMappedRunLayout {
            explicit: self,
            projected,
        })
    }
}

fn check_equal_paths(
    artifact: &Artifact,
    first: &ProjectRelativePath,
    second: &ProjectRelativePath,
) -> buck2_error::Result<()> {
    if first != second {
        return Err(MappedRunError::ConflictingArtifactPaths {
            artifact: artifact.to_string(),
            first: first.to_owned(),
            second: second.to_owned(),
        }
        .into());
    }
    Ok(())
}

/// A run's content dependencies and references that need a declared path, not more inputs.
#[derive(Default)]
pub(crate) struct ProjectedRunInputs {
    pub(crate) contents: BuckMutInsertionSet<ArtifactGroup>,
    path_only: BuckMutInsertionSet<ArtifactGroup>,
    pub(crate) has_digest: bool,
    collect_contents: bool,
}

impl ProjectedRunInputs {
    pub(crate) fn new(collect_contents: bool) -> Self {
        Self {
            collect_contents,
            ..Self::default()
        }
    }
}

impl<'v> CommandLineArtifactVisitor<'v> for ProjectedRunInputs {
    fn visit_input(
        &mut self,
        input: ArtifactGroup,
        props: InputProperties,
        _tags: Vec<&ArtifactTag>,
    ) {
        let InputProperties { hidden, requires } = props;
        match requires {
            Requires::Contents if self.collect_contents => {
                self.contents.insert(input);
            }
            Requires::Contents => {}
            Requires::Path if !hidden => {
                self.path_only.insert(input);
            }
            Requires::Path => {}
            Requires::Digest => self.has_digest = true,
        }
    }

    fn visit_declared_output(&mut self, _artifact: OutputArtifact<'v>, _tags: Vec<&ArtifactTag>) {}

    fn visit_frozen_output(&mut self, _artifact: Artifact, _tags: Vec<&ArtifactTag>) {}

    fn expand_transitive_set_projections(&self) -> bool {
        // Preserve the requirements of command-line args projections. The JSON path projections
        // are visited separately as one content group per root.
        true
    }
}

/// Borrows the fixed mapping, adding only paths supplied by the projections during this visit.
pub(crate) struct ResolvedMappedRunLayout<'a, 'v> {
    explicit: &'a MappedRunLayout,
    projected: Option<ProjectedPaths<'v>>,
}

struct ProjectedPaths<'v> {
    paths: BuckMutInsertionMap<Artifact, &'v ProjectRelativePath>,
    /// An explicit mapping can also have been declared as a content input by a projection.
    explicit_declared: Vec<bool>,
}

impl ResolvedMappedRunLayout<'_, '_> {
    fn projected_paths(&self) -> impl Iterator<Item = (&Artifact, &ProjectRelativePath)> {
        self.projected.iter().flat_map(|projected| {
            projected
                .paths
                .iter()
                .map(|(artifact, path)| (artifact, *path))
        })
    }

    fn input(&self, artifact: &Artifact) -> Option<(usize, &ProjectRelativePath)> {
        if let Some((index, _, path)) = self.explicit.inputs.get_full(artifact) {
            Some((index, path))
        } else {
            let (index, _, path) = self.projected.as_ref()?.paths.get_full(artifact)?;
            Some((self.explicit.inputs.len() + index, *path))
        }
    }

    fn output(&self, artifact: &Artifact) -> Option<&ProjectRelativePath> {
        self.explicit.output(artifact)
    }

    fn validate_path_only(
        &self,
        declarations: &ProjectedRunInputs,
        contains_group: impl Fn(&ArtifactGroup) -> bool,
        contains_artifact: impl Fn(&Artifact) -> bool,
    ) -> buck2_error::Result<()> {
        for group in &declarations.path_only {
            let declared = contains_group(group)
                || bound_artifact(group).is_some_and(|artifact| {
                    contains_artifact(artifact) || self.output(artifact).is_some()
                });
            if !declared {
                return Err(MappedRunError::MappedPathOnlyInput(group.dupe()).into());
            }
        }
        Ok(())
    }

    pub(crate) fn validate_query(
        &mut self,
        declarations: &ProjectedRunInputs,
    ) -> buck2_error::Result<()> {
        let projected = self
            .projected
            .as_mut()
            .internal_error("Expected projected layout")?;
        let mut all_inputs_known = true;
        for group in &declarations.contents {
            if let Some(artifact) = bound_artifact(group) {
                if let Some((index, _, _)) = self.explicit.inputs.get_full(artifact) {
                    projected.explicit_declared[index] = true;
                } else if !projected.paths.contains_key(artifact) {
                    return Err(MappedRunError::MissingArtifact(artifact.to_string()).into());
                }
            } else {
                // Only execution can resolve the contents of an opaque group or promise.
                all_inputs_known = false;
            }
        }
        let projected = self
            .projected
            .as_ref()
            .internal_error("Expected projected layout")?;
        self.validate_path_only(
            declarations,
            |group| declarations.contents.contains(group),
            |artifact| {
                self.input(artifact).is_some_and(|(index, _)| {
                    projected
                        .explicit_declared
                        .get(index)
                        .copied()
                        .unwrap_or(true)
                })
            },
        )?;
        if all_inputs_known {
            for (artifact, &seen) in self
                .explicit
                .inputs
                .keys()
                .zip(&projected.explicit_declared)
            {
                if !seen {
                    return Err(MappedRunError::UnreferencedInput(artifact.to_string()).into());
                }
            }
        }
        validate_mapped_paths(
            self.explicit
                .inputs
                .values()
                .chain(self.explicit.outputs.values())
                .map(|path| &**path)
                .chain(projected.paths.values().copied()),
        )
    }

    pub(crate) fn execution_inputs<'a>(
        &self,
        ctx: &dyn ActionExecutionCtx,
        groups: impl Iterator<Item = &'a ArtifactGroupValues>,
        declarations: Option<&ProjectedRunInputs>,
    ) -> buck2_error::Result<Vec<MappedCommandInput>> {
        let executor_fs = ctx.executor_fs();
        let fs = executor_fs.fs();
        let num_projected = self
            .projected
            .as_ref()
            .map_or(0, |projected| projected.paths.len());
        let mut seen = vec![false; self.explicit.inputs.len() + num_projected];
        let mut inputs = Vec::with_capacity(seen.len());
        for (artifact, value) in ArtifactGroupValues::iter_many(groups) {
            let (index, path) = self
                .input(artifact)
                .ok_or_else(|| MappedRunError::MissingArtifact(artifact.to_string()))?;
            if std::mem::replace(&mut seen[index], true) {
                continue;
            }
            let source = resolve_mapped_input_source(fs, artifact, value)?;
            inputs.push(MappedCommandInput {
                path: path.to_owned(),
                source,
                value: value.dupe(),
                requires_materialization: artifact.requires_materialization(fs),
            });
        }
        if let Some(declarations) = declarations {
            self.validate_path_only(
                declarations,
                |group| ctx.has_staged_input(group),
                |artifact| self.input(artifact).is_some_and(|(index, _)| seen[index]),
            )?;
        }
        if inputs.len() != seen.len() {
            let artifacts = self
                .explicit
                .inputs
                .keys()
                .chain(self.projected_paths().map(|(artifact, _)| artifact));
            for (artifact, seen) in artifacts.zip(seen) {
                if !seen {
                    return Err(MappedRunError::UnreferencedInput(artifact.to_string()).into());
                }
            }
        }
        Ok(inputs)
    }

    pub(crate) fn execution_paths(
        &self,
        ctx: &dyn ActionExecutionCtx,
        inputs: Vec<MappedCommandInput>,
        outputs: Vec<(CommandExecutionOutput, ProjectRelativePathBuf)>,
    ) -> buck2_error::Result<CommandExecutionPaths> {
        CommandExecutionPaths::new_mapped(
            inputs,
            outputs,
            self.explicit.working_directory.clone(),
            ctx.digest_config(),
            Some(&ctx.run_action_knobs().action_paths_interner),
        )
    }
}

impl ArtifactPathMapper for ResolvedMappedRunLayout<'_, '_> {
    fn get(&self, _artifact: &Artifact) -> Option<&ContentBasedPathHash> {
        None
    }

    fn mapped_resolver(&self) -> Option<&dyn MappedArtifactPathResolver> {
        Some(self)
    }
}

impl MappedArtifactPathResolver for ResolvedMappedRunLayout<'_, '_> {
    fn working_directory(&self) -> &ProjectRelativePath {
        &self.explicit.working_directory
    }

    fn resolve(
        &self,
        artifact: &Artifact,
        is_output: bool,
    ) -> buck2_error::Result<&ProjectRelativePath> {
        let path = if is_output {
            self.output(artifact)
        } else {
            self.input(artifact).map(|(_, path)| path)
        };
        path.ok_or_else(|| MappedRunError::MissingArtifact(artifact.to_string()).into())
    }
}

pub(crate) struct SharedMappedRunLayout<'a> {
    pub(crate) explicit: &'a MappedRunLayout,
    pub(crate) tree: &'a MappedInputTree,
}

impl ArtifactPathMapper for SharedMappedRunLayout<'_> {
    fn get(&self, _artifact: &Artifact) -> Option<&ContentBasedPathHash> {
        None
    }

    fn mapped_resolver(&self) -> Option<&dyn MappedArtifactPathResolver> {
        Some(self)
    }
}

impl MappedArtifactPathResolver for SharedMappedRunLayout<'_> {
    fn working_directory(&self) -> &ProjectRelativePath {
        &self.explicit.working_directory
    }

    fn resolve(
        &self,
        artifact: &Artifact,
        is_output: bool,
    ) -> buck2_error::Result<&ProjectRelativePath> {
        let path = if is_output {
            self.explicit.output(artifact)
        } else {
            self.tree.binding(artifact)?.map(|binding| binding.path())
        };
        path.ok_or_else(|| MappedRunError::MissingArtifact(artifact.to_string()).into())
    }
}

fn bound_artifact(group: &ArtifactGroup) -> Option<&Artifact> {
    match group {
        ArtifactGroup::Artifact(artifact) => Some(artifact),
        ArtifactGroup::Promise(promise) => promise.promise_artifact.get(),
        ArtifactGroup::TransitiveSetProjection(_) => None,
    }
}

fn output_key<'a>(output: &'a OutputArtifact<'_>) -> buck2_error::Result<BuildArtifactPathRef<'a>> {
    let path = output.get_path();
    if !path.projected_path.is_empty() {
        return Err(MappedRunError::ProjectedOutput(output.to_string()).into());
    }
    path.base_path
        .left()
        .internal_error("Expected a build output")
}

fn parse_path(parameter: &'static str, path: &str) -> buck2_error::Result<ProjectRelativePathBuf> {
    Ok(parse_path_ref(parameter, path)?.to_owned())
}

fn parse_path_ref<'a>(
    parameter: &'static str,
    path: &'a str,
) -> buck2_error::Result<&'a ProjectRelativePath> {
    parse_mapped_path(path).ok_or_else(|| {
        MappedRunError::InvalidPath {
            parameter,
            path: path.to_owned(),
        }
        .into()
    })
}
