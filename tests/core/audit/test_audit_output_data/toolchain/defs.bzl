# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

def _toolchain_impl(ctx):
    return [DefaultInfo(default_output = ctx.actions.write("tool.txt", "abcd", has_content_based_path = False))]

toolchain = rule(
    impl = _toolchain_impl,
    attrs = {},
    is_toolchain_rule = True,
)

def _uses_toolchain_impl(ctx):
    return [DefaultInfo(default_outputs = ctx.attrs.toolchain[DefaultInfo].default_outputs)]

# Its default output is the one of its toolchain.
uses_toolchain = rule(
    impl = _uses_toolchain_impl,
    attrs = {
        "toolchain": attrs.toolchain_dep(),
    },
)

def _execution_platforms_with_fallback_impl(ctx):
    return [
        DefaultInfo(),
        ExecutionPlatformRegistrationInfo(
            platforms = [p[ExecutionPlatformInfo] for p in ctx.attrs.platforms],
            fallback = ctx.attrs.fallback[ExecutionPlatformInfo],
        ),
    ]

execution_platforms_with_fallback = rule(
    impl = _execution_platforms_with_fallback_impl,
    attrs = {
        "fallback": attrs.dep(providers = [ExecutionPlatformInfo]),
        "platforms": attrs.list(attrs.dep(providers = [ExecutionPlatformInfo])),
    },
)
