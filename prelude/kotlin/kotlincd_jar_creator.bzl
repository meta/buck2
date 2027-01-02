# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//java:compiler_depth.bzl", "compiler_depth_for_action", "max_compiler_depth")
load(
    "@prelude//java:java_providers.bzl",
    "ClasspathSnapshotGranularity",
    "JavaCompileOutputs",  # @unused Used as a type
    "JavaCompilingDepsTSet",  # @unused Used as a type
    "JavaLibraryInfo",
    "generate_java_classpath_snapshot",
    "get_compiling_deps_tset",
    "make_compile_outputs",
)
load("@prelude//java:java_resources.bzl", "get_resources_map")
load("@prelude//java:java_toolchain.bzl", "AbiGenerationMode", "DepFiles", "JavaToolchainInfo")
load(
    "@prelude//java/plugins:java_annotation_processor.bzl",
    "AnnotationProcessorProperties",  # @unused Used as type
    "is_ksp_processor",
)
load(
    "@prelude//java/plugins:java_plugin.bzl",
    "PluginParams",  # @unused Used as type
)
load(
    "@prelude//java/utils:java_utils.bzl",
    "CustomJdkInfo",  # @unused Used as type
    "declare_prefixed_name",
)
load(
    "@prelude//jvm:cd_jar_creator_util.bzl",
    "BuildMode",
    "OutputPaths",
    "TargetType",
    "base_qualified_name",
    "declare_prefixed_output",
    "define_output_paths",
    "encode_command",
    "generate_abi_jars",
    "get_qualified_name",
    "get_source_only_abi_compiling_deps",
    "get_source_only_abi_jars",
    "prepare_cd_exe",
    "prepare_final_jar",
    "select_small_action_jvm_args",
    "setup_dep_files",
)
load(
    "@prelude//kotlin:kosabi_jar_creator.bzl",
    "KosabiActionOutputs",  # @unused Used as a type
    "KosabiMode",
    "KosabiTier",
    "classify_kosabi_tier",
    "create_kosabi_abi_jar",
    "parse_kosabi_mode",
)
load("@prelude//kotlin:kotlin_compile_spec.bzl", "RokokoCompilerMode")
load("@prelude//kotlin:kotlin_compiler_plugin_info.bzl", "abi_affecting_plugins")
load("@prelude//kotlin:kotlin_toolchain.bzl", "KotlinToolchainInfo")
load("@prelude//kotlin:kotlin_utils.bzl", "get_kotlinc_compatible_target", "jvm_abi_gen_preserves_declaration_order", "kotlinc_arg_text")
load(
    "@prelude//kotlin:kotlincd_plugin_plan.bzl",
    "ConfiguredPluginInput",  # @unused Used as a type
    "resolve_plugin_inputs",
    "write_library_plugin_plan_shadow",
)
load("@prelude//kotlin:rokoko_jar_creator.bzl", "create_rokoko_library_action", "resolve_rokoko_compiler_route")
load("@prelude//utils:argfile.bzl", "at_argfile")
load("@prelude//utils:expect.bzl", "expect")
load("@prelude//utils:utils.bzl", "map_idx")

_PLUGIN_PLAN_SHADOW_TARGET = read_root_config("kotlin", "plugin_plan_shadow_target", "")

