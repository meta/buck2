# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@fbcode_macros//build_defs:export_files.bzl", "export_file")
load("@fbcode_macros//build_defs:platform_utils.bzl", "platform_utils")
load("@fbcode_macros//build_defs:python_unittest.bzl", "python_unittest")
load("@fbcode_macros//build_defs/lib:re_test_utils.bzl", "re_test_utils")
load("@fbsource//tools/build_defs/testinfra:network_access_utils.bzl", "network_access_utils")
load("@fbsource//tools/target_determinator/macros:ci.bzl", "ci")
load("@fbsource//tools/target_determinator/macros:ci_hint.bzl", "ci_hint")
load("@prelude//:is_full_meta_repo.bzl", "is_full_meta_repo")
load(":e2e_common.bzl", "BUCK2_NON_ISOLATED_CI_SRCS", "e2e_flavor", _remove_ci_labels = "remove_ci_labels")

# buildifier: disable=unused-variable
def bxl_e2e_test(
    name,
    srcs,
    contacts = None,
    base_module = None,
    labels = (),
    deps = None,
    env = None,
    resources = None,
    skip_for_os = (),
    serialize_test_cases = None,
    cfg_modifiers = None,
    ci_srcs = [],
    ci_deps = [],
    ci_hint_reason = None,
    compatible_with = None,
    heavyweight_threads = "4",
    remote_execution = None,
    network_access = None,
    visibility = None,
    typing_validation = None,
    test_with_reverted_buck2 = False,
    # Kept for compatibility with existing callers that passed `buck2_e2e_test` kwargs.
    use_buck_api = False,  # @unused
    meta_only = False,  # @unused
):
    """
    Lightweight `python_unittest` macro for deployed-buck2 BXL tests (`bxl_test`,
    `check_dependencies_test`, and similar).

    The test runs `bxl_runner.py`, a standard-library-only runner for one
    `buck2 bxl` command, so it depends on neither Buck2's e2e harness nor
    `fbcode//buck2/tests/e2e_util/api:api`. Adding these tests anywhere in the
    repo therefore doesn't require visibility changes in `fbcode/buck2`.
    """
    _ = (use_buck_api, meta_only)
    if not is_full_meta_repo():
        return

    labels = list(labels or [])
    if remote_execution == None and not re_test_utils.labels_have_re_signal(labels):
        remote_execution = False
    if network_access == None:
        network_access = network_access_utils.all()

    for s in skip_for_os:
        if s not in ["darwin", "windows"]:
            fail("Skipped os must be one of darwin or windows, not {}".format(s))

    heavyweight_label = {
        "": "",
        "4": "heavyweight",
        "8": "heavyweight8_experimental",
    }.get(heavyweight_threads)
    if heavyweight_label == None:
        fail("Unsupported heavyweight thread count: {}".format(heavyweight_threads))
    labels.append(heavyweight_label)

    if serialize_test_cases == None or serialize_test_cases:
        labels.append("serialize_test_cases")

    ci_removals = []
    if "darwin" in skip_for_os:
        ci_removals.append(ci.remove(ci.mac(ci.aarch64(ci.opt()))))
    if "windows" in skip_for_os:
        ci_removals.append(ci.remove(ci.windows(ci.opt())))
    if ci_removals:
        labels = _remove_ci_labels(labels, ci_removals)

    test_env = dict(env or {})
    # Pin this after the caller's `env`: `BUCK2_CHANNEL` only means anything
    # to the deployed launcher, so an override would let a reverted-channel
    # test quietly run another buck2.
    test_env["TEST_EXECUTABLE"] = "buck2"

    if deps == None:
        test_deps = ["fbcode//buck2/tests/e2e_util:bxl_runner"]
    elif type(deps) == "tuple":
        test_deps = list(deps) + ["fbcode//buck2/tests/e2e_util:bxl_runner"]
    else:
        test_deps = deps + ["fbcode//buck2/tests/e2e_util:bxl_runner"]

    if e2e_flavor() == "buck2_non_isolated":
        # A `PACKAGE` file marks Buck2's own trees, and authors there don't
        # pass `ci_srcs`. No other package sets the flavor.
        ci_srcs = list(ci_srcs) + BUCK2_NON_ISOLATED_CI_SRCS

    kwargs = {"visibility": visibility} if visibility != None else {}
    variants = [(name, test_env)]
    if test_with_reverted_buck2:
        reverted_env = dict(test_env)
        reverted_env["BUCK2_CHANNEL"] = "previous"
        variants.append((name + "_with_reverted_buck2", reverted_env))

    for target_name, variant_env in variants:
        python_unittest(
            name = target_name,
            base_module = base_module,
            srcs = srcs,
            labels = labels,
            deps = test_deps,
            env = variant_env,
            emails = contacts,
            remote_execution = remote_execution,
            network_access = network_access,
            resources = resources,
            skip_on_mode_mac = "darwin" in skip_for_os,
            skip_on_mode_win = "windows" in skip_for_os,
            modifiers = cfg_modifiers or [],
            compatible_with = compatible_with,
            supports_static_listing = False,
            typing_validation = typing_validation,
            **kwargs,
        )

        if ci_srcs or ci_deps:
            # The caller's `ci_srcs`/`ci_deps`, plus the flavor's patterns above.
            # @lint-ignore BUCKLINT
            ci_hint(
                ci_srcs = ci_srcs,
                ci_deps = ci_deps,
                reason = ci_hint_reason or "BXL tests inspect targets outside their direct build graph dependencies",
                target = target_name,
                compatible_with = compatible_with,
                default_target_platform = platform_utils.get_cxx_platform_for_current_buildfile().target_platform,
            )

