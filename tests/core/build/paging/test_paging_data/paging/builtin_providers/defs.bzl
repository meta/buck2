# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

def _transition(platform):
    return platform

def _parse_test_listing(_listing):
    return []

def _parse_test_result(_name, _output, _exit_code):
    return []

def _none_fields_impl(ctx):
    # Every optional field of these builtin providers is left out, so it holds `None`.
    return [
        DefaultInfo(),
        ConstraintSettingInfo(label = ctx.label.raw_target()),
        ExternalRunnerTestInfo(type = "custom"),
        InternalRunnerTestInfo("custom", _parse_test_listing, _parse_test_result, ["list"]),
        LocalResourceInfo(setup = "setup", resource_env_vars = {"RESOURCE": "key"}),
        TransitionInfo(impl = _transition),
        WorkerInfo(exe = "worker"),
        WorkerRunInfo(exe = "run"),
    ]

none_fields = rule(impl = _none_fields_impl, attrs = {})