def create_jar_artifact_kotlincd(
    actions: AnalysisActions,
    actions_identifier: [str, None],
    abi_generation_mode: [AbiGenerationMode, None],
    java_toolchain: JavaToolchainInfo,
    kotlin_toolchain: KotlinToolchainInfo,
    label: Label,
    srcs: list[Artifact],
    remove_classes: list[str],
    resources: list[Artifact],
    resources_root: [str, None],
    annotation_processor_properties: AnnotationProcessorProperties,
    plugin_params: [PluginParams, None],
    manifest_file: Artifact | None,
    source_level: int,
    target_level: int,
    deps: list[Dependency],
    required_for_source_only_abi: bool,
    source_only_abi_deps: list[Dependency],
    check_source_only_abi_classpath: bool,
    extra_arguments: cmd_args,
    additional_classpath_entries: JavaCompilingDepsTSet | None,
    bootclasspath_entries: list[Artifact],
    bootclasspath_snapshot_entries: list[Artifact],
    custom_jdk_info: CustomJdkInfo | None,
    is_building_android_binary: bool,
    friend_paths: list[Dependency],
    kotlin_compiler_plugins: list[(Dependency, dict[str, [str, cmd_args]])],
    extra_kotlinc_arguments: list,
    incremental: bool,
    language_version: str,
    is_creating_subtarget: bool = False,
    optional_dirs: list[OutputArtifact] = [],
    jar_postprocessor: [RunInfo, None] = None,
    debug_port: [int, None] = None,
    enable_depfiles: [bool, None] = True,
    track_files_which_skipped_compilation: bool = False,
    ctx: AnalysisContext | None = None,
) -> (JavaCompileOutputs, Artifact | None, dict[str, Artifact]):
    resources_map = get_resources_map(
        java_toolchain = java_toolchain,
        package = label.package,
        resources = resources,
        resources_root = resources_root,
    )

    expect(abi_generation_mode != AbiGenerationMode("source"), "abi_generation_mode: source is not supported in kotlincd")
    if abi_generation_mode == AbiGenerationMode("source_only") and language_version < "2.0":
        fail(
            'source_only ABI generation is not supported with K1 (language_version {}). Either upgrade to K2 (language_version >= 2.0) or use abi_generation_mode = "class".'.format(
                language_version
            )
        )
    rokoko_compiler_mode, rokoko_compiler_tier = resolve_rokoko_compiler_route(
        label = label,
        srcs = srcs,
        is_creating_subtarget = is_creating_subtarget,
        kotlin_toolchain = kotlin_toolchain,
        annotation_processor_properties = annotation_processor_properties,
        plugin_params = plugin_params,
        kotlin_compiler_plugins = kotlin_compiler_plugins,
        resources_map = resources_map,
        remove_classes = remove_classes,
        manifest_file = manifest_file,
        jar_postprocessor = jar_postprocessor,
        custom_jdk_info = custom_jdk_info,
        optional_dirs = optional_dirs,
    )

    # The composable applier parity rule compares the library compile with the target's own
    # source-only ABI, and only kotlincd's library and source-only ABI actions carry that contract
    # (the own-ABI option, shape defaults and an ABI dep file that records what applier inference
    # reads): a target that checks the rule keeps kotlincd for both.
    checks_composable_applier_parity = _checks_composable_applier_parity(extra_kotlinc_arguments)
    if checks_composable_applier_parity:
        rokoko_compiler_mode, rokoko_compiler_tier = None, None
    is_rokoko_native_or_fallback = rokoko_compiler_mode in (RokokoCompilerMode("native"), RokokoCompilerMode("fallback"))

    actual_abi_generation_mode = abi_generation_mode or AbiGenerationMode("class") if srcs else AbiGenerationMode("none")
    kosabi_applicability_cell_root = (
        label.cell_root
        if not is_creating_subtarget and actual_abi_generation_mode == AbiGenerationMode("source_only") and kotlin_toolchain.kosabi_applicability_plugin != None
        else None
    )
    output_paths = define_output_paths(
        actions,
        actions_identifier,
        label,
        uses_content_based_paths = True,
        declare_annotations = rokoko_compiler_mode != RokokoCompilerMode("native"),
        emit_compiler_class_to_source_map = not is_creating_subtarget,
        emit_class_names = not is_creating_subtarget,
    )

    # Only create class-abi inline for class-mode targets. For source_only targets,
    # the fallback in cd_jar_creator_util.bzl (create_abi) handles class-abi generation
    # for subtargets. This keeps the kotlincd action key config-invariant. See T264990210.
    should_create_class_abi = (
        not is_creating_subtarget
        and not is_rokoko_native_or_fallback
        and actual_abi_generation_mode == AbiGenerationMode("class")
        and kotlin_toolchain.jvm_abi_gen_plugin != None
    )
    if should_create_class_abi:
        class_abi_jar = declare_prefixed_output(actions, actions_identifier, "class-abi.jar", has_content_based_path = True)
        class_abi_output_dir = declare_prefixed_output(actions, actions_identifier, "class_abi_dir", has_content_based_path = True, dir = True)
        jvm_abi_gen = cmd_args(output_paths.jar.as_output(), format = "{}/jvm-abi-gen.jar", parent = 1)
        should_use_jvm_abi_gen = True
    else:
        class_abi_jar = None
        class_abi_output_dir = None
        jvm_abi_gen = None
        should_use_jvm_abi_gen = False

    expect(
        incremental == False
        or kosabi_applicability_cell_root == None
        or (kotlin_toolchain.kosabi_applicability_incremental and kotlin_toolchain.incremental_input_tracking),
        "Kosabi applicability requires a full compilation unless kotlin.kosabi_applicability_incremental and " + "kotlin.incremental_input_tracking are set",
    )
    should_kotlinc_run_incrementally = kotlin_toolchain.enable_incremental_compilation and incremental and rokoko_compiler_mode == None
    incremental_state_dir = (
        declare_prefixed_output(actions, actions_identifier, "incremental_state", has_content_based_path = True, dir = True)
        if rokoko_compiler_mode == None
        else None
    )
    incremental_metadata_ignored_inputs_tag = actions.artifact_tag()

    compiling_deps_tset = get_compiling_deps_tset(actions, deps, [additional_classpath_entries] if additional_classpath_entries else [])
    friend_abi_compiler_depths = {}
    for friend in friend_paths:
        info = friend.get(JavaLibraryInfo)
        if info and info.library_output:
            friend_abi_compiler_depths[info.library_output.abi] = info.library_output.abi_compiler_depth
    full_library_compiler_depth = compiler_depth_for_action(
        label, "kotlincd_jar", compiling_deps_tset, identifier = actions_identifier, additional_depth = max_compiler_depth(friend_abi_compiler_depths.values())
    )

    # Compute the reduced SO-ABI classpath for applicability checking during
    # library builds. The applicability plugin needs to know which deps will be
    # available during source-only-abi generation (only deps with
    # required_for_source_only_abi=True or in source_only_abi_deps).
    source_only_abi_applicability_classpath = cmd_args()
    source_only_abi_applicability_classpath_origins = []
    so_abi_deps = None
    if actual_abi_generation_mode == AbiGenerationMode("source_only"):
        so_abi_deps = get_source_only_abi_compiling_deps(actions, compiling_deps_tset, source_only_abi_deps, check_classpath = check_source_only_abi_classpath)
        # Availability jars cost one extra action per source_only library; only
        # incrementally-compiled targets recover that cost, so the rest keep
        # the full source-only-ABI jars on the applicability classpath.
        if kotlin_toolchain.kosabi_availability_jars != None and should_kotlinc_run_incrementally:
            # The jars themselves are inputs that no dep file covers, so any change to them would rerun
            # this compile; the availability jars change only when what the checks read changes.
            # The checks still match the compiler's binary class files against the jars themselves,
            # so those go on the command too, in the same order, under the compile classpath's dep
            # file tag: the checks read only their paths.
            source_only_abi_applicability_classpath_origins = get_source_only_abi_jars(so_abi_deps, compiling_deps_tset, source_only_abi_deps)
            source_only_abi_applicability_classpath = _availability_jars(
                actions,
                actions_identifier,
                kotlin_toolchain.kosabi_availability_jars,
                source_only_abi_applicability_classpath_origins,
            )
        else:
            source_only_abi_applicability_classpath = cmd_args(so_abi_deps.project_as_args("source_only_abi_jars"))

    # Whether an incremental round's verdict comes from applicability, which the incremental compiler does not
    # track: turning it on or off changes `incremental_config.json`, which forces a full round. Changes to the
    # reduced classpath itself are fingerprinted by kotlincd.
    incremental_applicability_config = struct(mode = "ENFORCE") if kosabi_applicability_cell_root != None and should_kotlinc_run_incrementally else None

    track_class_usage = enable_depfiles and kotlin_toolchain.track_class_usage_plugin != None

    if track_files_which_skipped_compilation and not is_rokoko_native_or_fallback:
        files_which_skipped_compilation = declare_prefixed_output(actions, actions_identifier, "files_which_skipped_compilation", has_content_based_path = True)
        jvm_abi_files_which_skipped_compilation = (
            declare_prefixed_output(actions, actions_identifier, "jvm_abi_files_which_skipped_compilation", has_content_based_path = True)
            if should_use_jvm_abi_gen
            else None
        )
    else:
        files_which_skipped_compilation = None
        jvm_abi_files_which_skipped_compilation = None

    define_kotlincd_action = partial(
        _define_kotlincd_action,
        actions,
        java_toolchain,
        kotlin_toolchain,
        srcs,
        should_create_class_abi,
        class_abi_jar,
        jvm_abi_gen,
        class_abi_output_dir,
        optional_dirs,
        track_class_usage,
        compiling_deps_tset,
        debug_port,
        incremental_metadata_ignored_inputs_tag,
        jar_postprocessor,
        files_which_skipped_compilation,
        jvm_abi_files_which_skipped_compilation,
        incremental_applicability_config,
    )

    library_classpath_jars_tag = actions.artifact_tag()
    command_builder = _command_builder(
        label = label,
        srcs = srcs,
        remove_classes = remove_classes,
        annotation_processor_properties = annotation_processor_properties,
        plugin_params = plugin_params,
        manifest_file = manifest_file,
        source_level = source_level,
        target_level = target_level,
        compiling_deps_tset = compiling_deps_tset,
        bootclasspath_entries = bootclasspath_entries,
        system_image = custom_jdk_info.system_image if custom_jdk_info else None,
        abi_generation_mode = actual_abi_generation_mode,
        resources_map = resources_map,
        extra_arguments = extra_arguments,
        use_abi_dirs = bool(not is_creating_subtarget and srcs and track_class_usage and kotlin_toolchain.dep_files == DepFiles("per_class")),
    )

    # this is required for the Kotlin compiler to be able to use jspecify annotations
    extra_kotlinc_arguments = ["-Xjspecify-annotations=strict"] + extra_kotlinc_arguments

    shadow_plugin_inputs = (
        resolve_plugin_inputs(kotlin_compiler_plugins)
        if _PLUGIN_PLAN_SHADOW_TARGET
        and srcs
        and not is_creating_subtarget
        and rokoko_compiler_mode == None
        and _PLUGIN_PLAN_SHADOW_TARGET == str(label.raw_target())
        else None
    )

    def library_extra_params(library_kotlinc_arguments: list):
        return _encode_kotlin_extra_params(
            kotlin_toolchain = kotlin_toolchain,
            kotlin_compiler_plugins = kotlin_compiler_plugins,
            shadow_plugin_inputs = shadow_plugin_inputs,
            extra_kotlinc_arguments = library_kotlinc_arguments,
            bootclasspath_entries = bootclasspath_entries,
            bootclasspath_snapshot_entries = bootclasspath_snapshot_entries,
            friend_paths = [friend_path.library_output.abi for friend_path in map_idx(JavaLibraryInfo, friend_paths) if friend_path.library_output],
            target_level = target_level,
            should_use_jvm_abi_gen = should_use_jvm_abi_gen,
            kosabi_applicability_cell_root = kosabi_applicability_cell_root,
            should_kotlinc_run_incrementally = should_kotlinc_run_incrementally,
            incremental_state_dir = incremental_state_dir,
            language_version = language_version,
            source_only_abi_applicability_classpath = source_only_abi_applicability_classpath,
            library_ksp_options = _ksp_options(
                kotlin_toolchain.library_ksp_options,
                annotation_processor_properties,
                qualified_name = base_qualified_name(label),
                sampled_by_processor = kotlin_toolchain.sampled_library_ksp_options,
            ),
            source_only_abi_applicability_classpath_origins = source_only_abi_applicability_classpath_origins,
            classpath_jars_tag = library_classpath_jars_tag,
        )

    def prepare_library_jar():
        return prepare_final_jar(
            actions = actions,
            actions_identifier = actions_identifier,
            output_paths = output_paths,
            output = None,
            additional_compiled_srcs = None,
            jar_builder = java_toolchain.jar_builder,
            jar_postprocessor = jar_postprocessor,
            jar_postprocessor_runner = java_toolchain.postprocessor_runner[RunInfo] if java_toolchain.postprocessor_runner else None,
            zip_scrubber = java_toolchain.zip_scrubber,
            uses_content_based_paths = True,
            postprocessor_merged_into_compile_action = jar_postprocessor != None,
        )

    # The library compile, defined once its own source-only ABI is: with the composable applier
    # parity rule on, it reads that jar and compares the appliers it writes with the ones there,
    # and writes its report when it passes. A Rokoko compiler route, which a target that checks the
    # rule never takes, defines it first.
    library = {}
    plan_target = (
        label
        if _PLUGIN_PLAN_TARGET
        and _PLUGIN_PLAN_TARGET == str(label.raw_target())
        and srcs
        and not is_creating_subtarget
        and not should_kotlinc_run_incrementally
        and not checks_composable_applier_parity
        else None
    )

    rokoko_library_outputs = None
    if rokoko_compiler_mode != None:
        kotlin_extra_params = library_extra_params(extra_kotlinc_arguments)
        encoded_kotlincd_for_rokoko = None
        if rokoko_compiler_mode in (RokokoCompilerMode("shadow"), RokokoCompilerMode("fallback")):
            library_command_builder = command_builder(
                kotlin_extra_params = kotlin_extra_params,
                provide_classpath_snapshot = False,
                incremental_metadata_ignored_inputs_tag = None,
            )
            encoded_kotlincd_for_rokoko = library_command_builder(
                build_mode = BuildMode("LIBRARY"),
                target_type = TargetType("library"),
                output_paths = output_paths,
                classpath_jars_tag = library_classpath_jars_tag,
                source_only_abi_compiling_deps = None,
                track_class_usage = track_class_usage,
            )
        rokoko_library_outputs = create_rokoko_library_action(
            actions = actions,
            actions_identifier = actions_identifier,
            label = label,
            mode = rokoko_compiler_mode,
            tier = rokoko_compiler_tier,
            java_toolchain = java_toolchain,
            kotlin_toolchain = kotlin_toolchain,
            srcs = srcs,
            compiling_deps_tset = compiling_deps_tset,
            bootclasspath_entries = bootclasspath_entries,
            friend_paths = friend_paths,
            target_level = target_level,
            language_version = language_version,
            kotlin_compiler_plugins = kotlin_compiler_plugins,
            extra_kotlinc_arguments = extra_kotlinc_arguments,
            resources_map = resources_map,
            remove_classes = remove_classes,
            manifest_file = manifest_file,
            jar_postprocessor = jar_postprocessor,
            output_paths = output_paths,
            classpath_jars_tag = library_classpath_jars_tag,
            enable_depfiles = enable_depfiles,
            track_class_usage = track_class_usage,
            additional_compiler_depth = max_compiler_depth(friend_abi_compiler_depths.values()),
            qualified_name = base_qualified_name(label),
            encoded_kotlincd_command = encoded_kotlincd_for_rokoko,
            should_create_class_abi = should_create_class_abi,
            class_abi_jar = class_abi_jar,
            jvm_abi_gen = jvm_abi_gen,
            class_abi_output_dir = class_abi_output_dir,
            optional_dirs = optional_dirs,
            incremental_state_dir = incremental_state_dir,
            files_which_skipped_compilation = files_which_skipped_compilation,
            jvm_abi_files_which_skipped_compilation = jvm_abi_files_which_skipped_compilation,
            debug_port = debug_port,
            small_action_jvm_args = _kotlincd_small_action_jvm_args(base_qualified_name(label), srcs, kotlin_toolchain),
        )
        full_library_compiler_depth = rokoko_library_outputs.compiler_depth
        library["proto"] = rokoko_library_outputs.proto
        library["used_jars_json"] = rokoko_library_outputs.used_jars_json
        library["final_jar_output"] = prepare_library_jar()
        library["applicability_report"] = None

    def define_library(own_source_only_abi: Artifact | None) -> Artifact:
        if "final_jar_output" in library:
            return library["final_jar_output"].final_jar
        library_kotlinc_arguments = extra_kotlinc_arguments
        applicability_report = None
        if own_source_only_abi != None and kosabi_applicability_cell_root != None and _checks_composable_applier_parity(extra_kotlinc_arguments):
            parity_abi = (
                _without_resources(actions, actions_identifier, java_toolchain.jar_builder, own_source_only_abi, resources_map)
                if resources_map and should_kotlinc_run_incrementally
                else own_source_only_abi
            )
            library_kotlinc_arguments = extra_kotlinc_arguments + ["-P", cmd_args(parity_abi, format = _OWN_SOURCE_ONLY_ABI_OPTION + "{}")]

            # Only a compile that enforces the rule writes the report its validation reads: one that
            # only logs the rule's findings passes with them.
            if _composable_applier_parity_mode(extra_kotlinc_arguments) == "true":
                applicability_report = declare_prefixed_output(actions, actions_identifier, "applicability_report.json", has_content_based_path = True)
                library_kotlinc_arguments = library_kotlinc_arguments + [
                    "-P",
                    cmd_args(applicability_report.as_output(), format = _READY_REPORT_FILE_OPTION + "{}"),
                ]
        library_command_builder = command_builder(
            kotlin_extra_params = library_extra_params(library_kotlinc_arguments),
            provide_classpath_snapshot = should_kotlinc_run_incrementally,
            incremental_metadata_ignored_inputs_tag = incremental_metadata_ignored_inputs_tag if should_kotlinc_run_incrementally else None,
        )
        command = library_command_builder(
            build_mode = BuildMode("LIBRARY"),
            target_type = TargetType("library"),
            output_paths = output_paths,
            classpath_jars_tag = library_classpath_jars_tag,
            source_only_abi_compiling_deps = None,
            track_class_usage = track_class_usage,
        )
        plan = declare_prefixed_output(actions, actions_identifier, "effective_plugin_plan.json", has_content_based_path = True) if plan_target != None else None
        proto, used_jars_json = define_kotlincd_action(
            category_prefix = "",
            actions_identifier = actions_identifier,
            encoded_command = command,
            qualified_name = base_qualified_name(label),
            output_paths = output_paths,
            classpath_jars_tag = library_classpath_jars_tag,
            abi_dir = class_abi_output_dir if should_create_class_abi else None,
            target_type = TargetType("library"),
            is_creating_subtarget = is_creating_subtarget,
            incremental_state_dir = incremental_state_dir,
            should_action_run_incrementally = should_kotlinc_run_incrementally,
            plugin_plan = plan,
            plugin_plan_target = plan_target,
        )
        library["plugin_plan"] = plan
        final_jar_output = prepare_library_jar()
        library["proto"] = proto
        library["used_jars_json"] = used_jars_json
        library["final_jar_output"] = final_jar_output
        library["applicability_report"] = applicability_report
        if shadow_plugin_inputs != None:
            library["plugin_plan_shadow"] = write_library_plugin_plan_shadow(actions, actions_identifier, label, shadow_plugin_inputs)
        return final_jar_output.final_jar

    if not is_creating_subtarget:
        source_only_friend_abis = get_source_only_friend_path_abis(friend_paths, source_only_abi_deps)
        rokoko_kosabi_bin = (
            kotlin_toolchain.rokoko_kosabi_bin
            if not checks_composable_applier_parity
            and is_rokoko_kosabi_cohort_eligible(
                label = label,
                srcs = srcs,
                annotation_processor_properties = annotation_processor_properties,
                actual_abi_generation_mode = actual_abi_generation_mode,
                kotlin_toolchain = kotlin_toolchain,
            )
            else None
        )
        abi_kotlin_extra_params_builder = partial(
            _encode_kotlin_extra_params,
            kotlin_toolchain = kotlin_toolchain,
            kotlin_compiler_plugins = abi_affecting_plugins(kotlin_compiler_plugins),
            extra_kotlinc_arguments = extra_kotlinc_arguments,
            bootclasspath_entries = bootclasspath_entries,
            bootclasspath_snapshot_entries = bootclasspath_snapshot_entries,
            friend_paths = source_only_friend_abis,
            target_level = target_level,
            should_use_jvm_abi_gen = should_use_jvm_abi_gen,
            kosabi_applicability_cell_root = None,
            should_kotlinc_run_incrementally = False,
            incremental_state_dir = None,
            language_version = language_version,
            source_only_abi_applicability_classpath = cmd_args(),
            kosabi_jvm_abi_gen_options = kotlin_toolchain.kosabi_jvm_abi_gen_options
            + _kosabi_member_order_options(kotlin_toolchain, extra_kotlinc_arguments)
            + _compose_shape_default_options(kosabi_applicability_cell_root, extra_kotlinc_arguments),
            source_only_abi_ksp_options = _ksp_options(kotlin_toolchain.source_only_abi_ksp_options, annotation_processor_properties),
            rokoko_kosabi_bin = rokoko_kosabi_bin,
        )

        fallback_abi_kotlin_extra_params_builder = (
            partial(
                _encode_kotlin_extra_params,
                kotlin_toolchain = kotlin_toolchain,
                kotlin_compiler_plugins = abi_affecting_plugins(kotlin_compiler_plugins),
                extra_kotlinc_arguments = extra_kotlinc_arguments,
                bootclasspath_entries = bootclasspath_entries,
                bootclasspath_snapshot_entries = bootclasspath_snapshot_entries,
                friend_paths = source_only_friend_abis,
                target_level = target_level,
                should_use_jvm_abi_gen = should_use_jvm_abi_gen,
                kosabi_applicability_cell_root = None,
                should_kotlinc_run_incrementally = False,
                incremental_state_dir = None,
                language_version = language_version,
                source_only_abi_applicability_classpath = cmd_args(),
                kosabi_jvm_abi_gen_options = kotlin_toolchain.kosabi_jvm_abi_gen_options
                + _kosabi_member_order_options(kotlin_toolchain, extra_kotlinc_arguments),
                source_only_abi_ksp_options = _ksp_options(kotlin_toolchain.source_only_abi_ksp_options, annotation_processor_properties),
                rokoko_kosabi_bin = None,
            )
            if rokoko_kosabi_bin != None
            else abi_kotlin_extra_params_builder
        )

        additional_compiler_depth = max_compiler_depth([friend_abi_compiler_depths[abi] for abi in source_only_friend_abis])
        kosabi_outputs = (
            None
            if checks_composable_applier_parity
            else try_create_rokoko_kosabi_abi_jar(
                ctx = ctx,
                actions = actions,
                actions_identifier = actions_identifier,
                label = label,
                actual_abi_generation_mode = actual_abi_generation_mode,
                java_toolchain = java_toolchain,
                kotlin_toolchain = kotlin_toolchain,
                srcs = srcs,
                remove_classes = remove_classes,
                resources_map = resources_map,
                annotation_processor_properties = annotation_processor_properties,
                plugin_params = plugin_params,
                manifest_file = manifest_file,
                target_level = target_level,
                bootclasspath_entries = bootclasspath_entries,
                source_only_friend_abis = source_only_friend_abis,
                kotlin_compiler_plugins = kotlin_compiler_plugins,
                extra_kotlinc_arguments = extra_kotlinc_arguments,
                language_version = language_version,
                so_abi_deps = so_abi_deps,
                additional_compiler_depth = additional_compiler_depth,
                command_builder = command_builder,
                abi_kotlin_extra_params_builder = fallback_abi_kotlin_extra_params_builder,
                debug_port = debug_port,
            )
        )

        # kotlincd does not support source abi
        class_abi, _, source_only_abi, classpath_abi, classpath_abi_dir, abi_compiler_depth = generate_abi_jars(
            actions = actions,
            actions_identifier = actions_identifier,
            label = label,
            abi_generation_mode = actual_abi_generation_mode,
            additional_compiled_srcs = None,
            is_building_android_binary = is_building_android_binary,
            class_abi_generator = java_toolchain.class_abi_generator,
            final_jar = define_library,
            compiling_deps_tset = compiling_deps_tset,
            source_only_abi_deps = source_only_abi_deps,
            check_source_only_abi_classpath = check_source_only_abi_classpath,
            class_abi_jar = class_abi_jar,
            class_abi_output_dir = class_abi_output_dir,
            track_class_usage = kotlin_toolchain.track_class_usage_plugin != None,
            encode_abi_command = command_builder,
            define_action = define_kotlincd_action,
            uses_content_based_paths = True,
            kotlin_extra_params_builder = abi_kotlin_extra_params_builder,
            source_only_abi_compiling_deps = so_abi_deps,
            compiler_category = "kotlincd_jar",
            full_library_compiler_depth = full_library_compiler_depth,
            additional_compiler_depth = additional_compiler_depth,
            source_only_abi_override = kosabi_outputs,
        )
        abi_jar_snapshot = generate_java_classpath_snapshot(
            actions, java_toolchain.cp_snapshot_generator, ClasspathSnapshotGranularity("CLASS_MEMBER_LEVEL"), classpath_abi, actions_identifier
        )
        sub_target_outputs = {}
        if files_which_skipped_compilation:
            sub_target_outputs["files_which_skipped_compilation"] = files_which_skipped_compilation
        if jvm_abi_files_which_skipped_compilation:
            sub_target_outputs["jvm_abi_files_which_skipped_compilation"] = jvm_abi_files_which_skipped_compilation
        if rokoko_library_outputs != None:
            sub_target_outputs["kotlin_compile_spec_json"] = rokoko_library_outputs.spec_json
            if rokoko_library_outputs.shadow_report != None:
                sub_target_outputs["rokoko_shadow_report"] = rokoko_library_outputs.shadow_report
        if library.get("plugin_plan") != None:
            sub_target_outputs[_PLUGIN_PLAN_SUBTARGET] = library["plugin_plan"]
        if library["applicability_report"]:
            sub_target_outputs[APPLICABILITY_REPORT_SUB_TARGET] = library["applicability_report"]
        if "plugin_plan_shadow" in library:
            sub_target_outputs["kotlin_plugin_plan_shadow"] = library["plugin_plan_shadow"]
        return (
            make_compile_outputs(
                full_library = library["final_jar_output"].final_jar,
                preprocessed_library = library["final_jar_output"].preprocessed_jar,
                compiler_deps = compiling_deps_tset,
                class_abi = class_abi,
                source_only_abi = source_only_abi,
                classpath_abi = classpath_abi,
                classpath_abi_dir = classpath_abi_dir,
                full_library_compiler_depth = full_library_compiler_depth,
                abi_compiler_depth = abi_compiler_depth,
                required_for_source_only_abi = required_for_source_only_abi,
                annotation_processor_output = output_paths.annotations,
                incremental_state_dir = incremental_state_dir,
                abi_jar_snapshot = abi_jar_snapshot,
                used_jars_json = library["used_jars_json"],
                compiler_class_to_source_map = output_paths.compiler_class_to_source_map,
                class_names = output_paths.class_names,
            ),
            library["proto"],
            sub_target_outputs,
        )
    else:
        define_library(None)
        full_jar_snapshot = generate_java_classpath_snapshot(
            actions,
            java_toolchain.cp_snapshot_generator,
            ClasspathSnapshotGranularity("CLASS_MEMBER_LEVEL"),
            library["final_jar_output"].final_jar,
            actions_identifier,
        )
        return (
            make_compile_outputs(
                full_library = library["final_jar_output"].final_jar,
                preprocessed_library = library["final_jar_output"].preprocessed_jar,
                compiler_deps = compiling_deps_tset,
                required_for_source_only_abi = required_for_source_only_abi,
                annotation_processor_output = output_paths.annotations,
                abi_jar_snapshot = full_jar_snapshot,
                full_library_compiler_depth = full_library_compiler_depth,
                abi_compiler_depth = full_library_compiler_depth,
                used_jars_json = library["used_jars_json"],
            ),
            library["proto"],
            {},
        )

