# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

def _test_case(ctx):
    return [
        DefaultInfo(default_output = ctx.actions.write("output", "built")),
        ExternalRunnerTestInfo(
            command = ["fbpython", "-c", "raise SystemExit({})".format(ctx.attrs.exit_code)],
            type = "custom",
        ),
    ]

test_case = rule(impl = _test_case, attrs = {"exit_code": attrs.int()})

def _internal_build_only_test(ctx):
    return [
        DefaultInfo(default_output = ctx.actions.write("output", "built")),
        InternalRunnerTestInfo(
            type = "custom",
            listing_command = ["fbpython", "-c", ""],
            command = ["fbpython", "-c", "raise SystemExit(1)"],
            parse_test_listing = lambda _stdout: [{"filter": "case", "name": "case"}],
            parse_test_result = lambda _stdout, _stderr, _exit_code: [{"name": "case", "status": "FAIL"}],
        ),
    ]

internal_build_only_test = rule(impl = _internal_build_only_test, attrs = {})

def _non_test(ctx):
    return [
        DefaultInfo(default_output = ctx.actions.write("default_output", "built")),
        RunInfo(args = cmd_args(ctx.actions.write("run_output", "built"))),
    ]

non_test = rule(impl = _non_test, attrs = {})
