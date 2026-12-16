# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load(
    "@prelude//:artifact_tset.bzl",
    "ArtifactInfo",
    "ArtifactInfoTag",
    "ArtifactTSet",
)
load("@prelude//apple:apple_toolchain_types.bzl", "AppleToolchainInfo", "AppleToolsInfo")
load("@prelude//apple/swift:swift_module_map.bzl", "SWIFT_MODULE_MAP_SUFFIX")
load(
    "@prelude//linking:execution_preference.bzl",
    "LinkExecutionPreference",
    "LinkExecutionPreferenceDeterminatorInfo",
    "LinkExecutionPreferenceInfo",  # @unused Used as a type
    "get_action_execution_attributes",
)
load(
    "@prelude//utils:build_target_pattern.bzl",
    "BuildTargetPattern",  # @unused Used as a type
    "parse_build_target_pattern",
)
load("@prelude//utils:lazy.bzl", "lazy")

_SelectionCriteria = record(
    include_build_target_patterns = field(list[BuildTargetPattern], []),
    include_regular_expressions = field(list[BuckRegex], []),
    exclude_build_target_patterns = field(list[BuildTargetPattern], []),
    exclude_regular_expressions = field(list[BuckRegex], []),
    # The regular expressions as the scrubber and the dSYM allowlist tool match
    # them, against debug map paths instead of labels.
    include_path_regular_expressions = field(list[BuckRegex], []),
    exclude_path_regular_expressions = field(list[BuckRegex], []),
)

AppleSelectiveDebuggingInfo = provider(
    # @unsorted-dict-items
    fields = {
        "scrub_binary": provider_field(typing.Callable),
        "filter": provider_field(typing.Callable),
        "scrub_selected_debug_paths_file": provider_field(typing.Callable),
        # Set when using the `dsym_allowlist` filtering strategy, `None` otherwise.
        "generate_dsym_allowlist": provider_field(typing.Callable | None, default = None),
        # Set when the selected targets are only known at build time (`targets`
        # json type), `None` otherwise. Takes the context, an `ArtifactTSet` and
        # an output name, returns an `AppleSelectedDebugInfo` with the artifacts
        # of the selected targets, using the same selection as `filter`. With a
        # `dsym_binary` (and its link execution preference), returns the inputs
        # its dSYM needs instead: the artifacts of the targets whose debug map
        # entries the scrubber keeps in it, and all `.swiftmodule` files, with the
        # selective metadata of that dSYM.
        # Without a `dsym_binary`, each node of the `ArtifactTSet` must hold the
        # debug info of a whole binary, in topological order, like the result of
        # `filter` or an aggregate of such results: the Swift debug info of the
        # dependencies of a selected target is only kept from the node that holds
        # the target. With one, it is the debug info of that binary.
        "select_debug_info": provider_field(typing.Callable | None, default = None),
        # Set with a `spec` selection which has include regular expressions,
        # `None` otherwise. The scrubber and the dSYM allowlist tool match them
        # against debug map paths, which name the members of archives, so which
        # archives a dSYM needs is only known from the binary. Takes the context,
        # the unfiltered `ArtifactTSet` of a binary, the binary, its link
        # execution preference, an output name and the result of `filter`, and
        # returns an `AppleSelectedDsymArchives` with the debug info of the
        # targets whose debug map entries the scrubber keeps.
        "select_dsym_archives": provider_field(typing.Callable | None, default = None),
        # Takes the context, the `ArtifactTSet`s of the binary of a bundle and of
        # the bundles it contains, the `ArtifactTSet` of the SDKs and an output
        # name, and returns the `AppleDebugSupportFiles` of the selected targets:
        # their own Clang modules and modulemaps, those named by the Swift module
        # maps of the selected Swift targets, and, for a selected Swift target
        # without a module map, those of the Swift and Clang modules after it in
        # topological order, like `filter`. The selection is by label and object
        # path: a target only an include regular expression on an archive member
        # selects gets no support files, though the dSYMs have its debug info.
        "select_support_files": provider_field(typing.Callable),
        # Only `[focused-debug]` gets the selected debug info, see the attribute.
        "focused_debug_only": provider_field(bool, default = False),
    },
)

# The debug info (archives, Swift and Clang modules) of the targets whose
# entries the scrubber keeps in the debug map of a binary, picked at build time.
AppleSelectedDsymArchives = record(
    # Directory of symlinks to the artifacts, to use as an input of the dSYM
    # actions of the binary.
    artifacts = field(Artifact),
    # Replaces the `metadata` of `AppleSelectiveDebuggingFilteredDebugInfo`,
    # also counting these targets.
    metadata = field(Artifact),
)

# The artifacts of the selected targets, picked at build time.
AppleSelectedDebugInfo = record(
    # Directory of symlinks to the selected artifacts. Using it as an action input,
    # or materializing it, makes the selected artifacts available at their own paths.
    artifacts = field(Artifact),
    # The paths of the selected artifacts, one per line. It is a file inside
    # `artifacts`, so materializing it also materializes them. An action needs
    # `artifacts` itself as an input to get them.
    paths = field(Artifact),
    # Selective metadata saying whether any target is selected. With a
    # `dsym_binary`, whether the scrubber keeps any of its debug map entries: it
    # replaces the `metadata` of `AppleSelectiveDebuggingFilteredDebugInfo`, which
    # is `None` with a targets file.
    metadata = field(Artifact),
)

