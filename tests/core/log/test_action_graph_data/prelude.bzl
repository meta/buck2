# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

def _write(ctx):
    return [DefaultInfo(default_output = ctx.actions.write("a.txt", "a"))]

write = rule(impl = _write, attrs = {})

def _copy(ctx):
    src = ctx.attrs.src[DefaultInfo].default_outputs[0]
    return [DefaultInfo(default_output = ctx.actions.copy_file("b.txt", src))]

copy = rule(impl = _copy, attrs = {"src": attrs.dep()})

def _fail(ctx):
    out = ctx.actions.declare_output("never")
    ctx.actions.run(cmd_args(["sh", "-c", "exit 1", out.as_output()]), category = "fail", local_only = True)
    return [DefaultInfo(default_output = out)]

fail = rule(impl = _fail, attrs = {})

FilesInfo = provider(fields = ["files"])

Files = transitive_set(args_projections = {"paths": lambda value: value})

def _leaf(ctx):
    out = ctx.actions.write(ctx.label.name + ".txt", ctx.label.name)
    children = [dep[FilesInfo].files for dep in ctx.attrs.deps]
    return [
        DefaultInfo(default_output = out),
        FilesInfo(files = ctx.actions.tset(Files, value = out, children = children)),
    ]

leaf = rule(impl = _leaf, attrs = {"deps": attrs.list(attrs.dep(), default = [])})

def _src_leaf(ctx):
    out = ctx.actions.declare_output(ctx.label.name + ".txt")
    ctx.actions.run(cmd_args(["cp", ctx.attrs.src, out.as_output()]), category = "src_leaf", local_only = True)
    return [
        DefaultInfo(default_output = out),
        FilesInfo(files = ctx.actions.tset(Files, value = out)),
    ]

src_leaf = rule(impl = _src_leaf, attrs = {"src": attrs.source()})

def _consume(ctx):
    out = ctx.actions.declare_output("all.txt")
    files = ctx.attrs.dep[FilesInfo].files.project_as_args("paths")
    ctx.actions.run(
        cmd_args(["sh", "-c", 'cat "$@" > "$0"', out.as_output(), files]),
        category = "consume",
        local_only = True,
    )
    return [DefaultInfo(default_output = out)]

consume = rule(impl = _consume, attrs = {"dep": attrs.dep()})

def _dyn_f_impl(actions: AnalysisActions, src: ArtifactValue, out: OutputArtifact):
    actions.write(out, src.read_string())
    return []

_dyn_f = dynamic_actions(
    impl = _dyn_f_impl,
    attrs = {
        "out": dynattrs.output(),
        "src": dynattrs.artifact_value(),
    },
)

def _dyn(ctx):
    src = ctx.actions.write("dyn_input", "42")
    out = ctx.actions.declare_output("dyn_output")
    ctx.actions.dynamic_output_new(_dyn_f(src = src, out = out.as_output()))
    return [DefaultInfo(default_output = out)]

dyn = rule(impl = _dyn, attrs = {})

def _dyn_constant(ctx):
    # The lambda reads the output of `dep`, which a source edit can re-run without changing.
    src = ctx.attrs.dep[DefaultInfo].default_outputs[0]
    out = ctx.actions.declare_output("dyn_constant_output")
    ctx.actions.dynamic_output_new(_dyn_f(src = src, out = out.as_output()))
    return [DefaultInfo(default_output = out)]

dyn_constant = rule(impl = _dyn_constant, attrs = {"dep": attrs.dep()})

ValueInfo = provider(fields = ["text"])

def _read_value_impl(actions: AnalysisActions, src: ArtifactValue) -> list[Provider]:
    _ignore = (actions,)  # buildifier: disable=unused-variable
    return [ValueInfo(text = src.read_string())]

_read_value = dynamic_actions(
    impl = _read_value_impl,
    attrs = {"src": dynattrs.artifact_value()},
)

def _write_value_impl(actions: AnalysisActions, out: OutputArtifact, value: ResolvedDynamicValue) -> list[Provider]:
    actions.write(out, value.providers[ValueInfo].text)
    return []

_write_value = dynamic_actions(
    impl = _write_value_impl,
    attrs = {
        "out": dynattrs.output(),
        "value": dynattrs.dynamic_value(),
    },
)

def _dyn_value(ctx):
    src = ctx.actions.write("value_input", "7")
    value = ctx.actions.dynamic_output_new(_read_value(src = src))
    out = ctx.actions.declare_output("value_output")
    ctx.actions.dynamic_output_new(_write_value(out = out.as_output(), value = value))
    return [DefaultInfo(default_output = out)]

dyn_value = rule(impl = _dyn_value, attrs = {})

def _outer_impl(actions: AnalysisActions, src: ArtifactValue, out: OutputArtifact) -> list[Provider]:
    mid = actions.write("nested_mid", src.read_string())
    inner = actions.declare_output("nested_inner")
    actions.dynamic_output_new(_dyn_f(src = mid, out = inner.as_output()))
    actions.copy_file(out, inner)
    return []

