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
use std::time::Duration;

use buck2_artifact::artifact::artifact_type::Artifact;
use buck2_artifact::artifact::artifact_type::ArtifactErrors;
use buck2_artifact::artifact::artifact_type::OutputArtifact;
use buck2_build_api::actions::ActionName;
use buck2_build_api::actions::impls::json::visit_json_artifacts;
use buck2_build_api::artifact_groups::ArtifactGroup;
use buck2_build_api::interpreter::rule_defs::artifact::starlark_output_artifact::StarlarkOutputArtifactView;
use buck2_build_api::interpreter::rule_defs::artifact_tagging::ArtifactTag;
use buck2_build_api::interpreter::rule_defs::cmd_args::CommandLineArgLike;
use buck2_build_api::interpreter::rule_defs::cmd_args::CommandLineArtifactVisitor;
use buck2_build_api::interpreter::rule_defs::cmd_args::InputProperties;
use buck2_build_api::interpreter::rule_defs::cmd_args::Requires;
use buck2_build_api::interpreter::rule_defs::cmd_args::SimpleCommandLineArtifactVisitor;
use buck2_build_api::interpreter::rule_defs::cmd_args::StarlarkCmdArgs;
use buck2_build_api::interpreter::rule_defs::cmd_args::StarlarkCommandLineValueUnpack;
use buck2_build_api::interpreter::rule_defs::cmd_args::cmd_args_like::StarlarkCmdArgsLike;
use buck2_build_api::interpreter::rule_defs::command_executor_config::parse_custom_re_image;
use buck2_build_api::interpreter::rule_defs::command_executor_config::parse_meta_internal_extra_params;
use buck2_build_api::interpreter::rule_defs::context::AnalysisActions;
use buck2_build_api::interpreter::rule_defs::provider::builtin::run_info::RunInfo;
use buck2_build_api::interpreter::rule_defs::provider::builtin::worker_run_info::WorkerRunInfo;
use buck2_build_api::interpreter::rule_defs::transitive_set::TransitiveSetJsonProjection;
use buck2_core::category::Category;
use buck2_core::deferred::base_deferred_key::BaseDeferredKey;
use buck2_core::execution_types::executor_config::ReGangWorker;
use buck2_core::execution_types::executor_config::RemoteExecutorDependency;
use buck2_error::BuckErrorContext;
use buck2_error::conversion::from_any_with_tag;
use buck2_fs::paths::PathResultExt;
use buck2_fs::paths::forward_rel_path::ForwardRelativePathBuf;
use buck2_hash::BuckMutInsertionMap;
use buck2_hash::BuckMutInsertionSet;
use buck2_hash::BuckMutMap;
use buck2_interpreter::execution_group::StarlarkExecutionGroupView;
use dupe::Dupe;
use either::Either;
use host_sharing::WeightClass;
use host_sharing::WeightPercentage;
use mini_vec::MiniBoxSlice;
use starlark::environment::MemberTable;
use starlark::eval::Evaluator;
use starlark::starlark_methods;
use starlark::values::EmptyDict;
use starlark::values::EmptyList;
use starlark::values::StringValue;
use starlark::values::ValueOf;
use starlark::values::dict::StarlarkDict;
use starlark::values::list::StarlarkList;
use starlark::values::list_or_tuple::StarlarkListOrTuple;
use starlark::values::none::NoneOr;
use starlark::values::none::NoneType;
use starlark::values::string::StarlarkStr;
use starlark::values::typing::StarlarkCallable;
use starlark_map::small_map;

use crate::actions::impls::dep_file_fingerprint::StarlarkDepFileFingerprint;
use crate::actions::impls::run::MetadataParameter;
use crate::actions::impls::run::StarlarkRunActionValues;
use crate::actions::impls::run::UnregisteredRunAction;
use crate::actions::impls::run::dep_files::RunActionDepFiles;
use crate::actions::impls::run::mapped_layout::ArtifactPaths;
use crate::actions::impls::run::mapped_layout::MappedRunError;
use crate::actions::impls::run::mapped_layout::MappedRunLayout;
use crate::actions::impls::run::new_executor_preference;
use crate::context::execution_group::action_execution_group;
use crate::context::execution_group::check_default_execution_group_declared;