_SELECTED_PATHS_FILE_NAME = "debuginfo.artifacts"

# The files a debugger reads from disk next to the dSYMs, picked at build time:
# the explicitly built Clang modules and their modulemaps, which Swift
# expressions need for the Clang types, and the SDK. Swift modules and object
# files are not needed, since the dSYMs have the debug info and Swift modules.
AppleDebugSupportFiles = record(
    # Directory of symlinks to the files. Materializing it, or using it as an
    # action input, makes them available at their own paths.
    artifacts = field(Artifact),
    # The paths of the files, one per line. It is a file inside `artifacts`.
    paths = field(Artifact),
)

_SUPPORT_FILE_EXTENSIONS = [".pcm", ".modulemap"]

_SUPPORT_PATHS_FILE_NAME = "support_files.paths"

AppleSelectiveDebuggingFilteredDebugInfo = record(
    # Contains all artifacts, including those required for debugging (e.g., `.swiftmodule` files)
    infos = field(list[ArtifactInfo]),
    # Contains only artifacts for _selected_ targets, excluding any others
    selected_target_infos = field(list[ArtifactInfo]),
    swift_modules_labels = field(list[Label]),
    # `None` when the selection is only known at build time (`targets` json
    # type): `select_debug_info()` provides it then.
    metadata = field(Artifact | None),
    # Whether `metadata` says that a selected target is linked.
    is_any_selected_target_linked = field(bool, False),
)

# The type of selective debugging json input to utilze.
SelectiveDebuggingJsonTypes = [
    # Use a targets json file, read at build time, which lists the targets to
    # include (`{"targets": [...]}`) or contains a spec (`{"spec": {...}}`) with
    # the keys of a spec json file.
    "targets",
    # Use a spec json file specifying the targets to include
    # and exclude via build target patterns and regular expressions.
    "spec",
]

_SelectiveDebuggingJsonType = enum(*SelectiveDebuggingJsonTypes)

# How the debug info of non-selected targets is excluded.
SelectiveDebuggingFilteringStrategies = [
    # Rewrite the debug map (`N_OSO` entries) of linked binaries, so that the
    # debug info of non-selected targets cannot be found.
    "scrub_binary",
    # Leave linked binaries untouched and only restrict which objects get
    # linked into dSYMs, using `dsymutil --allow`. Requires a `dsymutil`
    # which supports that option.
    "dsym_allowlist",
]

_SelectiveDebuggingFilteringStrategy = enum(*SelectiveDebuggingFilteringStrategies)

_LOCAL_LINK_THRESHOLD = 0.2

_OBJECT_FILE_EXTENSIONS = [
    ".o",
    ".a",
]

def _apple_skip_adhoc_resigning_scrubbed_frameworks_attr_value(bundle_ctx: AnalysisContext) -> bool:
    override_value = bundle_ctx.attrs._skip_adhoc_resigning_scrubbed_frameworks_override
    if override_value != None:
        # Override takes precedence over any other value
        return override_value

    skip = bundle_ctx.attrs.skip_adhoc_resigning_scrubbed_frameworks
    return skip if skip != None else bundle_ctx.attrs._skip_adhoc_resigning_scrubbed_frameworks_default

def _should_skip_adhoc_sign_after_scrubbing(bundle_ctx: AnalysisContext) -> bool:
    sdk_name = bundle_ctx.attrs._apple_toolchain[AppleToolchainInfo].sdk_name
    if bundle_ctx.attrs.extension == "framework" and "iphonesimulator" in sdk_name:
        # While scrubbing invalidates the code signature, the signature of frameworks
        # are generally not checked by the system (unless running against the hardened
        # runtime for macOS apps). Re-signing scrubbed frameworks can take non-trivial
        # time, so skip it if it's not needed.
        return _apple_skip_adhoc_resigning_scrubbed_frameworks_attr_value(bundle_ctx)
    return False

def _generate_metadata_json_object(is_any_selected_target_linked: bool) -> dict[str, typing.Any]:
    return {
        "contains_focused_targets": is_any_selected_target_linked,
    }

def _selection_criteria(
    include_build_target_patterns: list[str],
    include_regular_expressions: list[str],
    exclude_build_target_patterns: list[str],
    exclude_regular_expressions: list[str],
) -> _SelectionCriteria:
    return _SelectionCriteria(
        include_build_target_patterns = [parse_build_target_pattern(pattern) for pattern in include_build_target_patterns],
        # TODO(nga): fancy is probably not needed here.
        include_regular_expressions = [regex(expression, fancy = True) for expression in include_regular_expressions],
        exclude_build_target_patterns = [parse_build_target_pattern(pattern) for pattern in exclude_build_target_patterns],
        exclude_regular_expressions = [regex(expression, fancy = True) for expression in exclude_regular_expressions],
        include_path_regular_expressions = [_path_regex(expression) for expression in include_regular_expressions],
        exclude_path_regular_expressions = [_path_regex(expression) for expression in exclude_regular_expressions],
    )

# Returns the spec a targets file carries under `spec`, or `None` when it lists
# `targets`.
def _targets_file_spec(targets_json: dict[str, typing.Any]) -> dict[str, list[str]] | None:
    spec = targets_json.get("spec")
    if spec != None and "targets" in targets_json:
        fail("A targets file can have either `targets` or `spec`, not both")
    return spec

