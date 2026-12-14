# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""Kotlin-first compilation spec (`KotlinCompileSpec`, schema v1) and tier classifier.

Decouples Buck2's Kotlin compilation contract from `javacd.api.v1.BaseJarCommand`
and `kotlincd.proto` so `rokoko-driver` can execute `shadow`, `fallback`, and
`native` modes from one normalized spec with explicit JDK roots and canonical
compiler plugin identities.
"""

load(
    "@prelude//java:java_providers.bzl",
    "JavaCompilingDepsTSet",  # @unused Used as a type
    "JavaLibraryInfo",
)
load("@prelude//java:java_toolchain.bzl", "JavaToolchainInfo")
load(
    "@prelude//java/plugins:java_annotation_processor.bzl",
    "AnnotationProcessorProperties",  # @unused Used as a type
)
load(
    "@prelude//java/plugins:java_plugin.bzl",
    "PluginParams",  # @unused Used as a type
)
load("@prelude//java/utils:java_utils.bzl", "CustomJdkInfo")  # @unused Used as a type
load("@prelude//kotlin:kotlin_compiler_plugin_info.bzl", "KotlinCompilerPluginInfo", "plugin_id_or_label")
load("@prelude//kotlin:kotlin_utils.bzl", "get_kotlinc_compatible_target", "kotlinc_arg_text")
load("@prelude//utils:expect.bzl", "expect")
load("@prelude//utils:utils.bzl", "map_idx")

SPEC_SCHEMA_VERSION = 1

# Orthogonal rollout salt: independent of `rokoko_kosabi_v1:`, `kotlincd_jit:`,
# and `in_aot_cache_arm` so compiler rollout cohorts never align with other experiments.
ROKOKO_COMPILER_ROLLOUT_SALT = "rokoko_compiler_v1:"

RokokoCompilerMode = enum(
    "off",
    "shadow",
    "fallback",
    "native",
)

KotlinCompileTier = enum(
    "tier0_pure_native",
    "tier1_packaged_native",
    "tier2_ksp2",
    "tier3_legacy",
)

_ARCHIVE_SUFFIXES = (".src.zip", "-sources.jar", ".srcjar")

def parse_rokoko_compiler_mode(raw: str) -> RokokoCompilerMode:
    """Parses `rokoko_compiler.mode` into `RokokoCompilerMode`."""
    if raw == "off":
        return RokokoCompilerMode("off")
    if raw == "shadow":
        return RokokoCompilerMode("shadow")
    if raw == "fallback":
        return RokokoCompilerMode("fallback")
    if raw == "native":
        return RokokoCompilerMode("native")
    fail("Invalid rokoko_compiler.mode `{}`; expected one of off, shadow, fallback, native".format(raw))

def in_rokoko_compiler_cohort(
    label: Label,
    target_percent: int = 0,
    target_prefixes: list[str] = [],
    targets: list[str] = [],
) -> bool:
    """Deterministic rollout selector keyed on `ROKOKO_COMPILER_ROLLOUT_SALT`."""
    raw = str(label.raw_target())
    if raw in targets:
        return True
    for prefix in target_prefixes:
        if prefix and raw.startswith(prefix):
            return True
    if target_percent <= 0:
        return False
    if target_percent >= 100:
        return True
    bucket = int(sha256(ROKOKO_COMPILER_ROLLOUT_SALT + raw)[:8], 16) % 100
    return bucket < target_percent

def _is_source_archive(src: Artifact) -> bool:
    for suffix in _ARCHIVE_SUFFIXES:
        if src.basename.endswith(suffix):
            return True
    return False

def split_kotlin_sources(
    srcs: list[Artifact],
) -> (list[Artifact], list[Artifact], list[Artifact], list[Artifact]):
    """Splits rule sources into `(kt_srcs, java_srcs, src_archives, other_srcs)`."""
    kt_srcs = []
    java_srcs = []
    src_archives = []
    other_srcs = []
    for src in srcs:
        if src.extension == ".kt":
            kt_srcs.append(src)
        elif src.extension == ".java":
            java_srcs.append(src)
        elif _is_source_archive(src):
            src_archives.append(src)
        else:
            other_srcs.append(src)
    return kt_srcs, java_srcs, src_archives, other_srcs

def _is_ksp_processor(ap) -> bool:
    if not ap.processors:
        return False
    for p in ap.processors:
        if not p.startswith("KSP:"):
            return False
    return True

def _plugin_supported(
    plugin: Dependency,
    supported_ids_or_labels: list[str],
) -> bool:
    if not supported_ids_or_labels:
        return False
    raw_label = str(plugin.label.raw_target())
    canonical_id = plugin_id_or_label(plugin)
    return canonical_id in supported_ids_or_labels or raw_label in supported_ids_or_labels

def classify_kotlin_compile_tier(
    srcs: list[Artifact],
    annotation_processor_properties: AnnotationProcessorProperties,
    plugin_params: [PluginParams, None],
    kotlin_compiler_plugins: list[(Dependency, dict[str, typing.Any])],
    supported_compiler_plugins: list[str],
    resources_map: dict[str, Artifact],
    remove_classes: list[str],
    manifest_file: Artifact | None,
    jar_postprocessor: [RunInfo, None],
    custom_jdk_info: CustomJdkInfo | None,
) -> KotlinCompileTier:
    """Classifies a Kotlin library compile into Tier 0..3 for Rokoko routing.

    - Tier 0 (`tier0_pure_native`): pure `.kt` sources, no AP/KSP/javac plugins,
      no unsupported compiler plugins, no packaging extras.
    - Tier 1 (`tier1_packaged_native`): pure Kotlin (`.kt` + optional source
      archives), supported compiler plugins only, with resources / `remove_classes`
      / manifest / jar postprocessor handled natively by `rokoko-driver`.
    - Tier 2 (`tier2_ksp2`): pure Kotlin with KSP2 annotation processors only.
    - Tier 3 (`tier3_legacy`): mixed `.java` sources, KAPT / javac annotation
      processors, javac `plugin_params`, unsupported compiler plugins, or custom
      JDK `system_image`.
    """
    kt_srcs, java_srcs, src_archives, other_srcs = split_kotlin_sources(srcs)
    if not kt_srcs and not src_archives:
        return KotlinCompileTier("tier3_legacy")
    if java_srcs or other_srcs:
        return KotlinCompileTier("tier3_legacy")
    if plugin_params != None:
        return KotlinCompileTier("tier3_legacy")
    if custom_jdk_info != None:
        return KotlinCompileTier("tier3_legacy")

    for plugin, _options in kotlin_compiler_plugins:
        info = plugin.get(KotlinCompilerPluginInfo)
        if info != None and info.writes_codegen_dir:
            return KotlinCompileTier("tier3_legacy")
        if not _plugin_supported(plugin, supported_compiler_plugins):
            return KotlinCompileTier("tier3_legacy")

    aps = annotation_processor_properties.annotation_processors if annotation_processor_properties else []
    has_ksp = False
    for ap in aps:
        if _is_ksp_processor(ap):
            has_ksp = True
        else:
            return KotlinCompileTier("tier3_legacy")
    if has_ksp:
        return KotlinCompileTier("tier2_ksp2")

    has_packaging_extras = bool(src_archives or resources_map or remove_classes or manifest_file != None or jar_postprocessor != None)
    if has_packaging_extras:
        return KotlinCompileTier("tier1_packaged_native")
    return KotlinCompileTier("tier0_pure_native")

def _module_name_for_label(label: Label) -> str:
    pkg = label.package.replace("/", ".")
    if pkg:
        return "{}.{}".format(pkg, label.name)
    return label.name

def _extract_jvm_default_mode(extra_kotlinc_arguments: list) -> (str | None, list):
    """Splits `-jvm-default` / `-Xjvm-default` out of extra args into a typed field."""
    mode = None
    remaining = []
    skip_next = False
    for idx, raw_arg in enumerate(extra_kotlinc_arguments):
        if skip_next:
            skip_next = False
            continue
        text = kotlinc_arg_text(raw_arg)
        if text.startswith("-jvm-default="):
            mode = text[len("-jvm-default=") :]
        elif text.startswith("-Xjvm-default="):
            mode = text[len("-Xjvm-default=") :]
        elif text in ("-jvm-default", "-Xjvm-default") and idx + 1 < len(extra_kotlinc_arguments):
            mode = kotlinc_arg_text(extra_kotlinc_arguments[idx + 1])
            skip_next = True
        else:
            remaining.append(raw_arg)
    return mode, remaining

def build_kotlin_compile_spec(
    label: Label,
    srcs: list[Artifact],
    compiling_deps_tset: [JavaCompilingDepsTSet, None],
    bootclasspath_entries: list[Artifact],
    friend_paths: list[Dependency],
    java_toolchain: JavaToolchainInfo,
    target_level: int,
    language_version: str,
    kotlin_compiler_plugins: list[(Dependency, dict[str, typing.Any])],
    extra_kotlinc_arguments: list,
    resources_map: dict[str, Artifact],
    remove_classes: list[str],
    manifest_file: Artifact | None,
    jar_postprocessor: [RunInfo, None],
    output_jar: Artifact,
    abi_dir: Artifact | None = None,
    class_names: Artifact | None = None,
    dep_file: Artifact | None = None,
    used_jars_json: Artifact | None = None,
    class_to_source_map: Artifact | None = None,
    annotations_dir: Artifact | None = None,
    jar_to_jar_dir_map: Artifact | None = None,
    primary_used_classes_json: cmd_args | None = None,
    classpath_jars_tag: ArtifactTag | None = None,
) -> (struct, cmd_args):
    """Constructs a `KotlinCompileSpec` v1 JSON struct and hidden input `cmd_args`."""
    kt_srcs, java_srcs, src_archives, other_srcs = split_kotlin_sources(srcs)
    expect(bool(kt_srcs or src_archives), "KotlinCompileSpec requires at least one Kotlin source or source archive")
    expect(not other_srcs, "KotlinCompileSpec cannot silently drop unrecognized source extensions")

    hidden = cmd_args()
    hidden.add(kt_srcs)
    hidden.add(java_srcs)
    hidden.add(src_archives)

    if compiling_deps_tset != None:
        cp_args = compiling_deps_tset.project_as_args("args_for_compiling", ordering = "topological")
        if classpath_jars_tag != None:
            cp_args = classpath_jars_tag.tag_artifacts(cp_args)
        classpath_json = cp_args
        hidden.add(cp_args)
    else:
        classpath_json = []

    friend_jars = [friend.library_output.abi for friend in map_idx(JavaLibraryInfo, friend_paths) if friend.library_output]
    hidden.add(friend_jars)
    hidden.add(bootclasspath_entries)

    # Explicit JDK roots — replaces kotlincd's implicit host JVM `java.home`.
    jdk_home = java_toolchain.java_base_jar
    jdk_extra_jars = filter(None, [java_toolchain.jdk_modules_jar])
    if jdk_home != None:
        hidden.add(jdk_home)
    hidden.add(jdk_extra_jars)

    plugins_json = []
    for plugin, options in kotlin_compiler_plugins:
        plugin_jar = plugin[DefaultInfo].default_outputs[0]
        hidden.add(plugin_jar)
        info = plugin.get(KotlinCompilerPluginInfo)
        affects_abi = info == None or not info.does_not_affect_abi
        plugin_opts = {}
        for k, v in options.items():
            plugin_opts[k] = v
            hidden.add(v)
        plugins_json.append(
            struct(
                plugin_id = info.plugin_id if info != None else None,
                label = str(plugin.label.raw_target()),
                jar = plugin_jar,
                affects_abi = affects_abi,
                options = plugin_opts,
            )
        )

    jvm_default_mode, filtered_extra_args = _extract_jvm_default_mode(extra_kotlinc_arguments)
    for res_art in resources_map.values():
        hidden.add(res_art)
    if manifest_file != None:
        hidden.add(manifest_file)
    if jar_postprocessor != None:
        hidden.add(jar_postprocessor)
    if jar_to_jar_dir_map != None:
        hidden.add(jar_to_jar_dir_map)

    outputs = {
        "jar": output_jar.as_output(),
    }
    if abi_dir != None:
        outputs["abi_dir"] = abi_dir.as_output()
    if class_names != None:
        outputs["class_names"] = class_names.as_output()
    if dep_file != None:
        outputs["dep_file"] = dep_file.as_output()
    if used_jars_json != None:
        outputs["used_jars_json"] = used_jars_json.as_output()
    if class_to_source_map != None:
        outputs["class_to_source_map"] = class_to_source_map.as_output()
    if annotations_dir != None:
        outputs["annotations_dir"] = annotations_dir.as_output()
    if jar_to_jar_dir_map != None:
        outputs["jar_to_jar_dir_map"] = jar_to_jar_dir_map
    if primary_used_classes_json != None:
        outputs["primary_used_classes_json"] = primary_used_classes_json

    spec = struct(
        schema_version = SPEC_SCHEMA_VERSION,
        target = str(label.raw_target()),
        module_name = _module_name_for_label(label),
        language_version = language_version,
        api_version = language_version,
        jvm_target = get_kotlinc_compatible_target(str(target_level)),
        jvm_default_mode = jvm_default_mode,
        kt_srcs = kt_srcs,
        java_srcs = java_srcs,
        src_archives = src_archives,
        classpath = classpath_json,
        bootclasspath = bootclasspath_entries,
        friend_paths = friend_jars,
        jdk_home = jdk_home,
        jdk_extra_jars = jdk_extra_jars,
        no_jdk = jdk_home == None,
        no_stdlib = True,
        no_reflect = True,
        plugins = plugins_json,
        extra_kotlinc_args = filtered_extra_args,
        resources_map = resources_map,
        remove_classes = remove_classes,
        manifest_file = manifest_file,
        jar_postprocessor_cmd = cmd_args(jar_postprocessor) if jar_postprocessor != None else [],
        outputs = outputs,
    )
    return spec, hidden