#[derive(Debug, buck2_error::Error)]
#[buck2(tag = Input)]
pub(crate) enum RunActionError {
    #[error("expected at least one output artifact, did not get any")]
    NoOutputsSpecified,
    #[error("`weight` must be a positive integer, got `{0}`")]
    InvalidWeight(u32),
    #[error("`timeout_seconds` must be a positive integer, got `{0}`")]
    InvalidTimeout(u32),
    #[error("`weight` and `weight_percentage` cannot both be passed")]
    DuplicateWeightsSpecified,
    #[error("`dep_files` value with key `{}` has an invalid count of associated outputs. Expected 1, got {}.", .key, .count)]
    InvalidDepFileOutputs { key: String, count: usize },
    #[error("`dep_files` with keys `{}` and `{}` are using the same tag", .first, .second)]
    ConflictingDepFiles { first: String, second: String },
    #[error("Dep-files input `{}` is tagged with multiple tags relevant for dep-files: `{}` and `{}`", .input, .tags[0], .tags[1])]
    ConflictingDepFileInputTags {
        input: ArtifactGroup,
        tags: Vec<String>,
    },
    #[error(
        "missing `metadata_path` parameter which is required when `metadata_env_var` parameter is present"
    )]
    MetadataPathMissing,
    #[error(
        "missing `metadata_env_var` parameter which is required when `metadata_path` parameter is present"
    )]
    MetadataEnvVarMissing,
    #[error(
        "Recursion limit exceeded when visiting artifacts: do you have a cycle in your inputs or outputs?"
    )]
    ArtifactVisitRecursionLimitExceeded,
    #[error(
        "`{}` was marked to be materialized on failure but is not declared as an output of the action.", .path
    )]
    FailedActionArtifactNotDeclared { path: String },
    #[error(
        "Action is marked with `incremental_remote_outputs` but output `{}` is content-based, which is not allowed.", .path
    )]
    IncrementalRemoteOutputsWithContentBasedOutputs { path: String },
    #[error(
        "Action is marked with `incremental_remote_outputs` but not `no_outputs_cleanup`, which is not allowed."
    )]
    IncrementalRemoteOutputsWithoutNoOutputsCleanup,
    #[error(
        "Action is marked with `expect_eligible_for_dedupe` but output `{}` is not content-based", .path
    )]
    ExpectEligibleForDedupeWithNonContentBasedOutput { path: String },
    #[error(
        "Action is marked with `expect_eligible_for_dedupe` but input `{}` is not eligible for dedupe", .input
    )]
    ExpectEligibleForDedupeWithIneligibleInput { input: ArtifactGroup },
}