_APPLICABILITY_PLUGIN_OPTION_PREFIX = "plugin:com.facebook.kotlin.compilerplugins.kosabiapplicability:"
_COMPOSABLE_APPLIER_PARITY_OPTION = _APPLICABILITY_PLUGIN_OPTION_PREFIX + "check-composable-applier-parity="
# `true` enforces the rule; `log` runs it with its findings logged. Both read the own source-only ABI.
_COMPOSABLE_APPLIER_PARITY_MODES = ("true", "log")
_OWN_SOURCE_ONLY_ABI_OPTION = _APPLICABILITY_PLUGIN_OPTION_PREFIX + "own-source-only-abi="
_READY_REPORT_FILE_OPTION = _APPLICABILITY_PLUGIN_OPTION_PREFIX + "ready-report-file="

# The sub-target holding the applicability report of a library compile that runs the composable
# applier parity rule. The compile writes the report only when it passes.
APPLICABILITY_REPORT_SUB_TARGET = "applicability_report"

def composable_applier_parity_validation(actions: AnalysisActions, applicability_report: Artifact) -> ValidationSpec:
    """The validation that the library compile passed the composable applier parity rule. Every
    build whose graph holds the library runs it, so a build that only compiles against the library's
    source-only ABI also fails when that compile does."""
    result = actions.declare_output("composable_applier_parity.json")

    def write_result(ctx: AnalysisContext, artifacts, outputs):
        ctx.actions.write_json(outputs[result], _validation_result(artifacts[applicability_report].read_json()))

    actions.dynamic_output(dynamic = [applicability_report], inputs = [], outputs = [result.as_output()], f = write_result)
    return ValidationSpec(name = "composable_applier_parity", validation_result = result)

