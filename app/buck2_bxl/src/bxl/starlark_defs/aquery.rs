/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use allocative::Allocative;
use buck2_artifact::actions::key::ActionKey;
use buck2_build_api::actions::query::ActionQueryNode;
use buck2_build_api::query::bxl::BxlAqueryFunctions;
use buck2_build_api::query::bxl::NEW_BXL_AQUERY_FUNCTIONS;
use buck2_build_api::query::oneshot::QUERY_FRONTEND;
use buck2_core::configuration::compatibility::IncompatiblePlatformReason;
use buck2_core::global_cfg_options::GlobalCfgOptions;
use buck2_core::provider::label::ConfiguredProvidersLabel;
use buck2_node::nodes::configured::ConfiguredTargetNode;
use buck2_node::nodes::unconfigured::TargetNode;
use buck2_query::query::syntax::simple::eval::set::TargetSet;
use buck2_query::query::syntax::simple::functions::helpers::CapturedExpr;
use derivative::Derivative;
use derive_more::Display;
use dice::DiceComputations;
use dupe::Dupe;
use either::Either;
use futures::FutureExt;
use starlark::any::ProvidesStaticType;
use starlark::eval::Evaluator;
use starlark::values::NoSerialize;
use starlark::values::StarlarkValue;
use starlark::values::Trace;
use starlark::values::TypeOf;
use starlark::values::UnpackValue;
use starlark::values::Value;
use starlark::values::ValueOf;
use starlark::values::ValueTyped;
use starlark::values::list::StarlarkList;
use starlark::values::none::NoneOr;
use starlark::values::none::NoneType;
use starlark::values::starlark_value;

use crate::bxl::starlark_defs::context::BxlContext;
use crate::bxl::starlark_defs::context::ErrorPrinter;
use crate::bxl::starlark_defs::nodes::action::StarlarkAction;
use crate::bxl::starlark_defs::nodes::action::StarlarkActionQueryNode;
use crate::bxl::starlark_defs::providers_expr::AnyProvidersExprArg;
use crate::bxl::starlark_defs::providers_expr::AnyProvidersLabelArg;
use crate::bxl::starlark_defs::providers_expr::AnyProvidersLabelListArg;
use crate::bxl::starlark_defs::providers_expr::ProvidersExpr;
use crate::bxl::starlark_defs::query_util::parse_query_evaluation_result;
use crate::bxl::starlark_defs::targetset::StarlarkTargetSet;
use crate::bxl::starlark_defs::uquery::UnpackUnconfiguredQueryArgs;
use crate::bxl::value_as_starlark_target_label::ValueAsStarlarkTargetLabel;

#[derive(
    ProvidesStaticType,
    Derivative,
    Display,
    Trace,
    NoSerialize,
    Allocative
)]
#[derivative(Debug)]
#[display("{:?}", self)]
#[allocative(skip)]
pub(crate) struct StarlarkAQueryCtx<'v> {
    #[derivative(Debug = "ignore")]
    ctx: ValueTyped<'v, BxlContext<'v>>,
    #[derivative(Debug = "ignore")]
    // Overrides the GlobalCfgOptions in the BxlContext
    global_cfg_options_override: GlobalCfgOptions,
}

