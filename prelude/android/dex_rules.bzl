# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//:paths.bzl", "paths")
load("@prelude//android:android_providers.bzl", "DexFilesInfo", "ExopackageDexInfo")
load("@prelude//android:android_toolchain.bzl", "AndroidToolchainInfo")
load("@prelude//android:voltron.bzl", "ROOT_MODULE", "get_apk_module_graph_info", "get_root_module_only_apk_module_graph_info", "is_root_module")
load("@prelude//java:dex.bzl", "DexLibraryInfo", "get_dex_produced_from_java_library")
load("@prelude//java:dex_toolchain.bzl", "DexToolchainInfo")
load("@prelude//java:java_library.bzl", "compile_to_jar")
load("@prelude//utils:argfile.bzl", "argfile", "at_argfile")
load("@prelude//utils:expect.bzl", "expect")
load("@prelude//utils:utils.bzl", "flatten")

# Android builds use a tool called `d8` to compile Java bytecode is DEX (Dalvik EXecutable)
# bytecode that runs on Android devices. Our Android builds have two distinct ways of
# doing that:
# 1) With pre-dexing enabled (this is the most common case for debug builds). That means that
#    d8 runs on every individual .jar file (to produce a .jar.dex file), and then at the APK
#    level we run d8 again to combine all the individual .jar.dex files.
# 2) With pre-dexing disabled (this is the case if it is explicitly disabled, we are running
#    proguard, or we preprocess the java classes at the APK level). This means that we run
#    d8 at the APK level on all the .jar files.
#
# The .dex files that we package into the APK consist of a single classes.dex "primary DEX"
# file, and N secondary DEX files. The classes that are put into the primary DEX are those
# that are required at startup, and are specified via `primary_dex_patterns` (classes which
# match one of those patterns are put into the primary DEX).
#
# The primary DEX is always stored in the root directory of the APK as `classes.dex`.
#
# We have 4 different ways of storing our secondary DEX files, which are specified via the
# `dex_compression` attribute:
# 1) `raw` compression. This means that we create `classes2.dex`, `classes3.dex`, ...,
#    `classesN.dex` and store each of them in the root directory of the APK.
# 2) `raw_subdir` compression. We store each secondary DEX file uncompressed at
#    `assets/secondary-program-dex-jars/secondary-I.dex`. This is like `raw` in
#    the sense that secondary DEX files are included in the APK without
#    additional compression. However, those raw DEXes are written to the
#    secondary dex subdirectory instead of to the root directory of the APK.
# 3) `jar` compression. For each secondary DEX file, we put a `classes.dex` entry into a
#    JAR file, and store it as an asset at `assets/secondary-program-dex-jars/secondary-I.dex.jar`
# 4) `xzs` compression. We do the same as `jar` compression, then concatenate all the jars
#    together and do `xz` compression on the result to produce a single
#    `assets/secondary-program-dex-jars/secondary.dex.jar.xzs`.
#
# For all compression types, we also package a `assets/secondary-program-dex-jars/metadata.txt`,
# which has an entry for each secondary DEX file:
# <secondary DEX file name> <sha1 hash of secondary DEX> <canary class name>
#
# A "canary class" is a Java class that we add to every secondary DEX. It is a known class that
# can be used for DEX verification when loading the DEX on a device.
#
# For compression types other than raw, we also include a metadata file per secondary DEX, which
# consists of a single line of the form:
# jar:<size of secondary dex jar (in bytes)> dex:<size of uncompressed dex file (in bytes)>
#
# If an APK has Voltron modules, then we produce a separate group of secondary DEX files for each
# module, and we put them into `assets/<module_name>` instead of `assets/secondary-program-dex-jars`.
# We produce a `metadata.txt` file for each Voltron module.

_DEX_MERGE_OPTIONS = ["--no-desugar", "--no-optimize"]

SplitDexMergeConfig = record(
    dex_compression = str,
    primary_dex_patterns = list[str],
    secondary_dex_weight_limit_bytes = int,
)

def _get_dex_compression(ctx: AnalysisContext) -> str:
    is_exopackage_enabled_for_secondary_dexes = _is_exopackage_enabled_for_secondary_dex(ctx)
    default_dex_compression = "jar" if is_exopackage_enabled_for_secondary_dexes else "raw"
    dex_compression = getattr(ctx.attrs, "dex_compression", None) or default_dex_compression
    expect(
        dex_compression in ["raw", "raw_subdir", "jar", "xzs"],
        "Only 'raw', 'raw_subdir', 'jar' and 'xzs' dex compression are supported at this time!",
    )

    return dex_compression

def get_split_dex_merge_config(ctx: AnalysisContext, android_toolchain: AndroidToolchainInfo) -> SplitDexMergeConfig:
    secondary_dex_weight_limit = getattr(ctx.attrs, "secondary_dex_weight_limit", None) or android_toolchain.secondary_dex_weight_limit
    return SplitDexMergeConfig(
        dex_compression = _get_dex_compression(ctx),
        primary_dex_patterns = ctx.attrs.primary_dex_patterns,
        secondary_dex_weight_limit_bytes = secondary_dex_weight_limit,
    )

def get_single_primary_dex(
    ctx: AnalysisContext,
    android_toolchain: AndroidToolchainInfo,
    java_library_jars: list[Artifact],
    is_optimized: bool = False,
    classpath_jars: list[Artifact] = [],
) -> DexFilesInfo:
    expect(
        not _is_exopackage_enabled_for_secondary_dex(ctx),
        "It doesn't make sense to enable secondary dex exopackage for single dex builds!",
    )
    d8_cmd = cmd_args(android_toolchain.d8_command[RunInfo])

    output_dex_file = ctx.actions.declare_output("classes.dex", has_content_based_path = False)
    d8_cmd.add(["--output-dex-file", output_dex_file.as_output()])

    jar_to_dex_file = argfile(actions = ctx.actions, name = "jar_to_dex_file.txt", args = java_library_jars)
    d8_cmd.add(["--files-to-dex-list", jar_to_dex_file])
    if classpath_jars:
        classpath_file = argfile(actions = ctx.actions, name = "classpath_jars.txt", args = classpath_jars)
        d8_cmd.add(["--classpath-files", classpath_file])

    d8_cmd.add(["--android-jar", android_toolchain.android_jar])
    d8_cmd.add(_desugared_library_args(ctx))
    if not is_optimized:
        d8_cmd.add("--no-optimize")

    ctx.actions.run(
        d8_cmd,
        category = "get_single_primary_dex",
        identifier = "{}:{}".format(ctx.label.package, ctx.label.name),
        allow_cache_upload = True,
        error_handler = android_toolchain.android_error_handler,
    )

    return DexFilesInfo(
        primary_dex = output_dex_file,
        root_module_bootstrap_dex_dirs = [],
        root_module_secondary_dex_dirs = [],
        non_root_module_secondary_dex_dirs = [],
        secondary_dex_exopackage_info = None,
        proguard_text_files_path = None,
        primary_dex_class_names = None,
    )

