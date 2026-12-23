# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""Standalone native Kosabi source-only ABI Buck2 action creator.

Supports two execution tiers behind `[rokoko_kosabi] mode`:
- Tier 1 (`native` / `fallback`): runs native `rokoko-kosabi` directly in a
  `kosabi` action with zero JDK, `kotlinc`, `kotlincd`, or plugin JAR inputs
  in `native` mode (and transparent exit-code-3 fallback to `kotlincd` in
  `fallback` mode).
- Tier 2 (`ksp2_native`): runs `rokoko-stubgen -> Ksp2Runner(:ksp2_aot) ->
  rokoko-kosabi` inside a single Remote Execution `kosabi` action (zero extra
  RE hops, zero `kotlinc`/`javac`/`JarDirectoryStep` JVM).

Kept standalone and opt-in so default `library` and `kotlincd` action keys are
unaffected until explicitly routed.
"""

load(
    "@prelude//java:compiler_depth.bzl",
    "JavaCompilerDepth",  # @unused Used as type
    "compiler_depth_for_action",
)
load(
    "@prelude//java:java_providers.bzl",
    "JavaCompilingDepsTSet",  # @unused Used as type
)
load(
    "@prelude//java/plugins:java_annotation_processor.bzl",
    "AnnotationProcessorProperties",
    "abi_affecting_annotation_processors",
    "abi_affecting_ksp_processors",
    "is_ksp_processor",
    "source_only_abi_annotation_processor_properties",
)
load(
    "@prelude//jvm:cd_jar_creator_util.bzl",
    "SourceOnlyAbiCompilingDepsTSet",  # @unused Used as type
)
load(
    "@prelude//jvm:launcher_runtime.bzl",
    "JvmAotCacheInfo",  # @unused Used as type
    "JvmLauncherRuntimeInfo",  # @unused Used as type
    "KSP2_RUNNER_JVM_ARGS",
    "KSP2_RUNNER_MAIN_CLASS",
    "jvm_tool_command",
)
load(
    "@prelude//kotlin:kotlin_compiler_plugin_info.bzl",
    "abi_affecting_plugins",
)
load(
    "@prelude//kotlin:kotlin_utils.bzl",
    "kotlinc_arg_text",
)

# Rollout salt orthogonal to `C1-100` (`"kotlincd_jit:"`).
ROKOKO_KOSABI_ROLLOUT_SALT = "rokoko_kosabi_v1:"

KosabiMode = enum(
    "off",
    "native",
    "fallback",
    "ksp2_native",
    "ksp2_fallback",
)

KosabiTier = enum(
    "tier1",
    "tier2_ksp2",
    "ineligible",
)

KosabiActionOutputs = record(
    abi_jar = Artifact,
    abi_as_dir = Artifact | None,
    dep_file = Artifact | None,
    used_classes_json = Artifact | None,
    compiler_depth = JavaCompilerDepth,
)

_PreparedKsp2 = record(
    sources = Artifact,
    classes = Artifact,
    usage = Artifact,
)

# Initial split cell: LV 2.5, no ABI compiler plugins and the standalone Agentic KSP processor.
_SPLIT_KSP2_ABI_PROCESSOR = "KSP:com.meta.atom.authoring.processor.AgenticProcessorProvider"

def parse_kosabi_mode(mode: str | None) -> KosabiMode:
    """Parses `[rokoko_kosabi] mode` (`off`, `native`, `fallback`, `ksp2_native`)."""
    if not mode:
        return KosabiMode("off")
    return KosabiMode(mode)

def in_rokoko_kosabi_arm(
    ctx: AnalysisContext,
    rollout_pct: int,
    salt: str = ROKOKO_KOSABI_ROLLOUT_SALT,
) -> bool:
    """Deterministic target-hash rollout gate orthogonal to `C1-100`."""
    if rollout_pct <= 0:
        return False
    if rollout_pct >= 100:
        return True
    return hash(salt + str(ctx.label.raw_target())) % 100 < rollout_pct

def _has_kotlin_source(srcs: list[Artifact]) -> bool:
    for src in srcs:
        if src.extension == ".kt":
            return True
    return False

def classify_kosabi_tier(
    srcs: list[Artifact],
    annotation_processor_properties: AnnotationProcessorProperties | None = None,
    kotlin_compiler_plugins: list[(Dependency, dict[str, typing.Any])] = [],
    supported_compiler_plugin_labels: list[str] = [],
) -> KosabiTier:
    """Classifies a target into native Tier 1, single-action Tier 2 (KSP2), or ineligible.

    Targets whose only processors declare `does_not_affect_abi = True` (e.g., IG JSON KSP)
    and whose non-ABI compiler plugins declare `KotlinCompilerPluginInfo(does_not_affect_abi = True)`
    are classified as zero-JVM `tier1`. Any ABI-affecting compiler plugin not explicitly listed in
    `supported_compiler_plugin_labels` fails closed as `ineligible`.
    """
    if not _has_kotlin_source(srcs):
        return KosabiTier("ineligible")

    abi_plugins = abi_affecting_plugins(kotlin_compiler_plugins)
    for plugin, _options in abi_plugins:
        if str(plugin.label.raw_target()) not in supported_compiler_plugin_labels:
            return KosabiTier("ineligible")

    if annotation_processor_properties == None:
        return KosabiTier("tier1")

    abi_aps = abi_affecting_annotation_processors(annotation_processor_properties)
    if not abi_aps:
        return KosabiTier("tier1")

    for ap in abi_aps:
        if not is_ksp_processor(ap):
            return KosabiTier("ineligible")
    return KosabiTier("tier2_ksp2")

def _module_name_for_label(label: Label) -> str:
    parts = [part for part in label.package.split("/") if part]
    parts.append(label.name)
    return ".".join(parts)

def resolve_source_only_abi_ksp_options(
    source_only_abi_ksp_options: dict[str, list[str]],
    annotation_processor_properties: AnnotationProcessorProperties | None,
) -> list[str]:
    """Resolves toolchain `source_only_abi_ksp_options` for a target's ABI-affecting KSP processors.

    Matches `kotlincd_jar_creator.bzl`'s `_ksp_options` (`KSP:<provider>` -> `["option=value", ...]`),
    scoped to `abi_affecting_ksp_processors` so non-ABI KSP processors and non-matching targets
    receive no options and keep unchanged action keys.
    """
    if not source_only_abi_ksp_options or annotation_processor_properties == None:
        return []
    options = []
    for ap in abi_affecting_ksp_processors(annotation_processor_properties):
        for name in ap.processors:
            options.extend(source_only_abi_ksp_options.get(name, []))
    return options

def _encode_abi_compiler_plugin_args(
    kotlin_compiler_plugins: list[(Dependency, dict[str, typing.Any])],
) -> list[typing.Any]:
    """Encodes ABI-affecting Kotlin compiler plugins for `rokoko-kosabi`.

    Filters out `KotlinCompilerPluginInfo(does_not_affect_abi = True)` plugins via
    `abi_affecting_plugins` so non-ABI plugins never enter `kosabi` action inputs.
    """
    args = []
    for plugin, plugin_options in abi_affecting_plugins(kotlin_compiler_plugins):
        plugin_jar = plugin[DefaultInfo].default_outputs[0]
        args.append(cmd_args("-Xplugin=", plugin_jar, delimiter = ""))
        if plugin_options:
            option_parts = [cmd_args(key, "=", value, delimiter = "") for key, value in plugin_options.items()]
            args.append("-P")
            args.append(cmd_args(option_parts, delimiter = ","))
    return args

def _write_dep_file_json(
    actions: AnalysisActions,
    output: str,
    content: typing.Any,
    classpath_jars_tag: ArtifactTag | None,
    uses_content_based_paths: bool,
    dep_file_fingerprints: list[typing.Any],
) -> typing.Any:
    if classpath_jars_tag != None and uses_content_based_paths:
        artifact, fingerprint = actions.write_json(
            output,
            content,
            dep_files_fingerprint_using_canonical_paths = True,
            has_content_based_path = uses_content_based_paths,
        )
        dep_file_fingerprints.append(fingerprint)
        return classpath_jars_tag.tag_artifacts(artifact)
    return actions.write_json(
        output,
        content,
        has_content_based_path = uses_content_based_paths,
    )

def _build_classpath_and_map(
    actions: AnalysisActions,
    identifier: str,
    compiling_deps: JavaCompilingDepsTSet | SourceOnlyAbiCompilingDepsTSet | None,
    classpath_jars_tag: ArtifactTag | None,
    bootclasspath_entries: list[Artifact],
    extra_classpaths: list[Artifact],
    uses_content_based_paths: bool,
    dep_file_fingerprints: list[typing.Any],
    use_abi_dirs: bool = True,
) -> (cmd_args, typing.Any, list[typing.Any]):
    """Builds colon-separated classpath args, optional jar->jar_dir map file, and hidden dep inputs."""
    cp_entries = cmd_args(delimiter = ":")
    hidden_inputs = []
    jar_map_file = None

    if compiling_deps != None:
        abi_jars = compiling_deps.project_as_args("source_only_abi_jars")
        if classpath_jars_tag != None:
            cp_entries.add(classpath_jars_tag.tag_artifacts(abi_jars))
            if use_abi_dirs:
                abi_and_dir = classpath_jars_tag.tag_artifacts(compiling_deps.project_as_args("source_only_abi_and_dir"))
                jar_map_file = _write_dep_file_json(
                    actions = actions,
                    output = "{}/kosabi_jar_to_jar_dir_map.json".format(identifier),
                    content = abi_and_dir,
                    classpath_jars_tag = classpath_jars_tag,
                    uses_content_based_paths = uses_content_based_paths,
                    dep_file_fingerprints = dep_file_fingerprints,
                )
                hidden_inputs.append(abi_and_dir)
        else:
            cp_entries.add(abi_jars)

    for entry in bootclasspath_entries:
        cp_entries.add(entry)
    for entry in extra_classpaths:
        cp_entries.add(entry)

    return cp_entries, jar_map_file, hidden_inputs

def has_explicit_jdk_flag(extra_args: list[typing.Any]) -> bool:
    """Returns True if `extra_args` (str or `attrs.arg`) sets `-no-jdk` or `-jdk-home`."""
    for arg in extra_args:
        text = kotlinc_arg_text(arg)
        if text == "-no-jdk" or text == "-jdk-home" or text.startswith("-jdk-home="):
            return True
    return False

def effective_certify_language_version_2_4(
    kotlinc_version: str | None,
    certify_language_version_2_4: bool | None,
) -> bool:
    """Only certifies Kotlin 2.4 when `kotlinc_version` is a known `2.4.*` release."""
    if kotlinc_version == None or not kotlinc_version.startswith("2.4."):
        return False
    if certify_language_version_2_4 != None:
        return certify_language_version_2_4
    return True

def _build_kosabi_argfile(
    actions: AnalysisActions,
    identifier: str,
    label: Label,
    srcs: list[Artifact],
    output_jar: Artifact,
    classpath_args: cmd_args,
    friend_jars: list[Artifact],
    language_version: str,
    api_version: str | None,
    jvm_target: str,
    jvm_default_mode: str | None,
    kotlinc_version: str | None,
    certify_language_version_2_4: bool | None,
    no_jdk: bool,
    jdk_home: Artifact | None,
    extra_args: list[typing.Any],
    uses_content_based_paths: bool,
    classpath_jars_tag: ArtifactTag | None = None,
    dep_file_fingerprints: list[typing.Any] = [],
    kotlin_compiler_plugins: list[(Dependency, dict[str, typing.Any])] = [],
    track_class_usage_plugin: Artifact | None = None,
) -> (typing.Any, list[typing.Any]):
    """Writes a kotlinc-style argfile consumed directly by `rokoko-kosabi`."""
    arg_lines = cmd_args(
        "-d",
        output_jar.as_output(),
        "-module-name",
        _module_name_for_label(label),
        "-no-stdlib",
        "-no-reflect",
        "-jvm-target",
        jvm_target,
        "-language-version",
        language_version,
        "-api-version",
        api_version or language_version,
    )
    if not has_explicit_jdk_flag(extra_args):
        if no_jdk or jdk_home == None:
            arg_lines.add("-no-jdk")
        else:
            arg_lines.add("-jdk-home", jdk_home)
    if jvm_default_mode:
        arg_lines.add("-jvm-default={}".format(jvm_default_mode))
    if kotlinc_version:
        arg_lines.add("-P", "plugin:com.facebook.k2.jvm.abi.gen:kotlincVersion={}".format(kotlinc_version))
    if effective_certify_language_version_2_4(kotlinc_version, certify_language_version_2_4):
        arg_lines.add("-P", "plugin:com.facebook.k2.jvm.abi.gen:certifyLanguageVersion24=true")
    arg_lines.add(cmd_args("-classpath=", classpath_args, delimiter = ""))
    if friend_jars:
        arg_lines.add(cmd_args("-Xfriend-paths=", cmd_args(friend_jars, delimiter = ","), delimiter = ""))
    for plugin_arg in _encode_abi_compiler_plugin_args(kotlin_compiler_plugins):
        arg_lines.add(plugin_arg)
    if track_class_usage_plugin != None:
        arg_lines.add(cmd_args("-Xplugin=", track_class_usage_plugin, delimiter = ""))
    for extra in extra_args:
        arg_lines.add(extra)
    for src in srcs:
        arg_lines.add(src)

    if classpath_jars_tag != None and uses_content_based_paths:
        (argfile, fingerprint), macro_files = actions.write(
            "{}/kosabi.argfile".format(identifier),
            arg_lines,
            allow_args = True,
            dep_files_fingerprint_using_canonical_paths = True,
            has_content_based_path = uses_content_based_paths,
        )
        dep_file_fingerprints.append(fingerprint)
        argfile_arg = classpath_jars_tag.tag_artifacts(argfile)
    else:
        argfile, macro_files = actions.write(
            "{}/kosabi.argfile".format(identifier),
            arg_lines,
            allow_args = True,
            has_content_based_path = uses_content_based_paths,
        )
        argfile_arg = argfile
    return argfile_arg, [arg_lines] + macro_files

def create_native_kosabi_abi_jar(
    ctx: AnalysisContext,
    kosabi_runner: RunInfo,
    kosabi_binary: RunInfo,
    srcs: list[Artifact],
    compiling_deps: JavaCompilingDepsTSet | SourceOnlyAbiCompilingDepsTSet | None,
    kotlin_compiler_plugins: list[(Dependency, dict[str, typing.Any])] = [],
    bootclasspath_entries: list[Artifact] = [],
    extra_classpaths: list[Artifact] = [],
    friend_jars: list[Artifact] = [],
    language_version: str = "2.4",
    api_version: str | None = None,
    jvm_target: str = "11",
    jvm_default_mode: str | None = "no-compatibility",
    kotlinc_version: str | None = None,
    certify_language_version_2_4: bool | None = None,
    no_jdk: bool = True,
    jdk_home: Artifact | None = None,
    extra_kosabi_args: list[typing.Any] = [],
    identifier: str = "source_only_abi",
    track_class_usage: bool = True,
    track_class_usage_plugin: Artifact | None = None,
    use_abi_dirs: bool = True,
    emit_abi_as_dir: bool = True,
    uses_content_based_paths: bool = True,
    output_jar: Artifact | None = None,
    output_dir: Artifact | None = None,
    dep_file: Artifact | None = None,
    classpath_jars_tag: ArtifactTag | None = None,
    fallback_cmd: cmd_args | None = None,
    fallback_env: dict[str, typing.Any] | None = None,
    fallback_exit_codes: list[int] = [3],
    fallback_dep_file_fingerprints: list[typing.Any] = [],
    kosabi_timeout_ms: int = 0,
    additional_compiler_depth: JavaCompilerDepth | None = None,
    prepared_ksp2: _PreparedKsp2 | None = None,
) -> KosabiActionOutputs:
    """Creates a Tier 1 `kosabi` action (`native` or `fallback`).

    In `native` mode (`fallback_cmd == None`), the action registers zero JDK,
    `kotlinc`, `kotlincd`, KSP, or non-ABI compiler plugin JAR inputs. Class-usage
    tracking is enabled only when `track_class_usage` is true and
    `track_class_usage_plugin != None` (matching `kotlincd_jar_creator.bzl`).
    Callers supplying `fallback_cmd` may pass pre-declared `output_jar`,
    `output_dir`, `dep_file`, and `classpath_jars_tag` (or use
    `__KOSABI_OUTPUT_JAR__`, `__KOSABI_OUTPUT_DIR__`, and `__KOSABI_DEP_FILE__`
    placeholders) so the fallback command writes directly to the declared outputs.
    """
    actions = ctx.actions
    if output_jar == None:
        output_jar = actions.declare_output(
            "{}/{}-source-only-abi.jar".format(identifier, ctx.label.name),
            has_content_based_path = uses_content_based_paths,
        )
    if output_dir == None and emit_abi_as_dir:
        output_dir = actions.declare_output(
            "{}/dir".format(identifier),
            dir = True,
            has_content_based_path = uses_content_based_paths,
        )

    effective_track_class_usage = track_class_usage and track_class_usage_plugin != None
    if not effective_track_class_usage:
        classpath_jars_tag = None
        dep_file = None
    if classpath_jars_tag == None and effective_track_class_usage and compiling_deps != None:
        classpath_jars_tag = actions.artifact_tag()
    if dep_file == None and classpath_jars_tag != None:
        dep_file = actions.declare_output(
            "{}/dep-file.txt".format(identifier),
            has_content_based_path = uses_content_based_paths,
        )

    dep_file_fingerprints = list(fallback_dep_file_fingerprints) if classpath_jars_tag != None else []

    cp_args, jar_map_file, hidden_inputs = _build_classpath_and_map(
        actions = actions,
        identifier = identifier,
        compiling_deps = compiling_deps,
        classpath_jars_tag = classpath_jars_tag,
        bootclasspath_entries = bootclasspath_entries,
        extra_classpaths = extra_classpaths,
        uses_content_based_paths = uses_content_based_paths,
        dep_file_fingerprints = dep_file_fingerprints,
        use_abi_dirs = use_abi_dirs,
    )

    argfile, argfile_hidden = _build_kosabi_argfile(
        actions = actions,
        identifier = identifier,
        label = ctx.label,
        srcs = srcs,
        output_jar = output_jar,
        classpath_args = cp_args,
        friend_jars = friend_jars,
        language_version = language_version,
        api_version = api_version,
        jvm_target = jvm_target,
        jvm_default_mode = jvm_default_mode,
        kotlinc_version = kotlinc_version,
        certify_language_version_2_4 = certify_language_version_2_4,
        no_jdk = no_jdk,
        jdk_home = jdk_home,
        extra_args = extra_kosabi_args,
        uses_content_based_paths = uses_content_based_paths,
        classpath_jars_tag = classpath_jars_tag,
        dep_file_fingerprints = dep_file_fingerprints,
        kotlin_compiler_plugins = kotlin_compiler_plugins,
        track_class_usage_plugin = track_class_usage_plugin if dep_file != None else None,
    )

    kosabi_cmd_file = actions.write_json(
        "{}/kosabi_cmd.json".format(identifier),
        cmd_args(kosabi_binary),
        has_content_based_path = uses_content_based_paths,
    )

    runner_cmd = cmd_args(
        kosabi_runner,
        "--kosabi-cmd-file",
        kosabi_cmd_file,
        "--kosabi-argfile",
        argfile,
        "--output-jar",
        output_jar.as_output(),
        "--kosabi-timeout-ms",
        str(kosabi_timeout_ms),
        hidden = [kosabi_binary, argfile_hidden] + hidden_inputs,
    )
    if prepared_ksp2 != None:
        # Always full-digest inputs, independent of native classpath dep-files.
        runner_cmd.add(
            "--prepared-ksp2-sources",
            prepared_ksp2.sources,
            "--prepared-ksp2-classes",
            prepared_ksp2.classes,
            "--prepared-ksp2-usage",
            prepared_ksp2.usage,
        )
    if output_dir != None:
        runner_cmd.add("--output-dir", output_dir.as_output())
    if dep_file != None and classpath_jars_tag != None:
        runner_cmd.add("--dep-file", classpath_jars_tag.tag_artifacts(dep_file.as_output()))
        if jar_map_file != None:
            runner_cmd.add("--jar-to-jar-dir-map", jar_map_file)

    if fallback_cmd != None:
        fallback_cmd_file = _write_dep_file_json(
            actions = actions,
            output = "{}/fallback_cmd.json".format(identifier),
            content = fallback_cmd,
            classpath_jars_tag = classpath_jars_tag,
            uses_content_based_paths = uses_content_based_paths,
            dep_file_fingerprints = dep_file_fingerprints,
        )
        runner_cmd.add(
            "--fallback-cmd-file",
            fallback_cmd_file,
            "--fallback-exit-codes",
            ",".join([str(c) for c in fallback_exit_codes]),
            "--fallback-on-frontend-error",
        )
        runner_cmd.add(cmd_args(hidden = fallback_cmd))
        if fallback_env:
            fallback_env_file = actions.write_json(
                "{}/fallback_env.json".format(identifier),
                fallback_env,
                has_content_based_path = uses_content_based_paths,
            )
            runner_cmd.add("--fallback-env-file", fallback_env_file, cmd_args(hidden = list(fallback_env.values())))

    dep_files_map = {"source_only_abi_classpath_jars": classpath_jars_tag} if classpath_jars_tag != None else {}
    actions.run(
        runner_cmd,
        category = "kosabi",
        identifier = identifier,
        dep_files = dep_files_map,
        dep_file_fingerprints = dep_file_fingerprints,
        allow_dep_file_cache_upload = True,
    )

    compiler_depth = compiler_depth_for_action(
        ctx.label,
        "kosabi",
        compiling_deps,
        identifier = identifier,
        source_only = True,
        additional_depth = additional_compiler_depth,
    )
    return KosabiActionOutputs(
        abi_jar = output_jar,
        abi_as_dir = output_dir,
        dep_file = dep_file,
        used_classes_json = None,
        compiler_depth = compiler_depth,
    )

def create_ksp2_native_kosabi_abi_jar(
    ctx: AnalysisContext,
    kosabi_runner: RunInfo,
    kosabi_binary: RunInfo,
    launcher_runtime: JvmLauncherRuntimeInfo,
    ksp2_runner_jar: Artifact,
    srcs: list[Artifact],
    annotation_processor_properties: AnnotationProcessorProperties,
    compiling_deps: JavaCompilingDepsTSet | SourceOnlyAbiCompilingDepsTSet | None,
    kotlin_compiler_plugins: list[(Dependency, dict[str, typing.Any])] = [],
    ksp2_aot_cache: JvmAotCacheInfo | None = None,
    stubgen_binary: RunInfo | None = None,
    bootclasspath_entries: list[Artifact] = [],
    extra_classpaths: list[Artifact] = [],
    friend_jars: list[Artifact] = [],
    ksp_options: list[str] = [],
    source_only_abi_ksp_options: dict[str, list[str]] = {},
    language_version: str = "2.4",
    api_version: str | None = None,
    jvm_target: str = "11",
    jvm_default_mode: str | None = "no-compatibility",
    ksp2_jvm_default_mode: str = "all",
    kotlinc_version: str | None = None,
    certify_language_version_2_4: bool | None = None,
    no_jdk: bool = True,
    jdk_home: Artifact | None = None,
    extra_kosabi_args: list[typing.Any] = [],
    identifier: str = "source_only_abi",
    track_class_usage: bool = True,
    track_class_usage_plugin: Artifact | None = None,
    use_abi_dirs: bool = True,
    emit_abi_as_dir: bool = True,
    uses_content_based_paths: bool = True,
    output_jar: Artifact | None = None,
    output_dir: Artifact | None = None,
    dep_file: Artifact | None = None,
    classpath_jars_tag: ArtifactTag | None = None,
    fallback_cmd: cmd_args | None = None,
    fallback_env: dict[str, typing.Any] | None = None,
    fallback_exit_codes: list[int] = [3],
    fallback_dep_file_fingerprints: list[typing.Any] = [],
    kosabi_timeout_ms: int = 0,
    additional_compiler_depth: JavaCompilerDepth | None = None,
) -> KosabiActionOutputs:
    """Creates a single RE `kosabi` action for Tier 2 (`ksp2_native`).

    Statically excludes `does_not_affect_abi = True` KSP processors first; when none
    remain, delegates straight to zero-JVM `create_native_kosabi_abi_jar`. Otherwise
    orchestrates optional `rokoko-stubgen -> Ksp2Runner(:ksp2_aot) -> rokoko-kosabi`
    inside a single RE action with zero `kotlinc`/`javac`/`JarDirectoryStep` JVM.
    Forwards toolchain `source_only_abi_ksp_options` (e.g., `ultralight`/`metagen`
    inert shortcut options, including `skip` mode) for the target's ABI-affecting KSP
    processors to `Ksp2Runner`.
    """
    filtered_ap_props = source_only_abi_annotation_processor_properties(annotation_processor_properties)
    abi_ksp_processors = abi_affecting_ksp_processors(filtered_ap_props)
    if not abi_ksp_processors:
        return create_native_kosabi_abi_jar(
            ctx = ctx,
            kosabi_runner = kosabi_runner,
            kosabi_binary = kosabi_binary,
            srcs = srcs,
            compiling_deps = compiling_deps,
            kotlin_compiler_plugins = kotlin_compiler_plugins,
            bootclasspath_entries = bootclasspath_entries,
            extra_classpaths = extra_classpaths,
            friend_jars = friend_jars,
            language_version = language_version,
            api_version = api_version,
            jvm_target = jvm_target,
            jvm_default_mode = jvm_default_mode,
            kotlinc_version = kotlinc_version,
            certify_language_version_2_4 = certify_language_version_2_4,
            no_jdk = no_jdk,
            jdk_home = jdk_home,
            extra_kosabi_args = extra_kosabi_args,
            identifier = identifier,
            track_class_usage = track_class_usage,
            track_class_usage_plugin = track_class_usage_plugin,
            use_abi_dirs = use_abi_dirs,
            emit_abi_as_dir = emit_abi_as_dir,
            uses_content_based_paths = uses_content_based_paths,
            output_jar = output_jar,
            output_dir = output_dir,
            dep_file = dep_file,
            classpath_jars_tag = classpath_jars_tag,
            fallback_cmd = fallback_cmd,
            fallback_env = fallback_env,
            fallback_exit_codes = fallback_exit_codes,
            fallback_dep_file_fingerprints = fallback_dep_file_fingerprints,
            kosabi_timeout_ms = kosabi_timeout_ms,
            additional_compiler_depth = additional_compiler_depth,
        )

    actions = ctx.actions
    if output_jar == None:
        output_jar = actions.declare_output(
            "{}/{}-source-only-abi.jar".format(identifier, ctx.label.name),
            has_content_based_path = uses_content_based_paths,
        )
    if output_dir == None and emit_abi_as_dir:
        output_dir = actions.declare_output(
            "{}/dir".format(identifier),
            dir = True,
            has_content_based_path = uses_content_based_paths,
        )

    # Fail closed on Tier 2 dep-files until Ksp2Runner proves complete processor
    # file-access tracking across all ABI-affecting KSP processors; keeping the
    # full classpath untagged prevents stale cache hits from partial KSP reports.
    classpath_jars_tag = None
    dep_file = None
    dep_file_fingerprints = []

    cp_args, jar_map_file, hidden_inputs = _build_classpath_and_map(
        actions = actions,
        identifier = identifier,
        compiling_deps = compiling_deps,
        classpath_jars_tag = classpath_jars_tag,
        bootclasspath_entries = bootclasspath_entries,
        extra_classpaths = extra_classpaths,
        uses_content_based_paths = uses_content_based_paths,
        dep_file_fingerprints = dep_file_fingerprints,
        use_abi_dirs = use_abi_dirs,
    )

    argfile, argfile_hidden = _build_kosabi_argfile(
        actions = actions,
        identifier = identifier,
        label = ctx.label,
        srcs = srcs,
        output_jar = output_jar,
        classpath_args = cp_args,
        friend_jars = friend_jars,
        language_version = language_version,
        api_version = api_version,
        jvm_target = jvm_target,
        jvm_default_mode = jvm_default_mode,
        kotlinc_version = kotlinc_version,
        certify_language_version_2_4 = certify_language_version_2_4,
        no_jdk = no_jdk,
        jdk_home = jdk_home,
        extra_args = extra_kosabi_args,
        uses_content_based_paths = uses_content_based_paths,
        classpath_jars_tag = classpath_jars_tag,
        dep_file_fingerprints = dep_file_fingerprints,
        kotlin_compiler_plugins = kotlin_compiler_plugins,
        track_class_usage_plugin = track_class_usage_plugin if dep_file != None else None,
    )

    # Write Ksp2Runner input list files.
    sources_cmd = cmd_args(srcs)
    sources_file, sources_macro_files = actions.write(
        "{}/ksp2_sources.txt".format(identifier),
        sources_cmd,
        allow_args = True,
        has_content_based_path = uses_content_based_paths,
    )

    ksp2_cp_lines = cmd_args()
    if compiling_deps != None:
        abi_jars = compiling_deps.project_as_args("source_only_abi_jars")
        ksp2_cp_lines.add(classpath_jars_tag.tag_artifacts(abi_jars) if classpath_jars_tag != None else abi_jars)
    for entry in bootclasspath_entries:
        ksp2_cp_lines.add(entry)
    for entry in extra_classpaths:
        ksp2_cp_lines.add(entry)
    if classpath_jars_tag != None and uses_content_based_paths:
        (ksp2_cp_artifact, ksp2_cp_fp), ksp2_cp_macro_files = actions.write(
            "{}/ksp2_classpath.txt".format(identifier),
            ksp2_cp_lines,
            allow_args = True,
            dep_files_fingerprint_using_canonical_paths = True,
            has_content_based_path = uses_content_based_paths,
        )
        dep_file_fingerprints.append(ksp2_cp_fp)
        ksp2_cp_file = classpath_jars_tag.tag_artifacts(ksp2_cp_artifact)
    else:
        ksp2_cp_file, ksp2_cp_macro_files = actions.write(
            "{}/ksp2_classpath.txt".format(identifier),
            ksp2_cp_lines,
            allow_args = True,
            has_content_based_path = uses_content_based_paths,
        )

    friends_cmd = cmd_args(friend_jars)
    friends_file, friends_macro_files = actions.write(
        "{}/ksp2_friends.txt".format(identifier),
        friends_cmd,
        allow_args = True,
        has_content_based_path = uses_content_based_paths,
    )

    proc_cp_lines = cmd_args()
    proc_names = []
    for ap in abi_ksp_processors:
        if ap.deps != None:
            proc_cp_lines.add(ap.deps.project_as_args("full_jar_args"))
        proc_names.extend(ap.processors)
    proc_cp_file, proc_cp_macro_files = actions.write(
        "{}/ksp2_processor_classpath.txt".format(identifier),
        proc_cp_lines,
        allow_args = True,
        has_content_based_path = uses_content_based_paths,
    )
    proc_names_file = actions.write(
        "{}/ksp2_processor_names.txt".format(identifier),
        "\n".join(proc_names) + ("\n" if proc_names else ""),
        has_content_based_path = uses_content_based_paths,
    )
    ap_params = list(filtered_ap_props.annotation_processor_params)
    ap_options_file = actions.write(
        "{}/ksp2_ap_options.txt".format(identifier),
        "\n".join(ap_params) + ("\n" if ap_params else ""),
        has_content_based_path = uses_content_based_paths,
    )
    effective_ksp_options = resolve_source_only_abi_ksp_options(source_only_abi_ksp_options, filtered_ap_props) + ksp_options
    ksp_options_file = actions.write(
        "{}/ksp2_ksp_options.txt".format(identifier),
        "\n".join(effective_ksp_options) + ("\n" if effective_ksp_options else ""),
        has_content_based_path = uses_content_based_paths,
    )

    # Launch standalone Ksp2Runner through bootstrapper_runtime + :ksp2_aot (`training_data = False`).
    ksp2_base_cmd, ksp2_env = jvm_tool_command(
        launcher_runtime = launcher_runtime,
        tool_jar = ksp2_runner_jar,
        main_class = KSP2_RUNNER_MAIN_CLASS,
        jvm_args = KSP2_RUNNER_JVM_ARGS,
        aot_cache = ksp2_aot_cache,
    )
    ksp2_full_cmd = cmd_args(
        ksp2_base_cmd,
        "--module_name",
        _module_name_for_label(ctx.label),
        "--jvm_target",
        jvm_target,
        "--language_version",
        language_version,
        "--jvm_default_mode",
        ksp2_jvm_default_mode,
        "--sources",
        sources_file,
        "--classpath",
        "__KSP2_CLASSPATH_FILE__",
        "--friends",
        friends_file,
        "--processor_classpath",
        proc_cp_file,
        "--processor_names",
        proc_names_file,
        "--ap_options",
        ap_options_file,
        "--ksp_options",
        ksp_options_file,
        "--is_source_only_abi",
        "--generated_sources_zip",
        "__KSP2_GENERATED_ZIP__",
        "--classes_and_resources_output",
        "__KSP2_CLASSES_OUT__",
    )
    if dep_file != None:
        ksp2_full_cmd.add("--ksp_dep_file", "__KSP2_DEP_FILE__")
    if no_jdk or jdk_home == None:
        ksp2_full_cmd.add("--no_jdk")
    else:
        ksp2_full_cmd.add("--jdk_home", jdk_home)

    ksp2_cmd_file = actions.write_json(
        "{}/ksp2_cmd.json".format(identifier),
        ksp2_full_cmd,
        has_content_based_path = uses_content_based_paths,
    )
    ksp2_env_file = actions.write_json(
        "{}/ksp2_env.json".format(identifier),
        ksp2_env,
        has_content_based_path = uses_content_based_paths,
    )
    kosabi_cmd_file = actions.write_json(
        "{}/kosabi_cmd.json".format(identifier),
        cmd_args(kosabi_binary),
        has_content_based_path = uses_content_based_paths,
    )

    all_hidden = (
        [
            kosabi_binary,
            argfile_hidden,
            ksp2_full_cmd,
            sources_cmd,
            sources_macro_files,
            ksp2_cp_lines,
            ksp2_cp_macro_files,
            friends_cmd,
            friends_macro_files,
            proc_cp_lines,
            proc_cp_macro_files,
        ]
        + list(ksp2_env.values())
        + hidden_inputs
    )

    runner_cmd = cmd_args(
        kosabi_runner,
        "--kosabi-cmd-file",
        kosabi_cmd_file,
        "--kosabi-argfile",
        argfile,
        "--output-jar",
        output_jar.as_output(),
        "--kosabi-timeout-ms",
        str(kosabi_timeout_ms),
        "--ksp2-cmd-file",
        ksp2_cmd_file,
        "--ksp2-env-file",
        ksp2_env_file,
        "--ksp2-classpath-file",
        ksp2_cp_file,
        hidden = all_hidden,
    )
    if stubgen_binary != None:
        stubgen_cmd = cmd_args(
            stubgen_binary,
            "--sources",
            cmd_args(srcs, delimiter = ","),
            "--classes-out",
            "__KOSABI_STUBS_DIR__",
            "--classpath",
            cp_args,
        )
        stubgen_cmd_file = _write_dep_file_json(
            actions = actions,
            output = "{}/stubgen_cmd.json".format(identifier),
            content = stubgen_cmd,
            classpath_jars_tag = classpath_jars_tag,
            uses_content_based_paths = uses_content_based_paths,
            dep_file_fingerprints = dep_file_fingerprints,
        )
        runner_cmd.add("--stubgen-cmd-file", stubgen_cmd_file, cmd_args(hidden = [stubgen_binary, stubgen_cmd]))
    if output_dir != None:
        runner_cmd.add("--output-dir", output_dir.as_output())
    if dep_file != None and classpath_jars_tag != None:
        runner_cmd.add("--dep-file", classpath_jars_tag.tag_artifacts(dep_file.as_output()))
        if jar_map_file != None:
            runner_cmd.add("--jar-to-jar-dir-map", jar_map_file)

    if fallback_cmd != None:
        fallback_cmd_file = _write_dep_file_json(
            actions = actions,
            output = "{}/fallback_cmd.json".format(identifier),
            content = fallback_cmd,
            classpath_jars_tag = classpath_jars_tag,
            uses_content_based_paths = uses_content_based_paths,
            dep_file_fingerprints = dep_file_fingerprints,
        )
        runner_cmd.add(
            "--fallback-cmd-file",
            fallback_cmd_file,
            "--fallback-exit-codes",
            ",".join([str(c) for c in fallback_exit_codes]),
            "--fallback-on-frontend-error",
        )
        runner_cmd.add(cmd_args(hidden = fallback_cmd))
        if fallback_env:
            fallback_env_file = actions.write_json(
                "{}/fallback_env.json".format(identifier),
                fallback_env,
                has_content_based_path = uses_content_based_paths,
            )
            runner_cmd.add("--fallback-env-file", fallback_env_file, cmd_args(hidden = list(fallback_env.values())))

    actions.run(
        runner_cmd,
        category = "kosabi",
        identifier = identifier,
    )

    compiler_depth = compiler_depth_for_action(
        ctx.label,
        "kosabi",
        compiling_deps,
        identifier = identifier,
        source_only = True,
        additional_depth = additional_compiler_depth,
    )
    return KosabiActionOutputs(
        abi_jar = output_jar,
        abi_as_dir = output_dir,
        dep_file = dep_file,
        used_classes_json = None,
        compiler_depth = compiler_depth,
    )

def _write_ksp2_list(actions: AnalysisActions, prefix: str, name: str, values: cmd_args, content_paths: bool) -> (Artifact, cmd_args):
    # Referencing a manifest alone does not declare the artifacts listed inside it.
    artifact, files = actions.write(prefix + "/" + name + ".txt", values, allow_args = True, has_content_based_path = content_paths)
    return artifact, cmd_args(hidden = [values, files])

# The split has two independent consumers of its inputs. Admit only the extra
# flags whose meaning is known for this cell, rather than letting a later flag
# replace a routed classpath, language version, output, tool, or report.
_SPLIT_KSP2_EXTRA_FLAGS = [
    "-Werror",
    "-Wextra",
    "-Xjspecify-annotations=strict",
    "-Xlambdas=class",
    "-Xsam-conversions=class",
    "-opt-in=com.facebook.litho.annotations.Hook",
]

# These exact pairs are emitted by the Android/toolchain defaults. No arbitrary
# plugin option (including an attached form of -P) is admitted.
_SPLIT_KSP2_PLUGIN_OPTIONS = [
    "plugin:androidx.compose.compiler.plugins.kotlin:sourceInformation=true",
    "plugin:org.jetbrains.kotlin.jvm.abi:preserveDeclarationOrder=true",
    "plugin:com.facebook.k2.jvm.abi.gen:composableInlineBodies=true",
]

_OPTION_KEY_CHARS = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_.-"

def _is_split_option_key(key: str) -> bool:
    if not key:
        return False
    for char in key.elems():
        if char not in _OPTION_KEY_CHARS:
            return False
    return True

def _supported_split_extra_args(args: list[typing.Any]) -> bool:
    expecting_plugin_option = False
    plugin_options = []
    jvm_default_seen = False
    for arg in args:
        text = kotlinc_arg_text(arg)
        if expecting_plugin_option:
            if text not in _SPLIT_KSP2_PLUGIN_OPTIONS or text in plugin_options:
                return False
            plugin_options.append(text)
            expecting_plugin_option = False
        elif text == "-P":
            expecting_plugin_option = True
        elif text.startswith("-Xwarning-level="):
            parts = text.removeprefix("-Xwarning-level=").split(":", 1)
            if len(parts) != 2 or not _is_split_option_key(parts[0]) or parts[1] not in ("disabled", "warning", "error"):
                return False
        elif text in ("-jvm-default=disable", "-jvm-default=enable", "-jvm-default=no-compatibility"):
            if jvm_default_seen:
                return False
            jvm_default_seen = True
        elif text not in _SPLIT_KSP2_EXTRA_FLAGS:
            return False
    return not expecting_plugin_option

def _canonical_split_ksp_option(option: str) -> bool:
    # D2 reads one option per line and trims it before splitting key=value.
    # Reject input whose semantics could change during that round trip.
    if option != option.strip():
        return False
    for char in option.elems():
        if char < " " or char > "~":
            return False
    parts = option.split("=", 1)
    if len(parts) != 2 or not _is_split_option_key(parts[0]):
        return False
    key, value = parts
    if key == "com.facebook.ksp.isKSP2":
        return value == "true"
    return key not in ("cp", "fileAccessHistoryReportFile", "com.facebook.buck.kotlin.generating_abi")

def _split_ksp2_cell(srcs, props, kotlin_compiler_plugins, ksp_options, abi_options, kwargs) -> bool:
    if kwargs.get("language_version") != "2.5" or kwargs.get("api_version") not in (None, "2.5") or kwargs.get("kotlinc_version") != "2.5.0":
        return False
    if not kwargs.get("use_abi_dirs") or not kwargs.get("track_class_usage") or not kwargs.get("no_jdk", True):
        return False
    for src in srcs:
        if "," in src.short_path or not (src.short_path.endswith(".src.zip") or src.extension in (".kt", ".java")):
            return False
    # Native Kosabi classifies the option-free Litho hook plugin as having no ABI effect.
    # Other ABI-affecting plugins need separate paired evidence before admission.
    for plugin, options in abi_affecting_plugins(kotlin_compiler_plugins):
        if str(plugin.label.raw_target()) != "fbsource//fbandroid/libraries/components/litho-compiler-plugin:litho-compiler-plugin" or options:
            return False
    if not _supported_split_extra_args(kwargs.get("extra_kosabi_args", [])):
        return False
    processors = abi_affecting_ksp_processors(props)
    names = [name for ap in processors for name in ap.processors]
    if names != [_SPLIT_KSP2_ABI_PROCESSOR]:
        return False
    params = list(props.annotation_processor_params)
    if "com.facebook.ksp.isKSP2=true" not in params or props.source_only_abi_annotation_processor_param_overrides:
        return False
    for option in params + ksp_options + abi_options:
        if not _canonical_split_ksp_option(option):
            return False
    return True

def _create_split_ksp2_action(
    ctx: AnalysisContext,
    runner: RunInfo,
    stubgen: RunInfo,
    srcs: list[Artifact],
    props: AnnotationProcessorProperties,
    compiling_deps: JavaCompilingDepsTSet | SourceOnlyAbiCompilingDepsTSet | None,
    options: list[str],
    jvm_default_mode: str,
    kwargs: dict,
) -> _PreparedKsp2:
    actions = ctx.actions
    prefix = kwargs["identifier"] + "/ksp2_abi"
    content_paths = kwargs["uses_content_based_paths"]
    cp = cmd_args()
    if compiling_deps != None:
        cp.add(compiling_deps.project_as_args("source_only_abi_jars"))
    cp.add(kwargs.get("bootclasspath_entries", []), kwargs.get("extra_classpaths", []))
    proc_cp = cmd_args()
    names = []
    for ap in abi_affecting_ksp_processors(props):
        if ap.deps != None:
            proc_cp.add(ap.deps.project_as_args("full_jar_args"))
        names.extend(ap.processors)
    generated = actions.declare_output(prefix + "/generated.src.zip", has_content_based_path = content_paths)
    classes = actions.declare_output(prefix + "/classes_and_resources", dir = True, has_content_based_path = content_paths)
    usage = actions.declare_output(prefix + "/ksp_dep_file.txt", has_content_based_path = content_paths)
    cmd = cmd_args(
        runner,
        "--stubgen_executable",
        stubgen,
        "--module_name",
        _module_name_for_label(ctx.label),
        "--kotlinc_version",
        kwargs["kotlinc_version"],
        "--language_version",
        kwargs["language_version"],
        "--jvm_target",
        kwargs["jvm_target"],
        "--jvm_default_mode",
        jvm_default_mode,
        "--is_source_only_abi",
        "--no_jdk",
        "--generated_sources_zip",
        generated.as_output(),
        "--classes_and_resources_output",
        classes.as_output(),
        "--ksp_dep_file",
        usage.as_output(),
    )
    for name, values in [
        ("sources", cmd_args(srcs)),
        ("classpath", cp),
        ("friends", cmd_args(kwargs.get("friend_jars", []))),
        ("processor_classpath", proc_cp),
        ("processor_names", cmd_args(names)),
        ("ap_options", cmd_args(props.annotation_processor_params)),
        ("ksp_options", cmd_args(options)),
    ]:
        manifest, inputs = _write_ksp2_list(actions, prefix, name, values, content_paths)
        cmd.add("--" + name, manifest, inputs)
    # No dep-files, input tags, or hidden pruning. D4 measures the complete processor read-set.
    actions.run(cmd, category = "ksp2_abi", identifier = kwargs["identifier"])
    return _PreparedKsp2(sources = generated, classes = classes, usage = usage)

def create_kosabi_abi_jar(
    ctx: AnalysisContext,
    mode: KosabiMode,
    kosabi_runner: RunInfo,
    kosabi_binary: RunInfo,
    srcs: list[Artifact],
    compiling_deps: JavaCompilingDepsTSet | SourceOnlyAbiCompilingDepsTSet | None,
    annotation_processor_properties: AnnotationProcessorProperties | None = None,
    kotlin_compiler_plugins: list[(Dependency, dict[str, typing.Any])] = [],
    supported_compiler_plugin_labels: list[str] = [],
    launcher_runtime: JvmLauncherRuntimeInfo | None = None,
    ksp2_runner_jar: Artifact | None = None,
    ksp2_aot_cache: JvmAotCacheInfo | None = None,
    stubgen_binary: RunInfo | None = None,
    split_ksp2_runner: RunInfo | None = None,
    split_stubgen: RunInfo | None = None,
    ksp_options: list[str] = [],
    source_only_abi_ksp_options: dict[str, list[str]] = {},
    ksp2_jvm_default_mode: str = "all",
    track_class_usage_plugin: Artifact | None = None,
    fallback_cmd: cmd_args | None = None,
    fallback_env: dict[str, typing.Any] | None = None,
    **kwargs,
) -> KosabiActionOutputs | None:
    """Unified opt-in dispatcher for Tier 1 (`native`/`fallback`) and Tier 2 (`ksp2_native`/`ksp2_fallback`).

    Returns `None` when `mode == KosabiMode("off")` or the target is ineligible so the
    caller keeps the existing `kotlincd` path untouched.
    """
    if mode == KosabiMode("off"):
        return None

    tier = classify_kosabi_tier(
        srcs = srcs,
        annotation_processor_properties = annotation_processor_properties,
        kotlin_compiler_plugins = kotlin_compiler_plugins,
        supported_compiler_plugin_labels = supported_compiler_plugin_labels,
    )
    if tier == KosabiTier("ineligible"):
        return None

    use_fallback = mode in (KosabiMode("fallback"), KosabiMode("ksp2_fallback"))
    if tier == KosabiTier("tier1"):
        return create_native_kosabi_abi_jar(
            ctx = ctx,
            kosabi_runner = kosabi_runner,
            kosabi_binary = kosabi_binary,
            srcs = srcs,
            compiling_deps = compiling_deps,
            kotlin_compiler_plugins = kotlin_compiler_plugins,
            track_class_usage_plugin = track_class_usage_plugin,
            fallback_cmd = fallback_cmd if use_fallback else None,
            fallback_env = fallback_env if use_fallback else None,
            **kwargs,
        )

    if mode not in (KosabiMode("ksp2_native"), KosabiMode("ksp2_fallback")):
        return None
    if mode == KosabiMode("ksp2_native") and split_ksp2_runner != None and split_stubgen != None:
        if annotation_processor_properties == None or track_class_usage_plugin == None:
            return None
        props = source_only_abi_annotation_processor_properties(annotation_processor_properties)
        abi_options = resolve_source_only_abi_ksp_options(source_only_abi_ksp_options, props)
        if not _split_ksp2_cell(srcs, props, kotlin_compiler_plugins, ksp_options, abi_options, kwargs):
            return None
        prepared = _create_split_ksp2_action(
            ctx, split_ksp2_runner, split_stubgen, srcs, props, compiling_deps, abi_options + ksp_options, ksp2_jvm_default_mode, kwargs
        )
        native_args = dict(kwargs)
        jvm_target = kwargs["jvm_target"]
        native_args["extra_kosabi_args"] = kwargs.get("extra_kosabi_args", []) + [
            "-Xjavac-arguments=-source,{},-target,{}".format(jvm_target, jvm_target),
        ]
        return create_native_kosabi_abi_jar(
            ctx = ctx,
            kosabi_runner = kosabi_runner,
            kosabi_binary = kosabi_binary,
            srcs = srcs,
            compiling_deps = compiling_deps,
            track_class_usage_plugin = track_class_usage_plugin,
            prepared_ksp2 = prepared,
            **native_args,
        )

    if launcher_runtime == None or ksp2_runner_jar == None or annotation_processor_properties == None:
        return None

    return create_ksp2_native_kosabi_abi_jar(
        ctx = ctx,
        kosabi_runner = kosabi_runner,
        kosabi_binary = kosabi_binary,
        launcher_runtime = launcher_runtime,
        ksp2_runner_jar = ksp2_runner_jar,
        srcs = srcs,
        annotation_processor_properties = annotation_processor_properties,
        compiling_deps = compiling_deps,
        kotlin_compiler_plugins = kotlin_compiler_plugins,
        ksp2_aot_cache = ksp2_aot_cache,
        stubgen_binary = stubgen_binary,
        ksp_options = ksp_options,
        source_only_abi_ksp_options = source_only_abi_ksp_options,
        ksp2_jvm_default_mode = ksp2_jvm_default_mode,
        track_class_usage_plugin = track_class_usage_plugin,
        fallback_cmd = fallback_cmd if use_fallback else None,
        fallback_env = fallback_env if use_fallback else None,
        **kwargs,
    )
