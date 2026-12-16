# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# @oss-disable[end= ]: load("@prelude//android/meta_only:compose_proguard_compat.bzl", "compose_animation_legacy_proguard_configs")
load(
    "@prelude//java:java_providers.bzl",
    "JavaPackagingDep",  # @unused Used as type
    "compile_time_read_marker_output",
)
load("@prelude//java:java_toolchain.bzl", "JavaToolchainInfo")
load("@prelude//java/utils:java_more_utils.bzl", "get_path_separator_for_exec_os")
load("@prelude//os_lookup:defs.bzl", "Os", "OsLookup")
load("@prelude//utils:argfile.bzl", "at_argfile")
load("@prelude//utils:expect.bzl", "expect")

ProguardOutput = record(
    jars_to_owners = dict[Artifact, TargetLabel],
    proguard_configuration_output_file = Artifact | None,
    proguard_mapping_output_file = Artifact,
    proguard_artifacts = list[Artifact],
    proguard_hidden_artifacts = list[Artifact],
)

def _get_proguard_command_line_args(
    ctx: AnalysisContext,
    input_jars_to_output_jars: dict[Artifact, Artifact],
    proguard_configs: list[Artifact],
    additional_jars: list[Artifact],
    mapping: Artifact,
    configuration: Artifact | None,
    seeds: Artifact | None,
    usage: Artifact | None,
    sdk_proguard_config_mode: str | None,
    sdk_proguard_config: Artifact | None,
    sdk_optimized_proguard_config: Artifact | None,
) -> (cmd_args, list[Artifact]):
    cmd = cmd_args()
    hidden = []
    cmd.add("-basedirectory", "<user.dir>")

    sdk_proguard_config_mode = sdk_proguard_config_mode or "none"
    if sdk_proguard_config_mode == "optimized":
        expect(sdk_optimized_proguard_config)
        cmd.add("-include", sdk_optimized_proguard_config)
        cmd.add("-optimizationpasses", str(ctx.attrs.optimization_passes))
        hidden.append(sdk_optimized_proguard_config)
    elif sdk_proguard_config_mode == "default":
        expect(sdk_proguard_config)
        cmd.add("-include", sdk_proguard_config)
        hidden.append(sdk_proguard_config)
    else:
        expect(sdk_proguard_config_mode == "none")

    for proguard_config in dedupe(proguard_configs):
        cmd.add("-include")
        cmd.add(cmd_args('"', proguard_config, '"', delimiter = ""))
        hidden.append(proguard_config)

    for jar_input, jar_output in input_jars_to_output_jars.items():
        cmd.add("-injars", jar_input, "-outjars", jar_output if jar_output == jar_input else jar_output.as_output())

    cmd.add("-libraryjars")
    cmd.add(cmd_args(additional_jars, delimiter = get_path_separator_for_exec_os(ctx)))
    hidden.extend(additional_jars)

    cmd.add("-printmapping", mapping.as_output())
    if configuration:
        cmd.add("-printconfiguration", configuration.as_output())
    if seeds:
        cmd.add("-printseeds", seeds.as_output())
    if usage:
        cmd.add("-printusage", usage.as_output())

    return cmd, hidden

def run_proguard(
    ctx: AnalysisContext,
    java_toolchain: JavaToolchainInfo,
    proguard_jar: Artifact,
    command_line_args_file: Artifact,
    command_line_args: cmd_args,
    mapping_file: Artifact,
    usage_file: Artifact,
    output_jars: list[Artifact],
):
    run_proguard_cmd = cmd_args()
    run_proguard_cmd.add(
        java_toolchain.java[RunInfo],
        "-XX:-MaxFDLimit",
        ctx.attrs.proguard_jvm_args,
        "-Xmx{}".format(java_toolchain.proguard_max_heap_size),
        "-jar",
        proguard_jar,
    )
    run_proguard_cmd.add(
        cmd_args(command_line_args_file, format = "@{}", hidden = command_line_args),
    )

    output_jars_file = ctx.actions.write("proguard/output_jars.txt", output_jars, has_content_based_path = False)

    is_windows = hasattr(ctx.attrs, "_exec_os_type") and ctx.attrs._exec_os_type[OsLookup].os == Os("windows")

    # Some proguard configs can propagate the "-dontobfuscate" flag which disables
    # obfuscation and prevents the mapping.txt and usage.txt file from being generated.
    # Scrub all jars emitted from proguard to make them deterministic.
    if not is_windows:
        sh_cmd = cmd_args([
            "sh",
            "-c",
            "touch $1 && touch $2 && $3 && $4 --paths-to-scrub $5 --create-if-not-present",
            "--",
            mapping_file.as_output(),
            usage_file.as_output(),
            cmd_args(run_proguard_cmd, delimiter = " "),
            cmd_args(ctx.attrs._java_toolchain[JavaToolchainInfo].zip_scrubber, delimiter = " "),
            output_jars_file,
        ])
    else:
        sh_cmd = cmd_args([
            "cmd.exe",
            "/c",
            cmd_args(
                [
                    cmd_args([mapping_file.as_output()], format = "echo. > {}"),
                    cmd_args([usage_file.as_output()], format = "echo. > {}"),
                    cmd_args(run_proguard_cmd, delimiter = " "),
                    cmd_args(
                        ctx.attrs._java_toolchain[JavaToolchainInfo].zip_scrubber,
                        "--paths-to-scrub",
                        output_jars_file,
                        "--create-if-not-present",
                        delimiter = " ",
                    ),
                ],
                delimiter = " && ",
            ),
        ])

    ctx.actions.run(sh_cmd, category = "run_proguard")

