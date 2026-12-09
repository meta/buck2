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
    "make_artifact_tset",
    "project_artifacts",
)
load("@prelude//:paths.bzl", "paths")
load("@prelude//:validation_deps.bzl", "get_validation_deps_outputs")
load("@prelude//apple:apple_test_frameworks_utility.bzl", "get_test_frameworks_bundle_parts")
load("@prelude//apple:apple_toolchain_types.bzl", "AppleToolchainInfo", "AppleToolsInfo")
load("@prelude//apple:debug.bzl", "AppleSelectiveDebuggableMetadata")
load(
    "@prelude//apple:modularization_dependency_graph.bzl",
    "ModularizationDependencyGraphInfo",  # @unused Used as a type
    "create_modularization_dep_graph_subtargets_and_provider",
)
# @oss-disable[end= ]: load("@prelude//apple/meta_only:apple_bundle_meta_validation.bzl", "apple_bundle_meta_validation")
# @oss-disable[end= ]: load("@prelude//apple/meta_only:linker_outputs.bzl", "subtargets_for_apple_bundle_extra_outputs")
load(
    "@prelude//apple/swift:swift_dynamic_replacement_targets.bzl",
    "SWIFT_DYNAMIC_REPLACEMENT_TARGETS_SUBTARGET",
    "swift_dynamic_replacement_targets_info",
    "write_swift_dynamic_replacement_targets",
)
load("@prelude//apple/swift:swift_toolchain_types.bzl", "SwiftToolchainInfo")
load("@prelude//apple/user:apple_selected_debug_path_file.bzl", "SELECTED_DEBUG_PATH_FILE_NAME")
load(
    "@prelude//apple/user:apple_selective_debugging.bzl",
    "AppleSelectedDebugInfo",  # @unused Used as a type
    "AppleSelectedDsymArchives",  # @unused Used as a type
    "AppleSelectiveDebuggingInfo",
    "get_debug_support_files",
)
load("@prelude//apple/validation:required_reasons.bzl", "get_required_reasons_validator_output")
load("@prelude//apple/validation:swiftmodule_change_analysis.bzl", "get_swiftmodule_change_analysis_output")
load(
    "@prelude//cxx:cxx_transitive_diagnostics.bzl",
    "cxx_transitive_diagnostics_combine",
)
load(
    "@prelude//cxx:index_store.bzl",
    "IndexStoreInfo",  # @unused Used as a type
    "create_index_store_subtargets_and_provider",
)
load(
    "@prelude//ide_integrations/xcode:data.bzl",
    "XCODE_DATA_SUB_TARGET",
    "XcodeDataInfoKeys",
    "generate_xcode_data",
)
load(
    "@prelude//linking:execution_preference.bzl",
    "LinkExecutionPreference",
    "LinkExecutionPreferenceInfo",
)
load(
    "@prelude//linking:link_info.bzl",
    "LinkCommandDebugOutputInfo",  # @unused Used as a type
    "UnstrippedLinkOutputInfo",
    "make_link_command_debug_output_json_info",
)
load("@prelude//target_stats:target_stats.bzl", "target_stats_aggregate_providers_and_subtargets")
load("@prelude//utils:arglike.bzl", "ArgLike")
load("@prelude//utils:lazy.bzl", "lazy")
load(
    "@prelude//utils:utils.bzl",
    "flatten",
)
load(
    "@prelude//xplugins:debug_artifacts.bzl",
    "xplugins_get_debug_artifacts_info",
    "xplugins_get_debug_artifacts_subtargets",
    "xplugins_get_function_mapping_manifest_info",
)
load(":apple_bundle_destination.bzl", "AppleBundleDestination")
load(
    ":apple_bundle_part.bzl",
    "AppleBundleCodesignManifestTreePart",
    "AppleBundlePart",
    "AppleBundleSigningContextTreePart",
    "SwiftStdlibArguments",
    "assemble_bundle",
    "bundle_output",
    "get_apple_bundle_part_relative_destination_path",
    "get_bundle_dir_name",
)
load(":apple_bundle_resources.bzl", "AppleBundleResourcePartListOutput", "get_apple_bundle_resource_part_list", "is_watch_app_bundle")
load(
    ":apple_bundle_types.bzl",
    "AppleBinaryExtraOutputsInfo",
    "AppleBundleBinaryOutput",
    "AppleBundleExtraOutputsInfo",
    "AppleBundleInfo",
    "AppleBundleLinkerMapInfo",
    "AppleBundleResourceInfo",
    "AppleBundleType",
    "AppleBundleTypeDefault",
    "AppleInfoPlistInfo",
)
load(":apple_bundle_utility.bzl", "get_bundle_min_target_version", "get_default_binary_dep", "get_flattened_binary_deps", "get_product_name")
load(":apple_code_signing_types.bzl", "CodeSignConfiguration", "get_code_signing_configuration_attr_value")
load(
    ":apple_dsym.bzl",
    "DEBUG_SUBTARGET",
    "DSYM_INFO_SUBTARGET",
    "DSYM_SUBTARGET",
    "EXTENDED_DSYM_INFO_SUBTARGET",
    "FOCUSED_DEBUG_SUBTARGET",
    "get_apple_dsym",
    "get_apple_dsym_ext",
    "get_apple_dsym_info_json",
    "get_deps_debuggable_infos",
)
load(":apple_sdk.bzl", "get_apple_sdk_name")
load(
    ":apple_sdk_metadata.bzl",
    "MacOSXCatalystSdkMetadata",
    "MacOSXSdkMetadata",
)
load(":apple_universal_binaries.bzl", "create_universal_binary")
load(
    ":debug.bzl",
    "AggregatedAppleDebugInfo",
    "AppleDebuggableInfo",
    "get_aggregated_debug_info",
)
load(":xcassets_bundle_catalogs.bzl", "XcassetsBundleResourceCatalogs", "xcassets_bundle_catalogs_providers")
load(":xcode.bzl", "apple_xcode_data_add_xctoolchain")

_INSTALL_DATA_FILE_NAME = "install_apple_data.json"

_PLIST = "plist"

_XCTOOLCHAIN_SUB_TARGET = "xctoolchain"
_XCTOOLCHAIN_FULL_SUB_TARGET = "xctoolchain-full"

AppleBundleDebuggableInfo = record(
    binary_info = field(AppleDebuggableInfo),
    # Debugable info of all bundle deps
    dep_infos = field(list[AppleDebuggableInfo]),
    # Concat of `binary_info` and `dep_infos`
    all_infos = field(list[AppleDebuggableInfo]),
)

AppleBundlePartListConstructorParams = record(
    # The binaries/executables, required to create a bundle
    binaries = field(list[AppleBundlePart]),
)

