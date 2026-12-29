/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::path::Path;
use std::time::Instant;

use buck2_build_api::actions::query::ActionQueryNode;
use buck2_build_api::interpreter::rule_defs::artifact::starlark_artifact_like::StarlarkArtifactView;
use buck2_build_api::interpreter::rule_defs::cmd_args::CommandLineArgLike;
use buck2_core::package::PackageLabel;
use buck2_core::pattern::parse_package::parse_package;
use buck2_fs::paths::abs_path::AbsPath;
use buck2_interpreter::types::package_path::StarlarkPackagePath;
use buck2_interpreter_for_build::interpreter::package_file_calculation::EvalPackageFile;
use buck2_interpreter_for_build::super_package::package_value::OwnedFrozenStarlarkPackageValue;
use buck2_interpreter_for_build::super_package::package_value::SuperPackageValuesImpl;
use buck2_node::metadata::key::MetadataKeyRef;
use buck2_node::nodes::configured::ConfiguredTargetNode;
use buck2_node::nodes::unconfigured::TargetNode;
use buck2_node::super_package::SuperPackage;
use dice::DiceComputations;
use dupe::Dupe;
use futures::FutureExt;
use starlark::environment::GlobalsBuilder;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::EmptyList;
use starlark::values::Heap;
use starlark::values::StringValue;
use starlark::values::UnpackValue;
use starlark::values::Value;
use starlark::values::ValueOf;
use starlark::values::list::AllocList;
use starlark::values::list::StarlarkList;
use starlark::values::none::NoneType;
use starlark::values::string::StarlarkStr;
use starlark::values::tuple::StarlarkTuple;

use super::artifacts::visit_artifact_path_without_associated_deduped;
use super::context::output::get_artifact_path_display;
use super::context::output::get_cmd_line_inputs;
use super::nodes::unconfigured::StarlarkTargetNode;
use crate::bxl::starlark_defs::context::BxlContext;
use crate::bxl::starlark_defs::context::BxlContextCoreData;
use crate::bxl::starlark_defs::eval_extra::BxlEvalExtra;
use crate::bxl::starlark_defs::nodes::action::StarlarkActionQueryNode;
use crate::bxl::starlark_defs::nodes::configured::StarlarkConfiguredTargetNode;
use crate::bxl::starlark_defs::targetset::StarlarkTargetSet;
use crate::bxl::starlark_defs::time::StarlarkInstant;
use crate::bxl::starlark_defs::visibility_intersection::StarlarkVisibilityIntersectionLayer;

/// Global methods on the target set.
#[starlark_module]
pub(crate) fn register_target_function(builder: &mut GlobalsBuilder) {
    /// Creates a target set from a list of configured nodes.
    ///
    /// Sample usage:
    /// ```python
    /// def _impl_ctarget_set(ctx):
    ///     targets = bxl.ctarget_set([cnode_a, cnode_b])
    ///     ctx.output.print(type(targets))
    ///     ctx.output.print(len(targets))
    /// ```
    fn ctarget_set<'v>(
        #[starlark(default = EmptyList)] nodes: ValueOf<
            'v,
            StarlarkList<'v, StarlarkConfiguredTargetNode>,
        >,
        heap: Heap<'v>,
    ) -> starlark::Result<ValueOf<'v, StarlarkTargetSet<ConfiguredTargetNode>>> {
        let nodes = nodes.try_to_vec::<StarlarkConfiguredTargetNode>()?;
        Ok(heap.alloc(StarlarkTargetSet::from_iter(
            nodes.into_iter().map(|node| node.0),
        )))
    }

    /// Creates a target set from a list of unconfigured nodes.
    ///
    /// Sample usage:
    /// ```python
    /// def _impl_utarget_set(ctx):
    ///     unode_a = ctx.unconfigured_targets("root//bin:foo")
    ///     unode_b = ctx.unconfigured_targets("root//bin:bar")
    ///     targets = bxl.utarget_set([unode_a, unode_b])
    ///     ctx.output.print(type(targets))
    ///     ctx.output.print(len(targets))
    /// ```
    fn utarget_set<'v>(
        #[starlark(default = EmptyList)] nodes: ValueOf<'v, StarlarkList<'v, StarlarkTargetNode>>,
        heap: Heap<'v>,
    ) -> starlark::Result<ValueOf<'v, StarlarkTargetSet<TargetNode>>> {
        let nodes = nodes.try_to_vec::<StarlarkTargetNode>()?;
        Ok(heap.alloc(StarlarkTargetSet::from_iter(
            nodes.into_iter().map(|node| node.0),
        )))
    }

    /// Creates a target set from a list of action query nodes.
    ///
    /// Sample usage:
    /// ```python
    /// def _impl_atarget_set(ctx):
    ///     actions = ctx.aquery().all_actions("//target")
    ///     excluded = bxl.atarget_set([actions[0]])
    ///     remaining = actions - excluded
    ///     ctx.output.print(len(remaining))
    /// ```
    fn atarget_set<'v>(
        #[starlark(default = EmptyList)] nodes: ValueOf<
            'v,
            StarlarkList<'v, StarlarkActionQueryNode>,
        >,
        heap: Heap<'v>,
    ) -> starlark::Result<ValueOf<'v, StarlarkTargetSet<ActionQueryNode>>> {
        let nodes = nodes.try_to_vec::<StarlarkActionQueryNode>()?;
        Ok(heap.alloc(StarlarkTargetSet::from_iter(
            nodes.into_iter().map(|node| node.0),
        )))
    }
}

