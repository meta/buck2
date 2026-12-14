# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

KotlinCompilerPluginInfo = provider(
    doc = "Information about a Kotlin compiler plugin: canonical identity, codegen contract, and ABI impact",
    fields = {
        "does_not_affect_abi": provider_field(bool, default = False),
        "plugin_id": provider_field(str | None, default = None),
        "writes_codegen_dir": provider_field(bool, default = False),
    },
)

def plugin_id_or_label(plugin: Dependency) -> str:
    """Returns canonical `KotlinCompilerPluginInfo.plugin_id`, falling back to raw target label."""
    info = plugin.get(KotlinCompilerPluginInfo)
    if info != None and info.plugin_id:
        return info.plugin_id
    return str(plugin.label.raw_target())

def _affects_abi(plugin: Dependency) -> bool:
    info = plugin.get(KotlinCompilerPluginInfo)
    return info == None or not info.does_not_affect_abi

def abi_affecting_plugins(
    plugins: list[(Dependency, dict[str, typing.Any])],
) -> list[(Dependency, dict[str, typing.Any])]:
    """Entries of `kotlin_compiler_plugins` that may affect ABI.

    A plugin without `KotlinCompilerPluginInfo` is kept: exclusion from ABI
    actions is opt-in per plugin definition.
    """
    return [(plugin, options) for (plugin, options) in plugins if _affects_abi(plugin)]
