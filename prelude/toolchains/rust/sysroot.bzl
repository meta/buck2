# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//:prelude.bzl", prelude = "native")
load("@prelude//cxx:cxx_context.bzl", "get_cxx_toolchain_info")
load("@prelude//cxx:cxx_toolchain_types.bzl", "LinkerType")
load("@prelude//decls:toolchains_common.bzl", "toolchains_common")
load(
    "@prelude//linking:link_info.bzl",
    "Archive",
    "ArchiveLinkable",
    "LibOutputStyle",
    "LinkInfo",
    "LinkInfos",
    "LinkStrategy",
    "MergedLinkInfo",
    "create_merged_link_info",
)
load(
    "@prelude//linking:linkable_graph.bzl",
    "LinkableGraph",  # @unused Used as a type
    "create_linkable_graph",
    "create_linkable_graph_node",
    "create_linkable_node",
)
load("@prelude//linking:shared_libraries.bzl", "SharedLibraryInfo", "merge_shared_libraries")
load("@prelude//linking:types.bzl", "Linkage")
load("@prelude//rust:build_params.bzl", "MetadataKind")
load("@prelude//rust:crate_name.bzl", "CrateName")
load(
    "@prelude//rust:link_info.bzl",
    "RustGraph",
    "RustGraphNode",
    "RustLinkInfo",
    "RustLinkStrategyInfo",
)
load("@prelude//rust:rust_toolchain.bzl", "PanicRuntime", "RustExplicitSysrootDeps", "RustToolchainInfo")
load("@prelude//third-party:providers.bzl", "third_party_build_info")

# The link graph for buck requires that we statically layout the dep graph for the sysroot.
# In an ideal world, we would infer this from the rmeta on each sysroot crate, but for now
# let's encode the deps here.
#
# Key is a sysroot crate, value is the crates it depends on. "private" is a placeholder for
# all of the sysroot crates that are not top-level (transitive deps etc).
_LINK_DEPS = {
    "alloc": ["core", "compiler_builtins"],
    "compiler_builtins": [],
    "core": ["compiler_builtins"],
    "panic_abort": ["private", "alloc", "core", "compiler_builtins"],
    "panic_unwind": ["private", "alloc", "core", "compiler_builtins"],
    "private": ["alloc", "core", "compiler_builtins"],
    "proc_macro": ["std", "private", "alloc", "core", "compiler_builtins"],
    "std": ["private", "alloc", "core", "compiler_builtins"],
    "test": ["std", "private", "alloc", "core", "compiler_builtins"],
}

# Crates that are depended on directly and accessed via `use {foo}::` and `extern crate {foo};`
# Otherwise, they are rolled up in `private` and not directly accessible (e.g. transitive deps of libstd)
_TOP_LEVEL_CRATES = [
    "alloc",
    "compiler_builtins",
    "core",
    "panic_abort",
    "panic_unwind",
    "proc_macro",
    "std",
    "test",
]

_EXCLUDES = [
    "sysroot",  # Dummy target, we don't need to include it ever
]

PrebuiltRustCompilerInfo = provider(
    fields = {
        "clippy_driver": RunInfo,
        # Whether the tools are only on the machine running the build, like a
        # `rustc` from PATH, so actions running them must stay local.
        "local_only": bool,
        "rustc": RunInfo,
        "rustdoc": RunInfo,
    }
)

PrebuiltSysrootInfo = provider(
    fields = {
        # (rlib, rmeta) for each of `_TOP_LEVEL_CRATES`.
        "crates": dict[str, (Artifact, Artifact)],
        # The directory with the standard library's rlibs.
        "libdir": Artifact,
        # The native libraries the standard library links against, as linker args.
        "native_libs": Artifact,
        # The paths of the rlibs in `libdir` that `private` stands for, as linker args.
        "private": Artifact,
        "triple": str,
    }
)

# The attrs of a rule whose impl returns `prebuilt_sysroot_providers`.
prebuilt_sysroot_attrs = {
    "compiler": attrs.exec_dep(providers = [PrebuiltRustCompilerInfo]),
    "triple": attrs.string(),
    "_cxx_toolchain": toolchains_common.cxx(),
    "_prebuilt_sysroot_tool": attrs.default_only(attrs.exec_dep(providers = [RunInfo], default = "prelude//rust/tools:prebuilt_sysroot")),
}

