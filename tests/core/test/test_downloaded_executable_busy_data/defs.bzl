# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

_DIGEST = read_config("test", "digest", "da39a3ee5e6b4b0d3255bfef95601890afd80709:0")

def _run_downloaded(ctx):
    tool = ctx.actions.declare_output("tool", has_content_based_path = False)
    ctx.actions.cas_artifact(
        tool.as_output(),
        _DIGEST,
        "buck2-testing",
        expires_after_timestamp = 0,
        is_executable = True,
        has_content_based_path = False,
    )
    out = ctx.actions.declare_output("out", has_content_based_path = False)
    # The downloaded file is the program, so the spawn itself is what a
    # writer inherited by another child can keep from starting.
    ctx.actions.run(
        [tool, ctx.attrs.src, out.as_output()],
        category = "run_downloaded",
        local_only = True,
    )
    return [
        DefaultInfo(default_output = out),
        ExternalRunnerTestInfo(
            # The test takes `out`, so buck2 builds it before running the test.
            command = ["fbpython", "-c", "", out],
            type = "custom",
            default_executor = CommandExecutorConfig(local_enabled = True, remote_enabled = False),
        ),
    ]

run_downloaded = rule(impl = _run_downloaded, attrs = {"src": attrs.source()})

def _ok(_ctx):
    return [
        DefaultInfo(),
        ExternalRunnerTestInfo(
            command = ["fbpython", "-c", ""],
            type = "custom",
        ),
    ]

ok_test = rule(impl = _ok, attrs = {})