def _validation_result(report: dict) -> dict:
    """Success for a READY report; for any other, a failure naming its findings and analysis issues."""
    if report.get("status") == "READY" and report.get("complete") == True:
        return {"data": {"status": "success"}, "version": 1}
    lines = ["{}: composable applier parity is {}".format(report.get("target"), report.get("status"))]
    for finding in report.get("findings", []):
        location = finding.get("location", {})
        lines.append(
            "- {} at {}//{}:{}: {} Fix: {}".format(
                finding.get("ruleId"),
                location.get("cell"),
                location.get("path", "<generated>"),
                location.get("startLine", "?"),
                finding.get("summary"),
                finding.get("bestFix", {}).get("summary"),
            )
        )
    for issue in report.get("analysisIssues", []):
        lines.append("- {}: {}".format(issue.get("reasonCode"), issue.get("explanation")))
    return {"data": {"message": "\n".join(lines), "status": "failure"}, "version": 1}

def _composable_applier_parity_mode(extra_kotlinc_arguments: list) -> str | None:
    """The composable applier parity rule's mode, `true` or `log`, or None when the rule is off: its
    option as a plugin value on its own or comma-joined with others, after `-P` or in the same
    argument."""
    for arg in extra_kotlinc_arguments:
        text = kotlinc_arg_text(arg)
        if text.startswith("-P"):
            text = text[len("-P") :]
        for option in text.split(","):
            if option.startswith(_COMPOSABLE_APPLIER_PARITY_OPTION):
                mode = option[len(_COMPOSABLE_APPLIER_PARITY_OPTION) :]
                if mode in _COMPOSABLE_APPLIER_PARITY_MODES:
                    return mode
    return None

def _checks_composable_applier_parity(extra_kotlinc_arguments: list) -> bool:
    """Whether the composable applier parity rule is on, enforcing or logging."""
    return _composable_applier_parity_mode(extra_kotlinc_arguments) != None

def _availability_jars(actions: AnalysisActions, actions_identifier: [str, None], tool: Dependency, jars: list[Artifact]) -> cmd_args:
    """The availability jars of `jars`, in the same order: see AvailabilityJars."""
    # The i-th availability jar is `<output>/<i>/<cell>.<package>.<target>/<jar name>`, so the compile
    # command still shows which dependency each one stands for.
    names = [_availability_jar_name(jar) for jar in jars]
    args = []
    for name, jar in zip(names, jars):
        args.extend([name, jar])
    output = declare_prefixed_output(actions, actions_identifier, "source_only_abi_availability_jars", has_content_based_path = True, dir = True)
    actions.run(
        cmd_args(
            tool[RunInfo],
            output.as_output(),
            at_argfile(
                actions = actions,
                name = declare_prefixed_name("source_only_abi_availability_jars.args", actions_identifier),
                args = args,
                has_content_based_path = True,
            ),
        ),
        category = "kosabi_availability_jars",
        identifier = actions_identifier,
    )
    return cmd_args([cmd_args(output, format = "{}/" + str(index) + "/" + name) for index, name in enumerate(names)])

def _availability_jar_name(jar: Artifact) -> str:
    # Classpath jars are build outputs, so they have an owner.
    owner = jar.owner
    return "{}.{}.{}/{}".format(owner.cell, owner.package.replace("/", "."), owner.name, jar.basename)

def _kosabi_member_order_options(kotlin_toolchain: KotlinToolchainInfo, extra_kotlinc_arguments: list) -> list[str]:
    """The k2-jvm-abi-gen options that order the members of the source-only ABI as the class ABI of
    a class-mode target orders them."""

    # jvm-abi-gen writes that class ABI, sorting its members unless the target sets jvm-abi-gen's
    # preserveDeclarationOrder option. Without jvm-abi-gen, the class ABI generator keeps the
    # order of the library jar.
    if kotlin_toolchain.jvm_abi_gen_plugin == None or jvm_abi_gen_preserves_declaration_order(extra_kotlinc_arguments):
        return []
    return ["preserveDeclarationOrder=false"]

def _compose_shape_default_options(kosabi_applicability_cell_root, extra_kotlinc_arguments: list) -> list[str]:
    """The k2-jvm-abi-gen option that gives a composable whose applier code off the source-only
    classpath leaves undecided its shape's default: only where the library compile enforces the
    composable applier parity rule, which fails the library whenever that default differs from the
    compiler's applier. A library that only logs the rule's findings gets no default.

    The source-only ABI carries no verdict of its own, built standalone or served from a cache: a
    build that compiles a consumer without requesting the provider's library compile can compile
    against a wrong default. The default is checked only where the provider's library compile runs:
    app builds, the CI builds that include it, and land."""
    if kosabi_applicability_cell_root == None or _composable_applier_parity_mode(extra_kotlinc_arguments) != "true":
        return []
    return ["composeShapeDefaults=true"]

def get_source_only_friend_path_abis(friend_paths: list[Dependency], source_only_abi_deps: list[Dependency]) -> list[Artifact]:
    """Returns friend ABI jars restricted to the source-only ABI classpath."""
    if not friend_paths:
        return []

    # Friendship grants internal access to a library already on the classpath; it does not add
    # that library to the classpath. Passing an excluded friend's jar to a source-only action
    # therefore only creates an unnecessary build dependency.
    # Match the reduced classpath by artifact, including aliases of the same library.
    explicit_abis = set()
    for dep in source_only_abi_deps:
        info = dep.get(JavaLibraryInfo)
        if info and info.library_output:
            explicit_abis.add(info.library_output.abi)

    friends = []
    for dep in friend_paths:
        info = dep.get(JavaLibraryInfo)
        if not info or not info.library_output:
            continue
        entry = info.library_output
        if entry.required_for_source_only_abi or entry.abi in explicit_abis:
            friends.append(entry.abi)
    return friends

def _encode_kotlin_extra_params(
    kotlin_toolchain: KotlinToolchainInfo,
    kotlin_compiler_plugins: list[(Dependency, dict[str, [str, cmd_args]])],
    extra_kotlinc_arguments: list,
    bootclasspath_entries: list[Artifact],
    bootclasspath_snapshot_entries: list[Artifact],
    friend_paths: list[Artifact],
    target_level: int,
    should_use_jvm_abi_gen: bool,
    kosabi_applicability_cell_root,
    should_kotlinc_run_incrementally: bool,
    incremental_state_dir: Artifact | None,
    language_version: str,
    source_only_abi_applicability_classpath: cmd_args = cmd_args(),
    source_only_abi_applicability_classpath_origins: list[Artifact] = [],
    classpath_jars_tag: ArtifactTag | None = None,
    kosabi_jvm_abi_gen_options: list[str] = [],
    source_only_abi_ksp_options: list[str] = [],
    library_ksp_options: list[str] = [],
    rokoko_kosabi_bin: Dependency | None = None,
    shadow_plugin_inputs: dict[Artifact, ConfiguredPluginInput] | None = None,
):
    kosabiPluginOptionsMap = {}

    if kotlin_toolchain.kosabi_stubs_gen_k2_plugin != None:
        kosabiPluginOptionsMap["kosabi_stubs_gen_k2_plugin"] = kotlin_toolchain.kosabi_stubs_gen_k2_plugin

    if kosabi_applicability_cell_root != None:
        kosabiPluginOptionsMap["kosabi_applicability_plugin"] = kotlin_toolchain.kosabi_applicability_plugin
        kosabiPluginOptionsMap["kosabi_applicability_cell_root"] = cmd_args(kosabi_applicability_cell_root, delimiter = "")

    if kotlin_toolchain.kosabi_jvm_abi_gen_k2_plugin != None:
        kosabiPluginOptionsMap["kosabi_jvm_abi_gen_k2_plugin"] = kotlin_toolchain.kosabi_jvm_abi_gen_k2_plugin

    # Rokoko stubgen .so (prototype engine). Present only when
    # kotlin.stubgen_engine=rokoko; the Java side branches on its presence.
    # Excluded from main-compile -Xplugin args in KosabiPluginOptions.
    if kotlin_toolchain.rokoko_stubgen_so != None:
        kosabiPluginOptionsMap["rokoko_stubgen_so"] = kotlin_toolchain.rokoko_stubgen_so[DefaultInfo].default_outputs[0]

    # Native Kosabi shadow binary. Attached only to matched source-only-abi cohort targets
    # so unmatched targets keep identical action keys and zero extra inputs.
    if rokoko_kosabi_bin != None:
        kosabiPluginOptionsMap["rokoko_kosabi_bin"] = rokoko_kosabi_bin[DefaultInfo].default_outputs[0]

    # Only a non-empty list is encoded, so an action without such options keeps its key.
    optional_params = {}
    if source_only_abi_ksp_options:
        optional_params["sourceOnlyAbiKspOptions"] = source_only_abi_ksp_options
    if library_ksp_options:
        optional_params["libraryKspOptions"] = library_ksp_options

    # Only availability jars have origins; leaving the field out otherwise keeps every other
    # compile command unchanged.
    if source_only_abi_applicability_classpath_origins:
        expect(classpath_jars_tag != None, "applicabilityClasspathOrigins requires classpath_jars_tag")
        optional_params["applicabilityClasspathOrigins"] = classpath_jars_tag.tag_artifacts(cmd_args(source_only_abi_applicability_classpath_origins))

    compiler_plugins = (
        {artifact: {"params": plugin.options} for artifact, plugin in shadow_plugin_inputs.items()}
        if shadow_plugin_inputs != None
        else {plugin[DefaultInfo].default_outputs[0]: {"params": plugin_options} for plugin, plugin_options in kotlin_compiler_plugins}
    )
    return struct(
        extraClassPaths = bootclasspath_entries,
        extraClassPathSnapshots = bootclasspath_snapshot_entries if should_kotlinc_run_incrementally else [],
        standardLibraryClassPath = kotlin_toolchain.kotlin_stdlib[JavaLibraryInfo].library_output.full_library,
        annotationProcessingClassPath = kotlin_toolchain.annotation_processing_jar[JavaLibraryInfo].library_output.full_library,
        jvmAbiGenPlugin = kotlin_toolchain.jvm_abi_gen_plugin,
        kotlinCompilerPlugins = compiler_plugins,
        kosabiPluginOptions = struct(**kosabiPluginOptionsMap),
        friendPaths = friend_paths,
        kotlinHomeLibraries = kotlin_toolchain.kotlin_home_libraries,
        jvmTarget = get_kotlinc_compatible_target(str(target_level)),
        shouldUseJvmAbiGen = should_use_jvm_abi_gen,
        shouldVerifySourceOnlyAbiConstraints = kosabi_applicability_cell_root != None,
        extraKotlincArguments = extra_kotlinc_arguments,
        depTrackerPlugin = kotlin_toolchain.track_class_usage_plugin,
        shouldKotlincRunIncrementally = should_kotlinc_run_incrementally,
        shouldKosabiUseShallowClassUsage = kotlin_toolchain.kosabi_shallow_class_usage,
        kosabiAbiValidationMode = kotlin_toolchain.kosabi_abi_validation_mode,
        kosabiJvmAbiGenOptions = kosabi_jvm_abi_gen_options,
        disableKosabiKeptBodyStubCheck = not kotlin_toolchain.kosabi_kept_body_stub_check,
        shouldReclaimReadOnlyOutputs = kotlin_toolchain.reclaim_read_only_outputs,
        incrementalStateDir = incremental_state_dir.as_output() if incremental_state_dir else None,
        languageVersion = language_version,
        javaBinary = cmd_args(kotlin_toolchain.java_binary_for_kotlincd[RunInfo], delimiter = " ") if kotlin_toolchain.java_binary_for_kotlincd else "",
        applicabilityClasspath = source_only_abi_applicability_classpath,
        shouldTrackIncrementalInputs = kotlin_toolchain.incremental_input_tracking,
        **optional_params,
    )