# Whether a targets file selects every target: a spec without criteria does.
def _selects_every_target(targets_json: dict[str, typing.Any]) -> bool:
    spec = _targets_file_spec(targets_json)
    return spec != None and not (
        spec["include_build_target_patterns"]
        or spec["include_regular_expressions"]
        or spec["exclude_build_target_patterns"]
        or spec["exclude_regular_expressions"]
    )

# Returns a function which tells whether an `ArtifactInfo` holds the debug info
# of a target a targets file selects: one of its `targets`, matched by package
# and name like the scrubber, or a target its `spec` selects, matched as a spec
# is at analysis time. The function must see the infos of a binary in
# topological order: a target selected because of its object files is visited
# before its Swift and Clang module infos, which carry the same label.
def _targets_file_selector(targets_json: dict[str, typing.Any]) -> typing.Callable[[ArtifactInfo], bool]:
    spec = _targets_file_spec(targets_json)
    if spec == None:
        selected_targets = set([target.split("//")[1] for target in targets_json["targets"]])
        return lambda info: "{}:{}".format(info.label.package, info.label.name) in selected_targets

    criteria = _selection_criteria(
        spec["include_build_target_patterns"],
        spec["include_regular_expressions"],
        spec["exclude_build_target_patterns"],
        spec["exclude_regular_expressions"],
    )
    path_selected_labels = set()

    def is_selected(info: ArtifactInfo) -> bool:
        if _is_label_included(info.label, criteria) or info.label in path_selected_labels:
            return True
        if _are_debug_map_paths_included(info, criteria):
            path_selected_labels.add(info.label)
            return True
        return False

    return is_selected

# Keeps the artifacts of the selected targets and, once a selected target contains
# Swift, the Swift debug info of the targets which follow it (i.e. its
# dependencies, in topological order). This is the selection `filter_debug_info()`
# makes at analysis time.
def _select_debug_infos(infos: list[ArtifactInfo], is_selected: typing.Callable[[ArtifactInfo], bool]) -> list[ArtifactInfo]:
    selected = []
    selected_targets_contain_swift = False
    for info in infos:
        is_swift_debug_info = ArtifactInfoTag("swift_debug_info") in info.tags
        if is_selected(info) or (selected_targets_contain_swift and is_swift_debug_info):
            selected.append(info)
            selected_targets_contain_swift = selected_targets_contain_swift or is_swift_debug_info
    return selected

def _select_debug_info_impl(
    actions: AnalysisActions,
    debug_info_tset: ArtifactTSet,
    kept_targets_json: ArtifactValue | None,
    targets_json: ArtifactValue,
    artifacts: OutputArtifact,
    metadata: OutputArtifact,
    paths: OutputArtifact,
) -> list[Provider]:
    if kept_targets_json:
        # The targets whose debug map entries the scrubber or the dSYM allowlist
        # tool keep in the binary, so that the dSYM gets what they keep, archive
        # members selected by an include regular expression included.
        kept_target_output_paths = set(kept_targets_json.read_json()["output_paths"])
        is_selected = lambda info: "{}/__{}__".format(info.label.package, info.label.name) in kept_target_output_paths
        contains_focused_targets = bool(kept_target_output_paths)
    else:
        is_selected = _targets_file_selector(targets_json.read_json())
        contains_focused_targets = None

    selected_artifacts = []
    seen = set()

    def add(artifact: Artifact):
        if artifact not in seen:
            seen.add(artifact)
            selected_artifacts.append(artifact)

    is_any_target_selected = False
    if debug_info_tset._tset:
        if kept_targets_json:
            # The debug info of one binary (its own `ArtifactTSet`, or the result
            # of `filter`), in topological order, so that the Swift and Clang
            # modules of a selected target come after it.
            nodes = [[info for node_infos in debug_info_tset._tset.traverse(ordering = "topological") for info in node_infos]]
        else:
            # The infos of a node come from a single binary, in topological order.
            nodes = debug_info_tset._tset.traverse()
        for infos in nodes:
            for info in _select_debug_infos(infos, is_selected):
                is_any_target_selected = True
                for artifact in info.artifacts:
                    add(artifact)
            if kept_targets_json:
                # `dsymutil` copies the Swift modules of all the linked targets
                # (the `N_AST` entries of the binary) into the dSYM, whichever
                # objects it links the debug info of.
                for info in infos:
                    if ArtifactInfoTag("swift_debug_info") in info.tags:
                        for artifact in info.artifacts:
                            if artifact.extension == ".swiftmodule":
                                add(artifact)

    entries = {"{}_{}".format(index, artifact.basename): artifact for index, artifact in enumerate(selected_artifacts)}
    entries[_SELECTED_PATHS_FILE_NAME] = actions.write(paths, selected_artifacts)
    actions.symlinked_dir(artifacts, entries)
    actions.write_json(
        metadata,
        _generate_metadata_json_object(is_any_target_selected if contains_focused_targets == None else contains_focused_targets),
        pretty = True,
    )
    return []

