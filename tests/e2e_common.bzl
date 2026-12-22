# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@fbsource//tools/target_determinator/macros:ci.bzl", "ci")
load("@prelude//:is_full_meta_repo.bzl", "is_full_meta_repo")

# Buck2's own non-isolated e2e tests inspect real targets and macros by label
# string at runtime, so the build graph gives target determinator no edge to
# follow from the files they read. Every test macro that honors the flavor
# adds these patterns, which is why authors in those trees don't pass their
# own `ci_srcs`.
BUCK2_NON_ISOLATED_CI_SRCS = [
    "fbandroid/buck2/**",
    "fbcode/buck2/cfg/**",
    "fbcode/buck2/prelude/**",
    "fbcode/buck2/platform/**",
    "fbcode/buck2/toolchains/**",
    "fbcode/buck2/tests/targets/**",
    "fbobjc/buck2/**",
    "xplat/buck2/**",
    "xplat/toolchains/**",
    "!xplat/toolchains/gator/**",
    "!xplat/toolchains/android/ndk/**",
    "fbcode/hermetic_infra/fdb/**",
    "tools/build_defs/**",
    "!tools/build_defs/llvm/**",
    "arvr/tools/build_defs/config/**",
    ".buckconfig",
    "tools/buckconfigs/**",
]

def e2e_flavor():
    """The flavor the calling package's `PACKAGE` file declares, if any.

    Only Buck2's own test trees set one, so a test anywhere else gets None
    and none of the behavior above.
    """
    # For autodeps
    read_package_value = getattr(native, "read_package_value", None)
    flavor = read_package_value and read_package_value("buck2_e2e_test.flavor")
    if flavor == None and not is_full_meta_repo():
        # Open source does not get the `PACKAGE` files that set the flavor.
        package = native.package_name()
        if package.startswith("tests/core/"):
            return "isolated"
        if package.startswith("tests/e2e/") or package == "tests/e2e":
            return "buck2_non_isolated"
    return flavor

def remove_ci_labels(labels, removals):
    """Apply CI removals without discarding CI labels the caller set.

    Only the last `ci:overwrite` group on a target counts, so the caller's CI
    labels must live in the same group as the removals. A caller may also pass
    a `select`, which isn't a string and stays with the other labels.
    """
    ci_labels = [label for label in labels if isinstance(label, str) and label.startswith("ci:")]
    other_labels = [label for label in labels if not (isinstance(label, str) and label.startswith("ci:"))]
    if "ci:overwrite" in ci_labels:
        for remove in removals:
            ci_labels = remove(ci_labels)
        return other_labels + ci_labels
    return other_labels + ci.labels(*(ci_labels + removals))
