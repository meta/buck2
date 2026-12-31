# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//jvm:cd_jar_creator_util.bzl", "declare_prefixed_output")

ConfiguredPluginInput = record(
    dependency = field(Label),
    options = field(dict[str, str | cmd_args]),
)

def resolve_plugin_inputs(plugins: list[(Dependency, dict[str, str | cmd_args])]) -> dict[Artifact, ConfiguredPluginInput]:
    # Preserve the command map's first key position and last value for duplicate artifacts.
    return {dep[DefaultInfo].default_outputs[0]: ConfiguredPluginInput(dependency = dep.label, options = options) for dep, options in plugins}

def write_library_plugin_plan_shadow(
    actions: AnalysisActions,
    identifier: str | None,
    label: Label,
    inputs: dict[Artifact, ConfiguredPluginInput],
) -> Artifact:
    """Export only the configured plugin portion of a library command, not effective JVM activation."""
    out = declare_prefixed_output(actions, identifier, "kotlin_plugin_plan_shadow.json", has_content_based_path = True)
    return actions.write_json(
        out,
        {
            "action_identifier": identifier,
            "configured_target": str(label),
            "coverage": "configured_library_inputs_only",
            "plugin_inputs": [
                {
                    "artifact_owner": str(artifact.owner) if artifact.owner != None else None,
                    "artifact_path": artifact,
                    "dependency": str(plugin.dependency),
                    "options": [[key, value] for key, value in plugin.options.items()],
                }
                for artifact, plugin in inputs.items()
            ],
            "schema_version": 1,
        },
        # The report does not forward inputs to its consumers. The write itself
        # still depends on producers needed to resolve content-based paths.
        with_inputs = False,
    )
