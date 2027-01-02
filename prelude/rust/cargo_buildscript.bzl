# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# Cargo build script runner compatible with Reindeer-generated targets.
#
# Use this reindeer.toml configuration to refer to this rule:
#
#     [buck]
#     buckfile_imports = """
#     load("@prelude//rust:cargo_buildscript.bzl", "buildscript_run")
#     """
#
#     # optional (this matches the default rule name):
#     buildscript_genrule = "buildscript_run"
#

load("@prelude//:asserts.bzl", "asserts")
load("@prelude//cxx:cxx_toolchain_types.bzl", "CxxToolchainInfo")
load(
    "@prelude//cxx:preprocessor.bzl",
    "cxx_inherited_preprocessor_infos",
    "cxx_merge_cpreprocessors",
)
load("@prelude//cxx:target_sdk_version.bzl", "get_target_triple")
load("@prelude//decls:common.bzl", "buck")
load("@prelude//decls:toolchains_common.bzl", "toolchains_common")
load("@prelude//linking:link_info.bzl", "LinkInfosTSet", "LinkStrategy", "MergedLinkInfo")
load("@prelude//os_lookup:defs.bzl", "Os", "OsLookup", "ScriptLanguage")
load(
    "@prelude//rust:rust_toolchain.bzl",
    "RustArchRunInfo",
    "RustToolchainInfo",
    "get_rust_arch_toolchain_info",
    "multi_arch_toolchain_attr",
    "require_rust_arch_variants",
)
load("@prelude//rust:targets.bzl", "targets")
# Local alias for arch transitions: inlined from
# `rust/buildscript/buildscript_platform.bzl` so OSS and isolated graphs do
# not need the `rust/buildscript` package to exist as a BUCK package.
# Same behavior as the shared rule: forwards providers with an incoming transition.
load("@prelude//rust/tools:attrs.bzl", "RustInternalToolsInfo")
load("@prelude//utils:cmd_script.bzl", "cmd_script")
load("@prelude//utils:selects.bzl", "selects")
load(":arch_action.bzl", "rust_arch_program_action", "rust_arch_run_aggregate")
load(":build.bzl", "dependency_args")
load(":build_params.bzl", "MetadataKind")
load(
    ":cargo_package.bzl",
    "apply_platform_attrs",
    "get_reindeer_platform_names",
    "get_reindeer_platforms",
)
load(":dep_context.bzl", "DepCollectionContext")
load(
    ":link_info.bzl",
    "DEFAULT_STATIC_LINK_STRATEGY",
    "RustProcMacroPlugin",
    "gather_explicit_sysroot_deps",
    "resolve_crate_deps",
    "resolve_rust_deps_inner",
)
load(":rust_toolchain.bzl", "PanicRuntime")

transition_alias = rule(
    impl = lambda ctx: ctx.attrs.actual.providers,
    attrs = {
        "actual": attrs.dep(),
        "labels": attrs.list(attrs.string(), default = []),
    },
    supports_incoming_transition = True,
)
_DUAL_ARCH = "fbsource//third-party/rust-toolchain/constraints:dual-arch-qualification[enabled]"

_RUSTC_OPT_LEVELS = ["0", "1", "2", "3", "s", "z"]