def get_multi_dex(
    ctx: AnalysisContext,
    android_toolchain: AndroidToolchainInfo,
    input_artifacts_to_owners: dict[Artifact, TargetLabel],
    primary_dex_patterns: list[str],
    proguard_configuration_output_file: Artifact | None = None,
    proguard_mapping_output_file: Artifact | None = None,
    is_optimized: bool = False,
    apk_module_graph_file: Artifact | None = None,
    enable_bootstrap_dexes = False,
    multidex_min_api: str | None = None,
    pre_dexed_inputs: bool = False,
    classpath_jars: list[Artifact] = [],
) -> DexFilesInfo:
    expect(
        not _is_exopackage_enabled_for_secondary_dex(ctx),
        "secondary dex exopackage can only be enabled on pre-dexed builds!",
    )
    expect(
        not pre_dexed_inputs or (multidex_min_api and int(multidex_min_api) > 21),
        "Pre-dexed native multidex inputs require multidex_min_api > 21",
    )
    expect(
        not pre_dexed_inputs or not primary_dex_patterns,
        "Pre-dexed native multidex inputs cannot honor primary_dex_patterns, because D8 rejects a main-dex list above min SDK 21",
    )
    primary_dex_file = ctx.actions.declare_output("classes.dex", has_content_based_path = False)
    primary_dex_class_names = ctx.actions.declare_output("primary_dex_class_names.txt", has_content_based_path = False)
    root_module_secondary_dex_output_dir = ctx.actions.declare_output("root_module_secondary_dex_output_dir", dir = True, has_content_based_path = False)
    secondary_dex_dir = ctx.actions.declare_output("secondary_dex_output_dir", dir = True, has_content_based_path = False)

    # dynamic actions are not valid with no input, but it's easier to use the same code regardless,
    # so just create an empty input.
    inputs = (
        [apk_module_graph_file]
        if apk_module_graph_file
        else [ctx.actions.write("empty_artifact_for_multi_dex_dynamic_action", [], has_content_based_path = False)]
    )
    outputs = [primary_dex_file, primary_dex_class_names, root_module_secondary_dex_output_dir, secondary_dex_dir]
    root_module_bootstrap_dex_output_dir = None
    if enable_bootstrap_dexes:
        root_module_bootstrap_dex_output_dir = ctx.actions.declare_output("root_module_bootstrap_dex_output_dir", dir = True, has_content_based_path = False)
        outputs.append(root_module_bootstrap_dex_output_dir)

    def do_multi_dex(ctx: AnalysisContext, artifacts, outputs):
        apk_module_graph_info = (
            get_apk_module_graph_info(ctx, apk_module_graph_file, artifacts) if apk_module_graph_file else get_root_module_only_apk_module_graph_info()
        )
        target_to_module_mapping_function = apk_module_graph_info.target_to_module_mapping_function
        module_to_inputs = {}
        for input_artifact, owner in input_artifacts_to_owners.items():
            module = target_to_module_mapping_function(str(owner))
            module_to_inputs.setdefault(module, []).append(input_artifact)

        secondary_dex_dir_srcs = {}
        all_inputs = flatten(module_to_inputs.values())
        all_inputs_list = argfile(actions = ctx.actions, name = "all_inputs_classpath.txt", args = all_inputs + classpath_jars)
        classpath_jars_list = argfile(actions = ctx.actions, name = "classpath_jars.txt", args = classpath_jars) if classpath_jars else None
        for module, module_inputs in module_to_inputs.items():
            multi_dex_cmd = cmd_args(android_toolchain.multi_dex_command[RunInfo])
            secondary_dex_compression_cmd = cmd_args(android_toolchain.secondary_dex_compression_command[RunInfo])

            uncompressed_secondary_dex_output_dir = ctx.actions.declare_output(
                "uncompressed_secondary_dex_output_dir_for_module_{}".format(module), dir = True, has_content_based_path = False
            )
            multi_dex_cmd.add("--secondary-dex-output-dir", uncompressed_secondary_dex_output_dir.as_output())
            secondary_dex_compression_cmd.add("--raw-secondary-dexes-dir", uncompressed_secondary_dex_output_dir)
            if is_root_module(module):
                primary_dex_patterns_file = ctx.actions.write("primary_dex_patterns", primary_dex_patterns, has_content_based_path = True)

                if pre_dexed_inputs:
                    expect(
                        not getattr(ctx.attrs, "minimize_primary_dex_size", False) and not enable_bootstrap_dexes,
                        "Pre-dexed native multidex inputs do not support primary dex sculpting",
                    )
                    inputs_to_dex = module_inputs
                elif getattr(ctx.attrs, "minimize_primary_dex_size", False) or enable_bootstrap_dexes:
                    primary_dex_inputs, inputs_to_dex = _get_primary_dex_and_secondary_dex_jars(
                        ctx,
                        module_inputs,
                        input_artifacts_to_owners,
                        primary_dex_patterns_file,
                        proguard_configuration_output_file,
                        proguard_mapping_output_file,
                        android_toolchain,
                    )

                    primary_dex_input_file = argfile(actions = ctx.actions, name = "primary_dex_inputs_for_root_module.txt", args = primary_dex_inputs)
                    multi_dex_cmd.add("--primary-dex-files-to-dex-list", primary_dex_input_file)
                    multi_dex_cmd.add("--minimize-primary-dex")

                    # Tells the multidex command to allow primary dex pattern matches to be spread across several dex files if needed
                    if enable_bootstrap_dexes:
                        multi_dex_cmd.add("--enable-bootstrap-dexes")
                        multi_dex_cmd.add("--bootstrap-dex-output-dir", outputs[root_module_bootstrap_dex_output_dir].as_output())
                        secondary_dex_compression_cmd.add("--bootstrap-dexes-dir", outputs[root_module_bootstrap_dex_output_dir])
                else:
                    inputs_to_dex = module_inputs
                    multi_dex_cmd.add("--primary-dex-patterns-path", primary_dex_patterns_file)

                multi_dex_cmd.add("--primary-dex", outputs[primary_dex_file].as_output())
                multi_dex_cmd.add("--primary-dex-class-names", outputs[primary_dex_class_names].as_output())
                secondary_dex_compression_cmd.add("--secondary-dex-output-dir", outputs[root_module_secondary_dex_output_dir].as_output())
            else:
                secondary_dex_dir_for_module = ctx.actions.declare_output(
                    "secondary_dex_output_dir_for_module_{}".format(module), dir = True, has_content_based_path = False
                )
                secondary_dex_subdir = secondary_dex_dir_for_module.project(_get_secondary_dex_subdir(module))
                secondary_dex_dir_srcs[_get_secondary_dex_subdir(module)] = secondary_dex_subdir
                secondary_dex_compression_cmd.add(
                    "--module-deps",
                    ctx.actions.write(
                        "module_deps_for_{}".format(module), apk_module_graph_info.module_to_module_deps_function(module), has_content_based_path = False
                    ),
                )
                secondary_dex_compression_cmd.add("--secondary-dex-output-dir", secondary_dex_dir_for_module.as_output())
                inputs_to_dex = module_inputs
            if not pre_dexed_inputs:
                if is_root_module(module):
                    if classpath_jars_list:
                        multi_dex_cmd.add("--classpath-files", classpath_jars_list)
                else:
                    multi_dex_cmd.add("--classpath-files", all_inputs_list)

            multi_dex_cmd.add("--module", module)
            multi_dex_cmd.add("--canary-class-name", apk_module_graph_info.module_to_canary_class_name_function(module))
            secondary_dex_compression_cmd.add("--module", module)
            secondary_dex_compression_cmd.add("--canary-class-name", apk_module_graph_info.module_to_canary_class_name_function(module))

            inputs_to_dex_file = argfile(actions = ctx.actions, name = "inputs_to_dex_file_for_module_{}.txt".format(module), args = inputs_to_dex)
            multi_dex_cmd.add("--files-to-dex-list", inputs_to_dex_file)
            if pre_dexed_inputs:
                multi_dex_cmd.add("--pre-dexed-inputs")

            multi_dex_cmd.add("--android-jar", android_toolchain.android_jar)
            desugared_library_args = [] if pre_dexed_inputs else _desugared_library_args(ctx)
            if desugared_library_args:
                expect(
                    not multidex_min_api or int(multidex_min_api) == ctx.attrs.min_sdk_version,
                    "With core library desugaring, `multidex_min_api` must equal `min_sdk_version`.",
                )
                multi_dex_cmd.add(desugared_library_args)
            elif multidex_min_api:
                multi_dex_cmd.add("--min-sdk-version", multidex_min_api)

            if not is_optimized:
                multi_dex_cmd.add("--no-optimize")

            if proguard_configuration_output_file:
                multi_dex_cmd.add("--proguard-configuration-file", proguard_configuration_output_file)
                multi_dex_cmd.add("--proguard-mapping-file", proguard_mapping_output_file)

            # `multi_dex_command` ends in `-jar <jar>`, so JVM options can't be appended to it.
            multi_dex_env = {}
            if android_toolchain.multi_dex_max_heap_size:
                multi_dex_env["JDK_JAVA_OPTIONS"] = "-Xmx{}".format(android_toolchain.multi_dex_max_heap_size)

            ctx.actions.run(
                multi_dex_cmd,
                category = "multi_dex",
                identifier = "{}:{}_module_{}".format(ctx.label.package, ctx.label.name, module),
                allow_cache_upload = True,
                env = multi_dex_env,
                error_handler = android_toolchain.android_error_handler,
            )

            secondary_dex_compression_cmd.add("--compression", _get_dex_compression(ctx))
            secondary_dex_compression_cmd.add("--xz-compression-level", str(getattr(ctx.attrs, "xz_compression_level", 4)))

            ctx.actions.run(
                secondary_dex_compression_cmd,
                category = "secondary_dex_compression",
                identifier = "{}:{}_module_{}".format(ctx.label.package, ctx.label.name, module),
                allow_cache_upload = True,
                error_handler = android_toolchain.android_error_handler,
            )

        ctx.actions.symlinked_dir(outputs[secondary_dex_dir], secondary_dex_dir_srcs)

    ctx.actions.dynamic_output(dynamic = inputs, inputs = [], outputs = [o.as_output() for o in outputs], f = do_multi_dex)

    return DexFilesInfo(
        primary_dex = primary_dex_file,
        root_module_bootstrap_dex_dirs = [root_module_bootstrap_dex_output_dir] if root_module_bootstrap_dex_output_dir else [],
        root_module_secondary_dex_dirs = [root_module_secondary_dex_output_dir],
        non_root_module_secondary_dex_dirs = [secondary_dex_dir],
        secondary_dex_exopackage_info = None,
        proguard_text_files_path = None,
        primary_dex_class_names = primary_dex_class_names,
    )

