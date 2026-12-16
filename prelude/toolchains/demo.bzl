# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//android/tools:jdk_system_image.bzl", "jdk_system_image")
load("@prelude//nodejs:nodejs_toolchain.bzl", "system_nodejs_toolchain")
load("@prelude//tests:test_toolchain.bzl", "noop_test_toolchain")
load("@prelude//toolchains:android.bzl", "android_ndk_cxx_toolchain_attrs", "android_sdk_tools", "system_android_aidl_toolchain", "system_android_toolchain")
load("@prelude//toolchains:cxx.bzl", "system_cxx_toolchain")
load("@prelude//toolchains:dex.bzl", "system_dex_toolchain", "system_noop_dex_toolchain")
load("@prelude//toolchains:erlang.bzl", "system_erlang_toolchain")
load("@prelude//toolchains:genrule.bzl", "system_genrule_toolchain")
load("@prelude//toolchains:haskell.bzl", "system_haskell_toolchain")
load(
    "@prelude//toolchains:java.bzl",
    "java_test_toolchain",
    "javacd_toolchain",
    "system_java_bootstrap_toolchain",
    "system_java_lib",
    "system_java_tool",
    "system_prebuilt_jar_bootstrap_toolchain",
    "system_prebuilt_jar_toolchain",
)
load("@prelude//toolchains:kotlin.bzl", "kotlincd_toolchain", "system_kotlin_bootstrap_toolchain")
load("@prelude//toolchains:ocaml.bzl", "system_ocaml_toolchain")
load(
    "@prelude//toolchains:python.bzl",
    "remote_python_toolchain",
    "system_python_bootstrap_toolchain",
    "system_python_wheel_toolchain",
)
load("@prelude//toolchains:remote_test_execution.bzl", "remote_test_execution_toolchain")
load("@prelude//toolchains:rust.bzl", "system_rust_toolchain")
load("@prelude//toolchains:zip_file.bzl", "zip_file_toolchain")
load("@prelude//toolchains/go:system_go_bootstrap_toolchain.bzl", "system_go_bootstrap_toolchain")
load("@prelude//toolchains/go:system_go_toolchain.bzl", "system_go_toolchain")

def _hack_impl(ctx):
    return ctx.attrs.actual.providers

android_hack_alias = rule(
    impl = _hack_impl,
    attrs = {
        "actual": attrs.toolchain_dep(),
    },
)