AppleBundlePartListOutput = record(
    # The parts to be copied into an Apple bundle, *including* binaries
    parts = field(list[AppleBundlePart]),
    # Part that holds the info.plist
    info_plist_part = field(AppleBundlePart),
    # Codesign manifest parts for inner bundles
    codesign_manifest_parts = field(list[AppleBundleCodesignManifestTreePart]),
    # Signing context parts for inner bundles
    signing_context_parts = field(list[AppleBundleSigningContextTreePart]),
    xcassets_catalogs = field([XcassetsBundleResourceCatalogs, None], None),
    xcassets_sub_targets = field(dict[str, list[Provider]], {}),
    xcassets_trim_providers = field(list[Provider], []),
    resource_output = field(AppleBundleResourcePartListOutput),
)

_AppleBundleBinaryParts = record(
    all_parts = field(list[AppleBundlePart]),
    primary_part = field(AppleBundlePart),
    sub_targets = field(dict[str, list[DefaultInfo]]),
)

# The selective debugging that applies to the bundle's outputs: `None` without
# selective debugging, or when it only applies to `[focused-debug]`.
def _get_selective_debugging_info(ctx: AnalysisContext) -> AppleSelectiveDebuggingInfo | None:
    if ctx.attrs.selective_debugging == None:
        return None
    selective_debugging_info = ctx.attrs.selective_debugging[AppleSelectiveDebuggingInfo]
    return None if selective_debugging_info.focused_debug_only else selective_debugging_info

def _get_binary(ctx: AnalysisContext) -> AppleBundleBinaryOutput:
    binary_deps = get_flattened_binary_deps(ctx.attrs.binary)
    if len(binary_deps) > 1:
        # Universal binaries get no focused dSYM: `[focused-debug]` lists their
        # full one.
        if _get_selective_debugging_info(ctx) != None:
            fail("Selective debugging is not supported for universal binaries.")
        return create_universal_binary(
            ctx = ctx,
            binary_deps = ctx.attrs.binary,
            binary_name = "{}-UniversalBinary".format(get_product_name(ctx)),
            dsym_bundle_name = _get_bundle_dsym_name(ctx),
            split_arch_dsym = ctx.attrs.split_arch_dsym,
        )
    else:
        binary_dep = binary_deps[0]
        if len(binary_dep[DefaultInfo].default_outputs) != 1:
            fail("Expected single output artifact. Make sure the implementation of rule from `binary` attribute is correct.")

        return _maybe_scrub_binary(ctx, binary_dep)

def _get_bundle_dsym_name(ctx: AnalysisContext) -> str:
    return paths.replace_extension(get_bundle_dir_name(ctx), ".dSYM")

def _scrub_binary(
    ctx,
    binary: Artifact,
    binary_execution_preference_info: None | LinkExecutionPreferenceInfo,
    focused_targets_labels: list[Label] = [],
    identifier: None | str = None,
) -> Artifact:
    # If fast adhoc code signing is enabled, we need to resign the binary as it won't be signed later.
    code_signing_configuration = get_code_signing_configuration_attr_value(ctx)
    if code_signing_configuration == CodeSignConfiguration("fast-adhoc"):
        apple_tools = ctx.attrs._apple_tools[AppleToolsInfo]
        adhoc_codesign_tool = apple_tools.adhoc_codesign_tool
    else:
        adhoc_codesign_tool = None

    selective_debugging_info = ctx.attrs.selective_debugging[AppleSelectiveDebuggingInfo]
    preference = binary_execution_preference_info.preference if binary_execution_preference_info else LinkExecutionPreference("any")
    return selective_debugging_info.scrub_binary(ctx, binary, preference, adhoc_codesign_tool, focused_targets_labels, identifier = identifier)

# Returns a `dsymutil --allow` file listing the debug map entries of `binary`
# that `_scrub_binary()` would keep.
def _generate_dsym_allowlist(
    ctx,
    binary: Artifact,
    binary_execution_preference_info: None | LinkExecutionPreferenceInfo,
    focused_targets_labels: list[Label],
) -> Artifact:
    selective_debugging_info = ctx.attrs.selective_debugging[AppleSelectiveDebuggingInfo]
    preference = binary_execution_preference_info.preference if binary_execution_preference_info else LinkExecutionPreference("any")
    return selective_debugging_info.generate_dsym_allowlist(ctx, binary, preference, focused_targets_labels)

def _maybe_scrub_binary(ctx, binary_dep: Dependency) -> AppleBundleBinaryOutput:
    binary = binary_dep[DefaultInfo].default_outputs[0]
    unstripped_binary = binary_dep.get(UnstrippedLinkOutputInfo).artifact if binary_dep.get(UnstrippedLinkOutputInfo) != None else None
    debuggable_info = binary_dep.get(AppleDebuggableInfo)
    if ctx.attrs.selective_debugging == None:
        return AppleBundleBinaryOutput(binary = binary, unstripped_binary = unstripped_binary, debuggable_info = debuggable_info)

    selective_debugging_info = ctx.attrs.selective_debugging[AppleSelectiveDebuggingInfo]
    if selective_debugging_info.focused_debug_only:
        return AppleBundleBinaryOutput(
            binary = binary,
            unstripped_binary = unstripped_binary,
            debuggable_info = debuggable_info,
            focused = _get_focused_binary_output(ctx, binary_dep, selective_debugging_info) if debuggable_info else None,
        )
    return _select_binary_debug_info(ctx, binary_dep)

# The `AppleBundleBinaryOutput` of `[focused-debug]`, with selective debugging
# that only applies to it. The selection only happens at build time (`targets`
# json type), so the debug info is not filtered nor flattened at analysis time.
def _get_focused_binary_output(ctx, binary_dep: Dependency, selective_debugging_info: AppleSelectiveDebuggingInfo) -> AppleBundleBinaryOutput:
    binary = binary_dep[DefaultInfo].default_outputs[0]
    unstripped_binary = binary_dep.get(UnstrippedLinkOutputInfo).artifact if binary_dep.get(UnstrippedLinkOutputInfo) != None else None
    debug_info_tset = binary_dep[AppleDebuggableInfo].debug_info_tset
    debug_binary = unstripped_binary if unstripped_binary else binary
    binary_execution_preference_info = binary_dep.get(LinkExecutionPreferenceInfo)
    dsym_allowlist = _generate_dsym_allowlist(ctx, debug_binary, binary_execution_preference_info, [])
    selected_debug_info = selective_debugging_info.select_debug_info(
        ctx,
        debug_info_tset,
        "selected_debug_info/{}".format(debug_binary.short_path),
        dsym_binary = debug_binary,
        dsym_binary_execution_preference = binary_execution_preference_info.preference if binary_execution_preference_info else LinkExecutionPreference("any"),
    )
    dsym_artifact = _get_binary_dsym(ctx, binary, _get_dsym_debug_info(ctx, debug_info_tset, selected_debug_info, None), dsym_allowlist)
    return AppleBundleBinaryOutput(
        binary = binary,
        unstripped_binary = unstripped_binary,
        debuggable_info = AppleDebuggableInfo(
            dsyms = [dsym_artifact],
            binaries = [debug_binary],
            debug_info_tset = debug_info_tset,
            selective_metadata = [AppleSelectiveDebuggableMetadata(dsym = dsym_artifact, metadata = selected_debug_info.metadata)],
        ),
        dsym_allowlist = dsym_allowlist,
        selected_debug_info = selected_debug_info,
    )

