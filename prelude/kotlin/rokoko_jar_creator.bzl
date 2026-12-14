# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""Buck2 action creator for `rokoko-driver` (`shadow`, `fallback`, and `native`).

Drives Kotlin library compilation through a single native Rust driver consuming
`KotlinCompileSpec` v1:
- `shadow`: runs authoritative `kotlincd` first, shadows with Rokoko on the exact
  same `KotlinCompileSpec` under a bounded timeout, and emits a structured JSON
  parity report (`[rokoko_shadow_report]`) without ever failing the build.
- `fallback`: runs Rokoko + native Rust deterministic packager first and falls
  back transparently to `kotlincd` on exit code 3 (never on exit code 1).
- `native`: runs Rokoko + native Rust deterministic packager with zero `kotlincd`,
  zero JDK launcher, and zero `kotlin_home_libraries` inputs.
"""

load("@prelude//java:compiler_depth.bzl", "JavaCompilerDepth", "compiler_depth_for_action")
load(
    "@prelude//java:java_providers.bzl",
    "JavaCompilingDepsTSet",  # @unused Used as a type
)
load("@prelude//java:java_toolchain.bzl", "DepFiles", "JavaToolchainInfo")
load(
    "@prelude//java/plugins:java_annotation_processor.bzl",
    "AnnotationProcessorProperties",  # @unused Used as a type
)
load(
    "@prelude//java/plugins:java_plugin.bzl",
    "PluginParams",  # @unused Used as a type
)
load("@prelude//java/utils:java_utils.bzl", "CustomJdkInfo")  # @unused Used as a type
load(
    "@prelude//jvm:cd_jar_creator_util.bzl",
    "OutputPaths",  # @unused Used as a type
    "declare_prefixed_output",
    "prepare_cd_exe",
)
load(
    "@prelude//kotlin:kotlin_compile_spec.bzl",
    "KotlinCompileTier",
    "RokokoCompilerMode",
    "build_kotlin_compile_spec",
    "classify_kotlin_compile_tier",
    "in_rokoko_compiler_cohort",
    "parse_rokoko_compiler_mode",
)
load("@prelude//kotlin:kotlin_toolchain.bzl", "KotlinToolchainInfo")
load("@prelude//utils:expect.bzl", "expect")

RokokoLibraryActionOutputs = record(
    mode = RokokoCompilerMode,
    tier = KotlinCompileTier,
    spec_json = Artifact,
    shadow_report = Artifact | None,
    proto = Artifact | None,
    used_jars_json = Artifact | None,
    compiler_depth = JavaCompilerDepth | None,
)

def resolve_rokoko_compiler_route(
    label: Label,
    srcs: list[Artifact],
    is_creating_subtarget: bool,
    kotlin_toolchain: KotlinToolchainInfo,
    annotation_processor_properties: AnnotationProcessorProperties,
    plugin_params: [PluginParams, None],
    kotlin_compiler_plugins: list[(Dependency, dict[str, typing.Any])],
    resources_map: dict[str, Artifact],
    remove_classes: list[str],
    manifest_file: Artifact | None,
    jar_postprocessor: [RunInfo, None],
    custom_jdk_info: CustomJdkInfo | None,
    optional_dirs: list[OutputArtifact] = [],
) -> (RokokoCompilerMode | None, KotlinCompileTier | None):
    """Returns `(mode, tier)` when `rokoko-driver` should handle this library compile, else `(None, None)`."""
    if kotlin_toolchain.rokoko_compiler_mode == "off":
        return None, None
    if is_creating_subtarget or not srcs:
        return None, None
    if kotlin_toolchain.rokoko_compiler_bin == None or kotlin_toolchain.rokoko_compiler_driver == None:
        return None, None
    mode = parse_rokoko_compiler_mode(kotlin_toolchain.rokoko_compiler_mode)
    if mode in (RokokoCompilerMode("native"), RokokoCompilerMode("fallback")) and optional_dirs:
        return None, None
    if not in_rokoko_compiler_cohort(
        label = label,
        target_percent = kotlin_toolchain.rokoko_compiler_target_percent,
        target_prefixes = kotlin_toolchain.rokoko_compiler_target_prefixes,
        targets = kotlin_toolchain.rokoko_compiler_targets,
    ):
        return None, None

    tier = classify_kotlin_compile_tier(
        srcs = srcs,
        annotation_processor_properties = annotation_processor_properties,
        plugin_params = plugin_params,
        kotlin_compiler_plugins = kotlin_compiler_plugins,
        supported_compiler_plugins = kotlin_toolchain.rokoko_compiler_supported_compiler_plugins,
        resources_map = resources_map,
        remove_classes = remove_classes,
        manifest_file = manifest_file,
        jar_postprocessor = jar_postprocessor,
        custom_jdk_info = custom_jdk_info,
    )
    if tier not in (KotlinCompileTier("tier0_pure_native"), KotlinCompileTier("tier1_packaged_native")):
        return None, None
    return mode, tier

def create_rokoko_library_action(
    actions: AnalysisActions,
    actions_identifier: [str, None],
    label: Label,
    mode: RokokoCompilerMode,
    tier: KotlinCompileTier,
    java_toolchain: JavaToolchainInfo,
    kotlin_toolchain: KotlinToolchainInfo,
    srcs: list[Artifact],
    compiling_deps_tset: [JavaCompilingDepsTSet, None],
    bootclasspath_entries: list[Artifact],
    friend_paths: list[Dependency],
    target_level: int,
    language_version: str,
    kotlin_compiler_plugins: list[(Dependency, dict[str, typing.Any])],
    extra_kotlinc_arguments: list,
    resources_map: dict[str, Artifact],
    remove_classes: list[str],
    manifest_file: Artifact | None,
    jar_postprocessor: [RunInfo, None],
    output_paths: OutputPaths,
    classpath_jars_tag: ArtifactTag,
    enable_depfiles: [bool, None],
    track_class_usage: bool,
    additional_compiler_depth: JavaCompilerDepth | None,
    # Primary kotlincd fields (used in `shadow` and `fallback` only; ignored in `native`)
    qualified_name: str,
    encoded_kotlincd_command: [struct, None] = None,
    should_create_class_abi: bool = False,
    class_abi_jar: [Artifact, None] = None,
    jvm_abi_gen: [cmd_args, None] = None,
    class_abi_output_dir: [Artifact, None] = None,
    optional_dirs: list[OutputArtifact] = [],
    incremental_state_dir: [Artifact, None] = None,
    files_which_skipped_compilation: [Artifact, None] = None,
    jvm_abi_files_which_skipped_compilation: [Artifact, None] = None,
    debug_port: [int, None] = None,
    small_action_jvm_args: list[str] = [],
) -> RokokoLibraryActionOutputs:
    """Defines a single `rokoko-driver` Buck2 action for `shadow`, `fallback`, or `native` mode."""
    rokoko_bin = kotlin_toolchain.rokoko_compiler_bin[RunInfo]
    driver_bin = kotlin_toolchain.rokoko_compiler_driver[RunInfo]
    rokoko_cmd_file = actions.write_json(
        declare_prefixed_output(actions, actions_identifier, "rokoko_cmd.json", has_content_based_path = True),
        cmd_args(rokoko_bin),
        with_inputs = True,
    )

    dep_files = {}
    used_jars_json_output = None
    dep_file_output = None
    jar_map_file = None
    primary_used_classes_json = None
    proto = None
    primary_cmd_file = None
    primary_env_file = None
    extra_hidden = cmd_args([rokoko_bin])

    want_depfiles = bool(enable_depfiles) and bool(srcs) and track_class_usage and kotlin_toolchain.dep_files in (DepFiles("per_jar"), DepFiles("per_class"))

    if mode in (RokokoCompilerMode("native"), RokokoCompilerMode("fallback")):
        expect(
            not optional_dirs and files_which_skipped_compilation == None and jvm_abi_files_which_skipped_compilation == None,
            "rokoko_jar native/fallback modes cannot bind kotlincd-only optional_dirs or skipped-compilation outputs",
        )

    if mode in (RokokoCompilerMode("shadow"), RokokoCompilerMode("fallback")):
        post_build_params = {}
        if should_create_class_abi and class_abi_jar != None and class_abi_output_dir != None:
            post_build_params["shouldCreateClassAbi"] = True
            post_build_params["libraryJar"] = output_paths.jar.as_output()
            post_build_params["abiJar"] = class_abi_jar.as_output()
            post_build_params["jvmAbiGen"] = jvm_abi_gen
            post_build_params["abiOutputDir"] = class_abi_output_dir.as_output()
        if optional_dirs:
            post_build_params["optionalDirs"] = optional_dirs
        if incremental_state_dir != None:
            post_build_params["incrementalStateDir"] = incremental_state_dir.as_output()
        if files_which_skipped_compilation != None:
            post_build_params["filesWhichSkippedCompilation"] = files_which_skipped_compilation.as_output()
        if jvm_abi_files_which_skipped_compilation != None:
            post_build_params["jvmAbiFilesWhichSkippedCompilation"] = jvm_abi_files_which_skipped_compilation.as_output()
        if jar_postprocessor != None:
            if "libraryJar" not in post_build_params:
                post_build_params["libraryJar"] = output_paths.jar.as_output()
            post_build_params["postProcessorCmd"] = cmd_args(jar_postprocessor, delimiter = " ")
        if output_paths.class_names != None:
            post_build_params["classNamesFile"] = output_paths.class_names.as_output()

        if want_depfiles:
            primary_used_classes_json = cmd_args(output_paths.jar.as_output(), format = "{}/kotlin-used-classes.json", parent = 1, delimiter = "")
            used_classes_json_outputs = [
                cmd_args(output_paths.jar.as_output(), format = "{}/used-classes.json", parent = 1),
                cmd_args(output_paths.jar.as_output(), format = "{}/kotlin-used-classes.json", parent = 1),
            ]
            used_jars_json_output = declare_prefixed_output(actions, actions_identifier, "jar/used-jars.json", has_content_based_path = True)
            dep_file_output = declare_prefixed_output(actions, actions_identifier, "jar/dep-file.txt", has_content_based_path = True)
            post_build_params["usedClasses"] = used_classes_json_outputs
            post_build_params["depFile"] = classpath_jars_tag.tag_artifacts(dep_file_output.as_output())
            post_build_params["usedJarsFile"] = used_jars_json_output.as_output()
            dep_files["classpath_jars"] = classpath_jars_tag

        kotlin_build_command = struct(
            buildCommand = encoded_kotlincd_command,
            postBuildParams = post_build_params,
        )
        proto_out = declare_prefixed_output(actions, actions_identifier, "jar_command.proto.json", has_content_based_path = True)
        proto_for_args = actions.write_json(proto_out, kotlin_build_command, with_inputs = True)
        proto = proto_out

        compiler = kotlin_toolchain.kotlincd[DefaultInfo].default_outputs[0]
        exe, _ = prepare_cd_exe(
            qualified_name,
            java = java_toolchain.java[RunInfo],
            class_loader_bootstrapper = kotlin_toolchain.class_loader_bootstrapper,
            compiler = compiler,
            main_class = kotlin_toolchain.kotlincd_main_class,
            worker = None,
            remote_worker = None,
            target_specified_debug_port = debug_port,
            toolchain_specified_debug_port = kotlin_toolchain.kotlincd_debug_port,
            toolchain_specified_debug_target = kotlin_toolchain.kotlincd_debug_target,
            extra_jvm_args = kotlin_toolchain.kotlincd_jvm_args,
            extra_jvm_args_target = kotlin_toolchain.kotlincd_jvm_args_target,
            java_runtime_version = java_toolchain.java_runtime_version,
            non_worker_jvm_args = small_action_jvm_args,
            aot = kotlin_toolchain.kotlincd_aot,
        )
        primary_cmd = cmd_args(exe, "--action-id", qualified_name, "--command-file", proto_for_args)
        primary_cmd_file = actions.write_json(
            declare_prefixed_output(actions, actions_identifier, "rokoko_primary_cmd.json", has_content_based_path = True),
            primary_cmd,
            with_inputs = True,
        )
        primary_env_file = actions.write_json(
            declare_prefixed_output(actions, actions_identifier, "rokoko_primary_env.json", has_content_based_path = True),
            {
                "BUCK_CLASSPATH": compiler,
                "JAVACD_ABSOLUTE_PATHS_ARE_RELATIVE_TO_CWD": "1",
            },
            with_inputs = True,
        )
        extra_hidden.add(compiler)
    else:
        # Pure `native` mode: zero kotlincd / JVM launcher inputs.
        if want_depfiles:
            used_jars_json_output = declare_prefixed_output(actions, actions_identifier, "jar/used-jars.json", has_content_based_path = True)
            dep_file_output = declare_prefixed_output(actions, actions_identifier, "jar/dep-file.txt", has_content_based_path = True)
            extra_hidden.add(classpath_jars_tag.tag_artifacts(dep_file_output.as_output()))
            dep_files["classpath_jars"] = classpath_jars_tag

    if compiling_deps_tset != None and want_depfiles and kotlin_toolchain.dep_files == DepFiles("per_class"):
        jar_map_out = declare_prefixed_output(actions, actions_identifier, "rokoko_jar_to_dir.json", has_content_based_path = True)
        jar_map_with_inputs = actions.write_json(
            jar_map_out,
            compiling_deps_tset.project_as_args("abi_and_dir", ordering = "topological"),
            with_inputs = True,
        )
        jar_map_file = jar_map_out
        extra_hidden.add(jar_map_with_inputs)

    spec_struct, spec_hidden = build_kotlin_compile_spec(
        label = label,
        srcs = srcs,
        compiling_deps_tset = compiling_deps_tset,
        bootclasspath_entries = bootclasspath_entries,
        friend_paths = friend_paths,
        java_toolchain = java_toolchain,
        target_level = target_level,
        language_version = language_version,
        kotlin_compiler_plugins = kotlin_compiler_plugins,
        extra_kotlinc_arguments = extra_kotlinc_arguments,
        resources_map = resources_map,
        remove_classes = remove_classes,
        manifest_file = manifest_file,
        jar_postprocessor = jar_postprocessor,
        output_jar = output_paths.jar,
        class_names = output_paths.class_names,
        dep_file = dep_file_output if mode != RokokoCompilerMode("shadow") else None,
        used_jars_json = used_jars_json_output if mode != RokokoCompilerMode("shadow") else None,
        class_to_source_map = output_paths.compiler_class_to_source_map,
        annotations_dir = output_paths.annotations if mode == RokokoCompilerMode("fallback") else None,
        jar_to_jar_dir_map = jar_map_file,
        primary_used_classes_json = primary_used_classes_json,
        classpath_jars_tag = classpath_jars_tag if want_depfiles else None,
    )
    spec_out = declare_prefixed_output(actions, actions_identifier, "kotlin_compile_spec.json", has_content_based_path = True)
    spec_for_args = actions.write_json(spec_out, spec_struct, with_inputs = True)

    driver_args = cmd_args(
        driver_bin,
        "--mode",
        mode.value,
        "--spec",
        spec_for_args,
        "--rokoko-cmd-file",
        rokoko_cmd_file,
        hidden = [spec_hidden, extra_hidden],
    )
    if primary_cmd_file != None:
        driver_args.add("--primary-cmd-file", primary_cmd_file)
    if primary_env_file != None:
        driver_args.add("--primary-env-file", primary_env_file)

    shadow_report = None
    if mode == RokokoCompilerMode("shadow"):
        shadow_report = declare_prefixed_output(
            actions,
            actions_identifier,
            "rokoko_shadow_report.json",
            has_content_based_path = True,
        )
        driver_args.add(
            "--shadow-report",
            shadow_report.as_output(),
            "--shadow-timeout-ms",
            str(kotlin_toolchain.rokoko_compiler_shadow_timeout_ms),
        )
        if kotlin_toolchain.rokoko_compiler_shadow_stderr_summary:
            driver_args.add("--shadow-stderr-summary")

    actions.run(
        driver_args,
        category = "rokoko_jar",
        identifier = actions_identifier,
        dep_files = dep_files,
        allow_dep_file_cache_upload = True,
        allow_cache_upload = True,
        low_pass_filter = False,
        weight = 2 if mode != RokokoCompilerMode("native") else 1,
        error_handler = kotlin_toolchain.kotlin_error_handler,
    )

    compiler_depth = compiler_depth_for_action(
        label,
        "rokoko_jar",
        compiling_deps_tset,
        identifier = actions_identifier,
        additional_depth = additional_compiler_depth,
    )

    return RokokoLibraryActionOutputs(
        mode = mode,
        tier = tier,
        spec_json = spec_out,
        shadow_report = shadow_report,
        proto = proto,
        used_jars_json = used_jars_json_output,
        compiler_depth = compiler_depth,
    )