# jar_splitter batching. Each jar is split independently (a class-name filter
# into a primary and a secondary jar), so how jars are batched never changes
# what is produced, and every jar keeps its own output path. Jars go into a
# FIXED number of buckets chosen by a stable hash of the owning target label,
# so a jar's bucket depends only on its own owner: adding or removing a library
# changes the inputs of its own bucket and no other, and the other jar_splitter
# actions keep their cache keys (contiguous chunks would shift every later
# batch instead). 1024 buckets is about 60 jars per action on the largest apps
# (~62k jars), which removes almost all of the fixed per-action cost (JVM start,
# input fetch, output upload), while a one-library change re-splits only its
# bucket's ~60 jars (tens of ms of execution each). Small apps end up with about
# one jar per bucket, i.e. the old one-action-per-jar behavior.
_JAR_SPLITTER_NUM_BUCKETS = 1024

def _desugared_library_args(ctx: AnalysisContext) -> list:
    """
    D8 arguments for core library desugaring. D8 must desugar for the min SDK that L8 compiles the
    desugared library for: below it, D8 calls `j$` classes that the library leaves out.
    """
    dex_toolchain = getattr(ctx.attrs, "_dex_toolchain", None)
    jars = dex_toolchain[DexToolchainInfo].desugared_library_jars if dex_toolchain else []
    if not jars:
        return []
    args = [["--desugared-lib", jar] for jar in jars]
    min_sdk_version = getattr(ctx.attrs, "min_sdk_version", None)
    if min_sdk_version:
        args.append(["--min-sdk-version", str(min_sdk_version)])
    return args

def add_desugared_library(ctx: AnalysisContext, dex_toolchain: DexToolchainInfo, dex_files_info: DexFilesInfo) -> DexFilesInfo:
    """
    Adds the desugared library of core library desugaring after the secondary dexes of the base APK,
    in dex files of its own, since D8 cannot merge it with other classes.
    """
    expect(
        not ctx.attrs.use_split_dex or _get_dex_compression(ctx) == "raw",
        'Core library desugaring needs `dex_compression = "raw"`, so that the desugared library is a dex of the APK.',
    )
    expect(
        ctx.attrs.use_split_dex or (ctx.attrs.min_sdk_version or 0) >= 21,
        "Core library desugaring needs `use_split_dex = True` below a `min_sdk_version` of 21: the desugared library is a secondary dex, which older devices load only with multidex.",
    )
    expect(
        not getattr(ctx.attrs, "enable_bootstrap_dexes", False) and not dex_files_info.secondary_dex_exopackage_info,
        "Core library desugaring does not support bootstrap dexes or secondary dex exopackage.",
    )
    secondary_dex_dir = ctx.actions.declare_output("root_module_secondary_dexes_with_desugared_library", dir = True, has_content_based_path = True)
    l8_cmd = cmd_args(
        dex_toolchain.l8_command[RunInfo],
        "--android-jar",
        dex_toolchain.android_jar,
        [["--desugared-lib", jar] for jar in dex_toolchain.desugared_library_jars],
        [["--secondary-dex-dir", dex_dir] for dex_dir in dex_files_info.root_module_secondary_dex_dirs],
        "--output-dir",
        secondary_dex_dir.as_output(),
    )
    # The min SDK that D8 desugared for, in `get_dex_produced_from_java_library` and `_desugared_library_args`.
    if ctx.attrs.min_sdk_version:
        l8_cmd.add("--min-sdk-version", str(ctx.attrs.min_sdk_version))
    ctx.actions.run(l8_cmd, category = "l8", allow_cache_upload = True)

    return DexFilesInfo(
        primary_dex = dex_files_info.primary_dex,
        primary_dex_class_names = dex_files_info.primary_dex_class_names,
        root_module_bootstrap_dex_dirs = dex_files_info.root_module_bootstrap_dex_dirs,
        root_module_secondary_dex_dirs = [secondary_dex_dir],
        non_root_module_secondary_dex_dirs = dex_files_info.non_root_module_secondary_dex_dirs,
        secondary_dex_exopackage_info = None,
        proguard_text_files_path = dex_files_info.proguard_text_files_path,
    )