def _make_rustc_shim(ctx: AnalysisContext, cwd: Artifact, arch: str | None = None) -> cmd_args:
    # Build scripts expect to receive a `rustc` which "just works." However,
    # our rustc sometimes has no sysroot available, so we need to make a shim
    # which supplies the sysroot deps if necessary
    toolchain = ctx.attrs._rust_toolchain
    toolchain_info = toolchain[RustToolchainInfo]
    arch_info = get_rust_arch_toolchain_info(ctx.attrs.multi_arch_toolchain, ctx.label)
    explicit_sysroot_deps = toolchain_info.explicit_sysroot_deps
    if explicit_sysroot_deps:
        dep_ctx = DepCollectionContext(
            advanced_unstable_linking = False,
            include_doc_deps = False,
            is_proc_macro = False,
            explicit_sysroot_deps = explicit_sysroot_deps,
            panic_runtime = PanicRuntime("unwind"),  # not actually used
        )
        deps = gather_explicit_sysroot_deps(dep_ctx)
        deps = resolve_crate_deps(ctx, resolve_rust_deps_inner(deps))
        dep_args, _ = dependency_args(
            ctx = ctx,
            internal_tools_info = ctx.attrs._rust_internal_tools_toolchain[RustInternalToolsInfo],
            transitive_dependency_dirs = set(),
            toolchain_info = toolchain_info,
            crate_deps = deps,
            subdir = "any",
            dep_link_strategy = DEFAULT_STATIC_LINK_STRATEGY,
            dep_metadata_kind = MetadataKind("full"),
            has_content_based_path = True,
            arch = arch,
            # The build script only probes the compiler with what it is given here.
            sources = False,
        )

        null_path = "nul" if ctx.attrs._exec_os_type[OsLookup].os == Os("windows") else "/dev/null"
        dep_args = cmd_args("--sysroot=" + null_path, "-Zunstable-options", dep_args, relative_to = cwd)
        dep_file_name = "rustc_dep_file" if arch == None else "rustc_dep_file_{}".format(arch)
        dep_file, _ = ctx.actions.write(dep_file_name, dep_args, allow_args = True, has_content_based_path = True)
        sysroot_args = cmd_args("@", dep_file, delimiter = "", hidden = dep_args)
    elif arch != None:
        sysroot_args = cmd_args(
            "--sysroot=",
            toolchain_info.sysroot_path,
            delimiter = "",
            hidden = toolchain_info.sysroot_path,
        )
    else:
        sysroot_args = cmd_args()

    compiler = toolchain_info.compiler if arch == None else arch_info.arch_variants[arch].compiler
    shim = cmd_script(
        actions = ctx.actions,
        name = "__rustc_shim" if arch == None else "__rustc_shim_{}".format(arch),
        cmd = cmd_args(compiler, sysroot_args, relative_to = cwd),
        language = ctx.attrs._exec_os_type[OsLookup].script,
        # Build scripts pass the toolchain's `rustc_flags` back to this rustc in
        # `CARGO_ENCODED_RUSTFLAGS`, and those flags may need unstable functionality.
        env = {"RUSTC_BOOTSTRAP": "1"} if toolchain_info.nightly_features else {},
        has_content_based_path = True,
    )

    return cmd_args(shim, hidden = shim)