def _select_binary_debug_info(ctx, binary_dep: Dependency) -> AppleBundleBinaryOutput:
    binary = binary_dep[DefaultInfo].default_outputs[0]
    unstripped_binary = binary_dep.get(UnstrippedLinkOutputInfo).artifact if binary_dep.get(UnstrippedLinkOutputInfo) != None else None
    debuggable_info = binary_dep.get(AppleDebuggableInfo)
    if debuggable_info:
        if debuggable_info.selective_metadata:
            fail("Binary cannot contain selective metadata, as it only gets scrubbed when embedded in a bundle")

        # If we have debuggable info for this binary, create the scrubed dsym for the binary and filter debug info.
        debug_info_tset = debuggable_info.debug_info_tset

        # The traversal is intentionally designed to be topological, allowing us to skip
        # portions of the debug info that are not transitive in relation to the focused targets.
        all_debug_info = debug_info_tset._tset.traverse(ordering = "topological")
        selective_debugging_info = ctx.attrs.selective_debugging[AppleSelectiveDebuggingInfo]
        filtered_debug_info = selective_debugging_info.filter(ctx, all_debug_info)

        filtered_external_debug_info = make_artifact_tset(
            actions = ctx.actions,
            label = ctx.label,
            infos = filtered_debug_info.infos,
        )

        # For debug symbols we take the unstripped unscrubbed binary
        debug_binary = unstripped_binary if unstripped_binary else binary
        dsym_allowlist = None
        if selective_debugging_info.generate_dsym_allowlist:
            dsym_allowlist = _generate_dsym_allowlist(ctx, debug_binary, binary_dep.get(LinkExecutionPreferenceInfo), filtered_debug_info.swift_modules_labels)
        else:
            binary = _scrub_binary(ctx, binary, binary_dep.get(LinkExecutionPreferenceInfo), filtered_debug_info.swift_modules_labels)

        selected_debug_info = None
        if selective_debugging_info.select_debug_info:
            binary_execution_preference_info = binary_dep.get(LinkExecutionPreferenceInfo)
            selected_debug_info = selective_debugging_info.select_debug_info(
                ctx,
                filtered_external_debug_info,
                "selected_debug_info/{}".format(debug_binary.short_path),
                dsym_binary = debug_binary,
                dsym_binary_execution_preference = binary_execution_preference_info.preference
                if binary_execution_preference_info
                else LinkExecutionPreference("any"),
            )
        dsym_archives = None
        if selective_debugging_info.select_dsym_archives:
            binary_execution_preference_info = binary_dep.get(LinkExecutionPreferenceInfo)
            dsym_archives = selective_debugging_info.select_dsym_archives(
                ctx,
                debug_info_tset,
                debug_binary,
                binary_execution_preference_info.preference if binary_execution_preference_info else LinkExecutionPreference("any"),
                "selected_dsym_archives/{}".format(debug_binary.short_path),
                filtered_debug_info,
            )
        dsym_artifact = _get_binary_dsym(
            ctx, binary, _get_dsym_debug_info(ctx, filtered_external_debug_info, selected_debug_info, dsym_archives), dsym_allowlist
        )

        filtered_map = {}
        for selected_target_info in filtered_debug_info.selected_target_infos:
            filtered_map.setdefault(selected_target_info.label, []).extend(selected_target_info.artifacts)

        debuggable_info = AppleDebuggableInfo(
            dsyms = [dsym_artifact],
            binaries = [debug_binary],
            debug_info_tset = filtered_external_debug_info,
            filtered_map = filtered_map,
            selective_metadata = [
                AppleSelectiveDebuggableMetadata(
                    dsym = dsym_artifact,
                    metadata = dsym_archives.metadata
                    if dsym_archives
                    else (selected_debug_info.metadata if selected_debug_info else filtered_debug_info.metadata),
                ),
            ],
        )
        return AppleBundleBinaryOutput(
            binary = binary,
            unstripped_binary = unstripped_binary,
            debuggable_info = debuggable_info,
            dsym_allowlist = dsym_allowlist,
            selected_debug_info = selected_debug_info,
            dsym_archives = dsym_archives,
            full_debuggable_info = binary_dep.get(AppleDebuggableInfo) if dsym_allowlist else None,
        )
    else:
        binary = _scrub_binary(ctx, binary, binary_dep.get(LinkExecutionPreferenceInfo))
        return AppleBundleBinaryOutput(binary = binary, unstripped_binary = unstripped_binary)

# Returns the inputs of a dSYM action: the objects whose debug info gets linked,
# and the Swift modules.
def _get_dsym_debug_info(
    ctx,
    debug_info_tset: ArtifactTSet | list[ArtifactTSet],
    selected_debug_info: [AppleSelectedDebugInfo, None],
    dsym_archives: [AppleSelectedDsymArchives, None],
) -> list[ArgLike]:
    archives = [dsym_archives.artifacts] if dsym_archives else []
    if selected_debug_info:
        return [selected_debug_info.artifacts] + archives
    return (
        project_artifacts(
            actions = ctx.actions,
            tsets = debug_info_tset,
        )
        + archives
    )

def _get_binary_dsym(ctx, binary: Artifact, debug_info: list[ArgLike], dsym_allowlist: [Artifact, None]) -> Artifact:
    dsym_artifact = get_apple_dsym(
        ctx = ctx,
        executable = binary,
        debug_info = debug_info,
        action_identifier = binary.short_path,
        # The binary is an output of another target when it's not scrubbed, so
        # its short path could conflict with outputs of this bundle.
        output_path_override = "selective_debugging/{}.dSYM".format(binary.short_path) if dsym_allowlist != None else None,
        dsym_allowlist = dsym_allowlist,
    )
    return dsym_artifact

def _get_binary_bundle_parts(
    ctx: AnalysisContext, binary_output: AppleBundleBinaryOutput, aggregated_debug_info: AggregatedAppleDebugInfo
) -> _AppleBundleBinaryParts:
    """Returns a tuple of all binary bundle parts and the primary bundle binary."""
    result = []

    primary_binary_part = AppleBundlePart(source = binary_output.binary, destination = AppleBundleDestination("executables"), new_name = get_product_name(ctx))
    result.append(primary_binary_part)

    selected_debug_target_part = _get_selected_debug_targets_part(ctx, aggregated_debug_info)
    if selected_debug_target_part:
        result.append(selected_debug_target_part)

    sub_targets = {
        "selected-debug-paths": [DefaultInfo(default_output = selected_debug_target_part.source if selected_debug_target_part else None)],
    }

    return _AppleBundleBinaryParts(
        all_parts = result,
        primary_part = primary_binary_part,
        sub_targets = sub_targets,
    )