#[starlark_methods]
pub(crate) static RUN_METHODS: MemberTable<AnalysisActions> = {
    /// Run a command to produce one or more artifacts.
    ///
    /// * `arguments`: must be of type `cmd_args`, or a type convertible to such (such as a list of
    ///   strings and artifacts). See below for detailed description of artifact arguments.
    /// * `env`: environment variables to set when the command is executed.
    /// * `category`: category and identifier - when used together, identify the action in Buck2's
    ///   event stream, and must be unique for a given target
    /// * `weight`: used to note how heavy the command is and will typically be set to a higher
    ///   value to indicate that less such commands should be run in parallel (if running locally)
    /// * `no_outputs_cleanup`: if this flag is set then Buck2 won't clean the outputs of a previous
    ///   build that might be present on a disk; in which case, command from arguments should be
    ///   responsible for the cleanup (that is useful, for example, when an action is supporting
    ///   incremental mode and its outputs are based on result from a previous build)
    /// * `metadata_env_var` and `metadata_path` should be used together: both set or both unset
    ///     * `metadata_path`: defines a path relative to the result directory for a file with
    ///       action metadata, which will be created right before the command will be run.
    ///     * Metadata contains the path relative to the Buck2 project root and hash digest for
    ///       every action input (this excludes symlinks as they could be resolved by a user script
    ///       if needed). The resolved path relative to the Buck2 project for the metadata file will
    ///       be passed to command from arguments, via the environment variable, with its name set
    ///       by `metadata_env_var`
    ///     * Both `metadata_env_var` and `metadata_path` are useful when making actions behave in
    ///       an incremental manner (for details, see [Incremental
    ///       Actions](https://buck2.build/docs/rule_authors/incremental_actions/))
    /// * `dep_files`: a dictionary mapping labels to `ArtifactTag` instances for tracking actual
    ///   dependencies via dependency files (depfiles). This enables precise incremental builds by
    ///   allowing the build tool to report which inputs it actually used.
    ///     * Each entry maps a string label (e.g., `"headers"`) to an `ArtifactTag` created via
    ///       `ctx.actions.artifact_tag()`
    ///     * The tag should be used to mark both the potential inputs (via `tag.tag_artifacts()`)
    ///       and the depfile output that will list the actual inputs used
    ///     * Buck2 then only tracks changes to the tagged inputs that the depfile lists, rather
    ///       than to all tagged inputs
    ///     * The depfile must list the tagged inputs that the command used, one project-relative
    ///       path per line. This is not the Makefile syntax that compilers write with `-MD -MF`,
    ///       which has to be converted first
    ///     * For complete documentation and examples, see [Dep
    ///       Files](https://buck2.build/docs/rule_authors/dep_files/)
    /// * `dep_file_fingerprints`: fingerprints returned alongside artifacts by `write` or
    ///   `write_json` with `dep_files_fingerprint_using_canonical_paths = True`. Their canonical contents contribute to
    ///   dep-file matching, and their referenced inputs are visited with their original tags.
    ///   Supply each corresponding artifact to the command separately, tagged for dep-file
    ///   filtering. Include fingerprints for nested files explicitly; they are not
    ///   discovered through command arguments.
    /// * `allow_offline_output_cache`: enables caching of this action's outputs for offline builds (default: `false`)
    ///     * When `true`, action outputs are cached during trace builds (via `buck2 debug trace-io`)
    ///       and restored during offline builds without re-executing the action
    ///     * Intended for actions that read from the network (e.g., downloads, remote artifact fetches)
    ///       which cannot execute in offline build environments where network access is restricted
    ///     * During trace builds: outputs are copied to `buck-out/offline-cache/` after successful execution
    ///     * During offline builds: if all outputs exist in offline cache, they are restored without
    ///       running the action; otherwise the action executes normally (graceful fallback)
    ///     * Requires `buck2.use_network_action_output_cache=true` config to take effect
    ///     * Example use case: caching network downloads in containerized offline build environments
    /// * The `prefer_local`, `prefer_remote` and `local_only` options allow selecting where the
    /// action should run if the executor selected for this target is a hybrid executor.
    ///     * All those options disable concurrent execution: the action will run on the preferred
    ///     platform first (concurrent execution only happens with a "full" hybrid executor).
    ///     * Execution may be retried on the "non-preferred" platform if it fails due to a
    ///     transient error, except for `local_only`, which does not allow this.
    ///     * If the executor selected is a remote-only executor and you use `local_only`, that's an
    ///     error. The other options will not raise errors.
    ///     * Setting more than one of those options is an error.
    ///     * Those flags behave the same way as the equivalent `--prefer-remote`, `--prefer-local`
    ///     and `--local-only` CLI flags. The CLI flags take precedence.
    ///     * The `force_full_hybrid_if_capable` option overrides the `use_limited_hybrid` hybrid.
    ///     The options listed above take precedence if set.
    /// * `remote_execution_dependencies`: list of dependencies which is passed to Remote Execution.
    ///   Each dependency is dictionary with the following keys:
    ///     * `smc_tier`: name of the SMC tier to call by RE Scheduler.
    ///     * `id`: name of the dependency.
    /// * `remote_execution_dynamic_image`: a custom Tupperware image which is passed to Remote Execution.
    ///   It takes a dictionary with the following keys:
    ///     * `identifier`: name of the SMC tier to call by RE Scheduler.
    ///         * `name`: name of the image.
    ///         * `uuid`: uuid of the image.
    ///     * `drop_host_mount_globs`: list of strings containing file
    ///     globs. Any mounts globs specified will not be bind mounted
    ///     from the host.
    /// * `timeout_seconds`: an optional timeout for the action, in seconds. If
    ///   the action takes longer than this, it will be cancelled and behave as if
    ///   it has failed. Must be a positive number. The default is no timeout.
    ///     * Use this to abort misbehaving actions (e.g. if an action sometimes
    ///     deadlock). In other words, use this when the build will fail either
    ///     way, and you want to just make it fail faster.
    ///     * Do NOT use  this to attempt to enforce e.g. a runtime policy on a
    ///     specific set of actions: action runtime is often variable so setting
    ///     a timeout to try and enforce a specific runtime goal will inevitably
    ///     result in flaky failures for end users running builds.
    ///  * `meta_internal_extra_params`: a dictionary to pass extra parameters to RE, can add more keys in the future:
    ///     * `remote_execution_policy`: refer to TExecutionPolicy. Keys: `priority`,
    ///       `region_preference`, `setup_preference_key` and `queue_timeout_s` (seconds the action
    ///       may wait in the RE queue; RE caps it at the platform's queue timeout).
    ///  * `error_handler`: an optional function that analyzes action failures and produces structured error information.
    ///     * Type signature: `def error_handler(ctx: ActionErrorCtx) -> list[ActionSubError]`
    ///     * The function receives an [`ActionErrorCtx`](../ActionErrorCtx) parameter and should return a list of [`ActionSubError`](../ActionSubError) objects
    ///     * Error handlers enable better error diagnostics and language-specific error categorization
    ///  * `outputs_for_error_handler`: Output files to be provided to the action error handler and read by
    /// [error handler](https://buck2.build/docs/api/build/ActionErrorCtx/#actionerrorctxoutput_artifacts) in the event of a failure..
    ///     * The output must also be declared as an output of the action
    ///     * The output artifact must be created if the action fails
    ///     * Nothing will be provided if left empty (Which is the default)
    ///
    /// * `artifact_paths`: optional sequence of `(artifact, path)` pairs. Pass outputs as
    ///   `out.as_output()`. Paths must be nonempty, normalized, and relative to the action's
    ///   working directory. Supply one path per input and output, including hidden and
    ///   transitive-set inputs. A mapping does not itself declare an input or output.
    ///   Inputs must be bound when the action is declared.
    ///   Mapped paths cannot be equal or contain one another. Map directory outputs as a
    ///   whole, not as projections. Buck2 still publishes outputs at their normal artifact paths.
    ///   A symlink inside a mapped directory must be relative, stay inside that directory,
    ///   and use `..` only before any named component. A standalone symlink cannot be mapped.
    /// * `artifact_path_projections`: optional list or tuple of `project_as_json` projections.
    ///   Each node projects a sequence of `(bound input artifact, path)` pairs, with the same
    ///   path rules as `artifact_paths`. These pairs declare the inputs as well as their paths.
    ///   Identical projected bindings coalesce with one another and with explicit input
    ///   bindings. Outputs still use `artifact_paths`.
    /// * `working_directory`: only with `artifact_paths` or `artifact_path_projections`.
    ///   A normalized path relative to the action's execution root. The empty string (the
    ///   default) means that root.
    /// * `scratch`: whether Buck2 creates a scratch directory and sets `BUCK_SCRATCH_PATH`.
    ///   Defaults to `False` for mapped actions and `True` otherwise. With scratch enabled,
    ///   `BUCK_SCRATCH_PATH` is relative to the working directory. Local execution uses the
    ///   scratch directory as `TEMP` and `TMP` on Windows and as `TMPDIR` elsewhere.
    ///   Mapped actions cannot enable scratch.
    ///
    /// Without a path mapping, commands run from the project root. In a mapped action, artifact
    /// references in arguments, `exe`, and `env` render using the mapped paths; literal strings
    /// and paths stored inside files are not rewritten. An artifact used in `relative_to` or
    /// with `ignore_artifacts` must also be an input or output of the action, for example through
    /// a projection binding or by including it in `hidden`.
    ///
    /// As they execute, actions have exclusive access to their output directory.
    ///
    /// Mapped actions do not support cell paths, persistent workers, action metadata,
    /// dep files, offline output caching, `salt_hidden`, or reuse of previous outputs
    /// (`no_outputs_cleanup` and `incremental_remote_outputs`).
    ///
    /// ### Input and output artifacts
    ///
    /// Run action consumes arbitrary number of input artifacts
    /// and produces at least one output artifact.
    ///
    /// Both input and output artifacts can be passed in:
    /// - positional `arguments` parameters
    /// - `env` dict
    ///
    /// Input artifacts must be already bound prior to this call,
    /// meaning these artifacts must be either:
    /// - source artifacts
    /// - coming from dependencies
    /// - declared locally and bound to another action (passed to `.as_output()`)
    ///   *before* this `run()` call
    /// - or created already bound with some simple action like `write()`
    ///
    /// Output artifacts must be declared locally (within the same analysis),
    /// and must not be already bound. Output artifacts become "bound" after this call.
    #[starlark(method)]
    fn run<'v>(
        this: &AnalysisActions<'v>,
        #[starlark(require = pos)] arguments: StarlarkCommandLineValueUnpack<'v>,
        #[starlark(require = named)] category: StringValue<'v>,
        #[starlark(require = named, default = NoneType)] identifier: NoneOr<StringValue<'v>>,
        #[starlark(require = named, default = EmptyDict)] env: ValueOf<
            'v,
            StarlarkDict<'v, StarlarkStr, StarlarkCmdArgsLike>,
        >,
        #[starlark(require = named, default = false)] local_only: bool,
        #[starlark(require = named, default = false)] prefer_local: bool,
        #[starlark(require = named, default = false)] prefer_remote: bool,
        #[starlark(require = named, default = true)] low_pass_filter: bool,
        #[starlark(require = named, default = false)] always_print_stderr: bool,
        #[starlark(require = named, default = NoneType)] weight: NoneOr<u32>,
        #[starlark(require = named, default = NoneType)] weight_percentage: NoneOr<u32>,
        #[starlark(require = named, default = EmptyDict)] dep_files: ValueOf<
            'v,
            StarlarkDict<'v, StarlarkStr, ArtifactTag>,
        >,
        #[starlark(require = named, default = EmptyList)] dep_file_fingerprints: ValueOf<
            'v,
            StarlarkListOrTuple<'v, StarlarkDepFileFingerprint<'v>>,
        >,
        #[starlark(require = named, default = NoneType)] metadata_env_var: NoneOr<&str>,
        #[starlark(require = named, default = NoneType)] metadata_path: NoneOr<&str>,
        #[starlark(require = named, default = EmptyList)] incremental_metadata_ignore_tags: ValueOf<
            'v,
            StarlarkListOrTuple<'v, ArtifactTag>,
        >,
        // TODO(scottcao): Refactor `no_outputs_cleanup` to `outputs_cleanup`
        #[starlark(require = named, default = false)] no_outputs_cleanup: bool,
        #[starlark(require = named, default = false)] incremental_remote_outputs: bool,
        #[starlark(require = named, default = NoneType)] allow_cache_upload: NoneOr<bool>,
        #[starlark(require = named, default = false)] allow_dep_file_cache_upload: bool,
        #[starlark(require = named, default = false)] allow_offline_output_cache: bool,
        #[starlark(require = named, default = false)] force_full_hybrid_if_capable: bool,
        #[starlark(require = named, default = NoneType)] exe: NoneOr<
            Either<ValueOf<'v, WorkerRunInfo<'v>>, ValueOf<'v, RunInfo<'v>>>,
        >,
        #[starlark(require = named, default = false)] unique_input_inodes: bool,
        #[starlark(require = named, default = NoneType)] error_handler: NoneOr<
            ValueOf<'v, StarlarkCallable>,
        >,
        eval: &mut Evaluator<'v, '_, '_>,
        #[starlark(require = named, default = EmptyList)] remote_execution_dependencies: ValueOf<
            'v,
            StarlarkList<'v, StarlarkDict<'v, StarlarkStr, StarlarkStr>>,
        >,
        #[starlark(require = named, default = EmptyList)] re_gang_workers: ValueOf<
            'v,
            StarlarkList<'v, StarlarkDict<'v, StarlarkStr, StarlarkStr>>,
        >,
        #[starlark(default = NoneType, require = named)] remote_execution_dynamic_image: NoneOr<
            StarlarkDict<'v>,
        >,
        #[starlark(require = named, default = NoneType)] timeout_seconds: NoneOr<u32>,
        #[starlark(require = named, default = NoneType)] meta_internal_extra_params: NoneOr<
            StarlarkDict<'v>,
        >,
        #[starlark(require = named, default = EmptyList)] outputs_for_error_handler: ValueOf<
            'v,
            StarlarkListOrTuple<'v, StarlarkOutputArtifactView<'v>>,
        >,
        #[starlark(require = named, default = NoneType)] expect_eligible_for_dedupe: NoneOr<bool>,
        #[starlark(require = named, default = NoneType)] exec_group: NoneOr<
            StarlarkExecutionGroupView<'v>,
        >,
        #[starlark(require = named, default = NoneType)] artifact_paths: NoneOr<ArtifactPaths<'v>>,
        #[starlark(require = named, default = NoneType)] artifact_path_projections: NoneOr<
            ValueOf<'v, StarlarkListOrTuple<'v, TransitiveSetJsonProjection<'v>>>,
        >,
        #[starlark(require = named, default = NoneType)] working_directory: NoneOr<&str>,
        #[starlark(require = named, default = NoneType)] scratch: NoneOr<bool>,
    ) -> starlark::Result<NoneType> {
        let exec_group = action_execution_group(exec_group)?;
        let artifact_paths = artifact_paths.into_option();
        let artifact_path_projections = artifact_path_projections.into_option();
        #[derive(Clone, Copy)]
        enum Layout {
            Unmapped,
            Explicit,
            Projected,
        }

        let layout = match (
            artifact_paths.is_some(),
            artifact_path_projections.is_some(),
        ) {
            (_, true) => Layout::Projected,
            (true, false) => Layout::Explicit,
            (false, false) => Layout::Unmapped,
        };
        let projected = matches!(layout, Layout::Projected);
        let mapped = !matches!(layout, Layout::Unmapped);
        let working_directory = working_directory.into_option();
        let scratch = scratch.into_option().unwrap_or(!mapped);
        if !mapped && working_directory.is_some() {
            return Err(
                buck2_error::Error::from(MappedRunError::WorkingDirectoryRequiresMapping).into(),
            );
        }
        if mapped {
            for (used, option) in [
                (scratch, "scratch = True"),
                (no_outputs_cleanup, "no_outputs_cleanup"),
                (incremental_remote_outputs, "incremental_remote_outputs"),
                (metadata_env_var.into_option().is_some(), "metadata_env_var"),
                (metadata_path.into_option().is_some(), "metadata_path"),
                (
                    incremental_metadata_ignore_tags.iter().next().is_some(),
                    "incremental_metadata_ignore_tags",
                ),
                (!dep_files.dict().is_empty(), "dep_files"),
                (
                    dep_file_fingerprints.iter().next().is_some(),
                    "dep_file_fingerprints",
                ),
                (allow_dep_file_cache_upload, "allow_dep_file_cache_upload"),
                (allow_offline_output_cache, "allow_offline_output_cache"),
            ] {
                if used {
                    return Err(
                        buck2_error::Error::from(MappedRunError::Unsupported(option)).into(),
                    );
                }
            }
        }
        if incremental_remote_outputs && !no_outputs_cleanup {
            // Precaution to make sure content-based paths are not involved.
            return Err(buck2_error::Error::from(
                RunActionError::IncrementalRemoteOutputsWithoutNoOutputsCleanup,
            )
            .into());
        }

        struct RunCommandArtifactVisitor<'v> {
            inner: SimpleCommandLineArtifactVisitor<'v>,
            layout: Layout,
            tagged_outputs: BuckMutMap<ArtifactTag, Vec<OutputArtifact<'v>>>,
            depth: u64,
            dep_file_artifact_tags: Option<BuckMutInsertionSet<&'v ArtifactTag>>,
            inputs_with_multiple_tags_for_dep_files: Vec<(ArtifactGroup, Vec<ArtifactTag>)>,
            has_digest_inputs: bool,
            mapped_path_only_inputs: BuckMutInsertionSet<ArtifactGroup>,
        }

        impl<'v> RunCommandArtifactVisitor<'v> {
            fn new(
                dep_files: ValueOf<'v, StarlarkDict<'v, StarlarkStr, ArtifactTag>>,
                layout: Layout,
            ) -> buck2_error::Result<Self> {
                // Without dep files no input is looked up in the set, which is most actions.
                let dep_file_artifact_tags = if dep_files.dict().is_empty() {
                    None
                } else {
                    let mut tags = BuckMutInsertionSet::with_capacity(dep_files.dict().len());
                    for entry in dep_files.iter() {
                        let (_key, tag) = entry?;
                        tags.insert(tag.as_ref());
                    }
                    Some(tags)
                };
                Ok(Self {
                    inner: SimpleCommandLineArtifactVisitor::new(),
                    layout,
                    tagged_outputs: BuckMutMap::default(),
                    depth: 0,
                    dep_file_artifact_tags,
                    inputs_with_multiple_tags_for_dep_files: Vec::new(),
                    has_digest_inputs: false,
                    mapped_path_only_inputs: BuckMutInsertionSet::default(),
                })
            }
        }

        impl<'v> CommandLineArtifactVisitor<'v> for RunCommandArtifactVisitor<'v> {
            fn visit_input(
                &mut self,
                input: ArtifactGroup,
                props: InputProperties,
                tags: Vec<&ArtifactTag>,
            ) {
                let InputProperties { hidden, requires } = props;
                match requires {
                    Requires::Contents => {}
                    Requires::Path if hidden => return,
                    Requires::Path => match self.layout {
                        Layout::Unmapped => {}
                        Layout::Explicit => {
                            self.mapped_path_only_inputs.insert(input);
                            return;
                        }
                        Layout::Projected => return,
                    },
                    Requires::Digest => self.has_digest_inputs = true,
                }
                if let Some(ref dep_file_artifact_tags) = self.dep_file_artifact_tags {
                    let dep_file_tags: Vec<&ArtifactTag> = tags
                        .iter()
                        .filter_map(|t| {
                            if dep_file_artifact_tags.contains(*t) {
                                Some(*t)
                            } else {
                                None
                            }
                        })
                        .collect();
                    if dep_file_tags.len() > 1 {
                        self.inputs_with_multiple_tags_for_dep_files.push((
                            input.dupe(),
                            dep_file_tags.into_iter().map(|t| t.dupe()).collect(),
                        ));
                    }
                }
                self.inner.visit_input(input, props, tags);
            }

            fn visit_declared_output(
                &mut self,
                artifact: OutputArtifact<'v>,
                tags: Vec<&ArtifactTag>,
            ) {
                for tag in tags.iter() {
                    self.tagged_outputs
                        .entry((*tag).dupe())
                        .or_default()
                        .push(artifact.dupe());
                }

                self.inner.visit_declared_output(artifact, tags);
            }

            fn visit_frozen_output(&mut self, artifact: Artifact, tags: Vec<&ArtifactTag>) {
                self.inner.visit_frozen_output(artifact, tags)
            }

            fn push_frame(&mut self) -> buck2_error::Result<()> {
                self.depth += 1;
                if self.depth > 1000 {
                    return Err(RunActionError::ArtifactVisitRecursionLimitExceeded.into());
                }
                Ok(())
            }

            fn pop_frame(&mut self) {
                self.depth = self.depth.saturating_sub(1);
            }

            fn expand_transitive_set_projections(&self) -> bool {
                !matches!(self.layout, Layout::Unmapped)
            }
        }

        let executor_preference = new_executor_preference(local_only, prefer_local, prefer_remote)?;

        let mut artifact_visitor = RunCommandArtifactVisitor::new(dep_files, layout)?;

        let starlark_args = StarlarkCmdArgs::try_from_value_typed(arguments)?;
        starlark_args.visit_artifacts(&mut artifact_visitor)?;
        let dep_file_fingerprints = dep_file_fingerprints
            .iter()
            .map(|fingerprint| Ok(fingerprint?.get()))
            .collect::<starlark::Result<Vec<_>>>()?;
        for fingerprint in &dep_file_fingerprints {
            fingerprint.as_ref().visit_inputs(&mut artifact_visitor)?;
        }

        // TODO(nga): we should not accept output artifacts in worker.
        let (starlark_exe, starlark_worker) = match exe.into_option() {
            Some(Either::Left(worker_run)) => {
                let worker = worker_run.worker();
                let starlark_exe = StarlarkCmdArgs::try_from_value(worker_run.exe().to_value())?;
                starlark_exe.visit_artifacts(&mut artifact_visitor)?;
                (starlark_exe, worker)
            }
            Some(Either::Right(exe)) => {
                let starlark_exe = StarlarkCmdArgs::try_from_value(exe.to_value())?;
                starlark_exe.visit_artifacts(&mut artifact_visitor)?;
                (starlark_exe, None)
            }
            None => (StarlarkCmdArgs::default(), None),
        };

        let weight = match (weight.into_option(), weight_percentage.into_option()) {
            (None, None) => WeightClass::Permits(1),
            (Some(v), None) => {
                if v == 0 {
                    return Err(buck2_error::Error::from(RunActionError::InvalidWeight(v)).into());
                }
                WeightClass::Permits(v.try_into().unwrap()) // We don't support < 32 bit platforms.
            }
            (None, Some(v)) => WeightClass::Percentage(
                WeightPercentage::try_new(v)
                    .map_err(|e| from_any_with_tag(e, buck2_error::ErrorTag::Tier0))
                    .buck_error_context("Invalid `weight_percentage`")?,
            ),
            (Some(..), Some(..)) => {
                return Err(
                    buck2_error::Error::from(RunActionError::DuplicateWeightsSpecified).into(),
                );
            }
        };

        for entry in env.iter() {
            entry?.1.get().visit_artifacts(&mut artifact_visitor)?;
        }

        let RunCommandArtifactVisitor {
            inner: mut artifacts,
            tagged_outputs,
            inputs_with_multiple_tags_for_dep_files,
            has_digest_inputs,
            mapped_path_only_inputs,
            ..
        } = artifact_visitor;

        if let Some(frozen) = artifacts.frozen_outputs.pop() {
            return Err(buck2_error::Error::from(ArtifactErrors::DuplicateBind(frozen)).into());
        }
        let mapped_layout = if mapped {
            if starlark_worker.is_some() {
                return Err(buck2_error::Error::from(MappedRunError::Unsupported(
                    "persistent workers",
                ))
                .into());
            }
            if has_digest_inputs {
                return Err(
                    buck2_error::Error::from(MappedRunError::Unsupported("salt_hidden")).into(),
                );
            }
            if !projected {
                for input in mapped_path_only_inputs {
                    if !artifacts.inputs.contains(&input) {
                        return Err(
                            buck2_error::Error::from(MappedRunError::MappedPathOnlyInput(input))
                                .into(),
                        );
                    }
                }
            }
            Some(Box::new(MappedRunLayout::new(
                artifact_paths,
                working_directory.unwrap_or_default(),
                &artifacts,
                projected,
            )?))
        } else {
            None
        };
        let expected_eligible_for_dedupe = expect_eligible_for_dedupe.into_option();
        let artifact_path_projections = artifact_path_projections
            .map(|roots| {
                roots
                    .iter()
                    .map(|root| {
                        let root = root?.get();
                        if expected_eligible_for_dedupe == Some(true) {
                            visit_json_artifacts(root.to_value(), &mut artifacts)?;
                        }
                        Ok(root)
                    })
                    .collect::<starlark::Result<MiniBoxSlice<_>>>()
            })
            .transpose()?;

        let mut dep_file_labels: BuckMutInsertionMap<ArtifactTag, Arc<str>> =
            BuckMutInsertionMap::new();

        for entry in dep_files.iter() {
            let (key, tag) = entry?;
            let key = key.as_str();
            let tag = tag.as_ref();
            let tagged = tagged_outputs.get(tag);
            let count = tagged.map_or(0, |t| t.len());

            if count != 1 {
                return Err(
                    buck2_error::Error::from(RunActionError::InvalidDepFileOutputs {
                        key: (*key).to_owned(),
                        count,
                    })
                    .into(),
                );
            }

            match dep_file_labels.entry(tag.dupe()) {
                small_map::Entry::Vacant(v) => {
                    v.insert(Arc::from(key));
                }
                small_map::Entry::Occupied(o) => {
                    return Err(
                        buck2_error::Error::from(RunActionError::ConflictingDepFiles {
                            first: (**o.get()).to_owned(),
                            second: (*key).to_owned(),
                        })
                        .into(),
                    );
                }
            }
        }

        if let Some((input, conflicting_tags)) = inputs_with_multiple_tags_for_dep_files.first() {
            return Err(
                buck2_error::Error::from(RunActionError::ConflictingDepFileInputTags {
                    input: input.dupe(),
                    tags: conflicting_tags
                        .iter()
                        .map(|t| (**dep_file_labels.get(t).unwrap()).to_owned())
                        .collect(),
                })
                .into(),
            );
        }

        let metadata_param = match (metadata_env_var.into_option(), metadata_path.into_option()) {
            (Some(env_var), Some(path)) => {
                let path: ForwardRelativePathBuf = path.to_owned().try_into().categorize_input()?;
                this.state()?.claim_output_path(eval, &path)?;
                buck2_error::Ok(Some(Box::new(MetadataParameter {
                    env_var: env_var.to_owned(),
                    path,
                    ignore_tags: incremental_metadata_ignore_tags
                        .iter()
                        .map(|x| buck2_error::Ok(x?.as_ref().dupe()))
                        .collect::<buck2_error::Result<_>>()?,
                })))
            }
            (Some(_), None) => Err(RunActionError::MetadataPathMissing.into()),
            (None, Some(_)) => Err(RunActionError::MetadataEnvVarMissing.into()),
            (None, None) => Ok(None),
        }?;

        if artifacts.declared_outputs.is_empty() {
            return Err(buck2_error::Error::from(RunActionError::NoOutputsSpecified).into());
        }
        let heap = eval.heap();

        let outputs_for_error_handler = outputs_for_error_handler
            .try_items()
            .map(|o| {
                let o = o?;
                match o {
                    StarlarkOutputArtifactView::Unfrozen(declared)
                        if artifacts.declared_outputs.contains(&declared.artifact()) =>
                    {
                        Ok(declared)
                    }
                    // A frozen one was bound by another analysis, so is not this action's
                    StarlarkOutputArtifactView::Unfrozen(_)
                    | StarlarkOutputArtifactView::Frozen(_) => Err(buck2_error::Error::from(
                        RunActionError::FailedActionArtifactNotDeclared {
                            path: o.to_string(),
                        },
                    )),
                }
            })
            .collect::<buck2_error::Result<Vec<_>>>()?;

        let action_category = Category::new(category.as_str())?;

        let starlark_values = heap.alloc(StarlarkRunActionValues {
            exe: heap.alloc_representation(starlark_exe),
            args: heap.alloc_representation(starlark_args),
            dep_file_fingerprints: MiniBoxSlice::from(dep_file_fingerprints),
            artifact_path_projections,
            env,
            worker: starlark_worker,
            identifier: identifier.into_option(),
            outputs_for_error_handler: MiniBoxSlice::from(outputs_for_error_handler),
        });

        let re_dependencies = remote_execution_dependencies
            .iter()
            .map(|d| {
                RemoteExecutorDependency::parse(
                    d?.try_items::<&str, &str>()
                        .collect::<starlark::Result<_>>()?,
                )
            })
            .collect::<buck2_error::Result<MiniBoxSlice<RemoteExecutorDependency>>>()?;

        let re_gang_workers = re_gang_workers
            .iter()
            .map(|w| {
                ReGangWorker::parse(
                    w?.try_items::<&str, &str>()
                        .collect::<starlark::Result<_>>()?,
                )
            })
            .collect::<buck2_error::Result<MiniBoxSlice<ReGangWorker>>>()?;

        let re_custom_image = parse_custom_re_image(remote_execution_dynamic_image.into_option())?;

        let extra_params =
            parse_meta_internal_extra_params(meta_internal_extra_params.into_option())?;

        let timeout = match timeout_seconds.into_option() {
            Some(t) => {
                if t == 0 {
                    return Err(buck2_error::Error::from(RunActionError::InvalidTimeout(t)).into());
                }
                Some(Duration::from_secs(t.into()))
            }
            None => None,
        };

        if incremental_remote_outputs {
            for o in artifacts.declared_outputs.iter() {
                if o.has_content_based_path() {
                    return Err(buck2_error::Error::from(
                        RunActionError::IncrementalRemoteOutputsWithContentBasedOutputs {
                            path: o.get_path().to_string(),
                        },
                    )
                    .into());
                }
            }
        }

        let action = UnregisteredRunAction {
            category: action_category,
            executor_preference,
            always_print_stderr,
            weight,
            low_pass_filter,
            dep_files: RunActionDepFiles {
                labels: dep_file_labels.freeze(),
            },
            metadata_param,
            mapped_layout,
            scratch,
            no_outputs_cleanup,
            incremental_remote_outputs,
            allow_cache_upload: allow_cache_upload.into_option(),
            allow_dep_file_cache_upload,
            allow_offline_output_cache,
            force_full_hybrid_if_capable,
            unique_input_inodes,
            remote_execution_dependencies: re_dependencies,
            re_gang_workers,
            remote_execution_custom_image: re_custom_image,
            meta_internal_extra_params: extra_params,
            expected_eligible_for_dedupe,
            timeout,
        };

        if expected_eligible_for_dedupe == Some(true) {
            let deferred_holder_key = &this.state()?.analysis_value_storage.self_key;
            let target_platform = if let BaseDeferredKey::TargetLabel(configured_label) =
                deferred_holder_key.owner()
            {
                Some(configured_label.cfg())
            } else {
                None
            };
            for o in artifacts.declared_outputs.iter() {
                if !o.has_content_based_path() {
                    return Err(buck2_error::Error::from(
                        RunActionError::ExpectEligibleForDedupeWithNonContentBasedOutput {
                            path: o.get_path().to_string(),
                        },
                    )
                    .into());
                }
            }

            for i in artifacts.inputs.iter() {
                if i.is_eligible_for_dedupe(target_platform)
                    == buck2_data::EligibleForDedupe::IneligibleInput
                {
                    return Err(buck2_error::Error::from(
                        RunActionError::ExpectEligibleForDedupeWithIneligibleInput {
                            input: i.dupe(),
                        },
                    )
                    .into());
                }
            }
        }

        check_default_execution_group_declared(this.state()?.execution_platform(), &exec_group)?;

        this.state()?.register_action_in_group(
            artifacts.declared_outputs,
            action,
            Some(starlark_values.to_value()),
            error_handler.into_option(),
            exec_group,
            || ActionName {
                category: category.as_str().to_owned(),
                identifier: identifier.into_option().map(|i| i.as_str().to_owned()),
            },
        )?;
        Ok(NoneType)
    }
};
