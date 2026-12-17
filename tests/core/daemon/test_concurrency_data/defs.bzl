# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

def _test_impl(ctx: AnalysisContext) -> list[Provider]:
    out = ctx.actions.declare_output("out", has_content_based_path = False)
    ctx.actions.run(
        [
            "fbpython",
            "-c",
            "import pathlib, socket, sys\nwith socket.create_connection(('127.0.0.1', int(sys.argv[1]))) as gate:\n    gate.sendall(b'long_running_target\\n')\n    gate.recv(1)\npathlib.Path(sys.argv[2]).touch()",
            ctx.attrs.port,
            out.as_output(),
        ],
        category = "test",
        identifier = "id",
        local_only = True,
    )
    return [DefaultInfo(out)]

test = rule(
    impl = _test_impl,
    attrs = {"port": attrs.string()},
)

def _short_test_impl(ctx: AnalysisContext) -> list[Provider]:
    out = ctx.actions.write("out", "done", has_content_based_path = False)
    return [DefaultInfo(out)]

short_test = rule(
    impl = _short_test_impl,
    attrs = {},
)
