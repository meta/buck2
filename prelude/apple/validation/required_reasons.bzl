# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load(
    "@prelude//:artifact_tset.bzl",
    "ArtifactTSet",  # @unused Used as a type
)
load("@prelude//apple:apple_toolchain_types.bzl", "AppleToolchainInfo")
load("@prelude//apple/swift:swift_toolchain_types.bzl", "SwiftToolchainInfo")

_AnalysisInput = record(
    argsfile = field(Artifact),
    identifier = field(str),
)

def get_required_reasons_validator_output(ctx, artifacts: ArtifactTSet) -> Artifact | None:
    if not ctx.attrs.validate_rrapi_usage:
        return None

    swift_toolchain_info = ctx.attrs._apple_toolchain.get(SwiftToolchainInfo)
    uses_content_based_paths = swift_toolchain_info != None and swift_toolchain_info.uses_content_based_paths
    label_to_input_artifacts = _get_analysis_input_artifacts(ctx, artifacts, uses_content_based_paths)
    if not label_to_input_artifacts:
        return None

    required_reasons_tools = ctx.attrs._apple_toolchain[AppleToolchainInfo].required_reasons_tools
    label_to_analysis_artifacts = _analyze_artifacts(
        ctx,
        "required_reasons_usage",
        required_reasons_tools.analyzer,
        label_to_input_artifacts,
        uses_content_based_paths,
    )
    return _validate_analysis_artifacts(
        ctx,
        "required_reasons_usage",
        required_reasons_tools.validator,
        label_to_analysis_artifacts,
        uses_content_based_paths,
    )

def _get_analysis_input_artifacts(ctx, artifacts: ArtifactTSet, uses_content_based_paths: bool) -> dict[Label, list[_AnalysisInput]]:
    underlying_tset = artifacts._tset
    if underlying_tset == None:
        return {}

    results = {}
    entries_per_target = {}
    for infos in underlying_tset.traverse():
        for info in infos:
            # The identifier names the files of an analysis action, so it is part of
            # that action's digest. It is derived from the unconfigured target that
            # owns the artifacts, not from the position in the traversal or from
            # the configuration, so that other targets entering or leaving the
            # traversal do not invalidate the action and configurations can share it.
            target = str(info.label.raw_target())
            index = entries_per_target.get(target, 0)
            entries_per_target[target] = index + 1
            identifier = "{}_{}".format(sha256(target)[:16], index)
            argsfile = ctx.actions.write(
                "artifacts-{}.txt".format(identifier),
                info.artifacts,
                with_inputs = True,
                has_content_based_path = uses_content_based_paths,
            )
            results.setdefault(info.label, []).append(_AnalysisInput(argsfile = argsfile, identifier = identifier))
    return results

def _analyze_artifacts(
    ctx, key: str, analysis_tool: RunInfo, label_to_artifacts: dict[Label, list[_AnalysisInput]], uses_content_based_paths: bool
) -> dict[Label, list[Artifact]]:
    label_to_analysis = {}
    for label, inputs in label_to_artifacts.items():
        for input in inputs:
            output = ctx.actions.declare_output("{}_{}.json".format(key, input.identifier), has_content_based_path = uses_content_based_paths)
            ctx.actions.run(
                cmd_args([
                    analysis_tool,
                    "--artifacts",
                    cmd_args(input.argsfile, format = "@{}"),
                    "--output",
                    output.as_output(),
                ]),
                category = "{}_analysis".format(key),
                identifier = "{}_{}".format(ctx.attrs.name, input.identifier),
            )
            label_to_analysis.setdefault(label, []).append(output)

    return label_to_analysis

def _validate_analysis_artifacts(
    ctx, key: str, validator_tool: RunInfo, label_to_artifacts: dict[Label, list[Artifact]], uses_content_based_paths: bool
) -> Artifact:
    input_json = ctx.actions.write_json(
        "{}_validator_args.json".format(key),
        label_to_artifacts,
        with_inputs = True,
        has_content_based_path = uses_content_based_paths,
    )

    output = ctx.actions.declare_output("{}.json".format(key), has_content_based_path = uses_content_based_paths)
    ctx.actions.run(
        cmd_args([
            validator_tool,
            "--analysis-json-path",
            input_json,
            "--output",
            output.as_output(),
        ]),
        category = "{}_validate".format(key),
        identifier = ctx.attrs.name,
    )
    return output
