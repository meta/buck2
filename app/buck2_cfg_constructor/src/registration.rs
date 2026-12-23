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
use buck2_core::cells::cell_path::CellPath;
use buck2_core::cells::paths::CellRelativePath;
use buck2_core::target::label::label::TargetLabel;
use buck2_interpreter::downstream_crate_starlark_defs::REGISTER_BUCK2_CFG_CONSTRUCTOR_GLOBALS;
use buck2_interpreter::downstream_crate_starlark_defs::REGISTER_BUCK2_CFG_CONSTRUCTOR_INTERNALS;
use buck2_interpreter_for_build::interpreter::build_context::BuildContext;
use buck2_interpreter_for_build::interpreter::build_context::PerFileTypeContext;
use buck2_interpreter_for_build::interpreter::package_file_extra::MAKE_CFG_CONSTRUCTOR;
use buck2_interpreter_for_build::interpreter::package_file_extra::PackageFileExtra;
use buck2_node::cfg_constructor::CfgConstructorImpl;
use buck2_node::cfg_constructor::NamedConstraintSettings;
use buck2_node::metadata::key::MetadataKeyRef;
use dupe::Dupe;
use starlark::any::ProvidesStaticType;
use starlark::environment::GlobalsBuilder;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::Freeze;
use starlark::values::NoSerialize;
use starlark::values::OwnedFrozen;
use starlark::values::StarlarkPagable;
use starlark::values::StarlarkValue;
use starlark::values::Trace;
use starlark::values::Value;
use starlark::values::ValueOf;
use starlark::values::list::AllocList;
use starlark::values::list_or_tuple::StarlarkListOrTuple;
use starlark::values::none::NoneOr;
use starlark::values::none::NoneType;
use starlark::values::starlark_value;
use starlark::values::string::StarlarkStr;

use crate::CfgConstructor;

#[derive(Debug, buck2_error::Error)]
#[buck2(tag = Input)]
enum RegisterCfgConstructorError {
    #[error("`set_cfg_constructor()` can only be called from the repository root `PACKAGE` file")]
    NotPackageRoot,
    #[error("`set_cfg_constructor()` can only be called at most once")]
    AlreadyRegistered,
    #[error("`named_constraint_settings` lists `{0}` more than once")]
    DuplicateNamedConstraintSetting(TargetLabel),
}

/// Value stored in `PackageFileExtra.cfg_constructor` field.
/// Not a real Starlark value.
#[derive(
    Debug,
    derive_more::Display,
    Trace,
    NoSerialize,
    ProvidesStaticType,
    Allocative,
    StarlarkPagable,
    Freeze
)]
#[display("{:?}", self)]
struct StarlarkCfgConstructor<'v> {
    stage0: Value<'v>,
    stage1: Value<'v>,
    key: String,
    aliases: Option<Value<'v>>,
    extra_data: Option<Value<'v>>,
    #[trace(static)]
    #[freeze(identity)]
    #[starlark_pagable(pagable)]
    named_constraint_settings: Option<Arc<Vec<TargetLabel>>>,
}

#[starlark_value(type = "StarlarkCfgConstructor", alloc = complex_and_frozen)]
impl<'v> StarlarkValue<'v> for StarlarkCfgConstructor<'v> {}

fn make_cfg_constructor(
    cfg_constructor: OwnedFrozen<Value<'static>>,
) -> buck2_error::Result<Arc<dyn CfgConstructorImpl>> {
    cfg_constructor.by_ref_with_reconstructor(|value, reconstructor| {
        let starlark = value.downcast_ref_err::<StarlarkCfgConstructor>()?;
        let field = |v| reconstructor.reconstruct::<Value<'static>>(v);
        let cfg_constructor: Arc<dyn CfgConstructorImpl> = Arc::new(CfgConstructor {
            cfg_constructor_pre_constraint_analysis: field(starlark.stage0),
            cfg_constructor_post_constraint_analysis: field(starlark.stage1),
            key: MetadataKeyRef::new(&starlark.key)?.to_owned(),
            aliases: starlark.aliases.map(field),
            extra_data: starlark.extra_data.map(field),
            named_constraint_settings: starlark.named_constraint_settings.dupe(),
        });
        Ok(cfg_constructor)
    })
}