def _make_cc_shim(ctx: AnalysisContext, name: str, cmd: cmd_args) -> cmd_args:
    """
    Wrap cmd, which can contain relative paths to executables and various
    resources, in a script that can be invoked from any directory.

    Different crates' build scripts run $CC from inside of $OUT_DIR, or from
    /tmp, not necessarily only from the directory that Buck gives to the build
    script execution. Also they pass arguments to $CC which are relative to the
    directory they chose to run it in.

    For a cmd like this:

        buck-out/v2/art/fbcode/tools/build/buck/wrappers/__fbcc__/0cdd64957fa390c4/fbcc \
        -resource-dir \
        fbcode/third-party-buck/platform010/build/llvm-fb/21/lib/clang/stable \
        -Bfbcode/third-party-buck/platform010/build/binutils/x86_64-facebook-linux/bin

    we use `absolute_prefix` to insert a recognizable marker `${..}/` in front
    of every argument that is a path. The markers are later substituted with an
    appropriate value after learning the buildscript-selected working directory.

        python3 \
        fbcode/buck2/prelude/rust/tools/from_any_dir.py \
        --cwd=/re_cwd/buck-out/v2/art/fbsource/eef091ffd45259ca/third-party/rust/vendor/gmp-mpfr-sys/__1-build-script-run__/cwd \
        ${..}/buck-out/v2/art/fbcode/tools/build/buck/wrappers/__fbcc__/0cdd64957fa390c4/fbcc \
        -resource-dir \
        ${..}/fbcode/third-party-buck/platform010/build/llvm-fb/21/lib/clang/stable \
        -B${..}/fbcode/third-party-buck/platform010/build/binutils/x86_64-facebook-linux/bin

    There are 4 categories of paths which are relative to different locations.

    1. Paths in the RunInfo of the from_any_dir tool, including the path of that
       Python program and paths in the toolchain's Python interpreter and global
       arguments to the Python interpreter. These are relative to the repo root
       and we do not prepend the marker. The wrapper script must change
       directory to the repo root before evaluating these paths.

    2. The buildscript-selected working directory. This is captured as an
       absolute path by the wrapper script and passed to from_any_dir's `--cwd`
       flag.

    3. Paths in `cmd`. We mark these for from_any_dir to rewrite relative to the
       buildscript-selected working directory. From_any_dir must change to that
       directory before evaluating these paths.

    4. Paths in the arguments passed by the build script to $CC. These are
       relative to the buildscript-selected working directory and we must have
       changed back to that directory before evaluating these paths.
    """

    internal_tools_info = ctx.attrs._rust_internal_tools_toolchain[RustInternalToolsInfo]

    language = ctx.attrs._exec_os_type[OsLookup].script
    if language == ScriptLanguage("sh"):
        script = ctx.actions.declare_output("{}.sh".format(name), has_content_based_path = True)
        wrapper, _ = ctx.actions.write(
            script,
            [
                "#!/usr/bin/env bash",
                # Capture buildscript-selected working directory.
                "cc_original_dir=$(pwd)",
                # Change directory to the script's location in buck-out, then up
                # to the repo root.
                'cd -- "$(dirname -- "$(realpath "${BASH_SOURCE[0]}")")"',
                cmd_args(ctx.label.project_root, relative_to = (script, 1), format = "cd {}"),
                # Run from_any_dir.py.
                cmd_args(
                    cmd_args(
                        cmd_args(internal_tools_info.from_any_dir, quote = "shell"),
                        '--cwd="${cc_original_dir}"',
                        cmd_args(cmd, absolute_prefix = "${..}/", quote = "shell"),
                        delimiter = " \\\n",
                    ),
                    # For linker, prepend every argument with `-Wl,`. Without this,
                    # when using Clang for the linker, arguments are intercepted
                    # by Clang instead of making it to the actual linker.
                    # >> clang++: error: unknown argument: '--as-needed'
                    format = '{} "${@/#/-Wl,}"\n' if name == "__ld_shim" else '{} "$@"\n',
                ),
            ],
            is_executable = True,
            allow_args = True,
        )
    elif language == ScriptLanguage("bat"):
        script = ctx.actions.declare_output("{}.bat".format(name), has_content_based_path = True)
        wrapper, _ = ctx.actions.write(
            script,
            [
                "@echo off",
                [
                    # Prepend every argument with `-Wl,`.
                    "setlocal enabledelayedexpansion",
                    'set "wl_args="',
                    "for %%a in (%*) do (",
                    '    set "wl_args=!wl_args! -Wl,%%~a"',
                    ")",
                ]
                if name == "__ld_shim"
                else [],
                "set cc_original_dir=%CD%",
                'cd /d "%~dp0"',
                cmd_args(ctx.label.project_root, relative_to = (script, 1), format = "cd {}"),
                cmd_args(
                    cmd_args(
                        cmd_args(internal_tools_info.from_any_dir, quote = "shell"),
                        '--cwd="%cc_original_dir%"',
                        cmd_args(cmd, absolute_prefix = "${..}\\", quote = "shell"),
                        delimiter = " ^\n  ",
                    ),
                    format = "{} !args!\n" if name == "__ld_shim" else "{} %*\n",
                ),
            ],
            is_executable = True,
            allow_args = True,
        )
    else:
        fail(language)

    return cmd_args(wrapper, hidden = [internal_tools_info.from_any_dir, cmd])

