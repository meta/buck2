# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("//config:defs.bzl", "REMOTE_EXECUTOR")

Run = exec_group()

def _tool_impl(ctx):
    script = ctx.actions.write("tool.py", ["import sys", "sys.exit(0)"])
    return [DefaultInfo(default_output = script), RunInfo(args = cmd_args("python3", script))]

tool = rule(impl = _tool_impl, attrs = {})

def _test_info(tool, **kwargs):
    return ExternalRunnerTestInfo(type = "custom", command = [tool[RunInfo]], use_project_relative_paths = True, run_from_project_root = True, **kwargs)

# Picks the machine with a hand-written executor. The target still resolves to the default
# execution platform, so `_tool` is configured for `linux_local` but runs on RE.
override_test = rule(
    impl = lambda ctx: [DefaultInfo(), _test_info(ctx.attrs._tool, default_executor = REMOTE_EXECUTOR)],
    attrs = {"_tool": attrs.exec_dep(default = "//:tool")},
)

# Picks the machine with the `Run` group: `run_on` constrains it to a registered platform, `_tool`
# is configured for that platform, and the test runs with that platform's executor.
group_test = rule(
    impl = lambda ctx: [DefaultInfo(), _test_info(ctx.attrs._tool, exec_group = Run)],
    attrs = {
        "run_on": attrs.exec_compatible_with(exec_group = Run, default = []),
        "_tool": attrs.exec_dep(default = "//:tool", exec_group = Run),
    },
    exec_groups = [Run],
)