def _in_ksp_options_sample(processor: str, qualified_name: str, per_mille: int) -> bool:
    # The `ksp_options_sample_v1:<processor>:` salt keeps each processor's cohort independent of
    # the others and of the JIT/AOT/Kosabi A/B splits. To recompute offline:
    # `Math.floorMod(("ksp_options_sample_v1:" + processor + ":" + "cell//path:name").hashCode(), 1000) < per_mille`.
    if per_mille <= 0:
        return False
    if per_mille >= 1000:
        return True
    return hash("ksp_options_sample_v1:" + processor + ":" + qualified_name.split("[")[0]) % 1000 < per_mille

def _ksp_options(
    by_processor: dict[str, list[str]],
    annotation_processor_properties: AnnotationProcessorProperties,
    qualified_name: str | None = None,
    sampled_by_processor: dict[str, (int, list[str])] | None = None,
) -> list[str]:
    """The toolchain's KSP options (`source_only_abi_ksp_options` or `library_ksp_options`, plus
    any in-sample `sampled_library_ksp_options`) for the processors this target runs."""
    if not by_processor and not sampled_by_processor:
        return []
    options = []
    for annotation_processor in annotation_processor_properties.annotation_processors:
        for name in annotation_processor.processors:
            options.extend(by_processor.get(name, []))
            if sampled_by_processor != None and qualified_name != None and name in sampled_by_processor:
                per_mille, sampled_options = sampled_by_processor[name]
                if _in_ksp_options_sample(name, qualified_name, per_mille):
                    options.extend(sampled_options)
    return options

def library_ksp_options(kotlin_toolchain: KotlinToolchainInfo, annotation_processor_properties: AnnotationProcessorProperties, label: Label) -> list[str]:
    """The `option=value` KSP options that the library action of `label` gives KSP2 (`libraryKspOptions`)."""
    return _ksp_options(
        kotlin_toolchain.library_ksp_options,
        annotation_processor_properties,
        qualified_name = base_qualified_name(label),
        sampled_by_processor = kotlin_toolchain.sampled_library_ksp_options,
    )

def _command_builder(
    label: Label,
    srcs: list[Artifact],
    remove_classes: list[str],
    annotation_processor_properties: AnnotationProcessorProperties,
    plugin_params: [PluginParams, None],
    manifest_file: Artifact | None,
    source_level: int,
    target_level: int,
    compiling_deps_tset: [JavaCompilingDepsTSet, None],
    bootclasspath_entries: list[Artifact],
    system_image: Artifact | None,
    abi_generation_mode: AbiGenerationMode,
    resources_map: dict[str, Artifact],
    extra_arguments: cmd_args,
    use_abi_dirs: bool,
):
    return partial(
        _encode_kotlin_command,
        label = label,
        srcs = srcs,
        remove_classes = remove_classes,
        annotation_processor_properties = annotation_processor_properties,
        plugin_params = plugin_params,
        manifest_file = manifest_file,
        source_level = source_level,
        target_level = target_level,
        compiling_deps_tset = compiling_deps_tset,
        bootclasspath_entries = bootclasspath_entries,
        system_image = system_image,
        abi_generation_mode = abi_generation_mode,
        resources_map = resources_map,
        extra_arguments = extra_arguments,
        use_abi_dirs = use_abi_dirs,
    )

def _encode_kotlin_command(
    label: Label,
    srcs: list[Artifact],
    remove_classes: list[str],
    annotation_processor_properties: AnnotationProcessorProperties,
    plugin_params: [PluginParams, None],
    manifest_file: Artifact | None,
    source_level: int,
    target_level: int,
    compiling_deps_tset: [JavaCompilingDepsTSet, None],
    bootclasspath_entries: list[Artifact],
    system_image: Artifact | None,
    abi_generation_mode: AbiGenerationMode,
    resources_map: dict[str, Artifact],
    extra_arguments: cmd_args,
    kotlin_extra_params: [struct, None],
    provide_classpath_snapshot: bool,
    use_abi_dirs: bool,
    incremental_metadata_ignored_inputs_tag: ArtifactTag | None = None,
):
    return partial(
        encode_command,
        label = label,
        srcs = srcs,
        remove_classes = remove_classes,
        annotation_processor_properties = annotation_processor_properties,
        plugin_params = plugin_params,
        manifest_file = manifest_file,
        source_level = source_level,
        target_level = target_level,
        compiling_deps_tset = compiling_deps_tset,
        bootclasspath_entries = bootclasspath_entries,
        system_image = system_image,
        abi_generation_mode = abi_generation_mode,
        resources_map = resources_map,
        extra_arguments = extra_arguments,
        kotlin_extra_params = kotlin_extra_params,
        provide_classpath_snapshot = provide_classpath_snapshot,
        use_abi_dirs = use_abi_dirs,
        incremental_metadata_ignored_inputs_tag = incremental_metadata_ignored_inputs_tag,
    )

def _kotlincd_small_action_jvm_args(
    qualified_name: str,
    srcs: list[Artifact],
    kotlin_toolchain: KotlinToolchainInfo,
) -> list[str]:
    return select_small_action_jvm_args(
        qualified_name = qualified_name,
        srcs = srcs,
        small_action_jvm_args = kotlin_toolchain.kotlincd_small_action_jvm_args,
        max_srcs = kotlin_toolchain.kotlincd_small_action_max_srcs,
        allowed_src_archives = kotlin_toolchain.kotlincd_small_action_allowed_src_archives,
        ab_target_percent = kotlin_toolchain.kotlincd_small_action_ab_target_percent,
        ab_max_srcs = kotlin_toolchain.kotlincd_small_action_ab_max_srcs,
        ab_salt = "kotlincd_jit:",
    )

_ROKOKO_KOSABI_COHORT_SALT = "rokoko_kosabi_v1:"
_ROKOKO_KOSABI_TIER1_SERVE_SALT = "rokoko_kosabi_tier1_serve_v1:"
_ROKOKO_KOSABI_TIER2_SERVE_SALT = "rokoko_kosabi_tier2_serve_v1:"

def _in_rokoko_kosabi_arm(qualified_name: str, percent: int, salt: str) -> bool:
    if percent <= 0:
        return False
    if percent >= 100:
        return True
    return hash(salt + qualified_name.split("[")[0]) % 100 < percent

def _in_rokoko_kosabi_cohort_arm(qualified_name: str, percent: int) -> bool:
    # The `rokoko_kosabi_v1:` salt keeps this split orthogonal to `_in_jit_ab_arm` (`kotlincd_jit:`).
    # To recompute offline:
    # `Math.floorMod(("rokoko_kosabi_v1:" + "cell//path:name").hashCode(), 100) < percent`.
    return _in_rokoko_kosabi_arm(qualified_name, percent, _ROKOKO_KOSABI_COHORT_SALT)

def _matches_rokoko_kosabi_target_or_prefix(
    label: Label,
    qualified_name: str,
    targets: list[str],
    target_prefixes: list[str],
) -> bool:
    base_name = qualified_name.split("[")[0]
    pkg_target = "{}:{}".format(label.package, label.name)
    cellless_target = "//" + pkg_target
    for target in targets:
        clean_target = target.split("[")[0]
        if clean_target == base_name or clean_target == pkg_target or clean_target == cellless_target:
            return True

    pkg_with_slash = label.package + "/"
    cellless_pkg_with_slash = "//" + pkg_with_slash
    cell_pkg_with_slash = "{}//{}/".format(label.cell, label.package)
    for prefix in target_prefixes:
        normalized = prefix if prefix.endswith("/") else prefix + "/"
        if normalized.startswith("//"):
            if cellless_pkg_with_slash.startswith(normalized):
                return True
        elif "//" in normalized:
            if cell_pkg_with_slash.startswith(normalized):
                return True
        elif pkg_with_slash.startswith(normalized):
            return True
    return False

_EXCLUDED_KOSABI_ABI_GEN_OPTIONS = [
    "outputDir",
    "kotlincVersion",
    "certifyLanguageVersion24",
    "rokoko_kosabi_bin",
    "rokoko_stubgen_so",
]

def is_rokoko_kosabi_in_cohort(
    label: Label,
    kotlin_toolchain: KotlinToolchainInfo,
) -> bool:
    qualified_name = base_qualified_name(label)
    if not _matches_rokoko_kosabi_target_or_prefix(
        label,
        qualified_name,
        kotlin_toolchain.rokoko_kosabi_targets,
        kotlin_toolchain.rokoko_kosabi_target_prefixes,
    ):
        return False
    return _in_rokoko_kosabi_cohort_arm(qualified_name, kotlin_toolchain.rokoko_kosabi_target_percent)

def _has_rokoko_kosabi_shadow_serving(kotlin_toolchain: KotlinToolchainInfo) -> bool:
    return (
        kotlin_toolchain.rokoko_kosabi_tier1_serve_percent > 0
        or bool(kotlin_toolchain.rokoko_kosabi_tier1_serve_targets)
        or kotlin_toolchain.rokoko_kosabi_tier2_serve_percent > 0
        or bool(kotlin_toolchain.rokoko_kosabi_tier2_serve_targets)
    )

def is_rokoko_kosabi_tier_selected_for_serving(
    label: Label,
    tier: KosabiTier,
    kotlin_toolchain: KotlinToolchainInfo,
) -> bool:
    """Per-tier serving selector overlay used when `[rokoko_kosabi] mode = shadow`.

    Default-off (`0` percent and empty target/prefix lists) so unselected targets
    keep byte-identical `kotlincd` shadow action keys.

    Precedence per tier:
    1. Explicit `serve_targets` matches unconditionally (even when `serve_percent == 0`).
    2. Otherwise, if `serve_percent <= 0`, the target is not selected.
    3. If `serve_prefixes` is non-empty, `serve_percent` applies across `serve_prefixes`.
    4. Else if `serve_targets` is non-empty, non-allowlisted targets stay unselected
       (preventing allowlists from leaking into inherited cohort targets).
    5. Otherwise `serve_percent` inherits `[rokoko_kosabi] targets` / `target_prefixes`.
    """
    if tier == KosabiTier("tier1"):
        serve_targets = kotlin_toolchain.rokoko_kosabi_tier1_serve_targets
        serve_prefixes = kotlin_toolchain.rokoko_kosabi_tier1_serve_target_prefixes
        serve_percent = kotlin_toolchain.rokoko_kosabi_tier1_serve_percent
        salt = _ROKOKO_KOSABI_TIER1_SERVE_SALT
    elif tier == KosabiTier("tier2_ksp2"):
        serve_targets = kotlin_toolchain.rokoko_kosabi_tier2_serve_targets
        serve_prefixes = kotlin_toolchain.rokoko_kosabi_tier2_serve_target_prefixes
        serve_percent = kotlin_toolchain.rokoko_kosabi_tier2_serve_percent
        salt = _ROKOKO_KOSABI_TIER2_SERVE_SALT
    else:
        return False

    qualified_name = base_qualified_name(label)
    if serve_targets and _matches_rokoko_kosabi_target_or_prefix(label, qualified_name, serve_targets, []):
        return True
    if serve_percent <= 0:
        return False
    if serve_prefixes:
        scope_targets = []
        scope_prefixes = serve_prefixes
    elif serve_targets:
        return False
    else:
        scope_targets = kotlin_toolchain.rokoko_kosabi_targets
        scope_prefixes = kotlin_toolchain.rokoko_kosabi_target_prefixes
    if not _matches_rokoko_kosabi_target_or_prefix(label, qualified_name, scope_targets, scope_prefixes):
        return False
    return _in_rokoko_kosabi_arm(qualified_name, serve_percent, salt)