/// The context for performing `aquery` operations in bxl. The functions offered on this ctx are
/// the same behaviour as the query functions available within aquery command.
///
/// An instance may be obtained with [`bxl.Context.aquery()`](../Context/#contextaquery).
///
/// Query results are `target_set`s of `action_query_node`s, which supports iteration,
/// indexing, `len()`, set addition/subtraction, and `equals()`.
///
/// Actions can be specified as:
/// - Target expressions (configured targets/providers)
/// - Existing action query nodes or target sets
/// - `bxl.Action` objects (obtained from `ctx.audit().output()`)
#[starlark_value(type = "bxl.AqueryContext", no_freeze)]
impl<'v> StarlarkValue<'v> for StarlarkAQueryCtx<'v> {
    /// The deps query for finding the transitive closure of dependencies.
    #[starlark(method)]
    fn deps(
        this: &StarlarkAQueryCtx<'v>,
        // TODO(nga): parameters should be either positional or named, not both.
        universe: UnpackActionNodes<'v>,
        #[starlark(default = NoneType)] depth: NoneOr<i32>,
        #[starlark(default = NoneType)] filter: NoneOr<&'v str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<ValueOf<'v, StarlarkTargetSet<ActionQueryNode>>> {
        let set = this
            .ctx
            .via_dice(eval, |dice| {
                dice.via(|dice| {
                    async {
                        let filter = filter
                            .into_option()
                            .map(buck2_query_parser::parse_expr)
                            .transpose()?;

                        let universe = unpack_action_nodes(this, dice, universe).await?;

                        let aquery_env =
                            get_aquery_env(&this.ctx, &this.global_cfg_options_override).await?;
                        aquery_env
                            .deps(
                                dice,
                                &universe,
                                depth.into_option().into(),
                                filter
                                    .as_ref()
                                    .map(|span| CapturedExpr { expr: span })
                                    .as_ref(),
                            )
                            .await
                    }
                    .boxed_local()
                })
            })
            .map(StarlarkTargetSet::from)?;
        Ok(eval.heap().alloc(set))
    }

    /// The rdeps query for finding the transitive closure of reverse dependencies.
    ///
    /// `universe` and `from` take what `deps` takes; a single action or node goes in a list. A
    /// target as `universe` stands for the actions of its default outputs and what they depend
    /// on. With a `filter`, pass actions as `universe`, not a target.
    ///
    /// Sample usage:
    /// ```python
    /// def _impl_rdeps(ctx):
    ///     actions = ctx.aquery().all_actions("root//bin:the_binary")
    ///     compiles = ctx.aquery().attrfilter("category", "cxx_compile", actions)
    ///     result = ctx.aquery().rdeps("root//bin:the_binary", compiles, 1)
    ///     ctx.output.print(result)
    /// ```
    #[starlark(method)]
    fn rdeps(
        this: &StarlarkAQueryCtx<'v>,
        #[starlark(require = pos)] universe: UnpackActionNodes<'v>,
        #[starlark(require = pos)] from: UnpackActionNodes<'v>,
        #[starlark(default = NoneType)] depth: NoneOr<i32>,
        #[starlark(require = named, default = NoneType)] filter: NoneOr<&'v str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<ValueOf<'v, StarlarkTargetSet<ActionQueryNode>>> {
        let set = this
            .ctx
            .via_dice(eval, |dice| {
                dice.via(|dice| {
                    async {
                        let filter = filter
                            .into_option()
                            .map(buck2_query_parser::parse_expr)
                            .transpose()?;
                        let universe = unpack_action_nodes(this, dice, universe).await?;
                        let targets = unpack_action_nodes(this, dice, from).await?;
                        get_aquery_env(&this.ctx, &this.global_cfg_options_override)
                            .await?
                            .rdeps(
                                dice,
                                &universe,
                                &targets,
                                depth.into_option().into(),
                                filter.as_ref().map(|expr| CapturedExpr { expr }).as_ref(),
                            )
                            .await
                    }
                    .boxed_local()
                })
            })
            .map(StarlarkTargetSet::from)?;
        Ok(eval.heap().alloc(set))
    }

    /// The `allpaths` query for computing all dependency paths from the actions of `from` to the
    /// actions of `to`.
    ///
    /// With a `filter`, pass actions as `from`, not a target.
    #[starlark(method)]
    fn allpaths(
        this: &StarlarkAQueryCtx<'v>,
        #[starlark(require = pos)] from: UnpackActionNodes<'v>,
        #[starlark(require = pos)] to: UnpackActionNodes<'v>,
        #[starlark(require = named, default = NoneType)] filter: NoneOr<&'v str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<ValueOf<'v, StarlarkTargetSet<ActionQueryNode>>> {
        let set = this
            .ctx
            .via_dice(eval, |dice| {
                dice.via(|dice| {
                    async {
                        let filter = filter
                            .into_option()
                            .map(buck2_query_parser::parse_expr)
                            .transpose()?;
                        let from = unpack_action_nodes(this, dice, from).await?;
                        let to = unpack_action_nodes(this, dice, to).await?;
                        get_aquery_env(&this.ctx, &this.global_cfg_options_override)
                            .await?
                            .allpaths(
                                dice,
                                &from,
                                &to,
                                filter.as_ref().map(|expr| CapturedExpr { expr }).as_ref(),
                            )
                            .await
                    }
                    .boxed_local()
                })
            })
            .map(StarlarkTargetSet::from)?;
        Ok(eval.heap().alloc(set))
    }

    /// The somepath query, which returns the actions on one dependency path from `from` to `to`,
    /// or an empty set when `from` does not depend on `to`.
    #[starlark(method)]
    fn somepath(
        this: &StarlarkAQueryCtx<'v>,
        #[starlark(require = pos)] from: UnpackActionNodes<'v>,
        #[starlark(require = pos)] to: UnpackActionNodes<'v>,
        #[starlark(require = named, default = NoneType)] filter: NoneOr<&'v str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<ValueOf<'v, StarlarkTargetSet<ActionQueryNode>>> {
        let set = this
            .ctx
            .via_dice(eval, |dice| {
                dice.via(|dice| {
                    async {
                        let filter = filter
                            .into_option()
                            .map(buck2_query_parser::parse_expr)
                            .transpose()?;
                        let from = unpack_action_nodes(this, dice, from).await?;
                        let to = unpack_action_nodes(this, dice, to).await?;
                        get_aquery_env(&this.ctx, &this.global_cfg_options_override)
                            .await?
                            .somepath(
                                dice,
                                &from,
                                &to,
                                filter.as_ref().map(|expr| CapturedExpr { expr }).as_ref(),
                            )
                            .await
                    }
                    .boxed_local()
                })
            })
            .map(StarlarkTargetSet::from)?;
        Ok(eval.heap().alloc(set))
    }

    /// Obtain all the actions declared within the analysis of a given target.
    ///
    /// This operation only makes sense on a target literal (it is a simple passthrough when passed
    /// an action).
    #[starlark(method)]
    fn all_actions(
        this: &StarlarkAQueryCtx<'v>,
        // TODO(nga): parameters should be either positional or named, not both.
        targets: UnpackActionNodes<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<ValueOf<'v, StarlarkTargetSet<ActionQueryNode>>> {
        let set = this
            .ctx
            .via_dice(eval, |dice| {
                dice.via(|dice| {
                    async {
                        let targets = unpack_action_nodes(this, dice, targets).await?;
                        get_aquery_env(&this.ctx, &this.global_cfg_options_override)
                            .await?
                            .all_actions(dice, &targets)
                            .await
                    }
                    .boxed_local()
                })
            })
            .map(StarlarkTargetSet::from)?;
        Ok(eval.heap().alloc(set))
    }

    /// Obtain the actions for all the outputs provided by the `DefaultInfo` for the targets passed
    /// as input. This includes both the `default_outputs` and `other_outputs`.
    ///
    /// This operation only makes sense on a target literal (it does nothing if passed something
    /// else).
    #[starlark(method)]
    fn all_outputs(
        this: &StarlarkAQueryCtx<'v>,
        // TODO(nga): parameters should be either positional or named, not both.
        targets: UnpackActionNodes<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<ValueOf<'v, StarlarkTargetSet<ActionQueryNode>>> {
        let set = this
            .ctx
            .via_dice(eval, |dice| {
                dice.via(|dice| {
                    async {
                        let targets = unpack_action_nodes(this, dice, targets).await?;

                        get_aquery_env(&this.ctx, &this.global_cfg_options_override)
                            .await?
                            .all_outputs(dice, &targets)
                            .await
                    }
                    .boxed_local()
                })
            })
            .map(StarlarkTargetSet::from)?;
        Ok(eval.heap().alloc(set))
    }

    /// The attrfilter query for rule attribute filtering.
    #[starlark(method)]
    fn attrfilter(
        this: &StarlarkAQueryCtx<'v>,
        // TODO(nga): parameters should be either positional or named, not both.
        attr: &str,
        value: &str,
        targets: UnpackActionNodes<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<ValueOf<'v, StarlarkTargetSet<ActionQueryNode>>> {
        let set = this.ctx.via_dice(eval, |dice| {
            dice.via(|dice| {
                async {
                    let targets = unpack_action_nodes(this, dice, targets).await?;

                    targets
                        .attrfilter(attr, &|v| Ok(v == value))
                        .map(StarlarkTargetSet::from)
                }
                .boxed_local()
            })
        })?;
        Ok(eval.heap().alloc(set))
    }

    /// Evaluates some general query string. `query_args` can be a target_set of unconfigured nodes, or
    /// a list of strings. Returns a `dict` of target labels mapped to their `target_set` results if `query_args`
    /// was passed in, otherwise returns a single `target_set`.
    ///
    /// Sample usage:
    /// ```python
    /// def _impl_eval(ctx):
    ///     result = ctx.aquery().eval(":foo")
    ///     ctx.output.print(result)
    /// ```
    #[starlark(method)]
    fn eval(
        this: &StarlarkAQueryCtx<'v>,
        query: &'v str,
        #[starlark(default = NoneType)] query_args: NoneOr<UnpackUnconfiguredQueryArgs<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let query_args = match query_args {
            NoneOr::None => Vec::new(),
            NoneOr::Other(query_args) => query_args.into_strings()?,
        };

        let heap = eval.heap();

        Ok(this.ctx.via_dice(eval, |dice| {
            dice.via(|dice| {
                async {
                    parse_query_evaluation_result(
                        QUERY_FRONTEND
                            .get()?
                            .eval_aquery(
                                dice,
                                &this.ctx.working_dir()?,
                                query,
                                &query_args,
                                this.global_cfg_options_override.clone(),
                            )
                            .await?,
                        heap,
                    )
                }
                .boxed_local()
            })
        })?)
    }
}