#[starlark_module]
pub(crate) fn register_set_cfg_constructor(globals: &mut GlobalsBuilder) {
    /// Register global cfg constructor.
    ///
    /// This function can only be called from the repository root `PACKAGE` file.
    ///
    /// Parameters:
    ///   * `stage0`: The first cfg constructor that will be invoked before configuration rules are analyzed.
    ///   * `stage1`: The second cfg constructor that will be invoked after configuration rules are analyzed.
    ///   * `key`: The key for cfg modifiers on PACKAGE values and metadata.
    ///   * `aliases`: The aliases map to use for input modifiers.
    ///   * `extra_data`: Some extra data that may be used by `set_cfg_constructor` implementation that is
    ///     custom to our implementation and may not be used in other context like open-source.
    ///   * `named_constraint_settings`: The constraint settings whose values name a
    ///     configuration, in the order they should appear. When it isn't given, the prelude
    ///     keeps its own list.
    fn set_cfg_constructor<'v>(
        #[starlark(require=named)] stage0: Value<'v>,
        #[starlark(require=named)] stage1: Value<'v>,
        #[starlark(require=named)] key: &str,
        #[starlark(require = named, default = NoneType)] aliases: NoneOr<Value<'v>>,
        #[starlark(require = named, default = NoneType)] extra_data: NoneOr<Value<'v>>,
        #[starlark(require = named, default = NoneType)] named_constraint_settings: NoneOr<
            ValueOf<'v, StarlarkListOrTuple<'v, StarlarkStr>>,
        >,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let build_context = BuildContext::from_context(eval)?;
        let ctx = match &build_context.additional {
            PerFileTypeContext::Package(ctx) => ctx,
            _ => {
                return Err(
                    buck2_error::Error::from(RegisterCfgConstructorError::NotPackageRoot).into(),
                );
            }
        };
        if ctx.path.dir()
            != CellPath::new(
                build_context.cell_info.cell_resolver().root_cell(),
                CellRelativePath::empty(),
            )
        {
            return Err(
                buck2_error::Error::from(RegisterCfgConstructorError::NotPackageRoot).into(),
            );
        }
        // Parse here, where the cell aliases of the root `PACKAGE` are in hand, so the
        // settings compare equal to the canonical labels in a configuration.
        let named_constraint_settings = named_constraint_settings
            .into_option()
            .map(|settings| {
                let settings = settings
                    .iter()
                    .map(|setting| {
                        TargetLabel::parse(
                            setting?.as_str(),
                            build_context.cell_name(),
                            build_context.cell_info.cell_resolver(),
                            build_context.cell_info.cell_alias_resolver(),
                        )
                        .map_err(starlark::Error::from)
                    })
                    .collect::<starlark::Result<Vec<_>>>()?;
                for (i, setting) in settings.iter().enumerate() {
                    if settings[..i].contains(setting) {
                        return Err(buck2_error::Error::from(
                            RegisterCfgConstructorError::DuplicateNamedConstraintSetting(
                                setting.dupe(),
                            ),
                        )
                        .into());
                    }
                }
                Ok::<_, starlark::Error>(Arc::new(settings))
            })
            .transpose()?;
        let package_file_extra: &PackageFileExtra = PackageFileExtra::get_or_init(eval)?;
        if package_file_extra.cfg_constructor.get().is_some() {
            return Err(
                buck2_error::Error::from(RegisterCfgConstructorError::AlreadyRegistered).into(),
            );
        }
        package_file_extra.cfg_constructor.get_or_init(|| {
            eval.heap()
                .alloc(StarlarkCfgConstructor {
                    stage0,
                    stage1,
                    key: key.to_owned(),
                    aliases: aliases.into_option(),
                    extra_data: extra_data.into_option(),
                    named_constraint_settings,
                })
                .to_value()
        });
        Ok(NoneType)
    }
}

#[starlark_module]
fn register_cfg_constructor_internals(globals: &mut GlobalsBuilder) {
    /// The project's named constraint settings as canonical labels, or `None` when the
    /// project didn't choose any. Only a cfg constructor and a transition run with these in
    /// hand, so other evaluations also get `None`.
    fn named_constraint_settings<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<AllocList<Vec<String>>>> {
        let settings = eval
            .extra
            .and_then(|extra| extra.downcast_ref::<NamedConstraintSettings>())
            .and_then(|settings| settings.0.as_ref());
        Ok(NoneOr::from_option(settings.map(|settings| {
            AllocList(settings.iter().map(ToString::to_string).collect())
        })))
    }
}

pub(crate) fn init_registration() {
    MAKE_CFG_CONSTRUCTOR.init(make_cfg_constructor);
    REGISTER_BUCK2_CFG_CONSTRUCTOR_GLOBALS.init(register_set_cfg_constructor);
    REGISTER_BUCK2_CFG_CONSTRUCTOR_INTERNALS.init(register_cfg_constructor_internals);
}