def _jar_splitter_bucket(owner_label: str) -> int:
    # Starlark's hash() of a string is deterministic (the Java String.hashCode
    # algorithm: the same value on every host, daemon and run, unlike Python's
    # salted hash()), so bucket membership is stable across builds and machines.
    # A positive divisor gives a non-negative result.
    return hash(owner_label) % _JAR_SPLITTER_NUM_BUCKETS

def _get_primary_dex_and_secondary_dex_jars(
    ctx: AnalysisContext,
    jars: list[Artifact],
    java_library_jars_to_owners: dict[Artifact, TargetLabel],
    primary_dex_patterns_file: Artifact,
    proguard_configuration_output_file: Artifact | None,
    proguard_mapping_output_file: Artifact | None,
    android_toolchain: AndroidToolchainInfo,
) -> (list[Artifact], list[Artifact]):
    # One jar_splitter action (one JVM launch, one RE scheduling round) per
    # non-empty bucket instead of one per jar. Within a bucket, jars are ordered
    # by (owner label, jar path), which does not depend on the order of the
    # dependency graph. The returned lists keep input order.
    owner_labels = [str(java_library_jars_to_owners[jar]) for jar in jars]
    indices_by_bucket = {}
    for i in range(len(jars)):
        indices_by_bucket.setdefault(_jar_splitter_bucket(owner_labels[i]), []).append(i)

    primary_by_index = {}
    secondary_by_index = {}
    for bucket in sorted(indices_by_bucket.keys()):
        indices = sorted(
            indices_by_bucket[bucket],
            key = lambda i: (owner_labels[i], jars[i].short_path),
        )
        jar_splitter_cmd = cmd_args(android_toolchain.jar_splitter_command[RunInfo])
        jar_splitter_cmd.add([
            "--primary-dex-patterns",
            primary_dex_patterns_file,
        ])
        if proguard_configuration_output_file:
            jar_splitter_cmd.add("--proguard-configuration-file", proguard_configuration_output_file)
            jar_splitter_cmd.add("--proguard-mapping-file", proguard_mapping_output_file)
        for i in indices:
            jar = jars[i]
            owner = java_library_jars_to_owners[jar]
            jar_identifier = "{}/{}/{}".format(owner.package, owner.name, jar.short_path)
            primary_dex_jar = ctx.actions.declare_output("root_module_primary_dex_jars/{}".format(jar_identifier), has_content_based_path = True)
            secondary_dex_jar = ctx.actions.declare_output("root_module_secondary_dex_jars/{}".format(jar_identifier), has_content_based_path = True)
            jar_splitter_cmd.add([
                "--input-jar",
                jar,
                "--primary-dex-classes-jar",
                primary_dex_jar.as_output(),
                "--secondary-dex-classes-jar",
                secondary_dex_jar.as_output(),
            ])
            primary_by_index[i] = primary_dex_jar
            secondary_by_index[i] = secondary_dex_jar

        ctx.actions.run(
            jar_splitter_cmd,
            category = "jar_splitter",
            identifier = "bucket_{}".format(bucket),
            allow_cache_upload = True,
            error_handler = android_toolchain.android_error_handler,
        )

    primary_dex_jars = [primary_by_index[i] for i in range(len(jars))]
    secondary_dex_jars = [secondary_by_index[i] for i in range(len(jars))]

    return primary_dex_jars, secondary_dex_jars

def merge_to_single_dex(ctx: AnalysisContext, android_toolchain: AndroidToolchainInfo, pre_dexed_libs: list[DexLibraryInfo]) -> DexFilesInfo:
    expect(
        not _is_exopackage_enabled_for_secondary_dex(ctx),
        "It doesn't make sense to enable secondary dex exopackage for single dex builds!",
    )
    output_dex_file = ctx.actions.declare_output("classes.dex", has_content_based_path = False)
    pre_dexed_artifacts_to_dex_file = ctx.actions.declare_output("pre_dexed_artifacts_to_dex_file.txt", has_content_based_path = False)
    pre_dexed_artifacts = [pre_dexed_lib.dex for pre_dexed_lib in pre_dexed_libs if pre_dexed_lib.dex != None]
    _merge_dexes(ctx.actions, android_toolchain, output_dex_file, pre_dexed_artifacts, pre_dexed_artifacts_to_dex_file)

    return DexFilesInfo(
        primary_dex = output_dex_file,
        root_module_bootstrap_dex_dirs = [],
        root_module_secondary_dex_dirs = [],
        non_root_module_secondary_dex_dirs = [],
        secondary_dex_exopackage_info = None,
        proguard_text_files_path = None,
        primary_dex_class_names = None,
    )

DexInputWithSpecifiedClasses = record(
    lib = DexLibraryInfo,
    dex_class_names = list[str],
)

DexInputsWithClassNamesAndWeightEstimatesFile = record(
    libs = list[DexLibraryInfo],
    weight_estimate_and_filtered_class_names_file = Artifact,
)

# When using jar compression, the secondary dex directory consists of N secondary dex jars, each
# of which has a corresponding .meta file (the secondary_dex_metadata_file) containing a single
# line of the form:
# jar:<size of secondary dex jar (in bytes)> dex:<size of uncompressed dex file (in bytes)>
#
# It also contains a metadata.txt file, which consists on N lines, one for each secondary dex
# jar. Those lines consist of:
# <secondary dex file name> <sha1 hash of secondary dex> <canary class>
#
# We write the line that needs to be added to metadata.txt for this secondary dex jar to
# secondary_dex_metadata_line, and we use the secondary_dex_canary_class_name for the
# <canary class>.
#
# When we have finished building all of the secondary dexes, we read each of the
# secondary_dex_metadata_line artifacts and write them to a single metadata.txt file.
# We do that for raw compression too, since it also has a metadata.txt file.
SecondaryDexMetadataConfig = record(
    secondary_dex_compression = str,
    secondary_dex_metadata_path = [str, None],
    secondary_dex_metadata_file = Artifact | None,
    secondary_dex_metadata_line = Artifact,
    secondary_dex_canary_class_name = str,
)

def _get_secondary_dex_jar_metadata_config(
    actions: AnalysisActions, secondary_dex_path: str, module: str, module_to_canary_class_name_function: typing.Callable, index: int
) -> SecondaryDexMetadataConfig:
    secondary_dex_metadata_path = secondary_dex_path + ".meta"
    return SecondaryDexMetadataConfig(
        secondary_dex_compression = "jar",
        secondary_dex_metadata_path = secondary_dex_metadata_path,
        secondary_dex_metadata_file = actions.declare_output(secondary_dex_metadata_path, has_content_based_path = False),
        secondary_dex_metadata_line = actions.declare_output("metadata_line_artifacts/{}/{}".format(module, index + 1), has_content_based_path = False),
        secondary_dex_canary_class_name = _get_fully_qualified_canary_class_name(module, module_to_canary_class_name_function, index + 1),
    )

