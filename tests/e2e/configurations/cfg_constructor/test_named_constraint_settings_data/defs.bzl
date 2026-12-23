# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//cfg/modifier:cfg_constructor.bzl", "cfg_constructor_post_constraint_analysis", "cfg_constructor_pre_constraint_analysis")
load("@prelude//cfg/modifier:common.bzl", "MODIFIER_METADATA_KEY")
load("@prelude//cfg/modifier:name.bzl", "cfg_name")

def init_cfg_constructor():
    settings = [
        "//:build_mode",
        "root//:os",
    ]
    if read_root_config("testing", "duplicate_named_setting", None):
        settings.append("root//:build_mode")
    set_cfg_constructor(
        aliases = struct(),
        extra_data = struct(),
        key = MODIFIER_METADATA_KEY,
        named_constraint_settings = settings,
        stage0 = cfg_constructor_pre_constraint_analysis,
        stage1 = cfg_constructor_post_constraint_analysis,
    )

def _release_impl(platform: PlatformInfo, refs: struct) -> PlatformInfo:
    constraints = dict(platform.configuration.constraints)
    for ref in [refs.release, refs.plumbing_on]:
        value = ref[ConstraintValueInfo]
        constraints[value.setting.label] = value
    cfg = ConfigurationInfo(constraints = constraints, values = {})
    return PlatformInfo(label = cfg_name(cfg), configuration = cfg)

_release = transition(
    impl = _release_impl,
    refs = {
        "plumbing_on": "root//:plumbing[on]",
        "release": "root//:build_mode[release]",
    },
)

def _impl(_ctx):
    return [DefaultInfo()]

test_rule = rule(impl = _impl, attrs = {})

parent_rule = rule(
    impl = _impl,
    attrs = {
        "dep": attrs.transition_dep(cfg = _release),
    },
)
