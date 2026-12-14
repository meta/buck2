/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::borrow::Cow;
use std::slice;
use std::sync::LazyLock;
use std::time::Instant;

use allocative::Allocative;
use async_trait::async_trait;
use buck2_artifact::artifact::artifact_dyn::ArtifactDyn;
use buck2_artifact::artifact::build_artifact::BuildArtifact;
use buck2_build_api::actions::Action;
use buck2_build_api::actions::ActionExecutionCtx;
use buck2_build_api::actions::UnregisteredAction;
use buck2_build_api::actions::box_slice_set::BoxSliceSet;
use buck2_build_api::actions::errors::execute_error::ExecuteError;
use buck2_build_api::actions::execute::action_executor::ActionExecutionKind;
use buck2_build_api::actions::execute::action_executor::ActionExecutionMetadata;
use buck2_build_api::actions::execute::action_executor::ActionOutputs;
use buck2_build_api::artifact_groups::ArtifactGroup;
use buck2_build_signals::env::WaitingData;
use buck2_common::file_ops::metadata::TrackedFileDigest;
use buck2_core::category::Category;
use buck2_core::content_hash::ContentBasedPathHash;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_error::buck2_error;
use buck2_error::internal_error;
use buck2_execute::directory::LazyActionDirectoryBuilder;
use buck2_execute::execute::blobs::ActionBlobs;
use buck2_execute::execute::command_executor::ActionExecutionTimingData;
use buck2_execute::execute::paths_with_digest::PathsWithDigestBuilder;
use buck2_execute::materialize::materializer::WriteRequest;
use buck2_hash::BuckMutInsertionSet;
use buck2_hash::buck_mut_insertion_map;
use dupe::Dupe;
use itertools::Itertools;
use pagable::Pagable;
use pagable::pagable_typetag;
use starlark::values::OwnedFrozen;
use starlark::values::Value;

use crate::actions::impls::produce;

#[derive(Allocative)]
pub(crate) struct UnregisteredWriteCasMetadata {
    pub(crate) inputs: BuckMutInsertionSet<ArtifactGroup>,
}

impl UnregisteredAction for UnregisteredWriteCasMetadata {
    fn register(
        self: Box<Self>,
        outputs: BuckMutInsertionSet<BuildArtifact>,
        _data: Option<OwnedFrozen<Value<'static>>>,
        _handler: Option<OwnedFrozen<Value<'static>>>,
    ) -> buck2_error::Result<Box<dyn Action>> {
        let output = outputs
            .into_iter()
            .exactly_one()
            .map_err(|_| internal_error!("write_cas_metadata requires exactly one output"))?;
        Ok(Box::new(WriteCasMetadata {
            inputs: self.inputs.into(),
            output,
        }))
    }
}

#[derive(Debug, Allocative, Pagable)]
struct WriteCasMetadata {
    inputs: BoxSliceSet<ArtifactGroup>,
    output: BuildArtifact,
}

#[pagable_typetag]
#[async_trait]
impl Action for WriteCasMetadata {
    fn kind(&self) -> buck2_data::ActionKind {
        buck2_data::ActionKind::Write
    }

    fn category(&self) -> Category {
        static CATEGORY: LazyLock<Category> =
            LazyLock::new(|| Category::builtin("write_cas_metadata"));
        *CATEGORY
    }

    fn identifier(&self) -> Option<&str> {
        Some(self.output.get_path().path().as_str())
    }

    fn inputs(&self) -> buck2_error::Result<Cow<'_, [ArtifactGroup]>> {
        Ok(Cow::Borrowed(self.inputs.as_slice()))
    }

    fn first_output(&self) -> &BuildArtifact {
        &self.output
    }

    fn outputs(&self) -> Cow<'_, [BuildArtifact]> {
        Cow::Borrowed(slice::from_ref(&self.output))
    }

    async fn execute(
        &self,
        ctx: &mut dyn ActionExecutionCtx,
        waiting_data: WaitingData,
    ) -> Result<(ActionOutputs, ActionExecutionMetadata), ExecuteError> {
        let start = Instant::now();
        let fs = ctx.fs();
        let config = ctx.digest_config();
        let mut dir = LazyActionDirectoryBuilder::empty();
        let mut metadata = PathsWithDigestBuilder::default();
        for input in self.inputs.iter() {
            let group = ctx.artifact_values(input);
            group.add_to_directory(&mut dir, fs)?;
            for (artifact, value) in group.iter() {
                let path = artifact.resolve_path(
                    fs,
                    artifact
                        .path_resolution_requires_artifact_value()
                        .then(|| value.content_based_path_hash())
                        .as_ref(),
                )?;
                let digest = value.digest().ok_or_else(|| {
                    buck2_error!(
                        buck2_error::ErrorTag::Input,
                        "Expected a file or directory digest for `{path}`"
                    )
                })?;
                metadata.add(path.into_forward_relative_path_buf(), digest);
            }
        }
        // Upload the transitive closure even when the manifest names only the directory root.
        let dir = dir
            .finalize()?
            .fingerprint(config.as_directory_serializer());
        ctx.re_client()
            .with_use_case(ctx.invocation_re_use_case())
            .upload(
                fs.fs(),
                ctx.materializer(),
                &ActionBlobs::new(config),
                ProjectRelativePath::empty(),
                &dir,
                None,
            )
            .await?;
        let content = metadata.build()?.0.0;
        let output = self.output.get_path();
        let content_hash = if output.is_content_based_path() {
            let digest = TrackedFileDigest::from_content(&content, config.cas_digest_config());
            Some(ContentBasedPathHash::new(digest.raw_digest().as_bytes())?)
        } else {
            None
        };
        let (value, _) = produce::write_here(
            ctx,
            WriteRequest {
                path: fs.resolve_build(output, content_hash.as_ref())?,
                content,
                is_executable: false,
                path_kind: output.path_resolution_method(),
            },
        )
        .await?;
        Ok((
            ActionOutputs::new(buck_mut_insertion_map![output.dupe() => value]),
            ActionExecutionMetadata {
                dep_file_db_writes_queued: 0,
                execution_kind: ActionExecutionKind::Simple,
                timing: ActionExecutionTimingData {
                    wall_time: Instant::now() - start,
                    ..Default::default()
                },
                input_files_bytes: None,
                waiting_data,
            },
        ))
    }
}
