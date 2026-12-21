# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

GoVersion = provider(
    fields = {
        "minor": provider_field(int),
    },
)

GoDistrInfo = provider(
    # @unsorted-dict-items
    fields = {
        "bin_go": provider_field(RunInfo),
        "go_root": provider_field(Artifact),
        "tool_asm": provider_field(RunInfo),
        "tool_compile": provider_field(RunInfo),
        "tool_cover": provider_field(RunInfo),
        "tool_cgo": provider_field(RunInfo),
        "tool_link": provider_field(RunInfo),
    },
)

GoToolchainInfo = provider(
    # @unsorted-dict-items
    fields = {
        "allow_cache_upload": provider_field(bool | None, default = None),
        "assembler": provider_field(RunInfo),
        "assembler_flags": provider_field(typing.Any, default = []),
        "cxx_compiler_flags": provider_field(typing.Any, default = []),
        "cgo": provider_field(RunInfo),
        "gen_embedcfg": provider_field(RunInfo),
        "go_wrapper": provider_field(RunInfo),
        "compiler": provider_field(RunInfo),
        "compiler_flags": provider_field(typing.Any, default = []),
        "pkg_analyzer": provider_field(RunInfo),
        "cover": provider_field(RunInfo),
        "env_go_arch": provider_field(str),
        "env_go_os": provider_field(str),
        "env_go_arm": provider_field(str | None, default = None),
        "env_go_root": provider_field(Artifact),
        "env_go_debug": provider_field(dict[str, str], default = {}),
        "env_go_experiment": provider_field(list[str], default = []),
        "external_linker_flags": provider_field(typing.Any, default = []),
        "go": provider_field(RunInfo),
        "linker": provider_field(RunInfo),
        "linker_flags": provider_field(typing.Any, default = []),
        "packer": provider_field(RunInfo),
        "build_tags": provider_field(list[str], default = []),
        "asan": provider_field(bool, default = False),
        "race": provider_field(bool, default = False),
        "fuzz": provider_field(bool, default = False),
        "version": provider_field(DynamicValue),  # GoVersion
    },
)

def get_toolchain_env_vars(toolchain: GoToolchainInfo) -> dict[str, str | cmd_args | Artifact]:
    env = {
        "GOARCH": toolchain.env_go_arch,
        "GOEXPERIMENT": ",".join(toolchain.env_go_experiment),
        "GOOS": toolchain.env_go_os,
    }

    if toolchain.env_go_arm != None:
        env["GOARM"] = toolchain.env_go_arm
    if toolchain.env_go_debug:
        godebug = ",".join(["{}={}".format(k, v) for k, v in toolchain.env_go_debug.items()])
        env["GODEBUG"] = godebug

    return env

def evaluate_cgo_enabled(cgo_enabled: bool, override_cgo_enabled: bool | None = None) -> bool:
    if override_cgo_enabled != None:
        return override_cgo_enabled

    return cgo_enabled

def resolve_go_version(actions: AnalysisActions, go_root: Artifact) -> DynamicValue:
    return actions.dynamic_output_new(
        _resolve_go_version(
            goversion_src = go_root.project("src/internal/goversion/goversion.go"),
        )
    )

# buildifier: disable=unused-variable
def _resolve_go_version_impl(actions: AnalysisActions, goversion_src: ArtifactValue) -> list[Provider]:
    _ = actions
    # goversion.go only specifies the release minor, including for development builds.
    for line in goversion_src.read_string().splitlines():
        if line.startswith("const Version = "):
            return [GoVersion(minor = int(line.removeprefix("const Version = ")))]
    fail("Could not read the Go version from {}".format(goversion_src))

_resolve_go_version = dynamic_actions(
    impl = _resolve_go_version_impl,
    attrs = {
        "goversion_src": dynattrs.artifact_value(),
    },
)