def _select_dsym_archives_impl(
    actions: AnalysisActions,
    debug_info_tset: ArtifactTSet,
    is_any_selected_target_linked: bool,
    kept_targets_json: ArtifactValue,
    archives: OutputArtifact,
    metadata: OutputArtifact,
) -> list[Provider]:
    kept_target_output_paths = set(kept_targets_json.read_json()["output_paths"])
    selected_artifacts = []
    seen = set()
    if debug_info_tset._tset:
        for infos in debug_info_tset._tset.traverse():
            for info in infos:
                if "{}/__{}__".format(info.label.package, info.label.name) not in kept_target_output_paths:
                    continue

                # All the debug info of a kept target, like selecting its label
                # does: its archive, and its Swift and Clang modules.
                for artifact in info.artifacts:
                    if artifact not in seen:
                        seen.add(artifact)
                        selected_artifacts.append(artifact)

    actions.symlinked_dir(archives, {"{}_{}".format(index, artifact.basename): artifact for index, artifact in enumerate(selected_artifacts)})
    actions.write_json(metadata, _generate_metadata_json_object(is_any_selected_target_linked or bool(selected_artifacts)), pretty = True)
    return []

def _write_support_files(actions: AnalysisActions, support_artifacts: list[Artifact], artifacts: OutputArtifact, paths: OutputArtifact):
    support_artifacts = list(set(support_artifacts))
    entries = {"{}_{}".format(index, artifact.basename): artifact for index, artifact in enumerate(support_artifacts)}
    entries[_SUPPORT_PATHS_FILE_NAME] = actions.write(paths, support_artifacts)
    actions.symlinked_dir(artifacts, entries)

def _get_support_artifacts(infos: list[ArtifactInfo]) -> list[Artifact]:
    return [artifact for info in infos for artifact in info.artifacts if artifact.extension in _SUPPORT_FILE_EXTENSIONS]

def _select_support_files_impl(
    actions: AnalysisActions,
    debug_info_tsets: list[ArtifactTSet],
    sdk_debug_info_tset: ArtifactTSet,
    selection: dict[str, typing.Any] | None,
    targets_json: ArtifactValue | None,
    artifacts: OutputArtifact,
    paths: OutputArtifact,
) -> list[Provider]:
    selection = targets_json.read_json() if targets_json else selection
    is_selected = _targets_file_selector(selection) if selection and not _selects_every_target(selection) else None
    sdk_artifacts = (
        [artifact for infos in sdk_debug_info_tset._tset.traverse() for info in infos for artifact in info.artifacts] if sdk_debug_info_tset._tset else []
    )

    all_support_artifacts = []
    candidates = []
    module_maps = []
    own = []
    fallback = []
    for debug_info_tset in debug_info_tsets:
        if not debug_info_tset._tset:
            continue

        # In topological order, as `filter` traverses it, so that the Swift and
        # Clang modules of a selected target come after it.
        infos = [info for node_infos in debug_info_tset._tset.traverse(ordering = "topological") for info in node_infos]
        if not is_selected:
            all_support_artifacts.extend(_get_support_artifacts(infos))
            continue

        # A selected target needs its own Clang modules (e.g. the underlying
        # module of a mixed Swift target), and a selected Swift target those of
        # its Swift module map, which its Clang debug info carries. Without one
        # (no explicit modules), take those of the Swift and Clang modules after
        # it, like `[debuginfo]`. The candidates are grouped by info, which
        # holds a Clang module with the modulemaps it was built from.
        candidates.extend([group for group in [_get_support_artifacts([info]) for info in infos] if group])
        swift_labels = set()
        module_map_labels = set()
        for info in infos:
            if not is_selected(info):
                continue
            own.extend(_get_support_artifacts([info]))
            info_module_maps = [artifact for artifact in info.artifacts if artifact.basename.endswith(SWIFT_MODULE_MAP_SUFFIX)]
            if info_module_maps:
                module_maps.extend(info_module_maps)
                module_map_labels.add(info.label)
            if lazy.is_any(lambda artifact: artifact.extension == ".swiftmodule", info.artifacts):
                swift_labels.add(info.label)
        no_module_map_labels = set([label for label in swift_labels if label not in module_map_labels])
        if no_module_map_labels:
            fallback.extend(_get_support_artifacts(_select_debug_infos(infos, lambda info: info.label in no_module_map_labels)))

    if not is_selected:
        _write_support_files(actions, all_support_artifacts + sdk_artifacts, artifacts, paths)
    elif module_maps:
        actions.dynamic_output_new(
            _select_support_files_with_module_maps(
                artifacts = artifacts,
                candidates = candidates,
                extra = own + fallback + sdk_artifacts,
                module_maps = list(set(module_maps)),
                paths = paths,
            ),
        )
    else:
        _write_support_files(actions, own + fallback + sdk_artifacts, artifacts, paths)
    return []

def _select_support_files_with_module_maps_impl(
    actions: AnalysisActions,
    candidates: list[list[Artifact]],
    extra: list[Artifact],
    module_maps: list[ArtifactValue],
    artifacts: OutputArtifact,
    paths: OutputArtifact,
) -> list[Provider]:
    pcm_names = set()
    for module_map in module_maps:
        for module in module_map.read_json():
            path = module.get("clangModulePath")
            if path:
                pcm_names.add(path.rsplit("/", 1)[-1])

    # Every `.pcm` is named after its module, at the root of the outputs of the
    # target that builds it, so the name is all that tells them apart. The
    # modulemaps are matched through the Clang module they were built with:
    # many have the same name (e.g. `swift-extended.modulemap`).
    def is_named(artifact: Artifact) -> bool:
        return artifact.extension == ".pcm" and artifact.basename in pcm_names

    selected = [artifact for group in candidates if lazy.is_any(is_named, group) for artifact in group]
    _write_support_files(actions, selected + extra, artifacts, paths)
    return []

