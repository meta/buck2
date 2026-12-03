# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//rust:rust_toolchain.bzl", "PanicRuntime", "RustToolchainInfo")
load("@prelude//toolchains/rust:rustup.bzl", _rustup_rust_toolchain = "rustup_rust_toolchain")
load(
    "@prelude//toolchains/rust:sysroot.bzl",
    "PrebuiltRustCompilerInfo",
    "prebuilt_sysroot_attrs",
    "prebuilt_sysroot_providers",
    "prebuilt_sysroot_rust_toolchain",
)
load("@prelude//toolchains/rust:triple.bzl", "DEFAULT_TARGET_TRIPLE")

rustup_rust_toolchain = _rustup_rust_toolchain

def _system_rust_toolchain_impl(ctx):
    return [
        DefaultInfo(),
        RustToolchainInfo(
            allow_lints = ctx.attrs.allow_lints,
            clippy_driver = RunInfo(args = ["clippy-driver"]),
            clippy_toml = ctx.attrs.clippy_toml[DefaultInfo].default_outputs[0] if ctx.attrs.clippy_toml else None,
            compiler = RunInfo(args = ["rustc"]),
            default_edition = ctx.attrs.default_edition,
            panic_runtime = PanicRuntime("unwind"),
            deny_lints = ctx.attrs.deny_lints,
            doctests = ctx.attrs.doctests,
            nightly_features = ctx.attrs.nightly_features,
            report_unused_deps = ctx.attrs.report_unused_deps,
            rustc_binary_flags = ctx.attrs.rustc_binary_flags,
            rustc_flags = ctx.attrs.rustc_flags,
            rustc_target_triple = ctx.attrs.target_triple,
            rustc_test_flags = ctx.attrs.rustc_test_flags,
            rustdoc = RunInfo(args = ["rustdoc"]),
            rustdoc_flags = ctx.attrs.rustdoc_flags,
            warn_lints = ctx.attrs.warn_lints,
        ),
    ]

_system_rust_toolchain = rule(
    impl = _system_rust_toolchain_impl,
    attrs = {
        "allow_lints": attrs.list(attrs.string(), default = []),
        "clippy_toml": attrs.option(attrs.dep(providers = [DefaultInfo]), default = None),
        "default_edition": attrs.option(attrs.string(), default = None),
        "deny_lints": attrs.list(attrs.string(), default = []),
        "doctests": attrs.bool(default = False),
        "nightly_features": attrs.bool(default = True),
        "report_unused_deps": attrs.bool(default = False),
        "rustc_binary_flags": attrs.list(attrs.arg(), default = []),
        "rustc_flags": attrs.list(attrs.arg(), default = []),
        "rustc_test_flags": attrs.list(attrs.arg(), default = []),
        "rustdoc_flags": attrs.list(attrs.arg(), default = []),
        "target_triple": attrs.string(default = DEFAULT_TARGET_TRIPLE),
        "warn_lints": attrs.list(attrs.string(), default = []),
    },
    is_toolchain_rule = True,
)

def _system_compiler_impl(_ctx):
    return [
        DefaultInfo(),
        PrebuiltRustCompilerInfo(
            clippy_driver = RunInfo(args = ["clippy-driver"]),
            local_only = True,
            rustc = RunInfo(args = ["rustc"]),
            rustdoc = RunInfo(args = ["rustdoc"]),
        ),
    ]

_system_compiler = rule(
    impl = _system_compiler_impl,
    attrs = {},
)

def _system_sysroot_impl(ctx):
    dist = ctx.actions.declare_output("sysroot", dir = True)
    ctx.actions.run(
        cmd_args(
            ctx.attrs._prebuilt_sysroot_tool[RunInfo],
            "copy-sysroot",
            "--triple",
            ctx.attrs.triple,
            "--out",
            dist.as_output(),
            "--",
            ctx.attrs.compiler[PrebuiltRustCompilerInfo].rustc,
        ),
        category = "rust_system_sysroot",
        # The sysroot is that of the `rustc` on this machine's PATH, which
        # nothing in the action's inputs identifies.
        local_only = True,
        allow_cache_upload = False,
    )
    return prebuilt_sysroot_providers(ctx, dist)

_system_sysroot = rule(
    impl = _system_sysroot_impl,
    attrs = prebuilt_sysroot_attrs,
)

def system_rust_toolchain(name: str, advanced_unstable_linking: bool = False, **kwargs):
    """A Rust toolchain running the `rustc`, `rustdoc` and `clippy-driver` on PATH.

    With `advanced_unstable_linking`, the standard library comes from the
    sysroot of that `rustc` (`rustc --print sysroot`, so with rustup, the one
    of the toolchain rustup picks for the project root), copied into buck-out
    the first time it is needed. It must have the standard library for
    `target_triple`. Nothing tells buck2 when that `rustc` changes, so
    after updating it, `buck2 clean` to copy its standard library again.

    `panic_runtime` (default `"unwind"`) is only supported with
    `advanced_unstable_linking`.
    """
    if not advanced_unstable_linking:
        _system_rust_toolchain(name = name, **kwargs)
        return

    if kwargs.pop("nightly_features", True) == False:
        fail("`advanced_unstable_linking` needs `nightly_features`")
    compiler = ":{}-rustc".format(name)
    sysroot = ":{}-sysroot".format(name)
    _system_compiler(name = compiler[1:])
    _system_sysroot(
        name = sysroot[1:],
        compiler = compiler,
        triple = kwargs.pop("target_triple", DEFAULT_TARGET_TRIPLE),
    )
    prebuilt_sysroot_rust_toolchain(name = name, compiler = compiler, sysroot = sysroot, **kwargs)