#[derive(Debug, buck2_error::Error, Clone)]
#[buck2(tag = Input)]
enum GetPathWithMaterializationError {
    #[error("Promise artifacts are not supported in `get_path_without_materialization()`")]
    PromiseArtifactsNotSupported,
}

/// Global methods on artifacts.
#[starlark_module]
pub(crate) fn register_artifact_function(builder: &mut GlobalsBuilder) {
    /// The output path of an artifact-like (source, build, declared). Takes an optional boolean to print the
    /// absolute or relative path. Note that this method returns an artifact path without asking for the artifact
    /// to be materialized (i.e. it may not actually exist on the disk yet).
    ///
    /// This is a risky function to call because you may accidentally pass this path to further BXL actions
    /// that expect the artifact to be materialized. If this happens, the BXL script will error out.
    /// If you want the path without materialization for other uses that don’t involve passing them into
    /// further actions, then it’s safe.
    ///
    /// Sample usage:
    /// ```python
    /// def _impl_get_path_without_materialization(ctx):
    ///     owner = ctx.cquery().owner("cell//path/to/file")[0]
    ///     artifact = owner.get_source("cell//path/to/file", ctx)
    ///     source_artifact_project_rel_path = get_path_without_materialization(artifact, ctx)
    ///     ctx.output.print(source_artifact_project_rel_path) # Note this artifact is NOT ensured or materialized
    /// ```
    fn get_path_without_materialization<'v>(
        #[starlark(require=pos)] this: StarlarkArtifactView<'v>,
        #[starlark(require=pos)] ctx: ValueOf<'v, BxlContext<'v>>,
        #[starlark(require = named, default = false)] abs: bool,
        heap: Heap<'v>,
    ) -> starlark::Result<StringValue<'v>> {
        let path = match this {
            StarlarkArtifactView::Artifact(a) => {
                let artifact = a.artifact();
                get_artifact_path_display(
                    artifact.get_path(),
                    abs,
                    ctx.project_fs(),
                    ctx.artifact_fs(),
                )?
            }
            StarlarkArtifactView::DeclaredArtifact(a) => get_artifact_path_display(
                a.get_artifact_path(),
                abs,
                ctx.project_fs(),
                ctx.artifact_fs(),
            )?,
            _ => {
                return Err(buck2_error::Error::from(
                    GetPathWithMaterializationError::PromiseArtifactsNotSupported,
                )
                .into());
            }
        };

        Ok(heap.alloc(&path))
    }

    /// The output paths of a `cmd_args()` inputs. The output paths will be returned as a list.
    /// Takes an optional boolean to print the absolute or relative path.
    /// Note that this method returns an artifact path without asking for the artifact to be materialized,
    /// (i.e. it may not actually exist on the disk yet).
    ///
    /// This is a risky function to call because you may accidentally pass this path to further BXL actions
    /// that expect the artifact to be materialized. If this happens, the BXL script will error out.
    /// If you want the path without materialization for other uses that don’t involve passing them into
    /// further actions, then it’s safe.
    ///
    /// Sample usage:
    /// ```python
    /// def _impl_get_paths_without_materialization(ctx):
    ///     node = ctx.configured_targets("root//bin:the_binary")
    ///     providers = ctx.analysis(node).providers()
    ///     path = get_paths_without_materialization(providers[RunInfo], ctx, abs=True) # Note this artifact is NOT ensured or materialized
    ///     ctx.output.print(path)
    /// ```
    fn get_paths_without_materialization<'v>(
        #[starlark(require=pos)] cmd_line: &'v dyn CommandLineArgLike<'v>,
        #[starlark(require=pos)] ctx: ValueOf<'v, BxlContext<'v>>,
        #[starlark(require = named, default = false)] abs: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let inputs = get_cmd_line_inputs(cmd_line)?;
        let mut result = Vec::new();

        for artifact_group in &inputs.inputs {
            result.push(artifact_group.dupe());
        }

        let mut paths = Vec::new();

        let heap = eval.heap();

        ctx.via_dice(eval, |dice_ctx| {
            dice_ctx.via(|dice_ctx| {
                visit_artifact_path_without_associated_deduped(
                    &result,
                    abs,
                    |artifact_path, abs| {
                        let path = get_artifact_path_display(
                            artifact_path,
                            abs,
                            ctx.project_fs(),
                            ctx.artifact_fs(),
                        )?;

                        paths.push(path);
                        Ok(())
                    },
                    dice_ctx,
                )
                .boxed_local()
            })
        })?;
        Ok(heap.alloc(AllocList(paths)).to_value())
    }
}