def _get_dsym_input_binary_arg(ctx: AnalysisContext, binary_output: AppleBundleBinaryOutput, primary_binary_path_arg: cmd_args) -> cmd_args:
    # The default binary has already been scrubbed if needed, only the unstripped one is left.
    unstripped_binary = binary_output.unstripped_binary
    if unstripped_binary:
        if _get_selective_debugging_info(ctx) != None and binary_output.dsym_allowlist == None:
            unstripped_binary = _scrub_binary(
                ctx, unstripped_binary, get_default_binary_dep(ctx.attrs.binary).get(LinkExecutionPreferenceInfo), identifier = "unstripped"
            )
        renamed_unstripped_binary = ctx.actions.copy_file(get_product_name(ctx), unstripped_binary, has_content_based_path = False)
        return cmd_args(renamed_unstripped_binary)
    else:
        return primary_binary_path_arg

def _apple_bundle_run_validity_checks(ctx: AnalysisContext):
    if ctx.attrs.extension == None:
        fail("`extension` attribute is required")

def _get_deps_selective_metadata(deps_debuggable_infos: list[AppleDebuggableInfo]) -> list[AppleSelectiveDebuggableMetadata]:
    all_metadatas = []
    for debuggable_info in deps_debuggable_infos:
        all_metadatas.extend(debuggable_info.selective_metadata)
    return all_metadatas

def _get_bundle_binary_dsym_artifacts(ctx: AnalysisContext, binary_output: AppleBundleBinaryOutput, executable_arg: ArgLike) -> list[Artifact]:
    if not ctx.attrs.split_arch_dsym:
        # Calling `dsymutil` on the correctly named binary in the _final bundle_ to yield dsym files
        # with naming convention compatible with Meta infra.
        binary_debuggable_info = binary_output.debuggable_info

        # With the `dsym_allowlist` strategy, the dSYM with all the debug info
        # takes the identifier and path a bundle without selective debugging
        # uses, so that both share it, see `_get_full_bundle_binary_dsym_artifacts()`.
        prefix = "selective_debugging_bundle/" if binary_output.dsym_allowlist else ""
        bundle_binary_dsym_artifact = get_apple_dsym_ext(
            ctx = ctx,
            executable = executable_arg,
            debug_info = _get_dsym_debug_info(
                ctx,
                binary_debuggable_info.debug_info_tset if binary_debuggable_info else [],
                binary_output.selected_debug_info,
                binary_output.dsym_archives,
            ),
            action_identifier = prefix + get_bundle_dir_name(ctx),
            output_path = prefix + _get_bundle_dsym_name(ctx),
            dsym_allowlist = binary_output.dsym_allowlist,
        )
        return [bundle_binary_dsym_artifact]
    else:
        return binary_output.debuggable_info.dsyms

# Returns the dSYMs of the bundle binary with all the debug info, when the ones
# `_get_bundle_binary_dsym_artifacts()` returns only have the selected part, else
# `None`. They are the dSYMs a bundle without selective debugging gets.
def _get_full_bundle_binary_dsym_artifacts(ctx: AnalysisContext, binary_output: AppleBundleBinaryOutput, executable_arg: ArgLike) -> list[Artifact] | None:
    full_debuggable_info = binary_output.full_debuggable_info
    if full_debuggable_info == None:
        return None
    return _get_bundle_binary_dsym_artifacts(
        ctx,
        AppleBundleBinaryOutput(
            binary = binary_output.binary,
            unstripped_binary = binary_output.unstripped_binary,
            debuggable_info = full_debuggable_info,
        ),
        executable_arg,
    )

def _get_all_agg_debug_info(
    ctx: AnalysisContext, binary_output: AppleBundleBinaryOutput, deps_debuggable_infos: list[AppleDebuggableInfo]
) -> AggregatedAppleDebugInfo:
    all_debug_infos = deps_debuggable_infos + ([binary_output.debuggable_info] if binary_output.debuggable_info else [])
    selective_debugging_info = _get_selective_debugging_info(ctx)
    select_debug_info = selective_debugging_info.select_debug_info if selective_debugging_info else None
    return get_aggregated_debug_info(ctx, all_debug_infos, select_debug_info)

def _maybe_scrub_selected_debug_paths_file(ctx: AnalysisContext, filtered_map: dict[Label, list[Artifact]]) -> Artifact:
    selective_debugging_info = _get_selective_debugging_info(ctx)
    if not selective_debugging_info:
        return ctx.actions.write(SELECTED_DEBUG_PATH_FILE_NAME, sorted(set([label.package for label in filtered_map.keys()])), has_content_based_path = False)

    return selective_debugging_info.scrub_selected_debug_paths_file(ctx, filtered_map, SELECTED_DEBUG_PATH_FILE_NAME)

def _get_selected_debug_targets_part(ctx: AnalysisContext, agg_debug_info: AggregatedAppleDebugInfo) -> [AppleBundlePart, None]:
    # Only app bundles need this. This file is searched by FBReport via
    # METAGetFocusedDebugPaths() which uses NSBundle URLForResource:
    if ctx.attrs.extension == "app" and agg_debug_info.debug_info.filtered_map:
        output = _maybe_scrub_selected_debug_paths_file(ctx, agg_debug_info.debug_info.filtered_map)
        return AppleBundlePart(source = output, destination = AppleBundleDestination("resources"), new_name = SELECTED_DEBUG_PATH_FILE_NAME)
    else:
        return None

def get_apple_bundle_part_list(ctx: AnalysisContext, params: AppleBundlePartListConstructorParams) -> AppleBundlePartListOutput:
    resource_part_list = get_apple_bundle_resource_part_list(ctx)

    test_frameworks_parts = []
    if getattr(ctx.attrs, "embed_xctest_frameworks", False):
        if getattr(ctx.attrs, "extension", "") == "app":
            # XCTest frameworks should only be enabled for the top-level app,
            # not for any other bundles in the dep graph
            test_frameworks_parts = get_test_frameworks_bundle_parts(
                ctx,
                # It's not possible to pass information down the graph whether
                # the `apple_test()` rdep needs Swift support, so just assume
                # it does, in the future, Obj-C only test targets would be rare.
                swift_support_needed = True,
            )

    return AppleBundlePartListOutput(
        parts = resource_part_list.resource_parts + params.binaries + test_frameworks_parts,
        info_plist_part = resource_part_list.info_plist_part,
        codesign_manifest_parts = resource_part_list.codesign_manifest_parts,
        signing_context_parts = resource_part_list.signing_context_parts,
        xcassets_catalogs = resource_part_list.xcassets_catalogs,
        xcassets_sub_targets = resource_part_list.xcassets_sub_targets,
        xcassets_trim_providers = resource_part_list.xcassets_trim_providers,
        resource_output = resource_part_list,
    )

