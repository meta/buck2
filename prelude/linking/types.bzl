# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# Ways a library can request to be linked (e.g. usually specific via a rule
# param like `preferred_linkage`). The actual link style used for a library is
# usually determined by a combination of this and the link style being exported
# via a provider.
Linkage = enum(
    "any",
    "static",
    "shared",
)

# How much of the link step may be redone when inputs change.
LinkPreference = enum("default", "full", "incremental")

# A legacy type that was previously used to encode both LibOutputStyle and LinkStrategy. Uses should
# be updated to use the appropriate new enum.
LinkStyle = enum(
    "static",
    "static_pic",
    "shared",
)

# Styles of LTO.
LtoMode = enum(
    # No LTO
    "none",
    # Object files contain both LTO IR and native code to allow binaries to link
    # either via standard or LTO.
    "fat",
    # Traditional, monolithic LTO.
    "monolithic",
    # https://clang.llvm.org/docs/ThinLTO.html
    "thin",
)