/// Global methods for Instant.
#[starlark_module]
pub(crate) fn register_instant_function(builder: &mut GlobalsBuilder) {
    /// Creates an Instant at the current time.
    ///
    /// Sample usage:
    /// ```python
    /// def _impl_elapsed_millis(ctx):
    ///     instant = now()
    ///     time_a = instant.elapsed_millis()
    ///     # do something that takes a long time
    ///     time_b = instant.elapsed_millis()
    ///
    ///     ctx.output.print(time_a)
    ///     ctx.output.print(time_b)
    /// ```
    ///
    /// This function is only accessible through Bxl.
    fn now<'v>(eval: &mut Evaluator<'v, '_, '_>) -> starlark::Result<ValueOf<'v, StarlarkInstant>> {
        BxlEvalExtra::from_context(eval)?;
        Ok(ValueOf::alloc(eval.heap(), StarlarkInstant(Instant::now())))
    }
}

/// This is used to mark the error returned by `fail_no_stacktrace()` (via context chaining).
/// We check if this marker is present after finishing BXL evaluation. If this marker is present,
/// then we hide the stacktrace. Otherwise, we emit the stacktrace to users.
#[derive(Debug, buck2_error::Error, Clone)]
#[error("fail:{0}")]
#[buck2(tag = Tier0)]
pub(crate) struct BxlErrorWithoutStacktrace(String);

impl std::error::Error for BxlErrorWithoutStacktrace {}

/// Global method for error handling.
#[starlark_module]
pub(crate) fn register_error_handling_function(builder: &mut GlobalsBuilder) {
    fn fail_no_stacktrace<'v>(
        #[starlark(args)] args: ValueOf<'v, StarlarkTuple<'v>>,
    ) -> anyhow::Result<NoneType> {
        let mut s = String::new();
        for x in args.items() {
            s.push(' ');
            match x.unpack_str() {
                Some(x) => s.push_str(x),
                None => x.collect_repr(&mut s),
            }
        }
        Err(BxlErrorWithoutStacktrace(s).into())
    }
}