def _infer_apple_bundle_type(ctx: AnalysisContext) -> AppleBundleType:
    if ctx.attrs.bundle_type != None:
        return AppleBundleType(ctx.attrs.bundle_type)

    return AppleBundleTypeDefault

def apple_bundle_impl(ctx: AnalysisContext) -> list[Provider]:
    _apple_bundle_run_validity_checks(ctx)

    binary_outputs = _get_binary(ctx)

    deps_debuggable_infos = get_deps_debuggable_infos(ctx)
    aggregated_debug_info = _get_all_agg_debug_info(ctx, binary_outputs, deps_debuggable_infos)

    binary_parts = _get_binary_bundle_parts(ctx, binary_outputs, aggregated_debug_info)
    apple_bundle_part_list_output = get_apple_bundle_part_list(ctx, AppleBundlePartListConstructorParams(binaries = binary_parts.all_parts))

    bundle = bundle_output(ctx)

    primary_binary_rel_path = get_apple_bundle_part_relative_destination_path(ctx, binary_parts.primary_part)

    validation_deps_outputs = get_validation_deps_outputs(ctx)

    incremental_bundling_override = None
    sdk_name = get_apple_sdk_name(ctx)
    if sdk_name == MacOSXSdkMetadata.name or sdk_name == MacOSXCatalystSdkMetadata.name:
        incremental_bundling_override = False

    bundle_result = assemble_bundle(
        ctx,
        bundle,
        apple_bundle_part_list_output.parts,
        apple_bundle_part_list_output.codesign_manifest_parts,
        apple_bundle_part_list_output.signing_context_parts,
        apple_bundle_part_list_output.info_plist_part,
        SwiftStdlibArguments(primary_binary_rel_path = primary_binary_rel_path),
        validation_deps_outputs,
        incremental_bundling_override = incremental_bundling_override,
    )
    sub_targets = bundle_result.sub_targets
    sub_targets.update(aggregated_debug_info.sub_targets)
    sub_targets.update(binary_parts.sub_targets)
    sub_targets.update(apple_bundle_part_list_output.xcassets_sub_targets)

    primary_binary_path = cmd_args([bundle, primary_binary_rel_path], delimiter = "/")
    primary_binary_path_arg = cmd_args(primary_binary_path, hidden = bundle)

    deps_with_binary = ctx.attrs.deps + get_flattened_binary_deps(ctx.attrs.binary)

    # The libraries below compiled for Swift dynamic replacement, as a JSON list
    # a hot reload session reads; an inner bundle also forwards them to the app.
    swift_dynamic_replacement_targets = swift_dynamic_replacement_targets_info(ctx, deps_with_binary, False)
    sub_targets[SWIFT_DYNAMIC_REPLACEMENT_TARGETS_SUBTARGET] = [
        DefaultInfo(default_output = write_swift_dynamic_replacement_targets(ctx, swift_dynamic_replacement_targets)),
    ]

    linker_maps_directory, linker_map_info = _linker_maps_data(ctx.actions, deps_with_binary)
    sub_targets["linker-maps"] = [DefaultInfo(default_output = linker_maps_directory)]

    xplugins_debug_info = xplugins_get_debug_artifacts_info(ctx, deps_with_binary)
    app_binary = get_default_binary_dep(ctx.attrs.binary) if ctx.attrs.extension == "app" and xplugins_debug_info else None
    xplugins_function_mapping_manifest_info = xplugins_get_function_mapping_manifest_info(
        ctx.actions,
        app_binary.label if app_binary else None,
        xplugins_debug_info,
    )
    sub_targets["xplugins"] = xplugins_get_debug_artifacts_subtargets(xplugins_function_mapping_manifest_info)

    link_cmd_debug_file, link_cmd_debug_info = _link_command_debug_data(ctx.actions, deps_with_binary)
    sub_targets["linker.command"] = [DefaultInfo(default_outputs = filter(None, [link_cmd_debug_file]))]

    # dsyms
    dsym_input_binary_arg = _get_dsym_input_binary_arg(ctx, binary_outputs, primary_binary_path_arg)
    binary_dsym_artifacts = _get_bundle_binary_dsym_artifacts(ctx, binary_outputs, dsym_input_binary_arg)
    # The same dSYM can reach a bundle through multiple dependency paths.
    dep_dsym_artifacts = set()
    for info in deps_debuggable_infos:
        dep_dsym_artifacts.update(info.dsyms)
    dep_dsym_artifacts = list(dep_dsym_artifacts)

    dsym_artifacts = binary_dsym_artifacts + dep_dsym_artifacts
    if dsym_artifacts:
        sub_targets[DSYM_SUBTARGET] = [DefaultInfo(default_outputs = dsym_artifacts)]

    full_binary_dsym_artifacts = _get_full_bundle_binary_dsym_artifacts(ctx, binary_outputs, dsym_input_binary_arg)
    full_dep_dsym_artifacts = set()
    for info in deps_debuggable_infos:
        full_dep_dsym_artifacts.update(info.full_dsyms if info.full_dsyms != None else info.dsyms)
    full_dep_dsym_artifacts = list(full_dep_dsym_artifacts)
    full_binary_dsym_artifacts = full_binary_dsym_artifacts if full_binary_dsym_artifacts != None else binary_dsym_artifacts

    # A binary scrubbed for selective debugging (the `scrub_binary` strategy, or
    # no `AppleDebuggableInfo`) has no dSYM with all the debug info, nor has a
    # bundle containing it.
    has_only_selected_dsyms = (_get_selective_debugging_info(ctx) != None and not binary_outputs.dsym_allowlist) or lazy.is_any(
        lambda info: info.has_only_selected_dsyms,
        deps_debuggable_infos,
    )
    has_full_dsyms = not has_only_selected_dsyms and (
        binary_outputs.full_debuggable_info != None or lazy.is_any(lambda info: info.full_dsyms != None, deps_debuggable_infos)
    )

    dsym_json_info = get_apple_dsym_info_json(binary_dsym_artifacts, dep_dsym_artifacts)
    dsym_info = ctx.actions.write_json("dsym-info.json", dsym_json_info.json_object, pretty = True, has_content_based_path = False)
    sub_targets[DSYM_INFO_SUBTARGET] = [
        DefaultInfo(default_output = dsym_info, other_outputs = dsym_json_info.outputs),
    ]

    deps_selective_metadata = _get_deps_selective_metadata(deps_debuggable_infos)
    binary_selective_metadata = []
    if binary_outputs.debuggable_info and binary_outputs.debuggable_info.selective_metadata:
        if len(binary_outputs.debuggable_info.selective_metadata) > 1:
            fail("Binary cannot have multiple selective metadata")

        # `AppleSelectiveDebuggableMetadata` for the binary is computed here because
        # the dSYMs for the bundle get regenerated (via call to `_get_bundle_binary_dsym_artifacts()`).
        # To ensure we have the correct dSYM path, metadata needs to be created here, as otherwise
        # the map will contain the value of the dSYM for the standalone binary, not for the binary
        # as part of the bundle.
        binary_selective_metadata = [
            AppleSelectiveDebuggableMetadata(dsym = binary_dsym, metadata = binary_outputs.debuggable_info.selective_metadata[0].metadata)
            for binary_dsym in binary_dsym_artifacts
        ]
    all_selective_metadata = binary_selective_metadata + deps_selective_metadata

    extended_dsym_json_info = get_apple_dsym_info_json(binary_dsym_artifacts, dep_dsym_artifacts, all_selective_metadata)
    extended_dsym_info = ctx.actions.write_json("extended-dsym-info.json", extended_dsym_json_info.json_object, pretty = True, has_content_based_path = False)
    sub_targets[EXTENDED_DSYM_INFO_SUBTARGET] = [
        DefaultInfo(default_output = extended_dsym_info, other_outputs = extended_dsym_json_info.outputs),
    ]

    swift_toolchain_info = ctx.attrs._apple_toolchain.get(SwiftToolchainInfo)
    # The SDKs of the bundle and of the bundles it contains (e.g. a watch app).
    sdk_debug_info_tset = make_artifact_tset(
        actions = ctx.actions,
        children = ([swift_toolchain_info.sdk_debug_info] if swift_toolchain_info and swift_toolchain_info.sdk_debug_info else [])
        + [info.sdk_debug_info_tset for info in deps_debuggable_infos if info.sdk_debug_info_tset],
    )

    # `[debug]` and `[focused-debug]` let a debugger pick all the debug info or
    # the selected part, whatever the configuration. Their output lists the
    # dSYMs like `[extended-dsym-info]`, and the files to have on disk next to
    # them (`support_files`, the path of a file listing them).
    full_binary_debuggable_info = binary_outputs.full_debuggable_info or binary_outputs.debuggable_info
    full_debug_info_tset = (
        make_artifact_tset(
            actions = ctx.actions,
            label = ctx.label,
            children = ([full_binary_debuggable_info.debug_info_tset] if full_binary_debuggable_info else [])
            + [info.full_debug_info_tset if info.full_debug_info_tset != None else info.debug_info_tset for info in deps_debuggable_infos],
        )
        if has_full_dsyms
        else None
    )
    if not has_only_selected_dsyms:
        full_support_files = get_debug_support_files(
            ctx,
            [full_debug_info_tset or aggregated_debug_info.debug_info.debug_info_tset],
            sdk_debug_info_tset,
            "debug_support_files",
        )
        full_dsym_json_info = get_apple_dsym_info_json(full_binary_dsym_artifacts, full_dep_dsym_artifacts)
        sub_targets[DEBUG_SUBTARGET] = [
            DefaultInfo(
                default_output = ctx.actions.write_json(
                    "debug.json",
                    full_dsym_json_info.json_object | {"support_files": full_support_files.paths},
                    pretty = True,
                    has_content_based_path = False,
                ),
                other_outputs = full_dsym_json_info.outputs + [full_support_files.artifacts],
            ),
        ]
    # With `focused_debug_only`, only `[focused-debug]` gets the selected debug
    # info, so it builds its own dSYMs. Else, the binary's dSYMs have it already
    # (with selective debugging).
    focused_dsym_json_info = None
    focused_dsyms = None
    focused_selective_metadata = None
    focused_debug_only = ctx.attrs.selective_debugging != None and ctx.attrs.selective_debugging[AppleSelectiveDebuggingInfo].focused_debug_only
    # A bundle without `focused_debug_only` passes on the focused dSYMs of the
    # bundles it contains, so that the bundles containing it list them.
    if focused_debug_only or lazy.is_any(lambda info: info.focused_dsyms != None, deps_debuggable_infos):
        # A binary without focused dSYMs (a universal binary, one without debug
        # info, or one of a bundle without `focused_debug_only`) lists those of
        # `[dsym-info]`, with the focused ones of the bundles it contains.
        if binary_outputs.focused:
            focused_binary_dsym_artifacts = _get_bundle_binary_dsym_artifacts(ctx, binary_outputs.focused, dsym_input_binary_arg)
            focused_selective_metadata = [
                AppleSelectiveDebuggableMetadata(dsym = binary_dsym, metadata = binary_outputs.focused.debuggable_info.selective_metadata[0].metadata)
                for binary_dsym in focused_binary_dsym_artifacts
            ]
        else:
            focused_binary_dsym_artifacts = binary_dsym_artifacts
            focused_selective_metadata = list(binary_selective_metadata)
        focused_dep_dsym_artifacts = set()
        for info in deps_debuggable_infos:
            focused_dep_dsym_artifacts.update(info.focused_dsyms if info.focused_dsyms != None else info.dsyms)
            focused_selective_metadata.extend(info.focused_selective_metadata if info.focused_selective_metadata != None else info.selective_metadata)
        focused_dep_dsym_artifacts = list(focused_dep_dsym_artifacts)
        focused_dsyms = focused_binary_dsym_artifacts + focused_dep_dsym_artifacts
        if focused_debug_only or binary_outputs.dsym_allowlist:
            focused_dsym_json_info = get_apple_dsym_info_json(focused_binary_dsym_artifacts, focused_dep_dsym_artifacts, focused_selective_metadata)
    if focused_dsym_json_info == None and binary_outputs.dsym_allowlist:
        focused_dsym_json_info = extended_dsym_json_info
    if focused_dsym_json_info:
        focused_binary_outputs = binary_outputs.focused or binary_outputs
        focused_support_files = ctx.attrs.selective_debugging[AppleSelectiveDebuggingInfo].select_support_files(
            ctx,
            ([focused_binary_outputs.debuggable_info.debug_info_tset] if focused_binary_outputs.debuggable_info else [])
            + [info.debug_info_tset for info in deps_debuggable_infos],
            sdk_debug_info_tset,
            "focused_debug_support_files",
        )
        sub_targets[FOCUSED_DEBUG_SUBTARGET] = [
            DefaultInfo(
                default_output = ctx.actions.write_json(
                    "focused-debug.json",
                    focused_dsym_json_info.json_object | {"support_files": focused_support_files.paths},
                    pretty = True,
                    has_content_based_path = False,
                ),
                other_outputs = focused_dsym_json_info.outputs + [focused_support_files.artifacts],
            ),
        ]

    binary_name = get_product_name(ctx)

    # Debug binaries used for symbolication without dSYMs.
    # Create a symlink such that the basename of the exposed debug artifact
    # matches the name the binary has within the bundle (`binary_name`) instead
    # of the basename of the linker output. That's needed since GSYM upload
    # has to know the filename under which the binary ends up in the bundle.
    unstripped_binary_artifact = binary_outputs.unstripped_binary if binary_outputs.unstripped_binary else binary_outputs.binary
    renamed_unstripped_binary = ctx.actions.symlink_file(
        ctx.actions.declare_output("__unstripped_binaries__", binary_name),
        unstripped_binary_artifact,
    )
    binary_debug_artifacts = [renamed_unstripped_binary] + flatten([info.binaries for info in deps_debuggable_infos])

    sub_targets[_PLIST] = [DefaultInfo(default_output = apple_bundle_part_list_output.info_plist_part.source)]
    info_plist_info = AppleInfoPlistInfo(info_plist = apple_bundle_part_list_output.info_plist_part.source)

    sub_targets[_XCTOOLCHAIN_SUB_TARGET] = ctx.attrs._apple_xctoolchain.providers
    sub_targets[_XCTOOLCHAIN_FULL_SUB_TARGET] = ctx.attrs._apple_xctoolchain_full.providers

    # Define the xcode data sub target
    plist_bundle_relative_path = get_apple_bundle_part_relative_destination_path(ctx, apple_bundle_part_list_output.info_plist_part)
    xcode_data_default_info, xcode_data_info = generate_xcode_data(
        ctx,
        "apple_bundle",
        bundle,
        _xcode_populate_attributes,
        processed_info_plist = apple_bundle_part_list_output.info_plist_part.source,
        info_plist_relative_path = plist_bundle_relative_path,
        resource_targets = apple_bundle_part_list_output.resource_output.resource_targets,
    )
    sub_targets[XCODE_DATA_SUB_TARGET] = xcode_data_default_info

    install_data = generate_install_data(ctx, plist_bundle_relative_path)

    # Collect extra bundle outputs
    extra_output_provider = _extra_output_provider(ctx)
    # @oss-disable[end= ]: extra_output_subtargets = subtargets_for_apple_bundle_extra_outputs(ctx, extra_output_provider)
    # @oss-disable[end= ]: sub_targets.update(extra_output_subtargets)

    # index store
    index_store_subtargets, index_store_info = _index_store_data(ctx, deps_with_binary)
    sub_targets.update(index_store_subtargets)

    # modularization dependency graphs
    mod_dep_graph_subtargets, mod_dep_graph_info = _modularization_dep_graph_data(ctx, deps_with_binary)
    sub_targets.update(mod_dep_graph_subtargets)

    target_stats_providers, target_stats_subtargets = target_stats_aggregate_providers_and_subtargets(ctx, deps = deps_with_binary)
    sub_targets.update(target_stats_subtargets)

    bundle_and_dsym_info_json = {
        "bundle": bundle,
        "dsym": dsym_json_info.json_object,
    }
    bundle_and_dsym_info = ctx.actions.write_json("bundle-and-dsym-info.json", bundle_and_dsym_info_json, has_content_based_path = False)
    sub_targets["bundle-and-dsym-info"] = [
        DefaultInfo(
            default_output = bundle_and_dsym_info,
            other_outputs = [bundle] + dsym_json_info.outputs,
        ),
    ]

    required_reasons_validator_output = get_required_reasons_validator_output(
        ctx,
        aggregated_debug_info.debug_info.debug_info_tset,
    )
    validation_specs = []
    if required_reasons_validator_output != None:
        sub_targets["required-reasons-validation"] = [
            DefaultInfo(default_output = required_reasons_validator_output),
        ]
        validation_specs.append(
            ValidationSpec(
                name = "required_reasons_usage",
                validation_result = required_reasons_validator_output,
            ),
        )
    # @oss-disable[end= ]: meta_validation = apple_bundle_meta_validation(ctx, apple_bundle_part_list_output)
    # @oss-disable[end= ]: sub_targets.update(meta_validation.sub_targets)
    # @oss-disable[end= ]: validation_specs.extend(meta_validation.validation_specs)
    validation_providers = [ValidationInfo(validations = validation_specs)] if validation_specs else []

    diagnostics_info = cxx_transitive_diagnostics_combine(
        ctx = ctx,
        diagnostics = [],
        deps = deps_with_binary,
    )
    transitive_diagnostic_artifacts = project_artifacts(
        actions = ctx.actions,
        tsets = diagnostics_info.transitive_diagnostics,
    )
    sub_targets["check"] = [DefaultInfo(default_output = None, other_outputs = transitive_diagnostic_artifacts)]

    sub_targets["swiftmodule-change-analysis"] = [DefaultInfo(default_output = get_swiftmodule_change_analysis_output(ctx, deps_with_binary))]

    providers = (
        [
            DefaultInfo(default_output = bundle, sub_targets = sub_targets),
            AppleBundleInfo(
                bundle = bundle,
                bundle_type = _infer_apple_bundle_type(ctx),
                binary_name = binary_name,
                contains_watchapp = lazy.is_any(lambda part: part.destination == AppleBundleDestination("watchapp"), apple_bundle_part_list_output.parts),
                skip_copying_swift_stdlib = ctx.attrs.skip_copying_swift_stdlib,
                codesign_manifest_tree = bundle_result.codesign_manifest_tree,
                signing_context_tree = bundle_result.signing_context_tree,
                signing_info = bundle_result.signing_info,
            ),
            AppleBundleResourceInfo(resource_output = apple_bundle_part_list_output.resource_output),
            AppleDebuggableInfo(
                dsyms = dsym_artifacts,
                binaries = binary_debug_artifacts,
                debug_info_tset = aggregated_debug_info.debug_info.debug_info_tset,
                filtered_map = aggregated_debug_info.debug_info.filtered_map,
                selective_metadata = all_selective_metadata,
                full_dsyms = full_binary_dsym_artifacts + full_dep_dsym_artifacts if has_full_dsyms else None,
                has_only_selected_dsyms = has_only_selected_dsyms,
                full_debug_info_tset = full_debug_info_tset,
                sdk_debug_info_tset = sdk_debug_info_tset,
                focused_dsyms = focused_dsyms,
                focused_selective_metadata = focused_selective_metadata,
            ),
            InstallInfo(
                installer = ctx.attrs._apple_toolchain[AppleToolchainInfo].installer,
                files = {
                    "app_bundle": bundle,
                    "options": install_data,
                },
            ),
            RunInfo(args = primary_binary_path_arg),
            linker_map_info,
            xcode_data_info,
            extra_output_provider,
            link_cmd_debug_info,
            index_store_info,
            mod_dep_graph_info,
            info_plist_info,
        ]
        + target_stats_providers
        + bundle_result.providers
        + validation_providers
    )
    providers += xcassets_bundle_catalogs_providers(ctx, apple_bundle_part_list_output.xcassets_catalogs)
    # @oss-disable[end= ]: providers += meta_validation.providers
    if xplugins_debug_info:
        providers.append(xplugins_debug_info)
    providers.append(xplugins_function_mapping_manifest_info)
    if swift_dynamic_replacement_targets:
        providers.append(swift_dynamic_replacement_targets)

    return providers