def _cargo_buildscript_impl(ctx: AnalysisContext) -> list[Provider]:
    cxx_toolchain_info = ctx.attrs._cxx_toolchain[CxxToolchainInfo]
    rust_toolchain = ctx.attrs._rust_toolchain
    rust_toolchain_info = rust_toolchain[RustToolchainInfo]
    arch_toolchain_info = get_rust_arch_toolchain_info(ctx.attrs.multi_arch_toolchain, ctx.label)

    cwd = ctx.actions.declare_output("cwd", dir = True, has_content_based_path = True)
    out_dir = ctx.actions.declare_output("OUT_DIR", dir = True, has_content_based_path = True)
    rustc_flags = ctx.actions.declare_output("rustc_flags", has_content_based_path = True)

    if ctx.attrs.manifest_dir != None:
        manifest_dir = ctx.attrs.manifest_dir[DefaultInfo].default_outputs[0]
    else:
        manifest_dir = ctx.actions.symlinked_dir("manifest_dir", ctx.attrs.filegroup_for_manifest_dir, has_content_based_path = True)

    base_cmd = [
        cmd_args("--rustc-cfg=", ctx.attrs.rustc_cfg[DefaultInfo].default_outputs[0], delimiter = ""),
        cmd_args("--manifest-dir=", manifest_dir, delimiter = ""),
        cmd_args("--create-cwd=", cwd.as_output(), delimiter = ""),
        cmd_args("--outfile=", rustc_flags.as_output(), delimiter = ""),
    ]

    if ctx.attrs.rustc_link_lib:
        base_cmd.append("--rustc-link-lib")
    if ctx.attrs.rustc_link_search:
        base_cmd.append("--rustc-link-search")

    # See https://doc.rust-lang.org/cargo/reference/environment-variables.html#environment-variables-cargo-sets-for-build-scripts

    rule_env = {}
    rule_env["CARGO"] = "/bin/false"
    rule_env["CARGO_PKG_NAME"] = ctx.attrs.package_name
    rule_env["CARGO_PKG_VERSION"] = ctx.attrs.version
    rule_env["OUT_DIR"] = out_dir.as_output()
    rule_env["RUSTC_LINKER"] = "/bin/false"
    rule_env["RUST_BACKTRACE"] = "1"

    if rust_toolchain_info.rustc_target_triple:
        rule_env["TARGET"] = rust_toolchain_info.rustc_target_triple
    elif ctx.attrs.rustc_host_tuple != None:
        base_cmd.append(cmd_args("--rustc-host-tuple=", ctx.attrs.rustc_host_tuple[DefaultInfo].default_outputs[0], delimiter = ""))

    # \037 == \x1f == the magic delimiter specified in the environment variable
    # reference above.
    rule_env["CARGO_ENCODED_RUSTFLAGS"] = cmd_args(
        rust_toolchain_info.rustc_flags,
        ["-Cunsafe-allow-abi-mismatch=sanitizer"] if rust_toolchain_info.sanitizer != None else [],
        delimiter = "\037",
    )

    host_triple = None
    if arch_toolchain_info == None:
        host_triple = targets.exec_triple(ctx)
        if host_triple:
            rule_env["HOST"] = host_triple

    for feature in ctx.attrs.features:
        upper_feature = feature.upper().replace("-", "_")
        rule_env["CARGO_FEATURE_{}".format(upper_feature)] = "1"

    opt_level = "0"
    for flag in rust_toolchain_info.rustc_flags:
        if isinstance(flag, ResolvedStringWithMacros):
            flag = str(flag)[1:-1]
        if type(flag) == "string" and flag.startswith("-Copt-level="):
            value = flag.removeprefix("-Copt-level=")
            if value in _RUSTC_OPT_LEVELS:
                opt_level = value
    rule_env["OPT_LEVEL"] = opt_level

    # C and C++ compilers for bindgen.
    target_triple = get_target_triple(ctx)
    preprocessor = cxx_merge_cpreprocessors(
        ctx.actions,
        [],
        cxx_inherited_preprocessor_infos(ctx.attrs.cxx_deps),
    )
    deps_preprocessor_flags = preprocessor.set.project_as_args("args")
    deps_tset = ctx.actions.tset(
        LinkInfosTSet,
        children = [dep[MergedLinkInfo]._infos[LinkStrategy("static_pic")] for dep in ctx.attrs.cxx_deps],
    )
    deps_link = deps_tset.project_as_args("default")
    sanitizer_flags = ["-fno-sanitize=all"]
    cc_is_clang = cxx_toolchain_info.c_compiler_info.compiler_type.startswith("clang")
    cxx_is_clang = cxx_toolchain_info.cxx_compiler_info.compiler_type.startswith("clang")
    rule_env["LD"] = _make_cc_shim(
        ctx = ctx,
        name = "__ld_shim",
        cmd = cmd_args(
            cxx_toolchain_info.linker_info.linker,
            cxx_toolchain_info.linker_info.linker_flags or [],
            rust_toolchain_info.linker_flags,
            sanitizer_flags,
        ),
    )
    cc_shim = _make_cc_shim(
        ctx = ctx,
        name = "__cc_shim",
        cmd = cmd_args(
            cxx_toolchain_info.c_compiler_info.compiler,
            cmd_args(rule_env["LD"], format = "--ld-path={}") if cc_is_clang else cmd_args(),
            cxx_toolchain_info.c_compiler_info.preprocessor_flags,
            cxx_toolchain_info.c_compiler_info.compiler_flags,
            deps_preprocessor_flags,
            deps_link,
            sanitizer_flags,
            ctx.attrs.cxx_flags,
            ["--target={}".format(target_triple)] if target_triple else [],
        ),
    )
    rule_env["CC"] = cc_shim
    rule_env["CXX"] = _make_cc_shim(
        ctx = ctx,
        name = "__cxx_shim",
        cmd = cmd_args(
            cxx_toolchain_info.cxx_compiler_info.compiler,
            cmd_args(rule_env["LD"], format = "--ld-path={}") if cxx_is_clang else cmd_args(),
            cxx_toolchain_info.cxx_compiler_info.preprocessor_flags,
            cxx_toolchain_info.cxx_compiler_info.compiler_flags,
            deps_preprocessor_flags,
            deps_link,
            sanitizer_flags,
            ctx.attrs.cxx_flags,
            ["--target={}".format(target_triple)] if target_triple else [],
        ),
    )
    rule_env["AR"] = _make_cc_shim(
        ctx = ctx,
        name = "__ar_shim",
        cmd = cmd_args(cxx_toolchain_info.linker_info.archiver),
    )
    binary_utilities_info = cxx_toolchain_info.binary_utilities_info
    if binary_utilities_info != None and binary_utilities_info.ranlib != None:
        rule_env["RANLIB"] = _make_cc_shim(
            ctx = ctx,
            name = "__ranlib_shim",
            cmd = cmd_args(binary_utilities_info.ranlib),
        )

    # A target that blanks CC leaves cc-rs with a `<target>-gcc` PATH lookup
    # when cross-compiling, which exists nowhere. Re-export the shim as
    # TARGET_CC, which cc-rs only consults when HOST != TARGET, below any
    # explicit CC_<target> and above CC, so native builds are unaffected.
    rust_target_triple = rust_toolchain_info.rustc_target_triple
    cc_override = ctx.attrs.env.get("CC", None)
    if isinstance(cc_override, ResolvedStringWithMacros):
        cc_override = str(cc_override)[1:-1]
    if (
        rust_target_triple != None
        and host_triple != None
        and rust_target_triple != host_triple
        and cc_override != None
        and cc_override.strip() == ""
        and "TARGET_CC" not in ctx.attrs.env
        and "CC_{}".format(rust_target_triple) not in ctx.attrs.env
        and "CC_{}".format(rust_target_triple.replace("-", "_")) not in ctx.attrs.env
    ):
        rule_env["TARGET_CC"] = cc_shim

    # Artifact paths in `rule_env` are relative to the project root. The single-arch build script
    # runs in `cwd`, so its RUSTC, the rustc flags it passes back to it, and target env need to be
    # translated. The dual-arch trampoline makes paths absolute itself.
    if arch_toolchain_info == None:
        if ctx.attrs.buildscript == None:
            fail("{} scalar build script is missing its executable".format(ctx.label))
        cwd_env = {
            "CARGO_ENCODED_RUSTFLAGS": rule_env["CARGO_ENCODED_RUSTFLAGS"],
            "RUSTC": _make_rustc_shim(ctx, cwd),
        } | ctx.attrs.env
        ctx.actions.run(
            cmd_args(ctx.attrs.runner[RunInfo], cmd_args("--buildscript=", ctx.attrs.buildscript[RunInfo], delimiter = ""), base_cmd),
            env = rule_env | {k: cmd_args(v, relative_to = cwd) for k, v in cwd_env.items()},
            category = "buildscript",
        )
    else:
        asserts.true(
            ctx.attrs.buildscript_arch != None,
            "{} dual-arch build script needs buildscript_arch".format(ctx.label),
        )
        buildscript_variants = require_rust_arch_variants(ctx.attrs.buildscript_arch[RustArchRunInfo].arch_variants, ctx.label)
        arch_programs = {}
        for arch, variant in arch_toolchain_info.arch_variants.items():
            env = (
                rule_env
                | ctx.attrs.env
                | variant.plain_env
                | variant.path_env
                | {
                    "HOST": variant.arch_triple,
                    "RUSTC": _make_rustc_shim(ctx, cwd, arch = arch),
                }
            )
            cmd = cmd_args(
                "/usr/bin/env",
                [cmd_args(key, "=", value, delimiter = "") for key, value in env.items()],
                ctx.attrs.runner[RunInfo],
                cmd_args("--buildscript=", buildscript_variants[arch], delimiter = ""),
                base_cmd,
                hidden = variant.runtime_and_plugin_inputs + env.values() + [ctx.attrs.runner[RunInfo], buildscript_variants[arch]],
            )
            arch_programs[arch] = RunInfo(args = cmd)
        ctx.actions.run(
            rust_arch_program_action(
                actions = ctx.actions,
                path = "buildscript-arch-action",
                archs = arch_programs,
            ),
            category = "buildscript",
        )

    return [
        DefaultInfo(
            default_output = None,
            sub_targets = {
                "out_dir": [DefaultInfo(default_output = out_dir)],
                "rustc_flags": [DefaultInfo(default_output = rustc_flags)],
            },
        )
    ]