impl<'v> StarlarkAQueryCtx<'v> {
    pub(crate) fn new(
        ctx: ValueTyped<'v, BxlContext<'v>>,
        global_target_platform: ValueAsStarlarkTargetLabel<'v>,
    ) -> buck2_error::Result<StarlarkAQueryCtx<'v>> {
        let global_cfg_options = ctx.resolve_global_cfg_options(global_target_platform, vec![])?;

        Ok(Self {
            ctx,
            global_cfg_options_override: global_cfg_options,
        })
    }
}

pub(crate) async fn get_aquery_env(
    ctx: &BxlContext<'_>,
    global_cfg_options_override: &GlobalCfgOptions,
) -> buck2_error::Result<Box<dyn BxlAqueryFunctions>> {
    (NEW_BXL_AQUERY_FUNCTIONS.get()?)(
        global_cfg_options_override.clone(),
        ctx.project_root().dupe(),
        ctx.cell_name(),
        ctx.cell_resolver().dupe(),
    )
    .await
}

#[derive(Debug, buck2_error::Error)]
#[buck2(tag = Input)]
enum AqueryArgError {
    #[error(
        "A list given to an aquery function holds action query nodes, or actions, or targets and providers, and this one holds more than one of these kinds: `{0}`"
    )]
    ListOfSeveralKinds(String),
}

