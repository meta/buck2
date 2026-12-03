# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# The executor of the Linux RE platform; the "before" test rule hand-writes the same config.
REMOTE_EXECUTOR = CommandExecutorConfig(
    local_enabled = False,
    remote_enabled = True,
    remote_execution_properties = {
        "platform": "linux-remote-execution",
    },
    remote_execution_use_case = "buck2-testing",
)

def _constraint_setting(ctx):
    return [DefaultInfo(), ConstraintSettingInfo(label = ctx.label.raw_target())]

constraint_setting = rule(
    impl = _constraint_setting,
    attrs = {},
)

def _constraint_value(ctx):
    value = ConstraintValueInfo(
        setting = ctx.attrs.setting[ConstraintSettingInfo],
        label = ctx.label.raw_target(),
    )
    return [
        DefaultInfo(),
        value,
        ConfigurationInfo(constraints = {value.setting.label: value}, values = {}),
    ]

constraint_value = rule(
    impl = _constraint_value,
    attrs = {"setting": attrs.dep(providers = [ConstraintSettingInfo])},
)

def _platform(ctx):
    cfg = ctx.attrs.constraint[ConfigurationInfo]
    return [
        DefaultInfo(),
        ExecutionPlatformInfo(
            label = ctx.label.raw_target(),
            configuration = cfg,
            executor_config = REMOTE_EXECUTOR
            if ctx.attrs.remote
            else CommandExecutorConfig(
                local_enabled = True,
                remote_enabled = False,
            ),
        ),
        PlatformInfo(label = str(ctx.label.raw_target()), configuration = cfg),
    ]

platform = rule(
    impl = _platform,
    attrs = {
        "constraint": attrs.dep(providers = [ConfigurationInfo]),
        "remote": attrs.bool(default = False),
    },
)

def _platforms(ctx):
    return [
        DefaultInfo(),
        ExecutionPlatformRegistrationInfo(
            platforms = [x[ExecutionPlatformInfo] for x in ctx.attrs.platforms],
        ),
    ]

platforms = rule(
    impl = _platforms,
    attrs = {"platforms": attrs.list(attrs.dep(providers = [ExecutionPlatformInfo]))},
)