_cargo_buildscript_rule = rule(
    impl = _cargo_buildscript_impl,
    attrs = {
        "buildscript": attrs.option(attrs.exec_dep(providers = [RunInfo]), default = None),
        "buildscript_arch": attrs.option(attrs.dep(providers = [RustArchRunInfo]), default = None),
        "cxx_deps": attrs.list(attrs.dep(), default = []),
        "cxx_flags": attrs.list(attrs.arg(), default = []),
        "env": attrs.dict(key = attrs.string(), value = attrs.arg(), default = {}),
        "features": attrs.list(attrs.string(), default = []),
        "filegroup_for_manifest_dir": attrs.option(attrs.dict(key = attrs.string(), value = attrs.source()), default = None),
        "manifest_dir": attrs.option(attrs.dep(), default = None),
        "multi_arch_toolchain": multi_arch_toolchain_attr(),
        "package_name": attrs.string(),
        "runner": attrs.default_only(attrs.exec_dep(providers = [RunInfo], default = "prelude//rust/tools:buildscript_run")),
        # *IMPORTANT* rustc_cfg must be a `dep` and not an `exec_dep` because
        # we want the `rustc --cfg` for the target platform, not the exec platform.
        "rustc_cfg": attrs.dep(default = "prelude//rust/tools:rustc_cfg"),
        "rustc_host_tuple": attrs.option(attrs.dep(), default = None),
        "rustc_link_lib": attrs.bool(default = False),
        "rustc_link_search": attrs.bool(default = False),
        "version": attrs.string(),
        "_cxx_toolchain": toolchains_common.cxx(),
        "_exec_os_type": buck.exec_os_type_arg(),
        "_rust_internal_tools_toolchain": attrs.default_only(
            attrs.toolchain_dep(default = "prelude//rust/tools:internal_tools_toolchain"),
        ),
        "_rust_toolchain": toolchains_common.rust(),
    },
    # Always empty, but needed to prevent errors
    uses_plugins = [RustProcMacroPlugin],
)