#[derive(UnpackValue)]
pub(crate) enum PackagePathArg<'v> {
    PackagePath(ValueOf<'v, StarlarkPackagePath>),
    Str(ValueOf<'v, StarlarkStr>),
}

impl<'v> PackagePathArg<'v> {
    pub(crate) fn pkg(&self, core: &BxlContextCoreData) -> buck2_error::Result<PackageLabel> {
        match self {
            PackagePathArg::PackagePath(package_path) => Ok(package_path.pkg().dupe()),
            PackagePathArg::Str(pkg_str) => {
                let pkg_str = pkg_str.as_str();
                if Path::new(pkg_str).is_absolute() && !pkg_str.starts_with("//") {
                    let path = core
                        .cell_resolver()
                        .get_cell_path_from_abs_path(AbsPath::new(pkg_str)?, core.project_root())?;
                    PackageLabel::new(path.cell(), path.path())
                } else {
                    parse_package(pkg_str, core.cell_alias_resolver())
                }
            }
        }
    }
}

pub(crate) async fn read_package_value_impl(
    dice: &mut DiceComputations<'_>,
    package: PackageLabel,
    key: &MetadataKeyRef,
) -> buck2_error::Result<Option<OwnedFrozenStarlarkPackageValue>> {
    let super_package = dice.eval_package_file(package).await?;
    Ok(
        SuperPackageValuesImpl::get(&**super_package.package_values())?
            .get_package_value(key)
            .cloned(),
    )
}

/// Resolve `package_path` and evaluate its `PACKAGE` file, returning the merged
/// `SuperPackage` (the contents of the `PACKAGE` file combined with those of its
/// ancestors). Only callable from within Bxl.
fn read_super_package<'v>(
    package_path: PackagePathArg<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<SuperPackage> {
    let bxl_eval_extra = BxlEvalExtra::from_context(eval)?;
    let package = package_path.pkg(&bxl_eval_extra.core)?;
    Ok(bxl_eval_extra
        .dice
        .via(|dice| async { dice.eval_package_file(package).await }.boxed_local())?)
}

#[starlark_module]
pub(crate) fn register_read_package_value_function(builder: &mut GlobalsBuilder) {
    /// Read package value from the specified package path.
    ///
    /// Returns the value specified in the PACKAGE file for the given package path and key,
    /// or None if not found.
    ///
    /// This function returns the nearest `name` value registered per `PACKAGE` based on the given
    /// `PackagePath` or str, or None if such value does not exist.
    ///
    /// The `package` parameter accepts any of the following:
    /// - A `PackagePath`
    /// - A string representing a package path (e.g., "root//some/package")
    /// - An absolute directory path within the project
    ///
    /// Sample usage:
    /// ```python
    /// def _impl_read_package_value(ctx):
    ///     # Get a unconfigured target from the package we want to read metadata from
    ///     node = ctx.unconfigured_targets("root//some/package:target")
    ///     pkg_path = node.label.package_path
    ///
    ///     # Read a package value with the given key from the unconfigured target
    ///     pkg_value1 = bxl.read_package_value(pkg_path, "aaa.bbb")
    ///
    ///     pkg_value2 = bxl.read_package_value("root//path/to/pkg", "aaa.ccc")
    /// ```
    // FIXME(JakobDegen): This ought to require a `BxlContext`
    fn read_package_value<'v>(
        #[starlark(require = pos)] package_path: PackagePathArg<'v>,
        #[starlark(require = pos)] key: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let metadata_key = MetadataKeyRef::new(key).map_err(buck2_error::Error::from)?;
        let bxl_eval_extra = BxlEvalExtra::from_context(eval)?;
        let package = package_path.pkg(&bxl_eval_extra.core)?;
        let value = bxl_eval_extra.dice.via(|dice| {
            async { read_package_value_impl(dice, package, metadata_key).await }.boxed_local()
        })?;
        Ok(value.map_or_else(Value::new_none, |value| value.add_to_heap(eval.heap())))
    }
}