def is_rokoko_kosabi_cohort_eligible(
    label: Label,
    srcs: list[Artifact],
    annotation_processor_properties: AnnotationProcessorProperties,
    actual_abi_generation_mode: AbiGenerationMode,
    kotlin_toolchain: KotlinToolchainInfo,
) -> bool:
    if actual_abi_generation_mode != AbiGenerationMode("source_only"):
        return False
    if kotlin_toolchain.rokoko_kosabi_mode != "shadow" or kotlin_toolchain.rokoko_kosabi_bin == None:
        return False
    has_kotlin_src = False
    for src in srcs:
        if src.extension == ".kt":
            has_kotlin_src = True
            break
    if not has_kotlin_src:
        return False
    for ap in annotation_processor_properties.annotation_processors:
        if ap.affects_abi and not is_ksp_processor(ap):
            return False
    return is_rokoko_kosabi_in_cohort(label, kotlin_toolchain)

def _has_compose_compiler_plugin(
    kotlin_compiler_plugins: list[(Dependency, dict[str, [str, cmd_args]])],
) -> bool:
    for plugin, _options in abi_affecting_plugins(kotlin_compiler_plugins):
        if "compose-compiler-plugin" in plugin[DefaultInfo].default_outputs[0].short_path or "compose-compiler-plugin" in str(plugin.label.raw_target()):
            return True
    return False

def ksp2_jvm_default_mode(extra_kotlinc_arguments: list) -> str:
    for raw_arg in extra_kotlinc_arguments:
        arg = kotlinc_arg_text(raw_arg)
        if arg.startswith("-Xjvm-default="):
            return arg.removeprefix("-Xjvm-default=")
        if arg.startswith("-jvm-default="):
            val = arg.removeprefix("-jvm-default=")
            return {
                "disable": "disable",
                "enable": "all-compatibility",
                "no-compatibility": "all",
            }.get(val, val)
    return "disabled"

def build_rokoko_kosabi_extra_args(
    kotlin_toolchain: KotlinToolchainInfo,
    kotlin_compiler_plugins: list[(Dependency, dict[str, [str, cmd_args]])],
    extra_kotlinc_arguments: list,
    remove_classes: list[str],
    manifest_file: Artifact | None,
) -> list[typing.Any]:
    args = []
    for raw_arg in extra_kotlinc_arguments:
        text = kotlinc_arg_text(raw_arg)
        if not text or text == "-verbose":
            continue
        args.append(raw_arg)

    # `rokoko-kosabi` derives Compose ABI emulation automatically from the
    # `-Xplugin=` Compose JAR path (`compose.rs:buck_enables_compose_emulation`);
    # also passing `enableComposeAbiEmulation=true` triggers a repeated-option
    # refusal (`RokokoKosabiShadowRunner.java:708-756`).
    has_compose_plugin = _has_compose_compiler_plugin(kotlin_compiler_plugins)

    abi_gen_options = []
    if kotlin_toolchain.kosabi_shallow_class_usage:
        abi_gen_options.append("shallowClassUsage=true")
    if kotlin_toolchain.kosabi_abi_validation_mode and kotlin_toolchain.kosabi_abi_validation_mode != "off":
        abi_gen_options.append("abiValidationMode=" + kotlin_toolchain.kosabi_abi_validation_mode)
    abi_gen_options.extend(kotlin_toolchain.kosabi_jvm_abi_gen_options)
    abi_gen_options.extend(_kosabi_member_order_options(kotlin_toolchain, extra_kotlinc_arguments))
    if not kotlin_toolchain.kosabi_kept_body_stub_check:
        abi_gen_options.append("keptBodyStubCheck=false")

    prefix = "plugin:com.facebook.k2.jvm.abi.gen:"
    for raw_option in abi_gen_options:
        option = raw_option.removeprefix(prefix)
        if not option:
            continue
        name = option.split("=", 1)[0]
        if name in _EXCLUDED_KOSABI_ABI_GEN_OPTIONS:
            continue
        if has_compose_plugin and name == "enableComposeAbiEmulation":
            continue
        args.extend(["-P", prefix + option])

    for pattern in remove_classes:
        args.append("--remove-classes=" + pattern)
    if manifest_file != None:
        args.append(cmd_args("--manifest-file=", manifest_file, delimiter = ""))
    return args

def _build_kotlincd_fallback_cmd(
    actions: AnalysisActions,
    source_only_abi_identifier: str,
    label: Label,
    srcs: list[Artifact],
    java_toolchain: JavaToolchainInfo,
    kotlin_toolchain: KotlinToolchainInfo,
    so_abi_deps,
    command_builder: typing.Callable,
    abi_kotlin_extra_params_builder: typing.Callable,
    effective_track_class_usage: bool,
    debug_port: [int, None],
) -> tuple:
    target_type = TargetType("source_only_abi")
    qualified_name = get_qualified_name(label, target_type)
    fallback_output_paths = define_output_paths(
        actions,
        source_only_abi_identifier,
        label,
        uses_content_based_paths = True,
        declare_annotations = False,
    )
    fallback_abi_dir = declare_prefixed_output(
        actions,
        source_only_abi_identifier,
        "dir",
        has_content_based_path = True,
        dir = True,
    )
    fallback_classpath_jars_tag = actions.artifact_tag() if effective_track_class_usage and so_abi_deps != None else None
    fallback_dep_file = (
        declare_prefixed_output(actions, source_only_abi_identifier, "jar/dep-file.txt", has_content_based_path = True)
        if fallback_classpath_jars_tag != None
        else None
    )

    fallback_kotlin_extra_params = abi_kotlin_extra_params_builder()
    fallback_encode_command = command_builder(
        kotlin_extra_params = fallback_kotlin_extra_params,
        provide_classpath_snapshot = False,
    )
    encoded_command = fallback_encode_command(
        build_mode = BuildMode("ABI"),
        target_type = target_type,
        output_paths = fallback_output_paths,
        classpath_jars_tag = fallback_classpath_jars_tag or actions.artifact_tag(),
        source_only_abi_compiling_deps = so_abi_deps,
        track_class_usage = kotlin_toolchain.track_class_usage_plugin != None,
    )

    post_build_params = {
        "abiJar": fallback_output_paths.jar.as_output(),
        "abiOutputDir": fallback_abi_dir.as_output(),
    }
    if fallback_dep_file != None and fallback_classpath_jars_tag != None:
        post_build_params["usedClasses"] = [
            cmd_args(fallback_output_paths.jar.as_output(), format = "{}/used-classes.json", parent = 1),
            cmd_args(fallback_output_paths.jar.as_output(), format = "{}/kotlin-used-classes.json", parent = 1),
        ]
        post_build_params["depFile"] = fallback_dep_file.as_output()

    proto = declare_prefixed_output(actions, source_only_abi_identifier, "jar_command.proto.json", has_content_based_path = True)
    fallback_dep_file_fingerprints = []
    if fallback_dep_file != None and fallback_classpath_jars_tag != None:
        proto, proto_fp = actions.write_json(
            proto,
            struct(buildCommand = encoded_command, postBuildParams = post_build_params),
            dep_files_fingerprint_using_canonical_paths = True,
        )
        proto_for_args = fallback_classpath_jars_tag.tag_artifacts(proto)
        fallback_dep_file_fingerprints.append(proto_fp)
    else:
        proto_for_args = actions.write_json(
            proto,
            struct(buildCommand = encoded_command, postBuildParams = post_build_params),
            with_inputs = True,
        )

    compiler = kotlin_toolchain.kotlincd[DefaultInfo].default_outputs[0]
    exe, _ = prepare_cd_exe(
        qualified_name,
        java = java_toolchain.java[RunInfo],
        class_loader_bootstrapper = kotlin_toolchain.class_loader_bootstrapper,
        compiler = compiler,
        main_class = kotlin_toolchain.kotlincd_main_class,
        worker = None,
        target_specified_debug_port = debug_port,
        toolchain_specified_debug_port = kotlin_toolchain.kotlincd_debug_port,
        toolchain_specified_debug_target = kotlin_toolchain.kotlincd_debug_target,
        extra_jvm_args = kotlin_toolchain.kotlincd_jvm_args,
        extra_jvm_args_target = kotlin_toolchain.kotlincd_jvm_args_target,
        java_runtime_version = java_toolchain.java_runtime_version,
        non_worker_jvm_args = _kotlincd_small_action_jvm_args(qualified_name, srcs, kotlin_toolchain),
        aot = kotlin_toolchain.kotlincd_aot,
    )
    fallback_cmd = cmd_args(exe, "--action-id", qualified_name, "--command-file", proto_for_args)
    fallback_env = {
        "BUCK_CLASSPATH": compiler,
        "JAVACD_ABSOLUTE_PATHS_ARE_RELATIVE_TO_CWD": "1",
    }
    return (
        fallback_output_paths.jar,
        fallback_abi_dir,
        fallback_dep_file,
        fallback_classpath_jars_tag,
        fallback_cmd,
        fallback_env,
        fallback_dep_file_fingerprints,
    )