def _xcode_populate_attributes(ctx, processed_info_plist: Artifact, info_plist_relative_path: str, resource_targets: list[Label]) -> dict[str, typing.Any]:
    data = {
        XcodeDataInfoKeys.BUNDLE_TYPE: _infer_apple_bundle_type(ctx),
        XcodeDataInfoKeys.DEPLOYMENT_VERSION: get_bundle_min_target_version(ctx, get_default_binary_dep(ctx.attrs.binary)),
        XcodeDataInfoKeys.INFO_PLIST: ctx.attrs.info_plist,
        XcodeDataInfoKeys.PROCESSED_INFO_PLIST: processed_info_plist,
        XcodeDataInfoKeys.INFO_PLIST_RELATIVE_PATH: info_plist_relative_path,
        XcodeDataInfoKeys.PRODUCT_NAME: get_product_name(ctx),
        XcodeDataInfoKeys.SDK: get_apple_sdk_name(ctx),
        XcodeDataInfoKeys.APP_EXTENSION_DEPENDENCIES: _app_extension_deps(ctx),
        XcodeDataInfoKeys.WATCH_APP_DEPENDENCIES: _watch_app_deps(ctx),
        XcodeDataInfoKeys.RESOURCE_TARGETS: resource_targets,
    }

    apple_xcode_data_add_xctoolchain(ctx, data)
    return data