def prebuilt_sysroot_providers(ctx: AnalysisContext, dist: Artifact) -> list[Provider]:
    """The providers of a sysroot from `dist`, a directory with rustup's layout.

    `dist` must have the standard library for `ctx.attrs.triple` in
    `lib/rustlib/<triple>/lib`.
    """
    compiler = ctx.attrs.compiler[PrebuiltRustCompilerInfo]
    triple = ctx.attrs.triple
    libdir = dist.project("lib/rustlib/{}/lib".format(triple))
    tool = ctx.attrs._prebuilt_sysroot_tool[RunInfo]

    # The file names of the rlibs carry a hash, which the tool drops.
    crates_dir = ctx.actions.declare_output("crates", dir = True)
    private = ctx.actions.declare_output("private.args")
    ctx.actions.run(
        cmd_args(
            tool,
            "crates",
            "--libdir",
            libdir,
            "--out",
            crates_dir.as_output(),
            "--private",
            private.as_output(),
            [cmd_args("--exclude", crate) for crate in _EXCLUDES],
            _TOP_LEVEL_CRATES,
        ),
        category = "rust_sysroot_crates",
    )
    crates = {crate: (crates_dir.project("lib{}.rlib".format(crate)), crates_dir.project("lib{}.rmeta".format(crate))) for crate in _TOP_LEVEL_CRATES}

    # Compiling an empty staticlib makes rustc report the native libraries
    # the standard library needs.
    native_libs_src = ctx.actions.write("native_libs.rs", "#![no_std]\nextern crate std;\n")
    native_libs = ctx.actions.declare_output("native-static-libs.txt")
    ctx.actions.run(
        cmd_args(
            compiler.rustc,
            "--crate-type=staticlib",
            "--crate-name=native_libs",
            "--edition=2021",
            "--target=" + triple,
            cmd_args(dist, format = "--sysroot={}"),
            cmd_args(native_libs.as_output(), format = "--print=native-static-libs={}"),
            "-o",
            ctx.actions.declare_output("staticlib/libnative_libs.a").as_output(),
            native_libs_src,
        ),
        category = "rust_sysroot_native_libs",
        local_only = compiler.local_only,
    )

    return [
        DefaultInfo(default_output = dist),
        PrebuiltSysrootInfo(
            crates = crates,
            libdir = libdir,
            native_libs = native_libs,
            private = private,
            triple = triple,
        ),
    ]

def _link_providers(
    ctx: AnalysisContext,
    name: str,
    deps: list[Dependency],
    archive: Artifact | None = None,
    post_flags: list[typing.Any] = [],
) -> (MergedLinkInfo, LinkableGraph, SharedLibraryInfo):
    cxx_toolchain = get_cxx_toolchain_info(ctx)
    link_info = LinkInfo(
        name = name,
        linkables = [
            ArchiveLinkable(
                archive = Archive(artifact = archive),
                linker_type = cxx_toolchain.linker_info.type,
                supports_lto = False,
            ),
        ]
        if archive
        else [],
        post_flags = post_flags,
    )
    link_infos = {style: LinkInfos(default = link_info) for style in [LibOutputStyle("archive"), LibOutputStyle("pic_archive")]}
    merged_link_info = create_merged_link_info(
        ctx,
        cxx_toolchain.pic_behavior,
        link_infos,
        preferred_linkage = Linkage("static"),
        deps = [dep[MergedLinkInfo] for dep in deps],
    )
    linkable_graph = create_linkable_graph(
        ctx,
        node = create_linkable_graph_node(
            ctx,
            linkable_node = create_linkable_node(
                ctx = ctx,
                default_soname = None,
                preferred_linkage = Linkage("static"),
                deps = deps,
                link_infos = link_infos,
            ),
        ),
        deps = deps,
    )
    shared_libs = merge_shared_libraries(ctx.actions, deps = [dep[SharedLibraryInfo] for dep in deps])
    return merged_link_info, linkable_graph, shared_libs

def _sysroot_crate_impl(ctx: AnalysisContext) -> list[Provider]:
    crate = ctx.attrs.crate
    rlib, rmeta = ctx.attrs.sysroot[PrebuiltSysrootInfo].crates[crate]

    deps = list(ctx.attrs.deps)
    if ctx.attrs.panic_runtime in ctx.attrs.panic_runtimes:
        deps.append(ctx.attrs.panic_runtimes[ctx.attrs.panic_runtime])

    merged_link_info, linkable_graph, shared_libs = _link_providers(ctx, crate, deps, rlib)

    crate_name = CrateName(simple = crate, dynamic = None)

    # The prelude doesn't tell rustc whether it is going to link, and when it
    # does, rustc wants the rlib itself in addition to the metadata.
    kinds = [MetadataKind("fast"), MetadataKind("full"), MetadataKind("link")]
    strategy = RustLinkStrategyInfo(
        outputs = {kind: rlib for kind in kinds},
        split_metadata = {kind: rmeta for kind in kinds},
        rust_debug_info = None,
    )

    return [
        DefaultInfo(default_output = rlib),
        merged_link_info,
        linkable_graph,
        shared_libs,
        RustLinkInfo(
            crate = crate_name,
            strategies = {link_strategy: strategy for link_strategy in LinkStrategy},
            graph = ctx.actions.tset(
                RustGraph,
                value = RustGraphNode(
                    merged_link_infos = [(dep.label.configured_target(), dep[MergedLinkInfo]) for dep in deps if RustLinkInfo not in dep]
                    + [(ctx.label.configured_target(), merged_link_info)],
                    linkable_graphs = [linkable_graph],
                ),
                children = [dep[RustLinkInfo].graph for dep in deps if RustLinkInfo in dep],
            ),
            shared_libs = shared_libs,
            third_party_build_info = third_party_build_info(ctx.actions),
        ),
    ]