def try_create_rokoko_kosabi_abi_jar(
    ctx: AnalysisContext | None,
    actions: AnalysisActions,
    actions_identifier: [str, None],
    label: Label,
    actual_abi_generation_mode: AbiGenerationMode,
    java_toolchain: JavaToolchainInfo,
    kotlin_toolchain: KotlinToolchainInfo,
    srcs: list[Artifact],
    remove_classes: list[str],
    resources_map: dict[str, Artifact],
    annotation_processor_properties: AnnotationProcessorProperties,
    plugin_params: [PluginParams, None],
    manifest_file: Artifact | None,
    target_level: int,
    bootclasspath_entries: list[Artifact],
    source_only_friend_abis: list[Artifact],
    kotlin_compiler_plugins: list[(Dependency, dict[str, [str, cmd_args]])],
    extra_kotlinc_arguments: list,
    language_version: str,
    so_abi_deps,
    additional_compiler_depth,
    command_builder: typing.Callable,
    abi_kotlin_extra_params_builder: typing.Callable,
    debug_port: [int, None],
) -> KosabiActionOutputs | None:
    if ctx == None or actual_abi_generation_mode != AbiGenerationMode("source_only"):
        return None
    is_shadow_overlay = kotlin_toolchain.rokoko_kosabi_mode == "shadow" and _has_rokoko_kosabi_shadow_serving(kotlin_toolchain)
    if not is_shadow_overlay and kotlin_toolchain.rokoko_kosabi_mode not in ("fallback", "native", "ksp2_native", "ksp2_fallback"):
        return None
    if debug_port != None or kotlin_toolchain.kotlincd_debug_port != None:
        return None
    if kotlin_toolchain.rokoko_kosabi_bin == None or kotlin_toolchain.rokoko_kosabi_runner == None:
        return None
    if resources_map or plugin_params != None or not bootclasspath_entries:
        return None
    if not is_shadow_overlay and not is_rokoko_kosabi_in_cohort(label, kotlin_toolchain):
        return None

    tier = classify_kosabi_tier(
        srcs = srcs,
        annotation_processor_properties = annotation_processor_properties,
        kotlin_compiler_plugins = kotlin_compiler_plugins,
        supported_compiler_plugin_labels = kotlin_toolchain.rokoko_kosabi_supported_compiler_plugins,
    )
    if tier == KosabiTier("ineligible"):
        return None

    if is_shadow_overlay:
        if not is_rokoko_kosabi_tier_selected_for_serving(label, tier, kotlin_toolchain):
            return None
        mode = KosabiMode("fallback") if tier == KosabiTier("tier1") else KosabiMode("ksp2_fallback")
    else:
        mode = parse_kosabi_mode(kotlin_toolchain.rokoko_kosabi_mode)

    split_ksp2_runner = kotlin_toolchain.rokoko_split_ksp2_abi_runner
    split_stubgen = kotlin_toolchain.rokoko_stubgen_cli
    has_split_ksp2_tools = split_ksp2_runner != None and split_stubgen != None
    if tier == KosabiTier("tier2_ksp2"):
        # Tier 2 serving (`mode=shadow` overlay or `ksp2_fallback`) stays fail-closed
        # on `kotlincd` until standalone `stubgen_binary` is wired and proven on a
        # real KSP processor fixture (kotlincd runs stubgen before KSP2).
        if is_shadow_overlay or mode == KosabiMode("ksp2_fallback"):
            return None
        if mode != KosabiMode("ksp2_native") or (
            not has_split_ksp2_tools and (kotlin_toolchain.rokoko_kosabi_ksp2_launcher_runtime == None or kotlin_toolchain.rokoko_kosabi_ksp2_runner == None)
        ):
            return None

    source_only_abi_identifier = declare_prefixed_name("source_only_abi", actions_identifier)
    effective_track_class_usage = (
        kotlin_toolchain.dep_files in (DepFiles("per_jar"), DepFiles("per_class")) and kotlin_toolchain.track_class_usage_plugin != None
    )

    output_jar = None
    output_dir = None
    dep_file = None
    classpath_jars_tag = None
    fallback_cmd = None
    fallback_env = None
    fallback_dep_file_fingerprints = []
    if (mode == KosabiMode("fallback") and tier == KosabiTier("tier1")) or mode == KosabiMode("ksp2_fallback"):
        output_jar, output_dir, dep_file, classpath_jars_tag, fallback_cmd, fallback_env, fallback_dep_file_fingerprints = _build_kotlincd_fallback_cmd(
            actions = actions,
            source_only_abi_identifier = source_only_abi_identifier,
            label = label,
            srcs = srcs,
            java_toolchain = java_toolchain,
            kotlin_toolchain = kotlin_toolchain,
            so_abi_deps = so_abi_deps,
            command_builder = command_builder,
            abi_kotlin_extra_params_builder = abi_kotlin_extra_params_builder,
            effective_track_class_usage = effective_track_class_usage,
            debug_port = debug_port,
        )

    return create_kosabi_abi_jar(
        ctx = ctx,
        mode = mode,
        kosabi_runner = kotlin_toolchain.rokoko_kosabi_runner[RunInfo],
        kosabi_binary = kotlin_toolchain.rokoko_kosabi_bin[RunInfo],
        srcs = srcs,
        compiling_deps = so_abi_deps,
        annotation_processor_properties = annotation_processor_properties,
        kotlin_compiler_plugins = kotlin_compiler_plugins,
        supported_compiler_plugin_labels = kotlin_toolchain.rokoko_kosabi_supported_compiler_plugins,
        launcher_runtime = kotlin_toolchain.rokoko_kosabi_ksp2_launcher_runtime,
        ksp2_runner_jar = (
            kotlin_toolchain.rokoko_kosabi_ksp2_runner[DefaultInfo].default_outputs[0] if kotlin_toolchain.rokoko_kosabi_ksp2_runner != None else None
        ),
        ksp2_aot_cache = kotlin_toolchain.rokoko_kosabi_ksp2_aot_cache,
        split_ksp2_runner = split_ksp2_runner[RunInfo] if has_split_ksp2_tools else None,
        split_stubgen = split_stubgen[RunInfo] if has_split_ksp2_tools else None,
        source_only_abi_ksp_options = kotlin_toolchain.source_only_abi_ksp_options,
        bootclasspath_entries = bootclasspath_entries,
        friend_jars = source_only_friend_abis,
        language_version = language_version,
        jvm_target = get_kotlinc_compatible_target(str(target_level)),
        jvm_default_mode = None,
        ksp2_jvm_default_mode = ksp2_jvm_default_mode(extra_kotlinc_arguments),
        kotlinc_version = kotlin_toolchain.kotlin_version,
        certify_language_version_2_4 = bool(kotlin_toolchain.kotlin_version and kotlin_toolchain.kotlin_version.startswith("2.4.")),
        extra_kosabi_args = build_rokoko_kosabi_extra_args(
            kotlin_toolchain = kotlin_toolchain,
            kotlin_compiler_plugins = kotlin_compiler_plugins,
            extra_kotlinc_arguments = extra_kotlinc_arguments,
            remove_classes = remove_classes,
            manifest_file = manifest_file,
        ),
        identifier = source_only_abi_identifier,
        track_class_usage = effective_track_class_usage,
        track_class_usage_plugin = kotlin_toolchain.track_class_usage_plugin,
        use_abi_dirs = kotlin_toolchain.dep_files == DepFiles("per_class"),
        emit_abi_as_dir = True,
        uses_content_based_paths = True,
        output_jar = output_jar,
        output_dir = output_dir,
        dep_file = dep_file,
        classpath_jars_tag = classpath_jars_tag,
        fallback_cmd = fallback_cmd,
        fallback_env = fallback_env,
        fallback_dep_file_fingerprints = fallback_dep_file_fingerprints,
        kosabi_timeout_ms = kotlin_toolchain.rokoko_kosabi_timeout_ms,
        additional_compiler_depth = additional_compiler_depth,
    )

# buildifier: disable=uninitialized
# buildifier: disable=unused-variable
def _define_kotlincd_action(
    # provided by factory
    actions: AnalysisActions,
    java_toolchain: JavaToolchainInfo,
    kotlin_toolchain: KotlinToolchainInfo,
    srcs: list[Artifact],
    should_create_class_abi: bool,
    class_abi_jar: [Artifact, None],
    jvm_abi_gen: [cmd_args, None],
    class_abi_output_dir: [Artifact, None],
    optional_dirs: list[OutputArtifact],
    track_class_usage: bool,
    compiling_deps_tset: [JavaCompilingDepsTSet, None],
    debug_port: [int, None],
    incremental_metadata_ignored_inputs_tag: ArtifactTag,
    jar_postprocessor: [RunInfo, None],
    files_which_skipped_compilation: [Artifact, None],
    jvm_abi_files_which_skipped_compilation: [Artifact, None],
    incremental_applicability_config: [struct, None],
    # end of factory provided
    category_prefix: str,
    actions_identifier: [str, None],
    encoded_command: struct,
    qualified_name: str,
    output_paths: OutputPaths,
    classpath_jars_tag: ArtifactTag,
    abi_dir: Artifact | None,
    target_type: TargetType,
    is_creating_subtarget: bool = False,
    incremental_state_dir: Artifact | None = None,
    should_action_run_incrementally: bool = False,
    plugin_plan: Artifact | None = None,
    plugin_plan_target: Label | None = None,
):
    compiler = kotlin_toolchain.kotlincd[DefaultInfo].default_outputs[0]
    exe, local_only = prepare_cd_exe(
        qualified_name,
        java = java_toolchain.java[RunInfo],
        class_loader_bootstrapper = kotlin_toolchain.class_loader_bootstrapper,
        compiler = compiler,
        main_class = kotlin_toolchain.kotlincd_main_class,
        worker = kotlin_toolchain.kotlincd_worker[WorkerInfo] if kotlin_toolchain.kotlincd_worker else None,
        target_specified_debug_port = debug_port,
        toolchain_specified_debug_port = kotlin_toolchain.kotlincd_debug_port,
        toolchain_specified_debug_target = kotlin_toolchain.kotlincd_debug_target,
        extra_jvm_args = kotlin_toolchain.kotlincd_jvm_args,
        extra_jvm_args_target = kotlin_toolchain.kotlincd_jvm_args_target,
        java_runtime_version = java_toolchain.java_runtime_version,
        non_worker_jvm_args = _kotlincd_small_action_jvm_args(qualified_name, srcs, kotlin_toolchain),
        aot = kotlin_toolchain.kotlincd_aot,
    )

    args = cmd_args()
    post_build_params = {}
    if target_type == TargetType("library") and should_create_class_abi:
        post_build_params["shouldCreateClassAbi"] = True
        post_build_params["libraryJar"] = output_paths.jar.as_output()
        post_build_params["abiJar"] = class_abi_jar.as_output()
        post_build_params["jvmAbiGen"] = jvm_abi_gen
        post_build_params["abiOutputDir"] = class_abi_output_dir.as_output()

    if target_type == TargetType("source_abi") or target_type == TargetType("source_only_abi"):
        post_build_params["abiJar"] = output_paths.jar.as_output()
        post_build_params["abiOutputDir"] = abi_dir.as_output()

    if optional_dirs:
        post_build_params["optionalDirs"] = optional_dirs

    if incremental_state_dir:
        post_build_params["incrementalStateDir"] = incremental_state_dir.as_output()

    if target_type == TargetType("library") and files_which_skipped_compilation:
        post_build_params["filesWhichSkippedCompilation"] = files_which_skipped_compilation.as_output()
    if target_type == TargetType("library") and jvm_abi_files_which_skipped_compilation:
        post_build_params["jvmAbiFilesWhichSkippedCompilation"] = jvm_abi_files_which_skipped_compilation.as_output()

    if jar_postprocessor and target_type == TargetType("library"):
        if "libraryJar" not in post_build_params:
            post_build_params["libraryJar"] = output_paths.jar.as_output()
        post_build_params["postProcessorCmd"] = cmd_args(jar_postprocessor, delimiter = " ")

    if output_paths.class_names:
        post_build_params["classNamesFile"] = output_paths.class_names.as_output()

    dep_files = {}
    used_jars_json_output = None
    if (
        not is_creating_subtarget
        and srcs
        and (kotlin_toolchain.dep_files == DepFiles("per_jar") or kotlin_toolchain.dep_files == DepFiles("per_class"))
        and track_class_usage
    ):
        used_classes_json_outputs = [
            cmd_args(output_paths.jar.as_output(), format = "{}/used-classes.json", parent = 1),
            cmd_args(output_paths.jar.as_output(), format = "{}/kotlin-used-classes.json", parent = 1),
        ]
        if target_type == TargetType("library"):
            used_jars_json_output = declare_prefixed_output(actions, actions_identifier, "jar/used-jars.json", has_content_based_path = True)
        if should_action_run_incrementally and kotlin_toolchain.dep_files == DepFiles("per_class") and compiling_deps_tset:
            # The combined projection is excluded from incremental metadata to avoid
            # enumerating ABI directories; the incremental compiler still needs the jars.
            args.add(classpath_jars_tag.tag_artifacts(cmd_args(hidden = compiling_deps_tset.project_as_args("args_for_compiling", ordering = "topological"))))
        setup_dep_files(
            actions,
            actions_identifier,
            post_build_params,
            classpath_jars_tag,
            used_classes_json_outputs,
            used_jars_json_output,
            uses_content_based_paths = True,
        )

        dep_files["classpath_jars"] = classpath_jars_tag

    kotlin_build_command = struct(
        buildCommand = encoded_command,
        postBuildParams = post_build_params,
    )

    proto = declare_prefixed_output(actions, actions_identifier, "jar_command.proto.json", has_content_based_path = True)
    dep_file_fingerprints = []
    if dep_files:
        proto, fingerprint = actions.write_json(
            proto,
            kotlin_build_command,
            dep_files_fingerprint_using_canonical_paths = True,
        )
        proto_for_args = classpath_jars_tag.tag_artifacts(proto)
        dep_file_fingerprints.append(fingerprint)
    else:
        proto_for_args = actions.write_json(proto, kotlin_build_command, with_inputs = True)

    args.add(
        "--action-id",
        qualified_name,
        "--command-file",
        proto_for_args,
    )

    if should_action_run_incrementally:
        args.add(
            "--incremental-config-file",
            _create_incremental_config(actions, actions_identifier, kotlin_build_command, kotlin_toolchain.kotlin_version, incremental_applicability_config),
        )

    incremental_run_params = (
        {
            "incremental_metadata_ignore_tags": [incremental_metadata_ignored_inputs_tag],
            "metadata_env_var": "ACTION_METADATA",
            "metadata_path": "action_metadata.json",
            "no_outputs_cleanup": True,
        }
        if should_action_run_incrementally
        else {}
    )
    actions.run(
        args,
        env = {
            "BUCK_CLASSPATH": compiler,
            "JAVACD_ABSOLUTE_PATHS_ARE_RELATIVE_TO_CWD": "1",
        },
        category = "{}kotlincd_jar".format(category_prefix),
        identifier = actions_identifier,
        dep_files = dep_files,
        dep_file_fingerprints = dep_file_fingerprints,
        allow_dep_file_cache_upload = True,
        allow_cache_upload = True,
        exe = exe,
        local_only = local_only,
        low_pass_filter = False,
        weight = 1,
        error_handler = kotlin_toolchain.kotlin_error_handler,
        **incremental_run_params,
    )
    if plugin_plan != None:
        expect(plugin_plan_target != None, "Expected configured KotlinCD plan target")
        _define_plugin_plan(actions, java_toolchain, kotlin_toolchain, plugin_plan_target, compiler, proto, encoded_command, plugin_plan)
    return proto, used_jars_json_output