def system_demo_toolchains():
    """
    All the default toolchains, suitable for a quick demo or early prototyping.
    Most real projects should copy/paste the implementation to configure them.
    """
    android_sdk_tools(
        name = "android_sdk_tools",
        visibility = ["PUBLIC"],
    )

    system_android_aidl_toolchain(
        name = "android_aidl",
        android_sdk_tools_target = ":android_sdk_tools",
        visibility = ["PUBLIC"],
    )

    jdk_system_image(
        name = "jdk_system_image",
        core_for_system_modules_jar = ":android_sdk_tools[core-for-system-modules.jar]",
    )

    system_android_toolchain(
        name = "android",
        android_sdk_tools_target = ":android_sdk_tools",
        jdk_system_image = ":jdk_system_image",
        visibility = ["PUBLIC"],
    )

    android_hack_alias(
        name = "android-hack",
        actual = ":cxx",
        visibility = ["PUBLIC"],
    )

    # With `[android] ndk_path`, C and C++ code for Android apps builds with the NDK.
    android_ndk_path = read_root_config("android", "ndk_path", None)
    cxx_attrs = android_ndk_cxx_toolchain_attrs(android_ndk_path) if android_ndk_path else {}
    system_cxx_toolchain(name = "cxx", visibility = ["PUBLIC"], **cxx_attrs)

    # `[android] core_library_desugaring = true` lets Android apps call `java.*` APIs newer than
    # their min SDK.
    system_dex_toolchain(
        name = "dex",
        android_sdk_tools_target = ":android_sdk_tools",
        core_library_desugaring = read_root_config("android", "core_library_desugaring", "false") == "true",
        visibility = ["PUBLIC"],
    )

    system_noop_dex_toolchain(
        name = "empty_dex",
        visibility = ["PUBLIC"],
    )

    system_genrule_toolchain(
        name = "genrule",
        visibility = ["PUBLIC"],
    )

    system_go_toolchain(
        name = "go",
        visibility = ["PUBLIC"],
    )

    system_go_bootstrap_toolchain(
        name = "go_bootstrap",
        visibility = ["PUBLIC"],
    )

    system_haskell_toolchain(
        name = "haskell",
        visibility = ["PUBLIC"],
    )

    javacd_toolchain(
        name = "java",
        java = ":java_tool",
        javac = ":javac_tool",
        jar = ":jar_tool",
        jlink = ":jlink_tool",
        jmod = ":jmod_tool",
        jrt_fs_jar = ":jrt_fs_jar",
        visibility = ["PUBLIC"],
    )

    system_java_bootstrap_toolchain(
        name = "java_bootstrap",
        java = ":java_tool",
        javac = ":javac_tool",
        jlink = ":jlink_tool",
        jmod = ":jmod_tool",
        jrt_fs_jar = ":jrt_fs_jar",
        visibility = ["PUBLIC"],
    )

    javacd_toolchain(
        name = "java_for_android",
        java = ":java_tool",
        javac = ":javac_tool",
        jar = ":jar_tool",
        jlink = ":jlink_tool",
        jmod = ":jmod_tool",
        jrt_fs_jar = ":jrt_fs_jar",
        visibility = ["PUBLIC"],
    )

    javacd_toolchain(
        name = "java_for_host_test",
        java = ":java_tool",
        javac = ":javac_tool",
        java_for_tests = ":java_tool",
        jar = ":jar_tool",
        jlink = ":jlink_tool",
        jmod = ":jmod_tool",
        jrt_fs_jar = ":jrt_fs_jar",
        visibility = ["PUBLIC"],
    )

    java_test_toolchain(
        name = "java_test",
        visibility = [
            "PUBLIC",
        ],
    )

    # The JDK in `[java] java_home`, else the one whose `java` is on `PATH`.
    java_home = read_root_config("java", "java_home", None)
    for tool in ["java", "javac", "jar", "jlink", "jmod"]:
        system_java_tool(
            name = tool + "_tool",
            tool_name = java_home + "/bin/" + tool if java_home else tool,
            java_home = java_home,
            java_version = read_root_config("java", "buck2_java_version", "21"),
            visibility = ["PUBLIC"],
        )

    system_java_lib(
        name = "jrt_fs_jar",
        jar = java_home + "/lib/jrt-fs.jar" if java_home else None,
    )

    kotlincd_toolchain(
        name = "kotlin",
        # KSP resolves JDK types, such as `java.lang.String` in Java class files, from this JDK.
        # Android targets resolve them from `android.jar`.
        java_binary_for_kotlincd = ":java_tool",
        visibility = ["PUBLIC"],
    )

    system_kotlin_bootstrap_toolchain(
        name = "kotlin_bootstrap",
        visibility = ["PUBLIC"],
    )

    kotlincd_toolchain(
        name = "kotlin_for_android",
        visibility = ["PUBLIC"],
    )

    system_ocaml_toolchain(
        name = "ocaml",
        visibility = ["PUBLIC"],
    )

    system_prebuilt_jar_toolchain(
        name = "prebuilt_jar",
        java = ":java_tool",
        visibility = ["PUBLIC"],
    )

    system_prebuilt_jar_bootstrap_toolchain(
        name = "prebuilt_jar_bootstrap",
        generate_snapshot = True,
        java = ":java_tool",
        visibility = ["PUBLIC"],
    )

    system_prebuilt_jar_bootstrap_toolchain(
        name = "prebuilt_jar_bootstrap_no_snapshot",
        java = ":java_tool",
        visibility = ["PUBLIC"],
    )

    remote_python_toolchain(
        name = "python",
        bootstrap = False,
        visibility = ["PUBLIC"],
    )

    system_python_bootstrap_toolchain(
        name = "python_bootstrap",
        visibility = ["PUBLIC"],
    )

    system_python_wheel_toolchain(
        name = "python_wheel",
        visibility = ["PUBLIC"],
    )

    system_rust_toolchain(
        name = "rust",
        default_edition = "2021",
        visibility = ["PUBLIC"],
    )

    remote_test_execution_toolchain(
        name = "remote_test_execution",
        visibility = ["PUBLIC"],
    )

    noop_test_toolchain(
        name = "test",
        visibility = ["PUBLIC"],
    )

    zip_file_toolchain(
        name = "zip_file",
        visibility = ["PUBLIC"],
    )

    system_nodejs_toolchain(
        name = "nodejs",
        visibility = ["PUBLIC"],
    )

    system_erlang_toolchain(
        name = "erlang-default",
        visibility = ["PUBLIC"],
    )