def _dual_arch_eligible_for_package() -> bool:
    if get_cell_name() == "fbcode":
        return True
    # Only fbsource third-party/fbcode paths are eligible. OSS and isolated
    # graphs (different cell) must stay scalar even when their base path
    # happens to start with `third-party/`, since they lack the
    # `fbsource//third-party/rust-toolchain/constraints` package.
    if get_cell_name() != "fbsource":
        return False
    base_path = get_base_path()
    return base_path.startswith("fbcode/") or base_path.startswith("third-party/")

def buildscript_run(
    name,
    buildscript_rule,
    package_name,
    version,
    platform = {},
    # path to crate's directory in source tree, e.g. "vendor/serde-1.0.100"
    local_manifest_dir = None,
    # target or subtarget containing crate, e.g. ":serde.git[serde]"
    manifest_dir = None,
    buildscript_compatible_with = None,
    arch_buildscript_rule = None,
    manifest_files = None,
    **kwargs,
):
    kwargs = apply_platform_attrs(platform, kwargs)

    if arch_buildscript_rule == None and _dual_arch_eligible_for_package():
        arch_variants = {}
        for arch in ["x86_64", "arm64"]:
            arch_name = "_{}-dual-arch-buildscript-{}".format(name, arch)
            transition_alias(
                name = arch_name,
                actual = buildscript_rule,
                incoming_transition = "@fbsource//third-party/rust-toolchain/platforms:final-arch-{}".format(arch),
                visibility = [],
            )
            arch_variants[arch] = ":" + arch_name
        aggregate_name = "_{}-dual-arch-buildscript".format(name)
        rust_arch_run_aggregate(
            name = aggregate_name,
            arch_variants = arch_variants,
        )
        arch_buildscript_rule = ":" + aggregate_name

    if manifest_dir == None and local_manifest_dir == None:
        existing_filegroup_name = "{}-{}.crate".format(package_name, version)
        if rule_exists(existing_filegroup_name):
            manifest_dir = ":{}".format(existing_filegroup_name)
        else:
            local_manifest_dir = "vendor/{}-{}".format(package_name, version)

    filegroup_for_manifest_dir = manifest_files
    if local_manifest_dir != None and filegroup_for_manifest_dir == None:
        prefix_with_trailing_slash = "" if local_manifest_dir in ("", ".") else "{}/".format(local_manifest_dir)
        filegroup_for_manifest_dir = {path.removeprefix(prefix_with_trailing_slash): path for path in glob(["{}**".format(prefix_with_trailing_slash)])}

    def platform_buildscript_build_name(plat):
        if name.endswith("-build-script-run"):
            # This is the expected case for Reindeer-generated targets, which
            # come in pairs build-script-run and build-script-build.
            return "{}-build-script-build-{}".format(
                name.removesuffix("-build-script-run"),
                plat,
            )
        else:
            return "{}-{}".format(name, plat)

    for i, plat in enumerate(get_reindeer_platform_names()):
        platform_target = platform_buildscript_build_name(plat)
        transition_alias(
            name = platform_target,
            actual = buildscript_rule,
            incoming_transition = "prelude//rust/buildscript:buildscript_platform_transition[{}]".format(i),
            target_compatible_with = buildscript_compatible_with,
            visibility = [],
        )

    buildscript_rule = selects.apply(
        get_reindeer_platforms(),
        lambda plat: buildscript_rule if plat == None else ":{}".format(platform_buildscript_build_name(plat)),
    )

    # Scalar build script always available: scalar-only toolchains
    # (stage1/stage2 sysroot builds) occur under qualification too.
    # The dual-arch aggregate stays qualification-gated so
    # default-config graphs stay small. Only gate behind the
    # fbsource constraint when eligible; OSS and isolated graphs have no
    # fbsource cell, so referencing it would break them.
    if _dual_arch_eligible_for_package():
        buildscript_arch_value = select({
            "DEFAULT": None,
            _DUAL_ARCH: arch_buildscript_rule,
        })
    else:
        buildscript_arch_value = arch_buildscript_rule

    rustc_host_tuple = kwargs.pop("rustc_host_tuple", "prelude//rust/tools:rustc_host_tuple")
    _cargo_buildscript_rule(
        name = name,
        buildscript = buildscript_rule,
        buildscript_arch = buildscript_arch_value,
        package_name = package_name,
        rustc_host_tuple = select({_DUAL_ARCH: None, "DEFAULT": rustc_host_tuple}) if arch_buildscript_rule != None else rustc_host_tuple,
        version = version,
        filegroup_for_manifest_dir = filegroup_for_manifest_dir,
        manifest_dir = manifest_dir,
        **kwargs,
    )
