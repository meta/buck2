# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

def _copy_impl(ctx):
    out = ctx.actions.declare_output("out", has_content_based_path = False)
    ctx.actions.run(
        cmd_args(
            ["fbpython", ctx.attrs.script, ctx.attrs.src, out.as_output()],
            hidden = ctx.attrs.unused,
        ),
        category = "copy",
    )
    return [DefaultInfo(out)]

# Copies `src`. A change to an `unused` file runs the copy again, to the same output.
copy = rule(
    impl = _copy_impl,
    attrs = {
        "script": attrs.source(),
        "src": attrs.source(),
        "unused": attrs.list(attrs.source(), default = []),
    },
)

def _digest_config_impl(ctx):
    config = ctx.actions.digest_config()
    out = ctx.actions.write_json(
        "digest_config.json",
        {
            "allows_blake3": config.allows_blake3(),
            "allows_blake3_keyed": config.allows_blake3_keyed(),
            "allows_sha1": config.allows_sha1(),
            "allows_sha256": config.allows_sha256(),
            "display": str(config),
        },
        has_content_based_path = False,
    )
    return [DefaultInfo(out)]

digest_config = rule(impl = _digest_config_impl, attrs = {})

def _content_based_impl(ctx):
    written = ctx.actions.write("written", ctx.attrs.content, has_content_based_path = True)
    copied = ctx.actions.declare_output("copied", has_content_based_path = True)
    ctx.actions.run(
        ["fbpython", ctx.attrs.script, written, copied.as_output()],
        category = "copy",
    )
    return [DefaultInfo(copied)]

# Writes `content` to an output with a content-based path, and copies that to another.
content_based = rule(
    impl = _content_based_impl,
    attrs = {
        "content": attrs.string(),
        "script": attrs.source(),
    },
)

def _metadata_impl(ctx):
    out = ctx.actions.declare_output("out.json", has_content_based_path = False)
    ctx.actions.run(
        cmd_args(
            ["fbpython", ctx.attrs.script, out.as_output()],
            hidden = ctx.attrs.inputs,
        ),
        category = "copy_metadata",
        metadata_env_var = "METADATA",
        metadata_path = "metadata.json",
    )
    return [DefaultInfo(out)]

# The action metadata buck2 gives an action whose inputs are `inputs`: their digests.
metadata = rule(
    impl = _metadata_impl,
    attrs = {
        "inputs": attrs.list(attrs.source()),
        "script": attrs.source(),
    },
)

def _tree_impl(ctx):
    out = ctx.actions.declare_output("tree", dir = True, has_content_based_path = False)
    ctx.actions.run(
        ["fbpython", ctx.attrs.script, ctx.attrs.src, ctx.attrs.constant, out.as_output()],
        category = "make_tree",
    )
    return [DefaultInfo(out)]

# A directory with a copy of `src` as `a` and one of `constant` as `sub/b`.
tree = rule(
    impl = _tree_impl,
    attrs = {
        "constant": attrs.source(),
        "script": attrs.source(),
        "src": attrs.source(),
    },
)

def _incremental_impl(ctx):
    out = ctx.actions.declare_output("out", has_content_based_path = False)
    ctx.actions.run(
        cmd_args(
            ["fbpython", ctx.attrs.script, out.as_output()],
            hidden = ctx.attrs.invalidate,
        ),
        category = "append",
        no_outputs_cleanup = True,
    )
    return [DefaultInfo(out)]

# Adds a line to its output each time it runs, when buck2 leaves it the output of its last run.
# A change to an `invalidate` file runs it again.
incremental = rule(
    impl = _incremental_impl,
    attrs = {
        "invalidate": attrs.list(attrs.source()),
        "script": attrs.source(),
    },
)

def _dep_file_impl(ctx):
    tag = ctx.actions.artifact_tag()
    dep_file = ctx.actions.declare_output("dep_file", has_content_based_path = False)
    out = ctx.actions.declare_output("out", has_content_based_path = False)
    ctx.actions.run(
        cmd_args(
            [
                "fbpython",
                ctx.attrs.script,
                tag.tag_artifacts(dep_file.as_output()),
                out.as_output(),
                tag.tag_artifacts(ctx.attrs.used),
            ],
            hidden = tag.tag_artifacts(ctx.attrs.unused),
        ),
        category = "copy_used",
        dep_files = {"used": tag},
    )
    return [DefaultInfo(out)]

# Copies `used`, and says in a dep file that it did not read `unused`.
dep_file = rule(
    impl = _dep_file_impl,
    attrs = {
        "script": attrs.source(),
        "unused": attrs.source(),
        "used": attrs.source(),
    },
)

def _check_impl(ctx):
    return [
        DefaultInfo(),
        ExternalRunnerTestInfo(
            type = "custom",
            command = ["fbpython", ctx.attrs.script, ctx.attrs.src, ctx.attrs.expected],
        ),
    ]

# A test that passes when `src` holds `expected` and nothing but white space around it.
check = rule(
    impl = _check_impl,
    attrs = {
        "expected": attrs.string(),
        "script": attrs.source(),
        "src": attrs.source(),
    },
)

def _local_impl(ctx):
    configuration = ConfigurationInfo(constraints = {}, values = {})
    platform = ExecutionPlatformInfo(
        label = ctx.label.raw_target(),
        configuration = configuration,
        executor_config = CommandExecutorConfig(local_enabled = True, remote_enabled = False),
    )
    return [
        DefaultInfo(),
        configuration,
        platform,
        ExecutionPlatformRegistrationInfo(platforms = [platform]),
    ]

# Every action runs locally, in Meta's build too.
local = rule(impl = _local_impl, attrs = {})