def bxl_test(src, name = None, labels = None, buck_args: list[str] | None = None, bxl_args: list[str] | None = None, env: dict[str, str] | None = None, **kwargs):
    """
    Creates a test target from a buck2 bxl script. BXL script must use "test" as entry
    point.

    Parameters:
        src: source path of BXL script, or an `export_file` target with the same
             name as the BXL script's path and `mode = "reference"`. Pass a
             target only if you need to use the same test script from `bxl_test`
             targets in different packages, otherwise the source path suffices.
        name: Name of the test target. If unspecified, use src as the name.
        buck_args: Arguments to `buck2 bxl` invocation for buck specifically.
            Common examples are `--config` flags and `---modifier` flags.
            Ex. buck_args = ["--config", "build.use_limited_hybrid=false"]
        bxl_args: Arguments to `buck2 bxl` invocation after `--`. These are
            arguments to bxl script specifically.
        env: Additional environment variables to pass to the test. These are
            merged with the internally-constructed env, with user-provided
            values taking precedence.
    """

    if not src.endswith(".bxl"):
        fail("`src` must end in '.bxl'. Found `{}` for `src`".format(src))

    if ":" not in src:
        # Need to include `name` to keep this target unique, in case there are multiple bxl_tests defined for same bxl file
        export_file_name = "{}.{}.export_file".format(src, name)
        export_file(name = export_file_name, src = src, mode = "reference")
        export_file_target = ":{}".format(export_file_name)

        bxl_main = "{}//{}/{}:test".format(native.get_cell_name(), native.package_name(), src)
        if not name:
            name = src
    else:
        export_file_target = src
        target_base, _, target_name = src.rpartition(":")
        bxl_main = "{}/{}:test".format(target_base, target_name)
        if not name:
            name = target_name

    merged_env = {
        "BXL_MAIN": bxl_main,
        # This env var is used to properly declare a dep on the src file.
        # I didn't use `resources` or `deps` because attaching to an env var makes debugging easier if needed.
        "_BXL_SRC": "$(location {})".format(export_file_target),
    }
    if bxl_args:
        merged_env["BXL_ARGS"] = " ".join(bxl_args)
    if buck_args:
        merged_env["BUCK_ARGS"] = " ".join(buck_args)
    if env:
        merged_env.update(env)

    bxl_e2e_test(
        name = name,
        env = merged_env,
        srcs = {"fbcode//buck2/tests/e2e_util:test_bxl_template.py": "test_bxl_template.py"},
        labels = ["bxl_test"] + (labels if labels else []),
        **kwargs,
    )
