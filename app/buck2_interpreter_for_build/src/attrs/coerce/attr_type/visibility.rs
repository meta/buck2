/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_node::attrs::arena::AttrToken;
use buck2_node::attrs::attr_type::AttrType;
use buck2_node::attrs::attr_type::visibility::VisibilityAttrType;
use buck2_node::attrs::coercion_context::AttrCoercionContext;
use buck2_node::attrs::configurable::AttrIsConfigurable;
use buck2_node::visibility::StarlarkTargetNameGlob;
use buck2_node::visibility::StarlarkVisibilityGroup;
use buck2_node::visibility::VisibilityPattern;
use buck2_node::visibility::VisibilityWithinViewBuilder;
use either::Either;
use starlark::typing::Ty;
use starlark::values::Value;

use crate::attrs::coerce::AttrTypeCoerce;
use crate::attrs::coerce::attr_type::AttrTypeExt;
use crate::attrs::coerce::attr_type::list::coerce_list;
use crate::attrs::coerce::attr_type::ty_maybe_select::TyMaybeSelect;
use crate::interpreter::selector::StarlarkSelector;

#[derive(Clone, Copy)]
pub(crate) enum PolicyKind {
    IncomingVisibility,
    WithinView,
}

#[derive(Debug, buck2_error::Error)]
enum VisibilityAttrTypeCoerceError {
    #[error("`visibility_group` is supported only in target `visibility`, not `within_view`")]
    #[buck2(tag = Input)]
    GroupsOnlyIncoming,
    #[error("Visibility attribute is not configurable (internal error)")]
    #[buck2(tag = Tier0)]
    AttrTypeNotConfigurable,
    #[error(
        "Visibility must be a list of strings, target_name_glob or visibility_group values, got `{0}`"
    )]
    #[buck2(tag = Input)]
    WrongIncomingType(String),
    #[error("Visibility must be a list of strings or target_name_glob values, got `{0}`")]
    #[buck2(tag = Input)]
    WrongType(String),
    #[error("Visibility attribute is not configurable (i.e. cannot use `select()`): `{0}`")]
    #[buck2(tag = Input)]
    NotConfigurable(String),
}

impl AttrTypeCoerce for VisibilityAttrType {
    fn coerce_item<'v>(
        &self,
        configurable: AttrIsConfigurable,
        ctx: &dyn AttrCoercionContext<'v>,
        value: Value<'v>,
    ) -> buck2_error::Result<AttrToken> {
        if configurable == AttrIsConfigurable::Yes {
            return Err(VisibilityAttrTypeCoerceError::AttrTypeNotConfigurable.into());
        }
        let v = parse_policy(ctx, value, PolicyKind::IncomingVisibility)?.build_visibility();
        ctx.attr_arena().encode_visibility(&v)
    }

    fn starlark_type(&self) -> TyMaybeSelect {
        visibility_starlark_type(PolicyKind::IncomingVisibility)
    }
}

pub(crate) fn visibility_starlark_type(policy: PolicyKind) -> TyMaybeSelect {
    let mut types = Vec::with_capacity(match policy {
        PolicyKind::IncomingVisibility => 3,
        PolicyKind::WithinView => 2,
    });
    types.extend([
        AttrType::string().starlark_type(),
        TyMaybeSelect::Basic(Ty::starlark_value::<StarlarkTargetNameGlob>()),
    ]);
    if let PolicyKind::IncomingVisibility = policy {
        types.push(TyMaybeSelect::Basic(Ty::starlark_value::<
            StarlarkVisibilityGroup,
        >()));
    }
    TyMaybeSelect::List(Box::new(TyMaybeSelect::Union(types)))
}

pub(crate) fn parse_visibility_with_view<'v>(
    ctx: &dyn AttrCoercionContext<'v>,
    attr: Value,
) -> buck2_error::Result<VisibilityWithinViewBuilder> {
    parse_policy(ctx, attr, PolicyKind::WithinView)
}

fn add_pattern<'v>(
    ctx: &dyn AttrCoercionContext<'v>,
    builder: &mut VisibilityWithinViewBuilder,
    pattern: Either<&str, &StarlarkTargetNameGlob>,
) -> buck2_error::Result<()> {
    match pattern {
        Either::Left(VisibilityPattern::PUBLIC) => builder.add_public(),
        Either::Left(s) => builder.add(VisibilityPattern::Parsed(ctx.coerce_target_pattern(s)?)),
        Either::Right(g) => builder.add(VisibilityPattern::TargetNameGlob(
            g.coerce(|s| ctx.coerce_target_pattern(s))?,
        )),
    }
    Ok(())
}