def _get_secondary_dex_raw_metadata_config(
    actions: AnalysisActions, module: str, module_to_canary_class_name_function: typing.Callable, index: int
) -> SecondaryDexMetadataConfig:
    return SecondaryDexMetadataConfig(
        secondary_dex_compression = "raw",
        secondary_dex_metadata_path = None,
        secondary_dex_metadata_file = None,
        secondary_dex_metadata_line = actions.declare_output("metadata_line_artifacts/{}/{}".format(module, index + 1), has_content_based_path = False),
        secondary_dex_canary_class_name = _get_fully_qualified_canary_class_name(module, module_to_canary_class_name_function, index + 1),
    )

def _get_filter_dex_batch_size() -> int:
    return 100

def _filter_pre_dexed_libs(
    actions: AnalysisActions,
    android_toolchain: AndroidToolchainInfo,
    primary_dex_patterns_file: Artifact,
    pre_dexed_libs: list[DexLibraryInfo],
    batch_number: int,
) -> DexInputsWithClassNamesAndWeightEstimatesFile:
    weight_estimate_and_filtered_class_names_file = actions.declare_output(
        "class_names_and_weight_estimates_for_batch_{}".format(batch_number), has_content_based_path = False
    )

    filter_dex_cmd_args = cmd_args([
        "--primary-dex-patterns",
        primary_dex_patterns_file,
        "--dex-target-identifiers",
        [lib.identifier for lib in pre_dexed_libs],
        "--class-names",
        [lib.class_names for lib in pre_dexed_libs],
        "--weight-estimates",
        [lib.weight_estimate for lib in pre_dexed_libs],
        "--ref-counts",
        [lib.ref_count for lib in pre_dexed_libs],
        "--synthetic-contexts",
        [lib.synthetic_contexts for lib in pre_dexed_libs],
        "--dex-units",
        [lib.dex_units for lib in pre_dexed_libs],
        "--output",
        weight_estimate_and_filtered_class_names_file.as_output(),
    ])

    filter_dex_cmd = cmd_args([
        android_toolchain.filter_dex_class_names[RunInfo],
        at_argfile(
            actions = actions,
            name = "filter_dex_cmd_args_{}".format(batch_number),
            args = filter_dex_cmd_args,
        ),
    ])
    actions.run(
        filter_dex_cmd,
        category = "filter_dex",
        identifier = "batch_{}".format(batch_number),
        allow_cache_upload = True,
        error_handler = android_toolchain.android_error_handler,
    )

    return DexInputsWithClassNamesAndWeightEstimatesFile(
        libs = pre_dexed_libs, weight_estimate_and_filtered_class_names_file = weight_estimate_and_filtered_class_names_file
    )

_SortedPreDexedInputs = record(
    module = str,
    primary_dex_inputs = list[list[DexInputWithSpecifiedClasses]],
    secondary_dex_inputs = list[list[DexInputWithSpecifiedClasses]],
)

def write_metadata_dot_txts_impl(
    actions: AnalysisActions, metadata_lines: list[str], metadata_line_artifacts: list[ArtifactValue], metadata_dot_txt_output: OutputArtifact
):
    actions.write(metadata_dot_txt_output, metadata_lines + [a.read_string().strip() for a in metadata_line_artifacts])
    return []

_write_metadata_dot_txts_dynamic_action = dynamic_actions(
    impl = write_metadata_dot_txts_impl,
    attrs = {
        "metadata_dot_txt_output": dynattrs.output(),
        "metadata_line_artifacts": dynattrs.list(dynattrs.artifact_value()),
        "metadata_lines": dynattrs.list(dynattrs.value(str)),
    },
)

