# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# Keeps the slow action out of the action cache, where a hit would skip the sleep.
_SEED = read_config("test", "seed", "")

def _ends_run_early(_ctx):
    return [
        DefaultInfo(),
        ExternalRunnerTestInfo(
            type = "custom",
            command = ["fbpython", "-c", ""],
            # The test only runs locally and its executor is remote, so buck2 cannot run it. The
            # test runner takes that for an infra error and ends the run.
            default_executor = CommandExecutorConfig(
                local_enabled = False,
                remote_enabled = True,
                remote_execution_properties = {"platform": "linux-remote-execution"},
                remote_execution_use_case = "buck2-testing",
            ),
        ),
    ]

ends_run_early = rule(impl = _ends_run_early, attrs = {})

def _slow_to_build(ctx):
    out = ctx.actions.declare_output("out", has_content_based_path = False)
    ctx.actions.run(
        ["fbpython", "-c", "import sys, time; time.sleep(10); open(sys.argv[1], 'w').close()", out.as_output(), _SEED],
        category = "sleep",
    )
    return [
        DefaultInfo(),
        ExternalRunnerTestInfo(
            type = "custom",
            # The test takes `out`, so the test runner only hears of it once `out` is built.
            command = ["fbpython", "-c", "", out],
            default_executor = CommandExecutorConfig(local_enabled = True, remote_enabled = False),
        ),
    ]

slow_to_build = rule(impl = _slow_to_build, attrs = {})
