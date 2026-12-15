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

use buck2_artifact::artifact::build_artifact::BuildArtifact;
use buck2_build_api::actions::ActionExecutionCtx;
use buck2_build_api::actions::execute::action_executor::ActionOutputs;
use buck2_common::file_ops::metadata::FileDigestConfig;
use buck2_common::io::trace::TracingIoProvider;
use buck2_execute::artifact_value::ArtifactValue;
use buck2_execute::directory::INTERNER;
use buck2_execute::entry::build_entry_from_disk;
use buck2_hash::BuckMutInsertionMap;
use dupe::Dupe;

use crate::actions::impls::produce;

/// Records in the trace that the offline cache holds the output artifact, with its value, so
/// that exporting the trace can materialize it there for use in an offline build.
pub(crate) fn record_offline_output(
    ctx: &dyn ActionExecutionCtx,
    tracer: &TracingIoProvider,
    output: &BuildArtifact,
    value: ArtifactValue,
) -> buck2_error::Result<()> {
    let offline_cache_path = ctx
        .fs()
        .resolve_offline_output_cache_path(output.get_path())?;
    tracer.add_buck_out_entry(offline_cache_path, Arc::new(value));

    Ok(())
}

/// Copies offline-cached BuildArtifact outputs to their output paths. Used only during offline
/// builds to ensure buck does not make any network requests.
///
/// Returns ActionOutputs with all requested outputs on success.
/// Returns error if ANY output is missing from offline cache.
pub(crate) async fn outputs_from_offline_cache(
    ctx: &mut dyn ActionExecutionCtx,
    outputs: &[&BuildArtifact],
) -> buck2_error::Result<ActionOutputs> {
    let mut restored_outputs = BuckMutInsertionMap::default();

    // Restore all outputs - any cache miss = total failure
    for output in outputs {
        let offline_cache_path = ctx
            .fs()
            .resolve_offline_output_cache_path(output.get_path())?;

        let file_digest_config = FileDigestConfig::build(ctx.digest_config().cas_digest_config());
        let (value, _hashing_time) = build_entry_from_disk(
            ctx.fs().fs().resolve(&offline_cache_path),
            file_digest_config,
            ctx.blocking_executor(),
            ctx.fs().fs().root(),
        )
        .await?;

        let entry = value
            .ok_or_else(|| {
                buck2_error::buck2_error!(
                    buck2_error::ErrorTag::Tier0,
                    "Missing offline cache entry: `{}`",
                    offline_cache_path
                )
            })?
            .map_dir(|dir| {
                dir.fingerprint(ctx.digest_config().as_directory_serializer())
                    .shared(&*INTERNER)
            });
        let value = ArtifactValue::new(entry, None);

        // Nothing vouches for the content of the offline cache, which the materializer does not
        // track: the copy at the output's path is what gets tracked, and puts it in the store.
        let build_path = ctx
            .fs()
            .resolve_build(output.get_path(), Some(&value.content_based_path_hash()))?;
        produce::copy_untracked(
            ctx,
            offline_cache_path,
            build_path,
            value.dupe(),
            None,
            file_digest_config,
        )
        .await?;

        restored_outputs.insert(output.get_path().dupe(), value);
    }

    Ok(ActionOutputs::new(restored_outputs))
}
