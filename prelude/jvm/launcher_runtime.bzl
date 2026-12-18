# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//decls:toolchains_common.bzl", "toolchains_common")
load("@prelude//java:java_toolchain.bzl", "JavaToolchainInfo")

JvmLauncherRuntimeInfo = provider(
    doc = """
    A JDK runtime image with a launcher jar linked in as a named module. Launching with
    `java -m <main_module>` leaves the application classpath empty, so a Java AOT cache trained
    with this runtime does not depend on the path or mtime of any file outside the image and loads
    wherever the image is materialized.
    """,
    fields = {
        # The image's `bin/java` with the launch flags, and the whole image as a hidden input.
        "java": provider_field(RunInfo),
        # The `--add-exports` and `--add-opens` that let classes on the classpath and in `module` use the internal
        # `jdk.compiler` APIs. Built once here and shared by every compile action that starts this runtime.
        "jdk_compiler_access_jvm_args": provider_field(list[str]),
        # `<module>/<main class>`, the argument to `-m`.
        "main_module": provider_field(str),
        "module": provider_field(str),
    },
)

def jdk_compiler_access_jvm_args(readers: str) -> list[str]:
    """
    The `--add-exports` and `--add-opens` that let `readers`, a comma-separated list of modules where
    `ALL-UNNAMED` stands for the classpath, use the internal `jdk.compiler` APIs that JVM compiler daemons need.
    """
    return [
        "--add-exports=jdk.compiler/com.sun.tools.javac.code={}".format(readers),
        "--add-exports=jdk.compiler/com.sun.tools.javac.comp={}".format(readers),
        "--add-exports=jdk.compiler/com.sun.tools.javac.file={}".format(readers),
        "--add-exports=jdk.compiler/com.sun.tools.javac.jvm={}".format(readers),
        "--add-exports=jdk.compiler/com.sun.tools.javac.main={}".format(readers),
        "--add-exports=jdk.compiler/com.sun.tools.javac.model={}".format(readers),
        "--add-exports=jdk.compiler/com.sun.tools.javac.processing={}".format(readers),
        "--add-exports=jdk.compiler/com.sun.tools.javac.parser={}".format(readers),
        "--add-exports=jdk.compiler/com.sun.tools.javac.tree={}".format(readers),
        "--add-opens=jdk.compiler/com.sun.tools.javac.api={}".format(readers),
        "--add-opens=jdk.compiler/com.sun.tools.javac.code={}".format(readers),
        "--add-opens=jdk.compiler/com.sun.tools.javac.jvm={}".format(readers),
        "--add-opens=jdk.compiler/com.sun.tools.javac.processing={}".format(readers),
        "--add-opens=jdk.compiler/com.sun.tools.javac.util={}".format(readers),
    ]

# This file is the one place that defines the JVM arguments for Java AOT caches: the ones a JVM started from a
# launcher runtime maps a cache with, the ones it trains a cache with, and how both follow from what the cache holds
# (`JvmAotCacheInfo`). Compile actions, `jvm_aot_cache_test` and the training builds of
# `xplat/buck2/platform/java/aot/update.sh` all take their arguments from `aot_jvm_args`.

JvmAotCacheInfo = provider(
    doc = "A Java AOT cache trained through a launcher runtime. Provided by `jvm_aot_cache`.",
    fields = {
        "cache": provider_field(Artifact),
        # Whether the cache holds training data (method profiles and compilation records). Caches are trained
        # with or without it according to this field (see `aot_jvm_args`).
        "training_data": provider_field(bool),
    },
)

JvmAotTraining = record(
    # The one target whose compile action records a cache. Other actions of a training build map no cache.
    target = field(Label),
    # Absolute path the training JVM writes the cache to.
    output = field(str),
)

# How a compiler daemon's one-shot JVMs use a Java AOT cache. Each JVM compiler daemon's toolchain holds one.
JvmAotConfig = record(
    launcher_runtime = field(JvmLauncherRuntimeInfo),
    # None: start from the launcher runtime without a cache.
    cache = field(JvmAotCacheInfo | None, None),
    # `-XX:AOTMode`: `on` fails a JVM that cannot map the cache, `auto` runs without it.
    mode = field(str, "on"),
    training = field(JvmAotTraining | None, None),
)