# Note that ctx.attrs.skip_proguard means that we should create the proguard command line (since
# e.g. Redex might want to consume it) but we don't actually run the proguard command.
def get_proguard_output(
    ctx: AnalysisContext,
    input_jars: dict[Artifact, TargetLabel],
    java_packaging_deps: list[JavaPackagingDep],
    additional_proguard_configs: list[Artifact],
    additional_jars: list[Artifact],
    sdk_proguard_config_mode: str | None,
    sdk_proguard_config: Artifact | None,
    sdk_optimized_proguard_config: Artifact | None,
    proguard_jar: Artifact,
    skip_proguard: bool = False,
) -> ProguardOutput:
    proguard_configs = [packaging_dep.proguard_config for packaging_dep in java_packaging_deps if packaging_dep.proguard_config]
    # @oss-disable[end= ]: if not skip_proguard:
        # @oss-disable[end= ]: proguard_configs = compose_animation_legacy_proguard_configs(ctx, proguard_configs)
    if ctx.attrs.proguard_config:
        proguard_configs.append(ctx.attrs.proguard_config)
    proguard_configs.extend(additional_proguard_configs)

    # A prebuilt jar's consumer rules are already its `proguard_config`.
    consumer_proguard_rules_extractor = ctx.attrs._java_toolchain[JavaToolchainInfo].consumer_proguard_rules_extractor
    library_jars = [packaging_dep.jar for packaging_dep in java_packaging_deps if packaging_dep.jar and not packaging_dep.is_prebuilt_jar]
    if consumer_proguard_rules_extractor and library_jars:
        library_consumer_rules = ctx.actions.declare_output("proguard/library_consumer_rules.pro", has_content_based_path = True)
        ctx.actions.run(
            cmd_args(
                consumer_proguard_rules_extractor[RunInfo],
                at_argfile(
                    actions = ctx.actions,
                    name = "proguard/library_jars.args",
                    args = cmd_args([cmd_args("--jar", jar) for jar in library_jars]),
                ),
                "--output",
                library_consumer_rules.as_output(),
            ),
            category = "extract_consumer_proguard_rules",
            identifier = "libraries",
        )
        proguard_configs.append(library_consumer_rules)

    # Packaged annotations can carry the compile-only `@CompileTimeRead` marker; ProGuard must
    # resolve it without packaging it.
    compile_time_read_marker = ctx.attrs._java_toolchain[JavaToolchainInfo].compile_time_read_marker
    if compile_time_read_marker != None:
        additional_jars = additional_jars + [compile_time_read_marker_output(compile_time_read_marker).full_library]

    if skip_proguard:
        input_jars_to_output_jars = {input_jar: input_jar for input_jar in input_jars.keys()}
        mapping = ctx.actions.write("proguard/mapping.txt", [], has_content_based_path = False)
        configuration = None
        seeds = None
        usage = None
    else:
        # Name each jar by a hash of its owner and its short path, numbered only among the jars that
        # share both, so that adding or removing an unrelated library does not rename it. Starlark's
        # hash() of a string is deterministic, and the count keeps names unique even if two owners'
        # hashes collide.
        input_jars_to_output_jars = {}
        name_counts = {}
        for input_jar, owner in input_jars.items():
            name = "{}/{}".format(hash(str(owner)) & 0xFFFFFFFF, input_jar.short_path)
            count = name_counts.get(name, 0)
            name_counts[name] = count + 1
            input_jars_to_output_jars[input_jar] = ctx.actions.declare_output(
                "proguard_output_jars/{}_{}_obfuscated.jar".format(name, count),
                has_content_based_path = False,
            )
        mapping = ctx.actions.declare_output("proguard/mapping.txt", has_content_based_path = True)
        configuration = ctx.actions.declare_output("proguard/configuration.txt", has_content_based_path = True)
        seeds = ctx.actions.declare_output("proguard/seeds.txt", has_content_based_path = True)
        usage = ctx.actions.declare_output("proguard/usage.txt", has_content_based_path = True)

    command_line_args, hidden_artifacts = _get_proguard_command_line_args(
        ctx,
        input_jars_to_output_jars,
        proguard_configs,
        additional_jars,
        mapping,
        configuration,
        seeds,
        usage,
        sdk_proguard_config_mode,
        sdk_proguard_config,
        sdk_optimized_proguard_config,
    )

    command_line_args_file = ctx.actions.write("proguard/command-line.txt", command_line_args, has_content_based_path = False)

    if skip_proguard:
        return ProguardOutput(
            jars_to_owners = input_jars,
            proguard_configuration_output_file = None,
            proguard_mapping_output_file = mapping,
            proguard_artifacts = [command_line_args_file, mapping],
            proguard_hidden_artifacts = hidden_artifacts,
        )
    else:
        run_proguard(
            ctx,
            ctx.attrs._java_toolchain[JavaToolchainInfo],
            proguard_jar,
            command_line_args_file,
            command_line_args,
            mapping,
            usage,
            input_jars_to_output_jars.values(),
        )
        output_jars = {output: input_jars[input_jar] for input_jar, output in input_jars_to_output_jars.items()}
        return ProguardOutput(
            jars_to_owners = output_jars,
            proguard_configuration_output_file = configuration,
            proguard_mapping_output_file = mapping,
            proguard_artifacts = [command_line_args_file, mapping, configuration, seeds, usage],
            proguard_hidden_artifacts = hidden_artifacts,
        )