#[starlark_module]
pub(crate) fn register_read_package_visibility_functions(builder: &mut GlobalsBuilder) {
    /// Read the `visibility` declared via `package()` in the `PACKAGE` files for the
    /// given package path.
    ///
    /// Returns the same JSON-shaped value as `buck2 audit package-values`: a list of
    /// visibility pattern strings (with `target_name_glob(...)` entries rendered as
    /// objects). An empty list means the package is visible to nothing by default.
    ///
    /// The `package_path` parameter accepts any of the following:
    /// - A `PackagePath`
    /// - A string representing a package path (e.g., "root//some/package")
    /// - An absolute directory path within the project
    ///
    /// Sample usage:
    /// ```python
    /// def _impl_read_package_visibility(ctx):
    ///     node = ctx.unconfigured_targets("root//some/package:target")
    ///     visibility = bxl.read_package_visibility(node.label.package_path)
    ///
    ///     visibility2 = bxl.read_package_visibility("root//path/to/pkg")
    /// ```
    fn read_package_visibility<'v>(
        #[starlark(require = pos)] package_path: PackagePathArg<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let super_package = read_super_package(package_path, eval)?;
        Ok(eval
            .heap()
            .alloc(super_package.visibility().to_json())
            .to_value())
    }

    /// Read the `within_view` declared via `package()` in the `PACKAGE` files for the
    /// given package path.
    ///
    /// Returns the same JSON-shaped value as `buck2 audit package-values`: a list of
    /// pattern strings, or `["PUBLIC"]` when the package may depend on anything (the
    /// default).
    ///
    /// The `package_path` parameter accepts any of the following:
    /// - A `PackagePath`
    /// - A string representing a package path (e.g., "root//some/package")
    /// - An absolute directory path within the project
    ///
    /// Sample usage:
    /// ```python
    /// def _impl_read_package_within_view(ctx):
    ///     node = ctx.unconfigured_targets("root//some/package:target")
    ///     within_view = bxl.read_package_within_view(node.label.package_path)
    ///
    ///     within_view2 = bxl.read_package_within_view("root//path/to/pkg")
    /// ```
    fn read_package_within_view<'v>(
        #[starlark(require = pos)] package_path: PackagePathArg<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let super_package = read_super_package(package_path, eval)?;
        Ok(eval
            .heap()
            .alloc(super_package.within_view().to_json())
            .to_value())
    }

    /// Read the visibility intersection propagated from `enforce_visibility_intersection()` in
    /// ancestor `PACKAGE` files for the given package path, in the legacy collapsed shape.
    ///
    /// Returns a list of pattern strings, `["PUBLIC"]` when no ancestor restricts
    /// visibility (the default), or `{"intersection": [list, ...]}` for several
    /// layers. Omits `visibility_exempt_targets` exemptions. Kept for backwards
    /// compatibility; new callers should use `read_package_visibility_intersection`.
    ///
    /// The `package_path` parameter accepts any of the following:
    /// - A `PackagePath`
    /// - A string representing a package path (e.g., "root//some/package")
    /// - An absolute directory path within the project
    ///
    /// Sample usage:
    /// ```python
    /// def _impl_read_package_visibility_cap(ctx):
    ///     node = ctx.unconfigured_targets("root//some/package:target")
    ///     visibility_cap = bxl.read_package_visibility_cap(node.label.package_path)
    ///
    ///     visibility_cap2 = bxl.read_package_visibility_cap("root//path/to/pkg")
    /// ```
    fn read_package_visibility_cap<'v>(
        #[starlark(require = pos)] package_path: PackagePathArg<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let super_package = read_super_package(package_path, eval)?;
        Ok(eval
            .heap()
            .alloc(super_package.visibility_intersection().to_legacy_json())
            .to_value())
    }

    /// Read the per-layer visibility intersection propagated from
    /// `enforce_visibility_intersection()` in ancestor `PACKAGE` files.
    ///
    /// Returns one `bxl.VisibilityIntersectionLayer` per contributing layer, or
    /// an empty list when no ancestor restricts visibility.
    ///
    /// The `package_path` parameter accepts any of the following:
    /// - A `PackagePath`
    /// - A string representing a package path (e.g., "root//some/package")
    /// - An absolute directory path within the project
    ///
    /// Sample usage:
    /// ```python
    /// def _impl_read_package_visibility_intersection(ctx):
    ///     node = ctx.unconfigured_targets("root//some/package:target")
    ///     for layer in bxl.read_package_visibility_intersection(node.label.package_path):
    ///         ctx.output.print(layer.patterns, layer.exempt_targets)
    ///
    ///     layers = bxl.read_package_visibility_intersection("root//path/to/pkg")
    /// ```
    fn read_package_visibility_intersection<'v>(
        #[starlark(require = pos)] package_path: PackagePathArg<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<AllocList<Vec<ValueOf<'v, StarlarkVisibilityIntersectionLayer>>>> {
        let super_package = read_super_package(package_path, eval)?;
        let heap = eval.heap();
        Ok(AllocList(
            super_package
                .visibility_intersection()
                .layers()
                .iter()
                .map(|layer| {
                    ValueOf::alloc(heap, StarlarkVisibilityIntersectionLayer(layer.dupe()))
                })
                .collect(),
        ))
    }

    /// Read the `within_view` cap propagated from `enforce_within_view_intersection()`
    /// in ancestor `PACKAGE` files for the given package path.
    ///
    /// Returns the same JSON-shaped value as `buck2 audit package-values`: a list of
    /// pattern strings, `["PUBLIC"]` when no ancestor caps `within_view` (the default),
    /// or `{"intersection": [list, ...]}` with one list per opted-in ancestor when
    /// several of them contributed to the cap.
    ///
    /// The `package_path` parameter accepts any of the following:
    /// - A `PackagePath`
    /// - A string representing a package path (e.g., "root//some/package")
    /// - An absolute directory path within the project
    ///
    /// Sample usage:
    /// ```python
    /// def _impl_read_package_within_view_cap(ctx):
    ///     node = ctx.unconfigured_targets("root//some/package:target")
    ///     within_view_cap = bxl.read_package_within_view_cap(node.label.package_path)
    ///
    ///     within_view_cap2 = bxl.read_package_within_view_cap("root//path/to/pkg")
    /// ```
    fn read_package_within_view_cap<'v>(
        #[starlark(require = pos)] package_path: PackagePathArg<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let super_package = read_super_package(package_path, eval)?;
        Ok(eval
            .heap()
            .alloc(super_package.within_view_cap().to_json())
            .to_value())
    }
}