def _linker_maps_data(actions: AnalysisActions, deps_with_binary: list[Dependency]) -> (Artifact, AppleBundleLinkerMapInfo):
    deps_linker_map_infos = filter(
        None,
        [dep.get(AppleBundleLinkerMapInfo) for dep in deps_with_binary],
    )
    deps_linker_maps = flatten([info.linker_maps for info in deps_linker_map_infos])
    all_maps = {map.basename: map for map in deps_linker_maps}
    directory = actions.copied_dir(
        "LinkMap",
        all_maps,
        has_content_based_path = False,
    )
    provider = AppleBundleLinkerMapInfo(linker_maps = all_maps.values())
    return (directory, provider)

def _link_command_debug_data(actions: AnalysisActions, deps_with_binary: list[Dependency]) -> (Artifact, LinkCommandDebugOutputInfo):
    debug_output_infos = filter(
        None,
        [dep.get(LinkCommandDebugOutputInfo) for dep in deps_with_binary],
    )
    all_debug_infos = flatten([debug_info.debug_outputs for debug_info in debug_output_infos])
    link_cmd_debug_output_file = make_link_command_debug_output_json_info(actions, all_debug_infos)
    return link_cmd_debug_output_file, LinkCommandDebugOutputInfo(debug_outputs = all_debug_infos)