_PLUGIN_PLAN_TARGET = read_root_config("kotlin", "effective_plugin_plan_target", "")
_PLUGIN_PLAN_SUBTARGET = "kotlin_effective_plugin_plan"

def _define_plugin_plan(
    actions: AnalysisActions,
    java_toolchain: JavaToolchainInfo,
    kotlin_toolchain: KotlinToolchainInfo,
    label: Label,
    compiler: Artifact,
    proto: Artifact,
    command: struct,
    output: Artifact,
):
    params = command.kotlinExtraParams
    base = command.baseJarCommand
    declarations = {}
    for artifact in params.kotlinCompilerPlugins:
        declarations[artifact] = "plugin"
    home = params.kotlinHomeLibraries
    for artifact in home if isinstance(home, list) else home.traverse():
        declarations[artifact] = "home"
    if params.jvmAbiGenPlugin != None:
        declarations[params.jvmAbiGenPlugin] = "plugin"
    for name, role in [
        ("kosabi_stubs_gen_k2_plugin", "plugin"),
        ("kosabi_jvm_abi_gen_k2_plugin", "plugin"),
        ("kosabi_applicability_plugin", "applicability"),
    ]:
        artifact = getattr(params.kosabiPluginOptions, name, None)
        if artifact != None:
            declarations[artifact] = role
    if params.depTrackerPlugin != None:
        declarations[params.depTrackerPlugin] = "dep_tracker"
    declarations[compiler] = "worker"
    for artifact in declarations:
        expect(artifact.owner != None, "Expected configured producer for KotlinCD plan artifact")
    inventory = actions.write_json(
        "effective_plugin_plan_declaration.json",
        {
            "actionName": base.buildTargetValue.fullyQualifiedName,
            "artifacts": [{"path": artifact, "producer": str(artifact.owner), "role": role} for artifact, role in declarations.items()],
            # Forward only input-bearing fields of the shared command. Forwarding the entire
            # command as cmd_args would also bind the real compile action's outputs.
            "inputs": [
                base.javaSrcs,
                base.compileTimeClasspathPaths,
                base.compileTimeClasspathAbiAndDirPaths,
                base.resolvedJavacOptions.bootclasspathList,
                base.resolvedJavacOptions.systemImage,
                params.extraClassPaths,
                params.applicabilityClasspath,
                params.standardLibraryClassPath,
            ],
            "kotlinVersion": kotlin_toolchain.kotlin_version,
            "target": str(label),
        },
        with_inputs = True,
        has_content_based_path = True,
    )
    trusted = actions.declare_output("effective_plugin_plan_inventory.json", has_content_based_path = True)
    candidate = actions.declare_output("effective_plugin_plan_candidate.json", has_content_based_path = True)
    exe = cmd_args(java_toolchain.java[RunInfo], "-cp", compiler, "com.facebook.buck.jvm.kotlin.cd.workertool.KotlinPluginPlan")
    for mode, category, inputs, result in [
        ("inventory", "kotlincd_plugin_plan_inventory", [], trusted),
        ("project", "kotlincd_effective_plugin_plan", [trusted], candidate),
        ("verify", "kotlincd_verify_plugin_plan", [trusted, candidate], output),
    ]:
        actions.run(
            cmd_args(exe, mode, proto, inventory, inputs, result.as_output()),
            category = category,
            env = {"JAVACD_ABSOLUTE_PATHS_ARE_RELATIVE_TO_CWD": "1"},
            metadata_env_var = "KOTLIN_PLUGIN_PLAN_INPUTS",
            metadata_path = "effective_plugin_plan_{}_inputs.json".format(mode),
        )

def _without_resources(
    actions: AnalysisActions, actions_identifier: [str, None], jar_builder: RunInfo, jar: Artifact, resources_map: dict[str, Artifact]
) -> Artifact:
    """
    `jar` without the library's own resources. The library compile names its own source-only ABI in a compiler
    option, and an incremental round compiles in full when a file an option names changes; the applier parity
    rule reads only the classes, so a resource-only edit must not change that file.
    """
    patterns = actions.write(
        declare_prefixed_name("own_source_only_abi_resources.txt", actions_identifier),
        ["^\\Q{}\\E(/.*)?$".format(name) for name in sorted(resources_map.keys())],
        has_content_based_path = True,
    )
    entries = actions.write(
        declare_prefixed_name("own_source_only_abi_entries.txt", actions_identifier),
        [jar],
        has_content_based_path = False,
    )
    classes = declare_prefixed_output(actions, actions_identifier, "own_source_only_abi_classes.jar", has_content_based_path = True)
    actions.run(
        cmd_args(
            jar_builder,
            "--output",
            classes.as_output(),
            "--entries-to-jar",
            entries,
            "--blocklist-patterns",
            patterns,
            "--blocklist-patterns-matcher",
            "substring",
            hidden = [jar],
        ),
        category = "own_source_only_abi_without_resources",
        identifier = actions_identifier,
    )
    return classes

def _create_incremental_config(
    actions: AnalysisActions,
    actions_identifier: [str, None],
    kotlin_build_command: struct,
    kotlin_version: str,
    applicability: [struct, None],
):
    incremental_meta_data_output = declare_prefixed_output(actions, actions_identifier, "incremental_config.json", has_content_based_path = True)
    kotlin_extra_params = kotlin_build_command.buildCommand.kotlinExtraParams

    # Optional fields, absent from the default config, so that the config of an action without input tracking and
    # without incremental applicability is the same as before either existed.
    optional_fields = {}

    # With input tracking, the other settings that kotlincd turns into compiler arguments, so that a change
    # compiles in full. Switching tracking either way changes the config, so that no round compares with a
    # record from before tracking was turned off.
    if kotlin_extra_params.shouldTrackIncrementalInputs:
        optional_fields["compiler_settings"] = _compiler_settings(kotlin_extra_params)
    if applicability:
        optional_fields["applicability"] = applicability
    incremental_meta_data = struct(
        version = 4,
        track_class_usage = kotlin_build_command.buildCommand.baseJarCommand.trackClassUsage,
        should_use_jvm_abi_gen = kotlin_extra_params.shouldUseJvmAbiGen,
        extra_kotlinc_arguments = kotlin_extra_params.extraKotlincArguments,
        kotlin_version = kotlin_version,
        **optional_fields,
    )
    return actions.write_json(incremental_meta_data_output, incremental_meta_data, with_inputs = True)

def _compiler_settings(kotlin_extra_params: struct) -> struct:
    """
    The settings in `kotlinExtraParams` that kotlincd turns into compiler arguments, besides those the
    incremental config records anyway. Paths, not content: kotlincd compares the content of compiler plugins
    and of the files that options name itself. Friend paths are recorded by their owners: they are classpath
    entries, whose paths can change with their content, which the classpath snapshots track.
    """
    return struct(
        jvm_target = kotlin_extra_params.jvmTarget,
        language_version = kotlin_extra_params.languageVersion,
        kotlin_compiler_plugins = kotlin_extra_params.kotlinCompilerPlugins,
        kosabi_plugin_options = kotlin_extra_params.kosabiPluginOptions,
        friend_paths = [str(path.owner.raw_target()) if path.owner else path.short_path for path in kotlin_extra_params.friendPaths],
        kotlin_home_libraries = kotlin_extra_params.kotlinHomeLibraries,
        jvm_abi_gen_plugin = kotlin_extra_params.jvmAbiGenPlugin,
        dep_tracker_plugin = kotlin_extra_params.depTrackerPlugin,
        should_verify_source_only_abi_constraints = kotlin_extra_params.shouldVerifySourceOnlyAbiConstraints,
        kosabi_abi_validation_mode = kotlin_extra_params.kosabiAbiValidationMode,
        should_kosabi_use_shallow_class_usage = kotlin_extra_params.shouldKosabiUseShallowClassUsage,
    )