def aot_jvm_args(cache: JvmAotCacheInfo | None, mode: str = "on", training_output: str | None = None) -> list:
    """
    JVM arguments for a JVM started from a launcher runtime (`JvmLauncherRuntimeInfo.java`): with `training_output`,
    to train `cache` to that path, otherwise to map `cache` (or no cache when None). They go after every other JVM
    argument, right before `-m`.

    Training follows what `cache` declares it holds, so that the cache always matches the arguments JVMs map it
    with:
    - Without training data, the training JVM records only loaded and linked classes (`-XX:-AOTRecordTraining`;
      the launcher runtime unlocks diagnostic options).
    - JDK 25 does not clean archived training profiles of classes that are unloaded before the profile's method is
      restored, and C1 crashes reading them. Compiler daemons load the same classes in several short-lived class
      loaders, so JVMs that use a cache with training data, or no cache, run without class unloading. Without
      training data that crash cannot happen, and JVMs keep class unloading: without it, compiled code of unloaded
      classes is never freed, and a C1-only JVM fills its 48 MB code cache on larger compiles.
      TODO(jselbo): drop `-XX:-ClassUnloading` once the JDK cleans those profiles.
    """
    training_data = cache.training_data if cache else True
    args = ["-XX:-ClassUnloading"] if training_data else []
    if training_output:
        return args + ["-XX:AOTCacheOutput=" + training_output] + ([] if training_data else ["-XX:-AOTRecordTraining"])
    if cache:
        return args + ["-XX:AOTMode={}".format(mode), cmd_args(cache.cache, format = "-XX:AOTCache={}")]
    return args

# JVM arguments shared by Ksp2Runner actions and `:ksp2_aot_test` so the AOT cache is trained,
# verified, and mapped with identical flags (KSP2 runs deep Kotlin Analysis API recursion).
KSP2_RUNNER_JVM_ARGS = ["-XX:-MaxFDLimit", "-Xss2m"]

KSP2_RUNNER_MAIN_CLASS = "com.facebook.buck.jvm.kotlin.ksp.runner.Ksp2Runner"

def jvm_tool_command(
    launcher_runtime: JvmLauncherRuntimeInfo,
    tool_jar: Artifact,
    main_class: str,
    jvm_args: list = [],
    aot_cache: JvmAotCacheInfo | None = None,
    aot_mode: str = "on",
    training_output: str | None = None,
) -> (cmd_args, dict[str, typing.Any]):
    """
    Command and environment to run `main_class` from `tool_jar` through `launcher_runtime`, with
    `aot_cache` if given (or recording a new cache to `training_output`). The jar is passed via
    `BUCK_CLASSPATH` so the JVM's own classpath stays empty and an AOT cache trained in one
    action maps in any other.
    """
    command = cmd_args(
        launcher_runtime.java,
        jvm_args,
        aot_jvm_args(aot_cache, aot_mode, training_output),
        "-m",
        launcher_runtime.main_module,
        main_class,
        hidden = tool_jar,
    )
    return command, {"BUCK_CLASSPATH": tool_jar}

def _jvm_launcher_runtime_impl(ctx: AnalysisContext) -> list[Provider]:
    java_toolchain = ctx.attrs._java_toolchain[JavaToolchainInfo]
    image = ctx.actions.declare_output("runtime", dir = True, has_content_based_path = False)
    ctx.actions.run(
        cmd_args([
            ctx.attrs._builder[RunInfo],
            "--java",
            java_toolchain.java[RunInfo],
            "--javac",
            java_toolchain.javac[RunInfo],
            "--jlink",
            java_toolchain.jlink[RunInfo],
            "--launcher-jar",
            ctx.attrs.launcher_jar,
            "--module",
            ctx.attrs.module,
            "--output",
            image.as_output(),
        ]),
        category = "jvm_launcher_runtime",
        prefer_remote = True,
    )
    java = RunInfo(
        args = cmd_args(
            image.project("bin/java"),
            # `-m` alone resolves only the launcher module's dependencies. `ALL-DEFAULT` adds the root modules a
            # classpath launch resolves (e.g. `jdk.unsupported`), which code loaded from the unnamed module expects.
            "--add-modules",
            "ALL-DEFAULT",
            # Keep machine code out of AOT caches: JDK 25 does not check that the CPU replaying cached adapters
            # supports the instructions they were generated with, and they crash with SIGILL on older hosts.
            # TODO(jselbo): this looks like a JDK bug; consider reporting it to OpenJDK.
            "-XX:+UnlockDiagnosticVMOptions",
            "-XX:-AOTAdapterCaching",
            "-XX:-AOTStubCaching",
            hidden = image,
        ),
    )
    return [
        DefaultInfo(default_output = image),
        java,
        JvmLauncherRuntimeInfo(
            jdk_compiler_access_jvm_args = jdk_compiler_access_jvm_args("ALL-UNNAMED,{}".format(ctx.attrs.module)),
            main_module = "{}/{}".format(ctx.attrs.module, ctx.attrs.main_class),
            module = ctx.attrs.module,
            java = java,
        ),
    ]

jvm_launcher_runtime = rule(
    impl = _jvm_launcher_runtime_impl,
    attrs = {
        "launcher_jar": attrs.source(doc = "Jar holding the launcher's main class and everything it loads from the system class loader."),
        "main_class": attrs.string(),
        "module": attrs.string(doc = "Name of the module the launcher jar becomes."),
        "_builder": attrs.exec_dep(default = "prelude//java/tools:jvm_launcher_runtime", providers = [RunInfo]),
        "_java_toolchain": toolchains_common.java_bootstrap(),
    },
)