def _index_store_data(ctx: AnalysisContext, deps_with_binary: list[Dependency]) -> (dict[str, list[Provider]], IndexStoreInfo):
    index_store_subtargets, index_store_info = create_index_store_subtargets_and_provider(ctx, [], [], deps_with_binary)
    return index_store_subtargets, index_store_info

def _modularization_dep_graph_data(ctx: AnalysisContext, deps_with_binary: list[Dependency]) -> (dict[str, list[Provider]], ModularizationDependencyGraphInfo):
    subtargets, info = create_modularization_dep_graph_subtargets_and_provider(ctx, None, deps_with_binary)
    return subtargets, info

def _extra_output_provider(ctx: AnalysisContext) -> AppleBundleExtraOutputsInfo:
    # Collect the sub_targets for this bundle's binary that are extra_linker_outputs.
    extra_outputs = []
    for binary_dep in get_flattened_binary_deps(ctx.attrs.binary):
        linker_outputs = ctx.attrs._apple_toolchain[AppleToolchainInfo].extra_linker_outputs
        binary_outputs = {k: v[DefaultInfo].default_outputs for k, v in binary_dep[DefaultInfo].sub_targets.items() if k in linker_outputs}
        extra_outputs.append(
            AppleBinaryExtraOutputsInfo(
                name = get_product_name(ctx),
                default_output = binary_dep[DefaultInfo].default_outputs[0],
                extra_outputs = binary_outputs,
            )
        )

    # Collect the transitive extra bundle outputs from the deps.
    for dep in ctx.attrs.deps:
        if AppleBundleExtraOutputsInfo in dep:
            extra_outputs.extend(dep[AppleBundleExtraOutputsInfo].extra_outputs)

    return AppleBundleExtraOutputsInfo(extra_outputs = extra_outputs)

def _app_extension_deps(ctx: AnalysisContext) -> list[str]:
    app_extension_deps = []
    for dep in ctx.attrs.deps:
        apple_bundle_info = dep.get(AppleBundleInfo)
        if apple_bundle_info and paths.split_extension(apple_bundle_info.bundle.short_path)[1] == ".appex":
            app_extension_deps.append(str(dep.label.raw_target()))
    return app_extension_deps

def _watch_app_deps(ctx: AnalysisContext) -> list[str]:
    # The watch apps the bundle embeds under `Watch/` (a watch app's extensions are listed among
    # its own `APP_EXTENSION_DEPENDENCIES`).
    watch_app_deps = []
    for dep in ctx.attrs.deps:
        apple_bundle_info = dep.get(AppleBundleInfo)
        if apple_bundle_info and is_watch_app_bundle(apple_bundle_info):
            watch_app_deps.append(str(dep.label.raw_target()))
    return watch_app_deps

def generate_install_data(ctx: AnalysisContext, plist_path: str, populate_rule_specific_attributes_func: [typing.Callable, None] = None, **kwargs) -> Artifact:
    data = {
        "fullyQualifiedName": ctx.label,
        "info_plist": plist_path,
        "platform_name": get_apple_sdk_name(ctx),
        ## TODO(T110665037): read from .buckconfig
        # We require the user to have run `xcode-select` and `/var/db/xcode_select_link` to symlink
        # to the selected Xcode. e.g: `/Applications/Xcode_14.2.app/Contents/Developer`
        "xcode_developer_path": "/var/db/xcode_select_link",
    }

    if populate_rule_specific_attributes_func:
        data.update(populate_rule_specific_attributes_func(ctx, **kwargs))

    return ctx.actions.write_json(_INSTALL_DATA_FILE_NAME, data, has_content_based_path = False)