def _sysroot_private_impl(ctx: AnalysisContext) -> list[Provider]:
    sysroot = ctx.attrs.sysroot[PrebuiltSysrootInfo]
    group = get_cxx_toolchain_info(ctx).linker_info.type == LinkerType("gnu")
    post_flags = (
        (["-Wl,--start-group"] if group else [])
        + [cmd_args(sysroot.private, format = "@{}", hidden = sysroot.libdir)]
        + (["-Wl,--end-group"] if group else [])
        + [cmd_args(sysroot.native_libs, format = "@{}")]
    )
    merged_link_info, linkable_graph, shared_libs = _link_providers(ctx, "private", ctx.attrs.deps, post_flags = post_flags)
    return [
        DefaultInfo(default_output = sysroot.private),
        merged_link_info,
        linkable_graph,
        shared_libs,
    ]

def _prebuilt_sysroot_toolchain_impl(ctx: AnalysisContext) -> list[Provider]:
    compiler = ctx.attrs.compiler[PrebuiltRustCompilerInfo]
    sysroot = ctx.attrs.sysroot[PrebuiltSysrootInfo]
    crates = ctx.attrs.crates

    # rustc finds the crates the sysroot crates depend on, `private` and the
    # sysroot crates themselves, by their hashed file names in a search path.
    # We'd like them to be real graph nodes instead, but analysis needs to know
    # the transitive crate graph ahead of time, and those names are only known
    # once the sysroot is unpacked.
    dependency_flags = [cmd_args(sysroot.libdir, format = "-Ldependency={}")]
    return [
        DefaultInfo(),
        RustToolchainInfo(
            advanced_unstable_linking = True,
            allow_lints = ctx.attrs.allow_lints,
            clippy_driver = compiler.clippy_driver,
            clippy_toml = ctx.attrs.clippy_toml[DefaultInfo].default_outputs[0] if ctx.attrs.clippy_toml else None,
            compiler = compiler.rustc,
            default_edition = ctx.attrs.default_edition,
            deny_lints = ctx.attrs.deny_lints,
            doctests = ctx.attrs.doctests,
            explicit_sysroot_deps = RustExplicitSysrootDeps(
                alloc = crates["alloc"],
                compiler_builtins = crates["compiler_builtins"],
                core = crates["core"],
                others = [crates["test"]],
                panic_abort = crates["panic_abort"],
                panic_unwind = crates["panic_unwind"],
                proc_macro = crates["proc_macro"],
                std = crates["std"],
            ),
            linker_deps = ([ctx.attrs.allocator_shim] if ctx.attrs.allocator_shim else []) + ctx.attrs.linker_deps,
            linker_flags = ctx.attrs.linker_flags,
            nightly_features = True,
            panic_runtime = PanicRuntime(ctx.attrs.panic_runtime),
            report_unused_deps = ctx.attrs.report_unused_deps,
            rustc_binary_flags = ctx.attrs.rustc_binary_flags,
            rustc_flags = dependency_flags + ctx.attrs.rustc_flags,
            rustc_target_triple = sysroot.triple,
            rustc_test_flags = ctx.attrs.rustc_test_flags,
            rustdoc = compiler.rustdoc,
            rustdoc_flags = dependency_flags + ctx.attrs.rustdoc_flags,
            warn_lints = ctx.attrs.warn_lints,
        ),
    ]

_link_node_attrs = {
    "deps": attrs.list(attrs.dep(), default = []),
    "labels": attrs.list(attrs.string(), default = []),
    "sysroot": attrs.dep(providers = [PrebuiltSysrootInfo]),
    "_cxx_toolchain": toolchains_common.cxx(),
}

_sysroot_crate = rule(
    impl = _sysroot_crate_impl,
    attrs = _link_node_attrs
    | {
        "crate": attrs.enum(_TOP_LEVEL_CRATES),
        "panic_runtime": attrs.option(attrs.enum(PanicRuntime.values()), default = None),
        "panic_runtimes": attrs.dict(attrs.enum(PanicRuntime.values()), attrs.dep(), default = {}),
    },
)

