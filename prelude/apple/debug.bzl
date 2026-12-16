# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load(
    "@prelude//:artifact_tset.bzl",
    "ArtifactTSet",
    "make_artifact_tset",
    "project_artifacts",
)

DEBUGINFO_SUBTARGET = "debuginfo"
DEBUGINFO_DB_SUBTARGET = "debuginfo-db"

AppleDebugInfo = TransitiveSetArgsProjection

AppleSelectiveDebuggableMetadata = record(
    # dSYM which the metadata applies for.
    dsym = field(Artifact),
    # JSON file containing metadata about the dSYM.
    #
    # This must be an artifact because there's no access to the focused targets
    # JSON file at analysis time.
    metadata = field(Artifact),
)

# Represents Apple debug info from both executables and bundles.
AppleDebuggableInfo = provider(
    fields = {
        "binaries": provider_field(list[Artifact], default = []),
        # Tset containing ArtifactInfos with either
        # a. the owning library target to artifacts, or
        # b. the owning bundle target to filtered artifacts
        "debug_info_tset": provider_field(ArtifactTSet),
        "dsyms": provider_field(list[Artifact]),
        # In the case of b above, contains the map of library target to artifacts, else None
        "filtered_map": provider_field([dict[Label, list[Artifact]], None], default = None),
        # The dSYMs `[focused-debug]` lists and their selective metadata, when this
        # bundle or a bundle it contains has selective debugging that only applies
        # to `[focused-debug]`: the focused dSYMs, or those of `dsyms` for a binary
        # without any (e.g. a universal binary, or the binary of a bundle without
        # `focused_debug_only`).
        "focused_dsyms": provider_field(list[Artifact] | None, default = None),
        "focused_selective_metadata": provider_field(list[AppleSelectiveDebuggableMetadata] | None, default = None),
        # The debug info with nothing filtered out, set with `full_dsyms`.
        "full_debug_info_tset": provider_field(ArtifactTSet | None, default = None),
        # The dSYMs with all the debug info, when `dsyms` only have the debug info
        # of the selected targets (selective debugging with the `dsym_allowlist`
        # strategy, which leaves the binaries untouched), else `None`.
        "full_dsyms": provider_field(list[Artifact] | None, default = None),
        # A binary of this bundle, or of a bundle it contains, has no dSYM with all
        # its debug info: selective debugging scrubbed it.
        "has_only_selected_dsyms": provider_field(bool, default = False),
        # The SDKs and Swift resource directories of the binaries of a bundle and
        # of the bundles it contains, for the debug support files.
        "sdk_debug_info_tset": provider_field(ArtifactTSet | None, default = None),
        "selective_metadata": provider_field(list[AppleSelectiveDebuggableMetadata], default = []),
    },
)

_AppleDebugInfo = record(
    debug_info_tset = ArtifactTSet,
    filtered_map = field([dict[Label, list[Artifact]], None]),
)

AggregatedAppleDebugInfo = record(
    debug_info = field(_AppleDebugInfo),
    # debug_info_tset = field(ArtifactTSet),
    sub_targets = field(dict[str, list[DefaultInfo]]),
)

# `select_debug_info` is `AppleSelectiveDebuggingInfo.select_debug_info`, when set.
def get_aggregated_debug_info(
    ctx: AnalysisContext, debug_infos: list[AppleDebuggableInfo], select_debug_info: typing.Callable | None = None
) -> AggregatedAppleDebugInfo:
    all_debug_info_tsets = []
    full_debug_info_tsets = []
    debug_info_map = {}

    # If the AppleDebuggableInfo has a filtered map, the tset contains filtered info with a label equivalent to the bundle that propagated the
    # artifacts. Thus, we need to track whether any of the infos have a filtered map, and if so propagate the filtered map.
    any_info_has_filtered_map = False
    for info in debug_infos:
        all_debug_info_tsets.append(info.debug_info_tset)

        if info.filtered_map:
            debug_info_map.update(info.filtered_map)
            any_info_has_filtered_map = True
        else:
            full_debug_info_tsets.append(info.debug_info_tset)

    debug_info_tset = make_artifact_tset(
        actions = ctx.actions,
        label = ctx.label,
        children = all_debug_info_tsets,
    )
    sub_targets = {}
    if select_debug_info:
        selected_debug_info = select_debug_info(ctx, debug_info_tset, "debuginfo.selected")
        sub_targets[DEBUGINFO_SUBTARGET] = [
            DefaultInfo(
                default_output = selected_debug_info.paths,
                # Materializing the paths file brings the selected artifacts, since
                # it lives in the directory, but an action that depends on
                # `[debuginfo]` needs the directory itself as an input.
                other_outputs = [selected_debug_info.artifacts],
            ),
        ]
    else:
        sub_targets[DEBUGINFO_SUBTARGET] = [
            DefaultInfo(
                default_output = ctx.actions.write(
                    "debuginfo.artifacts",
                    project_artifacts(
                        actions = ctx.actions,
                        tsets = debug_info_tset,
                    ),
                    with_inputs = True,
                    has_content_based_path = False,
                )
            ),
        ]

    full_debug_info_tset = make_artifact_tset(
        actions = ctx.actions,
        label = ctx.label,
        children = full_debug_info_tsets,
    )
    if full_debug_info_tset._tset:
        debug_info_map.update({info.label: info.artifacts for infos in full_debug_info_tset._tset.traverse() for info in infos})

    sub_targets[DEBUGINFO_DB_SUBTARGET] = [
        DefaultInfo(
            default_output = ctx.actions.write_json(DEBUGINFO_DB_SUBTARGET, debug_info_map, has_content_based_path = False),
        ),
    ]
    return AggregatedAppleDebugInfo(
        debug_info = _AppleDebugInfo(
            debug_info_tset = debug_info_tset,
            filtered_map = debug_info_map if any_info_has_filtered_map else None,
        ),
        sub_targets = sub_targets,
    )