def merge_to_split_dex(
    ctx: AnalysisContext,
    android_toolchain: AndroidToolchainInfo,
    pre_dexed_libs: list[DexLibraryInfo],
    split_dex_merge_config: SplitDexMergeConfig,
    apk_module_graph_file: Artifact | None = None,
    enable_bootstrap_dexes: bool = False,
) -> DexFilesInfo:
    is_exopackage_enabled_for_secondary_dex = _is_exopackage_enabled_for_secondary_dex(ctx)
    if is_exopackage_enabled_for_secondary_dex:
        supported_dex_compression = ["jar", "raw"]
        expect(
            split_dex_merge_config.dex_compression in supported_dex_compression,
            "Exopackage can only be enabled for secondary dexes when the dex compression is {}, but the dex compression is '{}'".format(
                supported_dex_compression, split_dex_merge_config.dex_compression
            ),
        )
    primary_dex_patterns_file = ctx.actions.write("primary_dex_patterns_file", split_dex_merge_config.primary_dex_patterns, has_content_based_path = False)

    pre_dexed_libs_with_class_names_and_weight_estimates_files = []

    batch_size = _get_filter_dex_batch_size()
    for batch_number, start_index in enumerate(range(0, len(pre_dexed_libs), batch_size)):
        end_index = min(start_index + batch_size, len(pre_dexed_libs))
        pre_dexed_libs_with_class_names_and_weight_estimates_files.append(
            _filter_pre_dexed_libs(
                ctx.actions,
                android_toolchain,
                primary_dex_patterns_file,
                pre_dexed_libs[start_index:end_index],
                batch_number,
            ),
        )

    # Create lib metadata mapping: identifier -> owner target label.
    # This is used by the sort tool to determine which module each lib belongs to.
    lib_metadata = {}
    for lib in pre_dexed_libs:
        if lib.dex:
            lib_metadata[lib.identifier] = str(lib.dex.owner.raw_target())
    lib_metadata_file = ctx.actions.write_json("pre_dexed_libs_metadata.json", lib_metadata, has_content_based_path = False)

    filter_dex_output_files = [input.weight_estimate_and_filtered_class_names_file for input in pre_dexed_libs_with_class_names_and_weight_estimates_files]
    dex_plan_file = ctx.actions.declare_output("dex_plan.json", has_content_based_path = False)
    sort_cmd = cmd_args([
        android_toolchain.sort_pre_dexed_files[RunInfo],
        "--lib-metadata",
        lib_metadata_file,
        "--weight-limit",
        str(split_dex_merge_config.secondary_dex_weight_limit_bytes),
        "--output",
        dex_plan_file.as_output(),
    ])
    sort_cmd.add("--filter-dex-outputs")
    sort_cmd.add(filter_dex_output_files)
    if apk_module_graph_file:
        sort_cmd.add("--module-graph")
        sort_cmd.add(apk_module_graph_file)
    if enable_bootstrap_dexes:
        sort_cmd.add("--enable-bootstrap-dexes")
    ctx.actions.run(
        sort_cmd,
        category = "sort_pre_dexed_files",
        allow_cache_upload = True,
    )

    input_artifacts = [dex_plan_file]
    if apk_module_graph_file:
        input_artifacts.append(apk_module_graph_file)
    primary_dex_artifact_list = ctx.actions.declare_output("pre_dexed_artifacts_for_primary_dex.txt", has_content_based_path = False)
    primary_dex_output = ctx.actions.declare_output("classes.dex", has_content_based_path = False)
    primary_dex_class_names_list = ctx.actions.declare_output("primary_dex_class_names_list.txt", has_content_based_path = False)
    root_module_bootstrap_dexes_dir = ctx.actions.declare_output("root_module_bootstrap_dexes_dir", dir = True, has_content_based_path = False)
    root_module_secondary_dexes_dir = ctx.actions.declare_output("root_module_secondary_dexes_dir", dir = True, has_content_based_path = False)
    root_module_secondary_dexes_subdir = root_module_secondary_dexes_dir.project(_get_secondary_dex_subdir(ROOT_MODULE))
    root_module_secondary_dexes_metadata = root_module_secondary_dexes_dir.project(paths.join(_get_secondary_dex_subdir(ROOT_MODULE), "metadata.txt"))
    non_root_module_secondary_dexes_dir = ctx.actions.declare_output("non_root_module_secondary_dexes_dir", dir = True, has_content_based_path = False)

    outputs = [
        primary_dex_output,
        primary_dex_artifact_list,
        primary_dex_class_names_list,
        root_module_bootstrap_dexes_dir,
        root_module_secondary_dexes_dir,
        non_root_module_secondary_dexes_dir,
    ]

    def merge_pre_dexed_libs(ctx: AnalysisContext, artifacts, outputs):
        # We still need the module graph info for metadata.txt generation (module deps).
        apk_module_graph_info = (
            get_apk_module_graph_info(ctx, apk_module_graph_file, artifacts) if apk_module_graph_file else get_root_module_only_apk_module_graph_info()
        )
        module_to_canary_class_name_function = apk_module_graph_info.module_to_canary_class_name_function

        plan = artifacts[dex_plan_file].read_json()

        # Build a lookup from identifier to DexLibraryInfo for resolving dex artifacts.
        libs_by_id = {}
        for batch in pre_dexed_libs_with_class_names_and_weight_estimates_files:
            for lib in batch.libs:
                libs_by_id[lib.identifier] = lib

        def resolve_plan_groups(groups):
            resolved = []
            class_names_list = []
            for group in groups:
                inputs_for_group = []
                for lib_id in group["lib_ids"]:
                    inputs_for_group.append(
                        DexInputWithSpecifiedClasses(
                            lib = libs_by_id[lib_id],
                            dex_class_names = [],  # class names come from the plan
                        )
                    )
                resolved.append(inputs_for_group)
                class_names_list.append(group["class_names"])
            return resolved, class_names_list

        sorted_pre_dexed_inputs = []
        plan_class_names = {}
        for module_plan in plan["modules"]:
            module = module_plan["module"]
            primary_groups, primary_class_names_list = resolve_plan_groups(module_plan["primary_groups"])
            secondary_groups, secondary_class_names_list = resolve_plan_groups(module_plan["secondary_groups"])

            sorted_pre_dexed_inputs.append(
                _SortedPreDexedInputs(
                    module = module,
                    primary_dex_inputs = primary_groups,
                    secondary_dex_inputs = secondary_groups,
                )
            )

            for i, class_names in enumerate(primary_class_names_list):
                plan_class_names[("primary", module, i)] = class_names
            for i, class_names in enumerate(secondary_class_names_list):
                plan_class_names[("secondary", module, i)] = class_names

        root_module_secondary_dexes_for_symlinking = {}
        root_module_bootstrap_dexes_for_symlinking = {}
        non_root_module_secondary_dexes_for_symlinking = {}
        metadata_line_artifacts_by_module = {}
        metadata_dot_txt_files_by_module = {}
        base_apk_dex_files_count = 0

        for sorted_pre_dexed_input in sorted_pre_dexed_inputs:
            module = sorted_pre_dexed_input.module
            secondary_dexes_for_symlinking = (
                root_module_secondary_dexes_for_symlinking if is_root_module(module) else non_root_module_secondary_dexes_for_symlinking
            )

            # Unpack since primary_dex_inputs is a list of lists (which may be a single list for status-quo behaviors)
            primary_dex_inputs = sorted_pre_dexed_input.primary_dex_inputs[0] if sorted_pre_dexed_input.primary_dex_inputs else []
            additional_base_apk_dex_inputs = sorted_pre_dexed_input.primary_dex_inputs[1:]
            pre_dexed_artifacts = [primary_dex_input.lib.dex for primary_dex_input in primary_dex_inputs if primary_dex_input.lib.dex]
            if pre_dexed_artifacts:
                expect(is_root_module(module), "module {} should not have a primary dex!".format(module))
                primary_class_names = plan_class_names[("primary", module, 0)]
                ctx.actions.write(
                    outputs[primary_dex_class_names_list].as_output(),
                    primary_class_names,
                )

                _merge_dexes(
                    ctx.actions,
                    android_toolchain,
                    outputs[primary_dex_output],
                    pre_dexed_artifacts,
                    outputs[primary_dex_artifact_list],
                    class_names_to_include = primary_dex_class_names_list,
                )
                base_apk_dex_files_count += 1

                # If primary dex classes were spread to many based on weight, merge additional dex files here.
                for bootstrap_idx, bootstrap_dex_input_list in enumerate(additional_base_apk_dex_inputs):
                    this_dex_number = base_apk_dex_files_count + 1
                    bootstrap_class_names = plan_class_names[("primary", module, bootstrap_idx + 1)]
                    bootstrap_dex_class_list = ctx.actions.write(
                        "class_list_for_bootstrap_dex_{}.txt".format(this_dex_number),
                        bootstrap_class_names,
                        has_content_based_path = False,
                    )

                    # Figure out the name of this file and prepare its location for symlinking in final output dir.
                    dex_file_name = "classes{}.dex".format(this_dex_number)
                    bootstrap_dex_artifact_list = ctx.actions.declare_output(
                        "pre_dexed_artifacts_for_bootstrap_dex_{}.txt".format(this_dex_number), has_content_based_path = False
                    )
                    bootstrap_dex_output = ctx.actions.declare_output(dex_file_name, has_content_based_path = False)
                    root_module_bootstrap_dexes_for_symlinking[dex_file_name] = bootstrap_dex_output
                    bootstrap_dex_artifacts = [bootstrap_dex_input.lib.dex for bootstrap_dex_input in bootstrap_dex_input_list]

                    _merge_dexes(
                        ctx.actions,
                        android_toolchain,
                        bootstrap_dex_output,
                        bootstrap_dex_artifacts,
                        bootstrap_dex_artifact_list,
                        class_names_to_include = bootstrap_dex_class_list,
                    )
                    base_apk_dex_files_count += 1

            else:
                expect(
                    not is_root_module(module),
                    "No primary dex classes were specified! Please add primary_dex_patterns to ensure that at least one class exists in the primary dex.",
                )

            secondary_dex_inputs = sorted_pre_dexed_input.secondary_dex_inputs
            raw_secondary_dexes_for_compressing = {}
            for i in range(len(secondary_dex_inputs)):
                if split_dex_merge_config.dex_compression in ["jar", "raw", "raw_subdir"]:
                    if split_dex_merge_config.dex_compression == "jar":
                        secondary_dex_path = _get_secondary_dex_subdir_path(i, module)
                        secondary_dex_metadata_config = _get_secondary_dex_jar_metadata_config(
                            ctx.actions, secondary_dex_path, module, module_to_canary_class_name_function, i
                        )
                        secondary_dexes_for_symlinking[secondary_dex_metadata_config.secondary_dex_metadata_path] = (
                            secondary_dex_metadata_config.secondary_dex_metadata_file
                        )
                    else:
                        secondary_dex_path = _get_raw_secondary_dex_path(
                            i,
                            module,
                            base_apk_dex_files_count,
                            is_exopackage_enabled_for_secondary_dex or split_dex_merge_config.dex_compression == "raw_subdir",
                        )
                        secondary_dex_metadata_config = _get_secondary_dex_raw_metadata_config(ctx.actions, module, module_to_canary_class_name_function, i)

                    secondary_dex_output = ctx.actions.declare_output(secondary_dex_path, has_content_based_path = False)
                    secondary_dexes_for_symlinking[secondary_dex_path] = secondary_dex_output
                    metadata_line_artifacts_by_module.setdefault(module, []).append(secondary_dex_metadata_config.secondary_dex_metadata_line)
                else:
                    secondary_dex_name = _get_raw_secondary_dex_name(i, module, base_apk_dex_files_count)
                    secondary_dex_output = ctx.actions.declare_output("{}/{}".format(module, secondary_dex_name), has_content_based_path = False)
                    raw_secondary_dexes_for_compressing[secondary_dex_name] = secondary_dex_output
                    secondary_dex_metadata_config = None

                this_dex_number = i + (base_apk_dex_files_count + 1 if is_root_module(module) else 2)
                secondary_dex_artifact_list = ctx.actions.declare_output(
                    "pre_dexed_artifacts_for_secondary_dex_{}_for_module_{}.txt".format(this_dex_number, module), has_content_based_path = False
                )

                canary_dex_input = _create_canary_class(
                    ctx,
                    i + 1,
                    module,
                    module_to_canary_class_name_function,
                    ctx.attrs._dex_toolchain[DexToolchainInfo],
                )
                all_class_names = canary_dex_input.dex_class_names + plan_class_names[("secondary", module, i)]
                secondary_dex_class_list = ctx.actions.write(
                    "class_list_for_secondary_dex_{}_for_module_{}.txt".format(this_dex_number, module),
                    all_class_names,
                    has_content_based_path = False,
                )
                pre_dexed_artifacts = [canary_dex_input.lib.dex] if canary_dex_input.lib.dex else []
                pre_dexed_artifacts.extend([dex_input.lib.dex for dex_input in secondary_dex_inputs[i] if dex_input.lib.dex])

                _merge_dexes(
                    ctx.actions,
                    android_toolchain,
                    secondary_dex_output,
                    pre_dexed_artifacts,
                    secondary_dex_artifact_list,
                    class_names_to_include = secondary_dex_class_list,
                    secondary_dex_metadata_config = secondary_dex_metadata_config,
                )

            if split_dex_merge_config.dex_compression in ["jar", "raw", "raw_subdir"]:
                metadata_dot_txt_path = "{}/metadata.txt".format(_get_secondary_dex_subdir(module))
                metadata_dot_txt_file = ctx.actions.declare_output(metadata_dot_txt_path, has_content_based_path = False)
                secondary_dexes_for_symlinking[metadata_dot_txt_path] = metadata_dot_txt_file
                metadata_dot_txt_files_by_module[module] = metadata_dot_txt_file
            else:
                raw_secondary_dexes_dir = ctx.actions.symlinked_dir(
                    "raw_secondary_dexes_dir_for_module_{}".format(module), raw_secondary_dexes_for_compressing, has_content_based_path = False
                )
                secondary_dex_dir_for_module = ctx.actions.declare_output("secondary_dexes_dir_for_{}".format(module), dir = True, has_content_based_path = False)
                secondary_dex_subdir = secondary_dex_dir_for_module.project(_get_secondary_dex_subdir(module))

                multi_dex_cmd = cmd_args(android_toolchain.secondary_dex_compression_command[RunInfo])
                multi_dex_cmd.add("--secondary-dex-output-dir", secondary_dex_dir_for_module.as_output())
                multi_dex_cmd.add("--raw-secondary-dexes-dir", raw_secondary_dexes_dir)
                multi_dex_cmd.add("--compression", _get_dex_compression(ctx))
                multi_dex_cmd.add("--xz-compression-level", str(ctx.attrs.xz_compression_level))
                multi_dex_cmd.add("--module", module)
                multi_dex_cmd.add("--canary-class-name", module_to_canary_class_name_function(module))
                if not is_root_module(module):
                    multi_dex_cmd.add(
                        "--module-deps",
                        ctx.actions.write(
                            "module_deps_for_{}".format(module), apk_module_graph_info.module_to_module_deps_function(module), has_content_based_path = False
                        ),
                    )

                ctx.actions.run(
                    multi_dex_cmd,
                    category = "multi_dex_from_raw_dexes",
                    identifier = "{}:{}_module_{}".format(ctx.label.package, ctx.label.name, module),
                    allow_cache_upload = True,
                    error_handler = android_toolchain.android_error_handler,
                )

                secondary_dexes_for_symlinking[_get_secondary_dex_subdir(module)] = secondary_dex_subdir

        for voltron_module, metadata_dot_txt in metadata_dot_txt_files_by_module.items():
            metadata_line_artifacts = metadata_line_artifacts_by_module[voltron_module]
            expect(metadata_line_artifacts != None, "Should have metadata lines!")

            metadata_lines = [".id {}".format(voltron_module)]
            metadata_lines.extend([".requires {}".format(module_dep) for module_dep in apk_module_graph_info.module_to_module_deps_function(voltron_module)])
            if split_dex_merge_config.dex_compression == "raw" and is_root_module(voltron_module) and not is_exopackage_enabled_for_secondary_dex:
                metadata_lines.append(".root_relative")
            ctx.actions.dynamic_output_new(
                _write_metadata_dot_txts_dynamic_action(
                    metadata_dot_txt_output = metadata_dot_txt.as_output(),
                    metadata_line_artifacts = metadata_line_artifacts,
                    metadata_lines = metadata_lines,
                ),
            )

        ctx.actions.symlinked_dir(
            outputs[root_module_secondary_dexes_dir],
            root_module_secondary_dexes_for_symlinking,
        )
        ctx.actions.symlinked_dir(
            outputs[root_module_bootstrap_dexes_dir],
            root_module_bootstrap_dexes_for_symlinking,
        )
        ctx.actions.symlinked_dir(
            outputs[non_root_module_secondary_dexes_dir],
            non_root_module_secondary_dexes_for_symlinking,
        )

    ctx.actions.dynamic_output(dynamic = input_artifacts, inputs = [], outputs = [o.as_output() for o in outputs], f = merge_pre_dexed_libs)

    if is_exopackage_enabled_for_secondary_dex:
        root_module_secondary_dex_dirs = []
        secondary_dex_exopackage_info = ExopackageDexInfo(
            metadata = root_module_secondary_dexes_metadata,
            directory = root_module_secondary_dexes_subdir,
        )
    else:
        root_module_secondary_dex_dirs = [root_module_secondary_dexes_dir]
        secondary_dex_exopackage_info = None

    return DexFilesInfo(
        primary_dex = primary_dex_output,
        root_module_bootstrap_dex_dirs = [root_module_bootstrap_dexes_dir],
        root_module_secondary_dex_dirs = root_module_secondary_dex_dirs,
        non_root_module_secondary_dex_dirs = [non_root_module_secondary_dexes_dir],
        secondary_dex_exopackage_info = secondary_dex_exopackage_info,
        proguard_text_files_path = None,
        primary_dex_class_names = primary_dex_class_names_list,
    )

