# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# The marker files are in `buck-out`, where a test can put them without changing the project.
_COPY_WHEN_RELEASED = """
import os, sys, time
name = sys.argv[3]
open("buck-out/started-" + name, "wb").close()
while not os.path.exists("buck-out/release-" + name):
    time.sleep(0.01)
open(sys.argv[2], "wb").write(open(sys.argv[1], "rb").read())
"""

def _held_copy_impl(ctx):
    # The action says it has started and then waits to be released, so that a test can act
    # while the command that runs it is still running.
    out = ctx.actions.declare_output("out.txt", has_content_based_path = False)
    ctx.actions.run(
        ["python3", "-c", _COPY_WHEN_RELEASED, ctx.attrs.src, out.as_output(), ctx.label.name],
        category = "held_copy",
        # The marker files are on this host.
        local_only = True,
    )
    return [DefaultInfo(default_output = out)]

held_copy = rule(
    impl = _held_copy_impl,
    attrs = {
        "src": attrs.source(),
    },
)
