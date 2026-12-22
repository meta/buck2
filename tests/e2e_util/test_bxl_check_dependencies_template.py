# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import os
import sys
import unittest

from buck2.tests.e2e_util.bxl_runner import run_bxl

# This is just a template test case for `check_dependencies_test`. It does not
# need to be edited for new `check_dependencies_test`.

FLAVOR = os.environ["FLAVOR"]

_ENV = {"BUCK2_TEST_DISABLE_LOG_UPLOAD": "false"}

# Cap jemalloc arenas for the flavors that walk a whole dependency graph: the
# default (4*ncpu) arenas each retain dirty pages rounded up to aarch64's 64KB
# page, inflating the buck2 daemon's DICE-graph RSS ~5x vs x86 (4KB pages).
# Cuts ARM peak ~68% to x86 parity, no x86 regression. See T286274456.
_GRAPH_ENV = {
    **_ENV,
    "BUCK2_MAX_BLOCKING_THREADS": "8",
    "BUCK2_RUNTIME_THREADS": "8",
    "MALLOC_CONF": "narenas:4,dirty_decay_ms:0,muzzy_decay_ms:0",
    "_RJEM_MALLOC_CONF": "narenas:4,dirty_decay_ms:0,muzzy_decay_ms:0",
}


def _list_arg(env_var: str, bxl_param: str) -> list[str]:
    value = os.environ[env_var]
    items = value.split(",") if value else []
    return [elem for item in items for elem in (bxl_param, item)]


def _optional_env_arg(key: str) -> list[str]:
    value = os.environ.get(key)
    return [value] if value else []


def _mode_argfile() -> str:
    mode = os.environ.get("CHECK_DEPENDENCIES_TEST_FBCODE_BUILD_MODE")
    if mode:
        return mode
    return "@fbcode//mode/" + {
        "darwin": "mac",
        "win32": "win",
    }.get(sys.platform, "dev")


class BxlCheckDependenciesTemplateTest(unittest.TestCase):
    def _run(self, *args: str, env: dict[str, str]) -> None:
        run_bxl(
            self.id(),
            os.environ["BXL_MAIN"],
            *args,
            env=env,
            expect_failure_msg=os.environ["EXPECT_FAILURE_MSG"],
        )

    if FLAVOR == "check_dependencies_test":

        def test_check_dependencies_bxl(self) -> None:
            self._run(
                _mode_argfile(),
                *_optional_env_arg("EXTRA_BUCK_ARGS_FILE"),
                "--",
                "--target",
                os.environ["TARGET"],
                "--verification_mode",
                os.environ["VERIFICATION_MODE"],
                *_list_arg("ALLOWLIST", "--allowlist_patterns"),
                *_list_arg("BLOCKLIST", "--blocklist_patterns"),
                "--target_deps",
                os.environ["TARGET_DEPS"],
                *(
                    ["--deps_filter_pattern", os.environ["DEPS_FILTER_PATTERN"]]
                    if os.environ.get("DEPS_FILTER_PATTERN")
                    else []
                ),
                *(
                    ["--deps_exclude_pattern", os.environ["DEPS_EXCLUDE_PATTERN"]]
                    if os.environ.get("DEPS_EXCLUDE_PATTERN")
                    else []
                ),
                env=_GRAPH_ENV,
            )

    elif FLAVOR == "audit_dependents_test":

        def test_audit_dependents_bxl(self) -> None:
            self._run(
                "--",
                "--target",
                os.environ["TARGET"],
                "--source_target",
                os.environ["SOURCE_TARGET"],
                "--allowlist_patterns",
                *_list_arg("ALLOWLIST", "--allowlist_patterns"),
                env=_ENV,
            )

    elif FLAVOR == "assert_dependencies_test":

        def test_check_dependencies_bxl(self) -> None:
            self._run(
                *_optional_env_arg("EXTRA_BUCK_ARGS_FILE"),
                "--",
                "--target",
                os.environ["TARGET"],
                *_list_arg("DEPS", "--deps"),
                env=_ENV,
            )

    elif FLAVOR == "check_mutually_exclusive_dependencies_test":

        def test_check_mutually_exclusive_dependencies_bxl(self) -> None:
            self._run(
                *_optional_env_arg("BUILD_MODE_ARGFILE"),
                "--",
                "--target",
                os.environ["TARGET"],
                "--mutually_exclusive_group",
                os.environ["MUTUALLY_EXCLUSIVE_GROUP"],
                "--target_deps",
                os.environ["TARGET_DEPS"],
                env=_GRAPH_ENV,
            )

    else:
        raise Exception(f"Found unknown test flavor: {FLAVOR}")