def _merge_dexes(
    actions: AnalysisActions,
    android_toolchain: AndroidToolchainInfo,
    output_dex_file: Artifact,
    pre_dexed_artifacts: list[Artifact],
    pre_dexed_artifacts_file: Artifact,
    class_names_to_include: Artifact | None = None,
    secondary_output_dex_file: Artifact | None = None,
    secondary_dex_metadata_config: [SecondaryDexMetadataConfig, None] = None,
):
    d8_cmd = cmd_args(android_toolchain.d8_command[RunInfo])
    d8_cmd.add(["--output-dex-file", output_dex_file.as_output()])

    pre_dexed_artifacts_to_dex_file = argfile(actions = actions, name = pre_dexed_artifacts_file, args = pre_dexed_artifacts)
    d8_cmd.add(["--files-to-dex-list", pre_dexed_artifacts_to_dex_file])

    d8_cmd.add(["--android-jar", android_toolchain.android_jar])
    d8_cmd.add(_DEX_MERGE_OPTIONS)

    if class_names_to_include:
        d8_cmd.add(["--pre-dex-class-names-path", class_names_to_include])

    if secondary_output_dex_file:
        d8_cmd.add(["--secondary-output-dex-file", secondary_output_dex_file.as_output()])

    if secondary_dex_metadata_config:
        d8_cmd.add(["--secondary-dex-compression", secondary_dex_metadata_config.secondary_dex_compression])
        if secondary_dex_metadata_config.secondary_dex_metadata_file:
            d8_cmd.add(["--secondary-dex-metadata-file", secondary_dex_metadata_config.secondary_dex_metadata_file.as_output()])
        d8_cmd.add(["--secondary-dex-metadata-line", secondary_dex_metadata_config.secondary_dex_metadata_line.as_output()])
        d8_cmd.add(["--secondary-dex-canary-class-name", secondary_dex_metadata_config.secondary_dex_canary_class_name])

    actions.run(
        d8_cmd,
        category = "merge_dexes",
        identifier = output_dex_file.short_path,
        allow_cache_upload = True,
        error_handler = android_toolchain.android_error_handler,
    )