_select_support_files_with_module_maps = dynamic_actions(
    impl = _select_support_files_with_module_maps_impl,
    attrs = {
        "artifacts": dynattrs.output(),
        "candidates": dynattrs.value(list[list[Artifact]]),
        "extra": dynattrs.value(list[Artifact]),
        "module_maps": dynattrs.list(dynattrs.artifact_value()),
        "paths": dynattrs.output(),
    },
)

_select_support_files = dynamic_actions(
    impl = _select_support_files_impl,
    attrs = {
        "artifacts": dynattrs.output(),
        "debug_info_tsets": dynattrs.value(list[ArtifactTSet]),
        "paths": dynattrs.output(),
        "sdk_debug_info_tset": dynattrs.value(ArtifactTSet),
        "selection": dynattrs.value(dict[str, typing.Any] | None),
        "targets_json": dynattrs.option(dynattrs.artifact_value()),
    },
)

# Returns the files a debugger reads from disk next to the dSYMs of the debug
# info in `debug_info_tsets`, one per binary or contained bundle. With a
# selection (`targets_json_file`, or the content of a targets file as
# `selection`), only those of the targets it selects, see
# `_targets_file_selector()`. `sdk_debug_info_tset` holds the SDKs.
def get_debug_support_files(
    ctx: AnalysisContext,
    debug_info_tsets: list[ArtifactTSet],
    sdk_debug_info_tset: ArtifactTSet,
    output_name: str,
    targets_json_file: Artifact | None = None,
    selection: dict[str, typing.Any] | None = None,
) -> AppleDebugSupportFiles:
    artifacts = ctx.actions.declare_output(output_name, dir = True, has_content_based_path = False)
    paths = ctx.actions.declare_output(output_name + ".paths", has_content_based_path = False)
    ctx.actions.dynamic_output_new(
        _select_support_files(
            artifacts = artifacts.as_output(),
            debug_info_tsets = debug_info_tsets,
            paths = paths.as_output(),
            sdk_debug_info_tset = sdk_debug_info_tset,
            selection = selection,
            targets_json = targets_json_file,
        ),
    )
    return AppleDebugSupportFiles(artifacts = artifacts, paths = artifacts.project(_SUPPORT_PATHS_FILE_NAME))

_select_dsym_archives = dynamic_actions(
    impl = _select_dsym_archives_impl,
    attrs = {
        "archives": dynattrs.output(),
        "debug_info_tset": dynattrs.value(ArtifactTSet),
        "is_any_selected_target_linked": dynattrs.value(bool),
        "kept_targets_json": dynattrs.artifact_value(),
        "metadata": dynattrs.output(),
    },
)

_select_debug_info = dynamic_actions(
    impl = _select_debug_info_impl,
    attrs = {
        "artifacts": dynattrs.output(),
        "debug_info_tset": dynattrs.value(ArtifactTSet),
        "kept_targets_json": dynattrs.option(dynattrs.artifact_value()),
        "metadata": dynattrs.output(),
        "paths": dynattrs.output(),
        "targets_json": dynattrs.artifact_value(),
    },
)

