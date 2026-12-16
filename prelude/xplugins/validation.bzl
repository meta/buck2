# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//cxx:cxx_toolchain_types.bzl", "CxxToolchainInfo")
load("@prelude//cxx:symbols.bzl", "extract_symbol_names")
load(":types.bzl", "XPluginsPluginUsageInfo")

def xplugins_func_definition_validation_spec(
    ctx: AnalysisContext,
    direct_deps: list[Dependency],
    objects: list[Artifact],
    toolchain: CxxToolchainInfo,
) -> ValidationSpec | None:
    if "xplugins_allow_missing_definition" in getattr(ctx.attrs, "labels", []):
        return None

    owner = ctx.label.raw_target()
    # A generated sibling can inherit deps without owning their registrations.
    manifests = []
    for dep in direct_deps:
        info = dep.get(XPluginsPluginUsageInfo)
        if info != None and info.validate_definitions and info.target.raw_target() == owner:
            manifests.append(info.usage_info)
    if not manifests:
        return None

    linker_type = toolchain.linker_info.type.value
    if linker_type not in ("darwin", "gnu") or not toolchain.binary_utilities_info or not toolchain.binary_utilities_info.nm:
        return None

    symbols = (
        extract_symbol_names(
            ctx,
            toolchain,
            "xplugins_func_defs.txt",
            objects = objects,
            category = "xplugins_func_def_symbols",
            defined_only = True,
            global_only = True,
        )
        if objects
        else None
    )
    out = ctx.actions.declare_output("xplugins_func_defs_validation.json", has_content_based_path = True)
    ctx.actions.dynamic_output_new(
        _check_definitions(
            manifests = manifests,
            symbols = symbols,
            prefix = "_" if linker_type == "darwin" else "",
            target = str(owner),
            out = out.as_output(),
        )
    )
    return ValidationSpec(name = "xplugins_func_defs", validation_result = out)

def _check_definitions_impl(
    actions: AnalysisActions,
    manifests: list[ArtifactValue],
    symbols: ArtifactValue | None,
    prefix: str,
    target: str,
    out: OutputArtifact,
) -> list[Provider]:
    defined = set(symbols.read_string().splitlines()) if symbols != None else set()
    missing = set()
    for manifest in manifests:
        for plugin in manifest.read_json()["feature_declarations"]:
            # DynamicCall registers shims for symbols owned by another library.
            if plugin.get("swift_plugin_generation") or plugin["socket"]["identifier"] == "DynamicCallSocket":
                continue
            for function in plugin.get("functions", {}).values():
                name = function.get("name")
                if name and prefix + name not in defined:
                    missing.add(name)

    message = ""
    if missing:
        message = "\n".join(
            ["Missing XPlugins function definitions in {}:".format(target)]
            + ["  - " + name for name in sorted(missing)]
            + ["", "Define each function in the target that registers it."],
        )
    actions.write_json(
        out,
        {
            "data": {"message": message, "status": "failure" if missing else "success"},
            "version": 1,
        },
    )
    return []

_check_definitions = dynamic_actions(
    impl = _check_definitions_impl,
    attrs = {
        "manifests": dynattrs.list(dynattrs.artifact_value()),
        "out": dynattrs.output(),
        "prefix": dynattrs.value(str),
        "symbols": dynattrs.option(dynattrs.artifact_value()),
        "target": dynattrs.value(str),
    },
)
