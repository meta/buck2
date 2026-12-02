# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# TODO(T107163344) These should be part of the Android toolchain!
# Move out once we have overlays.
DexToolchainInfo = provider(
    doc = "Dex toolchain info",
    fields = {
        "android_jar": provider_field(typing.Any, default = None),
        # Pre-dex also writes each class's ref counts for a library over a 64K limit.
        "class_ref_counts": provider_field(bool, default = False),
        "d8_command": provider_field(typing.Any, default = None),
        # Writes the classes of the desugar classpath that D8 can read. Pre-dex at min SDK 24 or higher
        # uses it instead of the whole classpath for libraries configured with
        # `prelude//android/constraints:pre_dex_desugar_classpath_view[enabled]`.
        "desugar_classpath_view_command": provider_field(typing.Any, default = None),
        # The jars of core library desugaring, `desugar_jdk_libs` and its configuration. D8 rewrites
        # calls to `java.*` APIs newer than the min SDK to this library, which `l8_command` adds to
        # the dexes of an `android_binary`.
        "desugared_library_jars": provider_field(list[typing.Any], default = []),
        "l8_command": provider_field(typing.Any, default = None),
    },
)