/// What a list given to an aquery function holds. A list holds one of the three kinds
/// throughout, which the type cannot say: `unpack_action_nodes` asks.
type ActionNodesItem<'v> =
    Either<StarlarkActionQueryNode, Either<StarlarkAction, TypeOf<'v, AnyProvidersLabelArg<'v>>>>;

#[derive(UnpackValue)]
enum UnpackActionNodes<'v> {
    ActionQueryNodesSet(ValueOf<'v, StarlarkTargetSet<ActionQueryNode>>),
    List(ValueOf<'v, StarlarkList<'v, ActionNodesItem<'v>>>),
    Providers(AnyProvidersLabelArg<'v>),
    TargetSet(ValueOf<'v, StarlarkTargetSet<TargetNode>>),
    ConfiguredTargetSet(ValueOf<'v, StarlarkTargetSet<ConfiguredTargetNode>>),
}

// Aquery operates on `ActionQueryNode`s. Under the hood, the target set of action query nodes is obtained
// by running analysis on a configured providers label. We can accept either a `TargetExpr`, `ProvidersExpr`,
// or a `TargetSet<ActionQueryNode>` (which would have been produced from a previous aquery). For `TargetExpr`
// and `ProvidersExpr`, we need to pass the aquery delegate a list of configured providers labels, and it will
// run analysis on them to construct the `ActionQueryNode`s.
async fn unpack_action_nodes<'v>(
    this: &StarlarkAQueryCtx<'v>,
    dice: &mut DiceComputations<'_>,
    expr: UnpackActionNodes<'v>,
) -> buck2_error::Result<TargetSet<ActionQueryNode>> {
    let aquery_env = get_aquery_env(&this.ctx, &this.global_cfg_options_override).await?;
    let providers_expr = match expr {
        UnpackActionNodes::ActionQueryNodesSet(action_nodes) => return Ok(action_nodes.0.clone()),
        UnpackActionNodes::List(list) => {
            // Which kind the list holds is asked in this order, so that an empty list is a
            // list of action query nodes.
            let value = list.to_value();
            if let Some(action_nodes) = ValueOf::<StarlarkList<StarlarkActionQueryNode>>::new(value)
            {
                return action_nodes
                    .try_items::<StarlarkActionQueryNode>()
                    .map(|v| buck2_error::Ok(v?.0))
                    .collect();
            }
            if let Some(actions) = ValueOf::<StarlarkList<StarlarkAction>>::new(value) {
                let action_keys: Vec<ActionKey> = actions
                    .try_items::<StarlarkAction>()
                    .map(|starlark_action| buck2_error::Ok(starlark_action?.0.key().dupe()))
                    .collect::<buck2_error::Result<_>>()?;

                return aquery_env.get_action_nodes(dice, action_keys).await;
            }
            match ValueOf::new(value) {
                Some(labels) => AnyProvidersExprArg::List(AnyProvidersLabelListArg::List(labels)),
                None => return Err(AqueryArgError::ListOfSeveralKinds(value.to_repr()).into()),
            }
        }
        UnpackActionNodes::Providers(arg) => AnyProvidersExprArg::One(arg),
        UnpackActionNodes::TargetSet(set) => {
            AnyProvidersExprArg::List(AnyProvidersLabelListArg::StarlarkTargetSet(set))
        }
        UnpackActionNodes::ConfiguredTargetSet(set) => {
            AnyProvidersExprArg::List(AnyProvidersLabelListArg::StarlarkConfiguredTargetSet(set))
        }
    };
    let providers = ProvidersExpr::<ConfiguredProvidersLabel>::unpack(
        providers_expr,
        &this.global_cfg_options_override,
        &this.ctx,
        dice,
    )
    .await?
    .labels()
    .cloned()
    .collect();

    let (incompatible_targets, result) = aquery_env.get_target_set(dice, providers).await?;

    if !incompatible_targets.is_empty() {
        this.ctx.print_to_error_stream(
            IncompatiblePlatformReason::skipping_message_for_multiple(incompatible_targets.iter()),
        )?;
    }

    Ok(result)
}