def _get_raw_secondary_dex_name(index: int, module: str, base_apk_dex_count: int) -> str:
    # Root module begins at 2 (primary classes.dex is 1)
    # Non-root module begins at 1 (classes.dex)
    if is_root_module(module):
        return "classes{}.dex".format(index + base_apk_dex_count + 1)
    elif index == 0:
        return "classes.dex"
    else:
        return "classes{}.dex".format(index + 1)

def _get_raw_secondary_dex_path(index: int, module: str, base_apk_dex_count: int, store_raw_secondary_dexes_in_secondary_dex_subdir: bool):
    if is_root_module(module):
        if store_raw_secondary_dexes_in_secondary_dex_subdir:
            return _get_secondary_dex_subdir_path(index, module, "dex")
        return _get_raw_secondary_dex_name(index, module, base_apk_dex_count)
    else:
        return "assets/{}/{}".format(module, _get_raw_secondary_dex_name(index, module, base_apk_dex_count))

def _get_secondary_dex_subdir_path(index: int, module: str, suffix: str = "dex.jar"):
    return "{}/{}-{}.{}".format(
        _get_secondary_dex_subdir(module),
        "secondary" if is_root_module(module) else module,
        index + 1,
        suffix,
    )

def _get_secondary_dex_subdir(module: str):
    return "assets/{}".format("secondary-program-dex-jars" if is_root_module(module) else module)

# We create "canary" classes and add them to each secondary dex jar to ensure each jar has a class
# that can be safely loaded on any system. This class is used during secondary dex verification.
_CANARY_FULLY_QUALIFIED_CLASS_NAME_TEMPLATE = "{}.dex{}.Canary"
_CANARY_FILE_NAME_TEMPLATE = "canary_classes/{}/dex{}/Canary.java"
_CANARY_CLASS_PACKAGE_TEMPLATE = "package {}.dex{};\n"
_CANARY_CLASS_INTERFACE_DEFINITION = "public interface Canary {}"

def _create_canary_class(
    ctx: AnalysisContext, index: int, module: str, module_to_canary_class_name_function: typing.Callable, dex_toolchain: DexToolchainInfo
) -> DexInputWithSpecifiedClasses:
    prefix = module_to_canary_class_name_function(module)
    index_string = str(index)
    if len(index_string) == 1:
        index_string = "0" + index_string
    canary_class_java_file = ctx.actions.write(
        _CANARY_FILE_NAME_TEMPLATE.format(prefix, index_string),
        [_CANARY_CLASS_PACKAGE_TEMPLATE.format(prefix, index_string), _CANARY_CLASS_INTERFACE_DEFINITION],
        has_content_based_path = True,
    )
    canary_class_jar = ctx.actions.declare_output(
        "canary_classes/{}/canary_jar_{}.jar".format(prefix, index_string),
        has_content_based_path = True,
    )
    compile_to_jar(ctx, [canary_class_java_file], output = canary_class_jar, actions_identifier = "{}_canary_class{}".format(prefix, index_string))

    dex_library_info = get_dex_produced_from_java_library(ctx, dex_toolchain = dex_toolchain, jar_to_dex = canary_class_jar)

    return DexInputWithSpecifiedClasses(
        lib = dex_library_info,
        dex_class_names = [_get_fully_qualified_canary_class_name(module, module_to_canary_class_name_function, index).replace(".", "/") + ".class"],
    )

def _get_fully_qualified_canary_class_name(module: str, module_to_canary_class_name_function: typing.Callable, index: int) -> str:
    prefix = module_to_canary_class_name_function(module)
    index_string = str(index)
    if len(index_string) == 1:
        index_string = "0" + index_string
    return _CANARY_FULLY_QUALIFIED_CLASS_NAME_TEMPLATE.format(prefix, index_string)

def _is_exopackage_enabled_for_secondary_dex(ctx: AnalysisContext) -> bool:
    return "secondary_dex" in getattr(ctx.attrs, "exopackage_modes", [])
