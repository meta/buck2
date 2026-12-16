# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

def _file(value):
    return value

FileSet = transitive_set(args_projections = {"files": _file})

FileSetInfo = provider(fields = ["files"])

# The files are written as bytes so that they hold the same on every platform.
_WRITE_BOTH = """
import sys
src, kept, copied, name = sys.argv[1:]
open(kept, "wb").write(name.encode() + b"\\n")
open(copied, "wb").write(open(src, "rb").read())
"""

def _file_set_node_impl(ctx):
    # One action with two outputs: `copied.txt` holds what `src` does, and `kept.txt`
    # stays as it is when `src` changes. A change to `src` therefore changes what the
    # action gives, but not a set that holds only `kept.txt`.
    kept = ctx.actions.declare_output("kept.txt", has_content_based_path = False)
    copied = ctx.actions.declare_output("copied.txt", has_content_based_path = False)
    ctx.actions.run(
        [
            "fbpython",
            "-c",
            _WRITE_BOTH,
            ctx.attrs.src,
            kept.as_output(),
            copied.as_output(),
            ctx.label.name,
        ],
        category = "write_both",
        identifier = ctx.label.name,
    )
    files = ctx.actions.tset(
        FileSet,
        value = copied if ctx.attrs.holds_copy else kept,
        children = [dep[FileSetInfo].files for dep in ctx.attrs.deps],
    )
    return [DefaultInfo(), FileSetInfo(files = files)]

file_set_node = rule(
    impl = _file_set_node_impl,
    attrs = {
        "deps": attrs.list(attrs.dep(providers = [FileSetInfo]), default = []),
        "holds_copy": attrs.bool(default = False),
        "src": attrs.source(),
    },
)

_CONCATENATE = """
import sys
open(sys.argv[1], "wb").write(b"".join(open(file, "rb").read() for file in sys.argv[2:]))
"""

def _file_set_user_impl(ctx):
    out = ctx.actions.declare_output("out.txt", has_content_based_path = False)
    ctx.actions.run(
        [
            "fbpython",
            "-c",
            _CONCATENATE,
            out.as_output(),
            ctx.attrs.dep[FileSetInfo].files.project_as_args("files"),
        ],
        category = "concatenate",
        identifier = ctx.label.name,
    )
    return [DefaultInfo(default_output = out)]

file_set_user = rule(
    impl = _file_set_user_impl,
    attrs = {
        "dep": attrs.dep(providers = [FileSetInfo]),
    },
)