_outer = dynamic_actions(
    impl = _outer_impl,
    attrs = {
        "out": dynattrs.output(),
        "src": dynattrs.artifact_value(),
    },
)

def _dyn_nested(ctx):
    src = ctx.actions.write("nested_input", "9")
    out = ctx.actions.declare_output("nested_output")
    ctx.actions.dynamic_output_new(_outer(src = src, out = out.as_output()))
    return [DefaultInfo(default_output = out)]

dyn_nested = rule(impl = _dyn_nested, attrs = {})

def _constant(ctx):
    # Reads `src` but writes the same bytes whatever it holds: editing `src` re-runs this action
    # without changing its output, so what consumes the output is reused.
    out = ctx.actions.declare_output("constant.txt")
    ctx.actions.run(
        cmd_args(["sh", "-c", 'echo constant > "$0"', out.as_output(), ctx.attrs.src]),
        category = "constant",
        local_only = True,
    )
    return [DefaultInfo(default_output = out)]

constant = rule(impl = _constant, attrs = {"src": attrs.source()})

def _pass_on(ctx):
    src = ctx.attrs.dep[DefaultInfo].default_outputs[0]
    out = ctx.actions.declare_output("passed.txt")
    ctx.actions.run(cmd_args(["cp", src, out.as_output()]), category = "pass_on", local_only = True)
    return [DefaultInfo(default_output = out)]

pass_on = rule(impl = _pass_on, attrs = {"dep": attrs.dep()})

def _join(ctx):
    out = ctx.actions.declare_output("joined.txt")
    inputs = [dep[DefaultInfo].default_outputs[0] for dep in ctx.attrs.deps] + [ctx.attrs.src]
    ctx.actions.run(
        cmd_args(["sh", "-c", 'cat "$@" > "$0"', out.as_output(), inputs]),
        category = "join",
        local_only = True,
    )
    return [DefaultInfo(default_output = out)]

join = rule(impl = _join, attrs = {"deps": attrs.list(attrs.dep()), "src": attrs.source()})

def _constant_in_dyn_f_impl(actions: AnalysisActions, src: Artifact, out: OutputArtifact):
    actions.run(
        cmd_args(["sh", "-c", 'echo constant > "$0"', out, src]),
        category = "constant_in_dyn",
        local_only = True,
    )
    return []

_constant_in_dyn_f = dynamic_actions(
    impl = _constant_in_dyn_f_impl,
    attrs = {
        "out": dynattrs.output(),
        "src": dynattrs.value(Artifact),
    },
)

def _constant_in_dyn(ctx):
    # As `constant`, with the action bound inside a dynamic output: editing `src` re-runs it
    # without changing its output, so what consumes the output is reused.
    out = ctx.actions.declare_output("constant_in_dyn.txt")
    ctx.actions.dynamic_output_new(_constant_in_dyn_f(src = ctx.attrs.src, out = out.as_output()))
    return [DefaultInfo(default_output = out)]

constant_in_dyn = rule(impl = _constant_in_dyn, attrs = {"src": attrs.source()})

def _two_in_dyn_f_impl(actions: AnalysisActions, src: Artifact, first: OutputArtifact, second: OutputArtifact):
    actions.run(
        cmd_args(["sh", "-c", 'cp "$2" "$0" && cp "$2" "$1"', first, second, src]),
        category = "two_in_dyn",
        local_only = True,
    )
    return []

_two_in_dyn_f = dynamic_actions(
    impl = _two_in_dyn_f_impl,
    attrs = {
        "first": dynattrs.output(),
        "second": dynattrs.output(),
        "src": dynattrs.value(Artifact),
    },
)

def _two_in_dyn(ctx):
    # One action bound inside a dynamic output writes both outputs, so the keys of both declared
    # outputs stand for that one action.
    src = ctx.attrs.dep[DefaultInfo].default_outputs[0]
    first = ctx.actions.declare_output("first.txt")
    second = ctx.actions.declare_output("second.txt")
    ctx.actions.dynamic_output_new(_two_in_dyn_f(src = src, first = first.as_output(), second = second.as_output()))
    return [DefaultInfo(default_outputs = [first, second])]

two_in_dyn = rule(impl = _two_in_dyn, attrs = {"dep": attrs.dep()})

def _join_outputs(ctx):
    out = ctx.actions.declare_output("joined_outputs.txt")
    inputs = ctx.attrs.dep[DefaultInfo].default_outputs + [ctx.attrs.src]
    ctx.actions.run(
        cmd_args(["sh", "-c", 'cat "$@" > "$0"', out.as_output(), inputs]),
        category = "join_outputs",
        local_only = True,
    )
    return [DefaultInfo(default_output = out)]

join_outputs = rule(impl = _join_outputs, attrs = {"dep": attrs.dep(), "src": attrs.source()})

def _src_files(ctx):
    # A tset that holds a source file: nothing below it is ever built.
    return [
        DefaultInfo(),
        FilesInfo(files = ctx.actions.tset(Files, value = ctx.attrs.src)),
    ]

src_files = rule(impl = _src_files, attrs = {"src": attrs.source()})