_sysroot_private = rule(
    impl = _sysroot_private_impl,
    attrs = _link_node_attrs,
)

_prebuilt_sysroot_toolchain = rule(
    impl = _prebuilt_sysroot_toolchain_impl,
    attrs = {
        "allocator_shim": attrs.option(attrs.dep(), default = None),
        "allow_lints": attrs.list(attrs.string(), default = []),
        "clippy_toml": attrs.option(attrs.dep(providers = [DefaultInfo]), default = None),
        "compiler": attrs.exec_dep(providers = [PrebuiltRustCompilerInfo]),
        "crates": attrs.dict(attrs.enum(_TOP_LEVEL_CRATES), attrs.dep(providers = [RustLinkInfo])),
        "default_edition": attrs.option(attrs.string(), default = None),
        "deny_lints": attrs.list(attrs.string(), default = []),
        "doctests": attrs.bool(default = False),
        "linker_deps": attrs.list(attrs.dep(), default = []),
        "linker_flags": attrs.list(attrs.arg(), default = []),
        "panic_runtime": attrs.enum(PanicRuntime.values(), default = "unwind"),
        "report_unused_deps": attrs.bool(default = False),
        "rustc_binary_flags": attrs.list(attrs.arg(), default = []),
        "rustc_flags": attrs.list(attrs.arg(), default = []),
        "rustc_test_flags": attrs.list(attrs.arg(), default = []),
        "rustdoc_flags": attrs.list(attrs.arg(), default = []),
        "sysroot": attrs.dep(providers = [PrebuiltSysrootInfo]),
        "warn_lints": attrs.list(attrs.string(), default = []),
    },
    is_toolchain_rule = True,
)

def prebuilt_sysroot_rust_toolchain(
    name: str,
    compiler: str,
    sysroot: str,
    panic_runtime: typing.Any = "unwind",
    visibility: list[str] | None = None,
    **kwargs,
):
    """Rust toolchain whose standard library is a prebuilt sysroot.

    The standard library that the Rust project distributes is a directory of rlibs.
    The rules here turn it into explicit sysroot deps, so a toolchain can use
    `advanced_unstable_linking` without building the standard library from source.

    See `rustup_rust_toolchain` for an all-in-one solution that downloads the toolchain
    from static.rust-lang.org similar to rustup.
    """

    def sysroot_dep(dep):
        return "{}-{}".format(sysroot, dep)

    _sysroot_private(
        name = sysroot_dep("private")[1:],
        deps = [sysroot_dep(dep) for dep in _LINK_DEPS["private"]],
        sysroot = sysroot,
    )
    for crate in _TOP_LEVEL_CRATES:
        _sysroot_crate(
            name = sysroot_dep(crate)[1:],
            crate = crate,
            deps = [sysroot_dep(dep) for dep in _LINK_DEPS[crate]],
            panic_runtime = panic_runtime if crate == "std" else None,
            panic_runtimes = {
                "abort": sysroot_dep("panic_abort"),
                "unwind": sysroot_dep("panic_unwind"),
            }
            if crate == "std"
            else {},
            sysroot = sysroot,
        )
    crates = {crate: sysroot_dep(crate) for crate in _TOP_LEVEL_CRATES}

    # rustc only builds rlibs with `advanced_unstable_linking`, so nothing
    # generates the allocator shim that it puts in the binaries it links.
    # Building ours with the toolchain that links it in would be a cycle.
    bootstrap = ":{}-bootstrap".format(name)
    _prebuilt_sysroot_toolchain(
        name = bootstrap[1:],
        compiler = compiler,
        crates = crates,
        panic_runtime = panic_runtime,
        sysroot = sysroot,
    )
    allocator_shim = ":{}-allocator_shim".format(name)
    prelude.rust_library(
        name = allocator_shim[1:],
        crate = "sysroot_allocator_shim",
        edition = "2024",
        link_whole = True,
        mapped_srcs = {"prelude//rust/tools:allocator_shim.rs": "lib.rs"},
        preferred_linkage = "static",
        rustc_flags = [
            "-Ainternal_features",
            "-Copt-level=3",
            "-Cdebug-assertions=off",
            "-Coverflow-checks=off",
        ],
        _rust_toolchain = bootstrap,
    )

    _prebuilt_sysroot_toolchain(
        name = name,
        allocator_shim = allocator_shim,
        compiler = compiler,
        crates = crates,
        panic_runtime = panic_runtime,
        sysroot = sysroot,
        visibility = visibility,
        **kwargs,
    )