fn parse_policy<'v>(
    ctx: &dyn AttrCoercionContext<'v>,
    attr: Value,
    policy: PolicyKind,
) -> buck2_error::Result<VisibilityWithinViewBuilder> {
    let list = match coerce_list(attr) {
        Ok(list) => list,
        Err(e) => {
            if StarlarkSelector::from_value(attr).is_some() {
                return Err(VisibilityAttrTypeCoerceError::NotConfigurable(attr.to_repr()).into());
            }
            return Err(e);
        }
    };

    let list = list.items();
    let mut builder = VisibilityWithinViewBuilder::with_capacity(list.len());
    for item in &list {
        if let Some(s) = item.unpack_str() {
            add_pattern(ctx, &mut builder, Either::Left(s))?;
        } else if let Some(target_name_glob) = item.downcast_ref::<StarlarkTargetNameGlob>() {
            add_pattern(ctx, &mut builder, Either::Right(target_name_glob))?;
        } else if let Some(group) = item.downcast_ref::<StarlarkVisibilityGroup>() {
            match policy {
                PolicyKind::IncomingVisibility => {
                    for p in group.patterns() {
                        add_pattern(ctx, &mut builder, p)?;
                    }
                }
                PolicyKind::WithinView => {
                    return Err(VisibilityAttrTypeCoerceError::GroupsOnlyIncoming.into());
                }
            }
        } else {
            if StarlarkSelector::from_value(*item).is_some() {
                return Err(VisibilityAttrTypeCoerceError::NotConfigurable(item.to_repr()).into());
            }
            return Err(match policy {
                PolicyKind::IncomingVisibility => {
                    VisibilityAttrTypeCoerceError::WrongIncomingType(item.to_repr())
                }
                PolicyKind::WithinView => VisibilityAttrTypeCoerceError::WrongType(item.to_repr()),
            }
            .into());
        }
    }
    Ok(builder)
}

#[cfg(test)]
mod tests {
    use buck2_node::attrs::attr_type::within_view::WithinViewAttrType;
    use buck2_node::attrs::coerced::kinds;
    use starlark::assert::Assert;
    use starlark::environment::GlobalsBuilder;
    use starlark::environment::Module;

    use super::*;
    use crate::attrs::coerce::testing::coercion_ctx;
    use crate::attrs::coerce::testing::to_value;

    #[test]
    fn incoming_group_flattens_to_existing_pattern_value() {
        // ast-grep-ignore: rust/buck2-no-starlark-module
        Module::with_temp_heap(|module| {
            let globals = GlobalsBuilder::standard()
                .with(|builder| builder.type_symbol::<StarlarkVisibilityGroup>())
                .build();
            let value = to_value(
                &module,
                &globals,
                "[visibility_group(patterns = ['cell1//allowed:'], message = 'replacement')]",
            );
            let ctx = coercion_ctx();
            let token = VisibilityAttrType
                .coerce_item(AttrIsConfigurable::No, &ctx, value)
                .unwrap();
            let arena = ctx.attr_arena();
            let visibility = arena
                .view(token.word())
                .downcast::<kinds::Visibility>()
                .unwrap();
            assert_eq!(
                visibility.0.to_json(),
                serde_json::json!(["cell1//allowed:"])
            );
        });
    }

    #[test]
    fn outgoing_group_keeps_its_existing_rejection() {
        // ast-grep-ignore: rust/buck2-no-starlark-module
        Module::with_temp_heap(|module| {
            let globals = GlobalsBuilder::standard()
                .with(|builder| builder.type_symbol::<StarlarkVisibilityGroup>())
                .build();
            let value = to_value(
                &module,
                &globals,
                "[visibility_group(patterns = [], message = 'replacement')]",
            );
            let error = WithinViewAttrType
                .coerce_item(AttrIsConfigurable::No, &coercion_ctx(), value)
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "`visibility_group` is supported only in target `visibility`, not `within_view`",
            );
        });
    }

    #[test]
    fn blank_group_messages_are_rejected() {
        let mut a = Assert::new();
        a.globals_add(|builder| builder.type_symbol::<StarlarkVisibilityGroup>());
        for message in [r"''", r"' \t\r\n'", "'\u{3000}\u{2003}'"] {
            a.fail(
                &format!("visibility_group(patterns = [], message = {message})"),
                "requires a `message` that is not empty or only whitespace",
            );
        }
        a.pass("visibility_group(patterns = [], message = ' kept ')");
    }

    #[test]
    fn wrong_entry_type_names_the_entries_each_policy_accepts() {
        // ast-grep-ignore: rust/buck2-no-starlark-module
        Module::with_temp_heap(|module| {
            let value = to_value(&module, &GlobalsBuilder::standard().build(), "[1]");
            let incoming = VisibilityAttrType
                .coerce_item(AttrIsConfigurable::No, &coercion_ctx(), value)
                .unwrap_err();
            assert_eq!(
                incoming.to_string(),
                "Visibility must be a list of strings, target_name_glob or visibility_group values, got `1`",
            );
            let outgoing = WithinViewAttrType
                .coerce_item(AttrIsConfigurable::No, &coercion_ctx(), value)
                .unwrap_err();
            assert_eq!(
                outgoing.to_string(),
                "Visibility must be a list of strings or target_name_glob values, got `1`",
            );
        });
    }
}
