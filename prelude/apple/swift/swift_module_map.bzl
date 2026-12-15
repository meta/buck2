# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//utils:arglike.bzl", "ArgLike")  # @unused Used as a type
load(":swift_incremental_support.bzl", "get_uses_content_based_paths")
load(":swift_toolchain_types.bzl", "SwiftCompiledModuleInfo", "SwiftCompiledModuleTset")

# The suffix of the names of the Swift module maps of a module.
SWIFT_MODULE_MAP_SUFFIX = ".swift_module_map.json"

def _swift_module_map_struct(module: SwiftCompiledModuleInfo):
    if module.is_swiftmodule:
        return struct(
            isFramework = module.is_framework,
            moduleName = module.module_name,
            modulePath = cmd_args(module.output_artifact, delimiter = ""),
        )
    return struct(
        isFramework = module.is_framework,
        moduleName = module.module_name,
        clangModulePath = module.output_artifact,
        clangModuleMapPath = cmd_args(module.clang_modulemap_path, delimiter = ""),
    )

def _write_swift_module_map_impl(actions: AnalysisActions, modules: SwiftCompiledModuleTset, output: OutputArtifact) -> list[Provider]:
    seen = set()
    entries = []
    for module in modules.traverse():
        key = (module.module_name, module.is_swiftmodule)
        if key not in seen:
            seen.add(key)
            entries.append(_swift_module_map_struct(module))

    actions.write_json(output, entries, pretty = True)
    return []

_write_swift_module_map = dynamic_actions(
    impl = _write_swift_module_map_impl,
    attrs = {
        "modules": dynattrs.value(SwiftCompiledModuleTset),
        "output": dynattrs.output(),
    },
)

def write_swift_module_map_with_deps(ctx: AnalysisContext, module_name: str, all_deps: SwiftCompiledModuleTset) -> (Artifact, ArgLike):
    artifact = ctx.actions.declare_output(
        module_name + ".deduplicated" + SWIFT_MODULE_MAP_SUFFIX,
        has_content_based_path = get_uses_content_based_paths(ctx),
    )
    ctx.actions.dynamic_output_new(
        _write_swift_module_map(modules = all_deps, output = artifact.as_output()),
    )

    # Keep the module artifacts as compiler inputs even though the map is written later.
    return (artifact, cmd_args(artifact, hidden = all_deps.project_as_args("swift_module_map_inputs")))
