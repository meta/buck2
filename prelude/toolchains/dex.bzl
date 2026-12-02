# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//:native.bzl", "native")
load("@prelude//java:dex_toolchain.bzl", "DexToolchainInfo")

def system_noop_dex_toolchain(name, visibility = None):
    _dex_toolchain_rule(
        name = name,
        visibility = visibility,
    )

# The version of `desugar_jdk_libs` that `core_library_desugaring` uses, and the SHA-1 of its jars.
_DESUGAR_JDK_LIBS_VERSION = "2.1.5"
_DESUGAR_JDK_LIBS_SHA1 = {
    "desugar_jdk_libs": "2aa1e5e7eb1f9082b4d88990c5f7aea7e95efc0a",
    "desugar_jdk_libs_configuration": "da4ab8ec3d9362b527fb30476ca3a8afdd48a9e9",
}

def system_dex_toolchain(name, android_sdk_tools_target, core_library_desugaring = False, visibility = None):
    """
    With `core_library_desugaring`, Android apps can call `java.*` APIs newer than their min SDK,
    as with `isCoreLibraryDesugaringEnabled` in Gradle: D8 rewrites the calls to `desugar_jdk_libs`,
    which `android_binary` adds to the APK. Its secondary dexes must be raw (`dex_compression`).
    """
    desugared_library_jars = []
    if core_library_desugaring:
        for artifact, sha1 in _DESUGAR_JDK_LIBS_SHA1.items():
            jar = "{}-{}.jar".format(name, artifact)
            native.remote_file(
                name = jar,
                sha1 = sha1,
                url = "mvn:https://maven.google.com:com.android.tools:{}:jar:{}".format(artifact, _DESUGAR_JDK_LIBS_VERSION),
            )
            desugared_library_jars.append(":" + jar)

    _dex_toolchain_rule(
        name = name,
        android_jar = "{}[android.jar]".format(android_sdk_tools_target),
        d8_command_binary = "prelude//toolchains/android/src/com/facebook/buck/android/dex:run_d8_binary",
        desugared_library_jars = desugared_library_jars,
        l8_command_binary = "prelude//toolchains/android/src/com/facebook/buck/android/dex:run_l8_binary" if desugared_library_jars else None,
        visibility = visibility,
    )

def _dex_toolchain_rule_impl(ctx):
    return [
        DefaultInfo(),
        DexToolchainInfo(
            android_jar = ctx.attrs.android_jar,
            class_ref_counts = ctx.attrs.class_ref_counts,
            d8_command = ctx.attrs.d8_command_binary,
            desugared_library_jars = ctx.attrs.desugared_library_jars,
            l8_command = ctx.attrs.l8_command_binary,
        ),
    ]

_dex_toolchain_rule = rule(
    attrs = {
        "android_jar": attrs.option(attrs.source(), default = None),
        "class_ref_counts": attrs.bool(default = False),
        "d8_command_binary": attrs.option(attrs.exec_dep(providers = [RunInfo]), default = None),
        "desugared_library_jars": attrs.list(attrs.source(), default = []),
        "l8_command_binary": attrs.option(attrs.exec_dep(providers = [RunInfo]), default = None),
    },
    impl = _dex_toolchain_rule_impl,
    is_toolchain_rule = True,
)