def apple_selective_debugging_impl(ctx: AnalysisContext) -> list[Provider]:
    json_type = _SelectiveDebuggingJsonType(ctx.attrs.json_type)
    filtering_strategy = _SelectiveDebuggingFilteringStrategy(ctx.attrs.filtering_strategy)
    if ctx.attrs.focused_debug_only and (
        filtering_strategy != _SelectiveDebuggingFilteringStrategy("dsym_allowlist") or json_type != _SelectiveDebuggingJsonType("targets")
    ):
        fail("`focused_debug_only` requires the `dsym_allowlist` filtering strategy and the `targets` json type.")

    scrubber = ctx.attrs._apple_tools[AppleToolsInfo].selective_debugging_scrubber
    dsym_allowlist_tool = ctx.attrs._apple_tools[AppleToolsInfo].selective_debugging_dsym_allowlist_tool

    targets_json_file = None
    spec_selection = None
    selection_args = cmd_args()
    if json_type == _SelectiveDebuggingJsonType("targets"):
        targets_json_file = ctx.attrs.targets_json_file or ctx.actions.write_json("targets.json", {"targets": []}, has_content_based_path = False)

        # If a targets json file is not provided, write an empty json file:
        selection_args.add("--targets-file")
        selection_args.add(targets_json_file)
    elif json_type == _SelectiveDebuggingJsonType("spec"):
        json_data = {
            "exclude_build_target_patterns": ctx.attrs.exclude_build_target_patterns,
            "exclude_regular_expressions": ctx.attrs.exclude_regular_expressions,
            "include_build_target_patterns": ctx.attrs.include_build_target_patterns,
            "include_regular_expressions": ctx.attrs.include_regular_expressions,
        }
        spec_selection = json_data
        spec_file = ctx.actions.write_json("selective_debugging_spec.json", json_data, has_content_based_path = False)
        selection_args.add("--spec-file")
        selection_args.add(spec_file)
    else:
        fail("Expected json_type to be either `targets` or `spec`.")
    cmd = cmd_args(scrubber, selection_args)

    selection_criteria = _selection_criteria(
        ctx.attrs.include_build_target_patterns,
        ctx.attrs.include_regular_expressions,
        ctx.attrs.exclude_build_target_patterns,
        ctx.attrs.exclude_regular_expressions,
    )

    def scrub_selected_debug_paths_file(inner_ctx: AnalysisContext, filtered_map: dict[Label, list[Artifact]], output_name: str) -> Artifact:
        package_names = [label.package for label in filtered_map.keys()]

        # In the event that _SelectiveDebuggingJsonType was "spec", we expect that `filtered_map`
        # was already filtered as part of scrubbing the binary in the apple_bundle.
        #
        # See `_maybe_scrub_binary()` in apple_bundle.bzl
        if json_type != _SelectiveDebuggingJsonType("targets"):
            return inner_ctx.actions.write(output_name, sorted(set(package_names)), has_content_based_path = False)

        def scrub_selected_debug_paths_action(dynamic_ctx: AnalysisContext, artifacts, outputs):
            targets_json = artifacts[targets_json_file].read_json()
            if _targets_file_spec(targets_json) == None:
                packages = [
                    # "cell//path/to/some/thing:target" -> "path/to/some/thing"
                    target.split("//")[1].split(":")[0]
                    for target in targets_json["targets"]
                ]
                selected_packages = filter(lambda p: p in packages, package_names)
            else:
                is_selected = _targets_file_selector(targets_json)
                selected_packages = [
                    label.package
                    for label, label_artifacts in filtered_map.items()
                    if is_selected(ArtifactInfo(label = label, artifacts = label_artifacts, tags = []))
                ]
            dynamic_ctx.actions.write(
                outputs.values()[0],
                sorted(set(selected_packages)),
            )

        output = inner_ctx.actions.declare_output(output_name, has_content_based_path = False)
        inner_ctx.actions.dynamic_output(
            dynamic = [targets_json_file],
            inputs = [],
            outputs = [output.as_output()],
            f = scrub_selected_debug_paths_action,
        )

        return output

    def select_debug_info(
        inner_ctx: AnalysisContext,
        debug_info_tset: ArtifactTSet,
        output_name: str,
        dsym_binary: Artifact | None = None,
        dsym_binary_execution_preference: LinkExecutionPreference = LinkExecutionPreference("any"),
    ) -> AppleSelectedDebugInfo:
        kept_targets_json = None
        if dsym_binary:
            kept_targets_json = inner_ctx.actions.declare_output(output_name + ".kept_targets.json", has_content_based_path = False)
            action_execution_properties = get_action_execution_attributes(dsym_binary_execution_preference)
            inner_ctx.actions.run(
                cmd_args(dsym_allowlist_tool, selection_args, "--input", dsym_binary, "--kept-targets-output", kept_targets_json.as_output()),
                category = "selective_debugging_kept_targets",
                identifier = output_name,
                prefer_local = action_execution_properties.prefer_local,
                prefer_remote = action_execution_properties.prefer_remote,
                local_only = action_execution_properties.local_only,
                force_full_hybrid_if_capable = action_execution_properties.full_hybrid,
            )
        artifacts = inner_ctx.actions.declare_output(output_name, dir = True, has_content_based_path = False)
        metadata = inner_ctx.actions.declare_output(output_name + ".selective_metadata.json", has_content_based_path = False)
        paths = inner_ctx.actions.declare_output(output_name + ".paths", has_content_based_path = False)
        inner_ctx.actions.dynamic_output_new(
            _select_debug_info(
                artifacts = artifacts.as_output(),
                debug_info_tset = debug_info_tset,
                kept_targets_json = kept_targets_json,
                metadata = metadata.as_output(),
                paths = paths.as_output(),
                targets_json = targets_json_file,
            )
        )
        return AppleSelectedDebugInfo(artifacts = artifacts, paths = artifacts.project(_SELECTED_PATHS_FILE_NAME), metadata = metadata)

    def select_dsym_archives(
        inner_ctx: AnalysisContext,
        debug_info_tset: ArtifactTSet,
        dsym_binary: Artifact,
        dsym_binary_execution_preference: LinkExecutionPreference,
        output_name: str,
        filtered_debug_info: AppleSelectiveDebuggingFilteredDebugInfo,
    ) -> AppleSelectedDsymArchives:
        kept_targets_json = inner_ctx.actions.declare_output(output_name + ".kept_targets.json", has_content_based_path = False)
        action_execution_properties = get_action_execution_attributes(dsym_binary_execution_preference)
        inner_ctx.actions.run(
            cmd_args(dsym_allowlist_tool, selection_args, "--input", dsym_binary, "--kept-targets-output", kept_targets_json.as_output()),
            category = "selective_debugging_kept_targets",
            identifier = output_name,
            prefer_local = action_execution_properties.prefer_local,
            prefer_remote = action_execution_properties.prefer_remote,
            local_only = action_execution_properties.local_only,
            force_full_hybrid_if_capable = action_execution_properties.full_hybrid,
        )
        archives = inner_ctx.actions.declare_output(output_name, dir = True, has_content_based_path = False)
        metadata = inner_ctx.actions.declare_output(output_name + ".selective_metadata.json", has_content_based_path = False)
        inner_ctx.actions.dynamic_output_new(
            _select_dsym_archives(
                archives = archives.as_output(),
                debug_info_tset = debug_info_tset,
                is_any_selected_target_linked = filtered_debug_info.is_any_selected_target_linked,
                kept_targets_json = kept_targets_json,
                metadata = metadata.as_output(),
            )
        )
        return AppleSelectedDsymArchives(artifacts = archives, metadata = metadata)

    def scrub_binary(
        inner_ctx,
        executable: Artifact,
        executable_link_execution_preference: LinkExecutionPreference,
        adhoc_codesign_tool: [RunInfo, None],
        focused_targets_labels: list[Label],
        identifier: None | str = None,
    ) -> Artifact:
        inner_cmd = cmd_args(cmd)
        subdir = "{}/".format(identifier) if identifier else ""
        output = inner_ctx.actions.declare_output("debug_scrubbed/{}{}".format(subdir, executable.short_path), has_content_based_path = False)

        action_execution_properties = get_action_execution_attributes(executable_link_execution_preference)

        # If we're provided a codesign tool, provider it to the scrubber binary so that it may sign
        # the binary after scrubbing.
        if adhoc_codesign_tool and (not _should_skip_adhoc_sign_after_scrubbing(inner_ctx)):
            inner_cmd.add(["--adhoc-codesign-tool", adhoc_codesign_tool])
        inner_cmd.add(["--input", executable])
        inner_cmd.add(["--output", output.as_output()])
        _add_persisted_targets_args(inner_ctx, inner_cmd, focused_targets_labels)
        inner_ctx.actions.run(
            inner_cmd,
            category = "scrub_binary",
            identifier = output.short_path,
            prefer_local = action_execution_properties.prefer_local,
            prefer_remote = action_execution_properties.prefer_remote,
            local_only = action_execution_properties.local_only,
            force_full_hybrid_if_capable = action_execution_properties.full_hybrid,
        )
        return output

    def filter_debug_info(inner_ctx: AnalysisContext, debug_info: TransitiveSetIterator) -> AppleSelectiveDebuggingFilteredDebugInfo:
        artifact_infos = []
        selected_target_infos = []
        is_any_selected_target_linked = False
        is_using_spec = json_type == _SelectiveDebuggingJsonType("spec")
        selected_targets_contain_swift = False
        # Targets selected because an include regular expression matches one of
        # their object files. The traversal visits the node with the objects of
        # a target before the nodes with its Swift and Clang modules, which
        # carry the same label.
        path_selected_labels = set()
        for infos in debug_info:
            for info in infos:
                is_swift_debug_info = ArtifactInfoTag("swift_debug_info") in info.tags
                is_selected = _is_label_included(info.label, selection_criteria) or info.label in path_selected_labels
                if not is_selected and _are_debug_map_paths_included(info, selection_criteria):
                    path_selected_labels.add(info.label)
                    is_selected = True

                # Once a selected target is known to be linked, there is no need to look further.
                if is_using_spec and is_selected and not is_any_selected_target_linked:
                    is_any_selected_target_linked = lazy.is_any(lambda debug_artifact: debug_artifact.extension in _OBJECT_FILE_EXTENSIONS, info.artifacts)

                if is_selected:
                    # `selected_target_infos` should only include targets explicitly selected by the user,
                    # not anything included in addition to support the debugger (e.g., `.swiftmodule` files)
                    selected_target_infos.append(info)
                if is_selected or (selected_targets_contain_swift and is_swift_debug_info):
                    # There might be a few ArtifactInfo corresponding to the same Label,
                    # so to avoid overwriting, we need to preserve all artifacts.
                    artifact_infos.append(info)
                    selected_targets_contain_swift = selected_targets_contain_swift or ArtifactInfoTag("swift_debug_info") in info.tags

        metadata_output = None
        if is_using_spec:
            metadata_output = inner_ctx.actions.write_json(
                "selective_metadata_with_spec.json",
                _generate_metadata_json_object(is_any_selected_target_linked),
                pretty = True,
                has_content_based_path = False,
            )

        return AppleSelectiveDebuggingFilteredDebugInfo(
            infos = artifact_infos,
            selected_target_infos = selected_target_infos,
            swift_modules_labels = [],
            metadata = metadata_output,
            is_any_selected_target_linked = is_any_selected_target_linked,
        )

    def generate_dsym_allowlist(
        inner_ctx,
        executable: Artifact,
        executable_link_execution_preference: LinkExecutionPreference,
        focused_targets_labels: list[Label],
    ) -> Artifact:
        output = inner_ctx.actions.declare_output("selective_debugging/{}.dsym_allowlist.yaml".format(executable.short_path), has_content_based_path = False)
        inner_cmd = cmd_args(dsym_allowlist_tool, selection_args, "--input", executable, "--output", output.as_output())
        _add_persisted_targets_args(inner_ctx, inner_cmd, focused_targets_labels)
        action_execution_properties = get_action_execution_attributes(executable_link_execution_preference)
        inner_ctx.actions.run(
            inner_cmd,
            category = "selective_debugging_dsym_allowlist",
            identifier = output.short_path,
            prefer_local = action_execution_properties.prefer_local,
            prefer_remote = action_execution_properties.prefer_remote,
            local_only = action_execution_properties.local_only,
            force_full_hybrid_if_capable = action_execution_properties.full_hybrid,
        )
        return output

    def preference_for_links(links: list[Label], deps_preferences: list[LinkExecutionPreferenceInfo]) -> LinkExecutionPreference:
        # If any dependent links were run locally, prefer that the current link is also performed locally,
        # to avoid needing to upload the previous link.
        dep_prefered_local = lazy.is_any(lambda info: info.preference == LinkExecutionPreference("local"), deps_preferences)
        if dep_prefered_local:
            return LinkExecutionPreference("local")

        # If we're not provided a list of links, we can't make an informed determination.
        if not links:
            return LinkExecutionPreference("any")

        matching_links = filter(None, [link for link in links if _is_label_included(link, selection_criteria)])

        # If more than 20% of targets being linked are also downloaded for debugging, perform the
        # link locally, as we'd need to download the object files anyway (and can skip downloading the link output).
        # Otherwise, perform the link remotely, and we'll just download the debug data separately.
        if len(matching_links) / len(links) >= _LOCAL_LINK_THRESHOLD:
            return LinkExecutionPreference("local")
        return LinkExecutionPreference("remote")

    return [
        DefaultInfo(),
        AppleSelectiveDebuggingInfo(
            scrub_binary = scrub_binary,
            filter = filter_debug_info,
            scrub_selected_debug_paths_file = scrub_selected_debug_paths_file,
            generate_dsym_allowlist = generate_dsym_allowlist if filtering_strategy == _SelectiveDebuggingFilteringStrategy("dsym_allowlist") else None,
            select_debug_info = select_debug_info if json_type == _SelectiveDebuggingJsonType("targets") else None,
            select_dsym_archives = select_dsym_archives if json_type == _SelectiveDebuggingJsonType("spec") and ctx.attrs.include_regular_expressions else None,
            # With a spec, the debug info was filtered at analysis time; the
            # criteria select again within it.
            select_support_files = lambda inner_ctx, debug_info_tsets, sdk_debug_info_tset, output_name: get_debug_support_files(
                inner_ctx,
                debug_info_tsets,
                sdk_debug_info_tset,
                output_name,
                targets_json_file = targets_json_file if json_type == _SelectiveDebuggingJsonType("targets") else None,
                selection = {"spec": spec_selection} if json_type == _SelectiveDebuggingJsonType("spec") else None,
            ),
            focused_debug_only = ctx.attrs.focused_debug_only,
        ),
        LinkExecutionPreferenceDeterminatorInfo(preference_for_links = preference_for_links),
    ]

