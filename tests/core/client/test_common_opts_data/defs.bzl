# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

def _local_action_impl(ctx: AnalysisContext) -> list[Provider]:
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.run(
        [
            "fbpython",
            "-c",
            "import pathlib, sys; pathlib.Path(sys.argv[1]).write_text('ok')",
            out.as_output(),
        ],
        category = "local_action",
        local_only = True,
    )
    return [DefaultInfo(default_output = out)]

local_action = rule(impl = _local_action_impl, attrs = {})
