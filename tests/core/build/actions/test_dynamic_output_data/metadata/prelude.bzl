# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

def _tree(ctx):
    tool = ctx.actions.write("tool", "hello", is_executable = True)
    tree = ctx.actions.copied_dir("tree", {"bin/tool": tool}, has_content_based_path = False)
    return [DefaultInfo(default_output = tree)]

tree = rule(impl = _tree, attrs = {})

def _describe_impl(actions, inputs: dict[str, ArtifactMetadata], output: OutputArtifact, readable: ArtifactValue | None):
    if readable != None and readable.read_string() != "config":
        fail("Expected to read the shared config")
    actions.write_json(
        output,
        {
            name: {
                "digest": m.digest,
                "exec": m.is_executable,
                "hash": m.hash,
                "kind": m.kind,
                "size": m.size,
            }
            for name, m in inputs.items()
        },
    )
    return []

_describe = dynamic_actions(
    impl = _describe_impl,
    attrs = {
        "inputs": dynattrs.dict(str, dynattrs.artifact_metadata()),
        "output": dynattrs.output(),
        "readable": dynattrs.option(dynattrs.artifact_value()),
    },
)

def _manifest(ctx):
    tree = ctx.attrs.tree[DefaultInfo].default_outputs[0]
    source = ctx.attrs.source
    if ctx.attrs.symlink:
        source = ctx.actions.symlink_file("link", source)
    inputs = {"source": source, "tool": tree.project("bin/tool"), "tree": tree}
    if ctx.attrs.mixed:
        inputs["config"] = ctx.actions.write("config.txt", "config", has_content_based_path = False)
    result = ctx.actions.declare_output("manifest.json", has_content_based_path = False)
    ctx.actions.dynamic_output_new(
        _describe(
            inputs = inputs,
            readable = inputs.get("config"),
            output = result.as_output(),
        )
    )
    return [DefaultInfo(default_output = result)]

manifest = rule(
    impl = _manifest,
    attrs = {
        "mixed": attrs.bool(default = False),
        "source": attrs.source(),
        "symlink": attrs.bool(default = False),
        "tree": attrs.dep(),
    },
)
