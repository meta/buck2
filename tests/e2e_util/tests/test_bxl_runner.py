# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import os
import subprocess
import unittest
from typing import Any
from unittest import mock

from buck2.tests.e2e_util import bxl_runner


def _result(
    returncode: int = 0, stdout: bytes = b"", stderr: bytes = b""
) -> subprocess.CompletedProcess[bytes]:
    return subprocess.CompletedProcess([], returncode, stdout, stderr)


class BxlRunnerTest(unittest.TestCase):
    def _run(
        self,
        result: subprocess.CompletedProcess[bytes],
        cleanup: subprocess.CompletedProcess[bytes] | None = None,
        **kwargs: Any,
    ) -> mock.MagicMock:
        env = {
            "BUCK2_DAEMON_UUID": "outer",
            "BUCK2_MAX_BLOCKING_THREADS": "4",
            "TEST_PILOT": "1",
            "TPX_TIMEOUT_SEC": "1000",
        }
        with (
            mock.patch.dict(os.environ, env, clear=False),
            mock.patch.object(
                bxl_runner.subprocess,
                "run",
                side_effect=[result, cleanup if cleanup is not None else _result()],
            ) as run,
            mock.patch.object(bxl_runner, "_ensure_fseventsd_running"),
        ):
            os.environ.pop("BUCK_E2E_KEEP_TEMP", None)
            os.environ.pop("TEST_EXECUTABLE", None)
            self.last_run = run
            bxl_runner.run_bxl("Case.test_bxl", "fbcode//x:y.bxl:test", **kwargs)
        return run

    def test_a_success_cleans_its_own_isolation_directory(self) -> None:
        run = self._run(_result())
        bxl, clean = (call.args[0] for call in run.call_args_list)
        self.assertEqual(bxl[:2], ["buck2", "--isolation-dir"])
        self.assertEqual(bxl[3:], ["bxl", "fbcode//x:y.bxl:test"])
        self.assertEqual(clean, ["buck2", "--isolation-dir", bxl[2], "clean"])

    def test_the_environment_doesnt_nest_in_the_outer_daemon(self) -> None:
        run = self._run(_result(), env={"BUCK2_TEST_DISABLE_LOG_UPLOAD": "false"})
        env = run.call_args_list[0].kwargs["env"]
        self.assertNotIn("BUCK2_DAEMON_UUID", env)
        self.assertNotIn("BUCK2_MAX_BLOCKING_THREADS", env)
        self.assertNotIn("TEST_PILOT", env)
        self.assertEqual(env["BUCK2_HARD_ERROR"], "false")
        self.assertEqual(env["BUCK2_SELF_TEST_TIMEOUT_S"], "910")
        # A caller's own environment wins over the runner's defaults.
        self.assertEqual(env["BUCK2_TEST_DISABLE_LOG_UPLOAD"], "false")

    def test_a_failure_reports_stderr_and_kills_the_daemon(self) -> None:
        with self.assertRaisesRegex(AssertionError, "boom"):
            self._run(_result(1, stderr=b"boom"))
        self.assertEqual(self.last_run.call_args_list[1].args[0][-1], "kill")

    def test_an_expected_failure_must_match(self) -> None:
        self._run(_result(1, stderr=b"Banned Dep"), expect_failure_msg="banned.*dep")
        with self.assertRaisesRegex(AssertionError, "Did not find pattern"):
            self._run(_result(1, stderr=b"other"), expect_failure_msg="banned")
        with self.assertRaisesRegex(AssertionError, "expected it to fail"):
            self._run(_result(), expect_failure_msg="banned")

    def test_a_failed_cleanup_fails_the_test(self) -> None:
        with self.assertRaisesRegex(AssertionError, "could not clean"):
            self._run(_result(), cleanup=_result(1, stderr=b"could not clean"))

    def test_only_the_bxl_command_gets_the_callers_environment(self) -> None:
        run = self._run(_result(), env={"BUCK2_TEST_DISABLE_LOG_UPLOAD": "false"})
        self.assertEqual(
            run.call_args_list[1].kwargs["env"]["BUCK2_TEST_DISABLE_LOG_UPLOAD"],
            "true",
        )