def _add_persisted_targets_args(ctx: AnalysisContext, cmd: cmd_args, focused_targets_labels: list[Label]):
    if len(focused_targets_labels) > 0:
        additional_labels_json = ctx.actions.write_json(
            ctx.attrs.name + ".additional_labels.json",
            {"targets": [label.raw_target() for label in focused_targets_labels]},
            has_content_based_path = False,
        )
        cmd.add(["--persisted-targets-file", additional_labels_json])

def _is_label_included(label: Label, selection_criteria: _SelectionCriteria) -> bool:
    # If no include criteria are provided, we then include everything, as long as it is not excluded.
    if selection_criteria.include_build_target_patterns or selection_criteria.include_regular_expressions:
        if not _check_if_label_matches_patterns_or_expressions(
            label, selection_criteria.include_build_target_patterns, selection_criteria.include_regular_expressions
        ):
            return False

    # If included (above snippet), ensure that this target is not excluded.
    return not _check_if_label_matches_patterns_or_expressions(
        label, selection_criteria.exclude_build_target_patterns, selection_criteria.exclude_regular_expressions
    )

# Whether the scrubber or the dSYM allowlist tool would keep any object file of
# `info` because of an include regular expression, which they match against
# debug map paths: such a target must be selected for its objects to be inputs
# of the dSYM actions, even when the expression doesn't match its label.
def _are_debug_map_paths_included(info: ArtifactInfo, selection_criteria: _SelectionCriteria) -> bool:
    if not selection_criteria.include_path_regular_expressions:
        return False
    for pattern in selection_criteria.exclude_build_target_patterns:
        if pattern.matches(info.label):
            return False
    for artifact in info.artifacts:
        if artifact.extension not in _OBJECT_FILE_EXTENSIONS:
            continue
        path = _debug_map_path(info.label, artifact)
        if lazy.is_any(lambda expression: expression.match(path), selection_criteria.include_path_regular_expressions) and not lazy.is_any(
            lambda expression: expression.match(path),
            selection_criteria.exclude_path_regular_expressions,
        ):
            return True
    return False

# The debug map path of `artifact`, without what analysis can't see: the
# `buck-out/v2/gen/` prefix, the configuration or content hash, and the
# folder `declare_output()` hides from `short_path` (e.g. `__objects__`).
def _debug_map_path(label: Label, artifact: Artifact) -> str:
    return "{}/{}/__{}__/{}".format(label.cell, label.package, label.name, artifact.short_path)

# Like the scrubber, drops the cell from an expression that starts with one.
def _path_regex(expression: str) -> BuckRegex:
    double_slash_index = expression.find("//")
    return regex(expression[double_slash_index + 1 :] if double_slash_index != -1 else expression, fancy = True)

def _check_if_label_matches_patterns_or_expressions(label: Label, patterns: list[BuildTargetPattern], expressions: list[BuckRegex]) -> bool:
    for pattern in patterns:
        if pattern.matches(label):
            return True
    for expression in expressions:
        if expression.match(str(label)):
            return True
    return False
