#!/usr/bin/env fbpython
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import json
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import typechecker

# The report schema that readers of typecheck_report.json depend on: each key
# with its JSON type(s). `tool_error` is present only on a failed check.
REPORT_SCHEMA = {
    "exit_code": (int,),
    "cli_exit_code": (int, type(None)),
    "plugins_unchecked": (bool,),
    "werror": (bool,),
    "nowarn": (bool,),
    "language_version": (str, type(None)),
    "java_sources_skipped": (int,),
    "sources_checked": (int,),
    "duration_s": (int, float),
    "diagnostics": (list,),
}
DIAGNOSTIC_SCHEMA = {
    "file": str,
    "line": int,
    "col": int,
    "severity": str,
    "code": str,
}

# A fake CLI: refuses any argv but `check --format=json @<argfile>`, prints
# the JSON file next to it, and exits with the code in the file next to it.
FAKE_CLI = """#!/bin/sh
if [ "$#" -ne 3 ] || [ "$1" != check ] || [ "$2" != --format=json ]; then
  echo "unexpected argv: $*" >&2
  exit 64
fi
case "$3" in @*) ;; *) echo "no argfile: $3" >&2; exit 64 ;; esac
printf '%s' "$ROKOKO_TELEMETRY_PARENT" > "{dir}/telemetry_parent"
cat "{dir}/stdout"
exit "$(cat {dir}/rc)"
"""


def _record(severity, code, line=3, column=5, message="m"):
    return {
        "file": "A.kt",
        "line": line,
        "column": column,
        "severity": severity,
        "code": code,
        "message": message,
    }


class TypecheckerReportTest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.dir = pathlib.Path(self._tmp.name)
        self.cli = self.dir / "cli"
        self.cli.write_text(FAKE_CLI.replace("{dir}", str(self.dir)))
        self.cli.chmod(0o755)
        (self.dir / "classpath").write_text("lib.jar")
        self.src = self.dir / "A.kt"
        self.src.write_text("fun f() = 1\n")
        self.output = self.dir / "report.json"

    def tearDown(self):
        self._tmp.cleanup()

    def _run(self, stdout, rc=0, extra=()):
        (self.dir / "stdout").write_text(stdout)
        (self.dir / "rc").write_text(str(rc))
        argv = [
            "typechecker.py",
            "--typechecker-binary",
            str(self.cli),
            "--classpath-file",
            str(self.dir / "classpath"),
            "--srcs",
            str(self.src),
            "--output",
            str(self.output),
            "--language-version",
            "2.4",
            *extra,
        ]
        with mock.patch.object(sys, "argv", argv):
            typechecker.main()
        return json.loads(self.output.read_text())

    def _report(self, diagnostics, rc=0, extra=()):
        return self._run(json.dumps({"diagnostics": diagnostics}), rc, extra)

    def assertSchema(self, report):
        for key, types in REPORT_SCHEMA.items():
            self.assertIn(key, report)
            self.assertIsInstance(report[key], types, key)
        for d in report["diagnostics"]:
            for key, typ in DIAGNOSTIC_SCHEMA.items():
                self.assertIsInstance(d[key], typ, key)

    def test_clean_check_reports_exit_0_without_tool_error(self):
        report = self._report([])
        self.assertSchema(report)
        self.assertEqual(report["exit_code"], 0)
        self.assertEqual(report["cli_exit_code"], 0)
        self.assertEqual(report["command_mode"], "check_json")
        self.assertNotIn("tool_error", report)
        self.assertEqual(report["sources_checked"], 1)

    def test_error_diagnostic_keeps_the_col_record_schema(self):
        report = self._report([_record("ERROR", "UNRESOLVED_REFERENCE")], rc=1)
        self.assertSchema(report)
        self.assertEqual(report["exit_code"], 1)
        self.assertEqual(report["cli_exit_code"], 1)
        self.assertNotIn("tool_error", report)
        self.assertEqual(
            report["diagnostics"],
            [
                {
                    "file": "A.kt",
                    "line": 3,
                    "col": 5,
                    "severity": "ERROR",
                    "code": "UNRESOLVED_REFERENCE",
                    "message": "m",
                }
            ],
        )

    def test_records_keep_cli_order(self):
        records = [
            _record("WARNING", "DEPRECATION", line=9),
            _record("ERROR", "TYPE_MISMATCH", line=2),
        ]
        report = self._report(records, rc=1)
        self.assertEqual(
            [(d["line"], d["code"]) for d in report["diagnostics"]],
            [(9, "DEPRECATION"), (2, "TYPE_MISMATCH")],
        )

    def test_werror_escalates_a_warning(self):
        report = self._report(
            [_record("WARNING", "UNUSED_VARIABLE")], rc=1, extra=["--werror"]
        )
        self.assertSchema(report)
        self.assertEqual(report["exit_code"], 1)
        self.assertTrue(report["werror"])
        self.assertNotIn("tool_error", report)

    def test_nowarn_does_not_hide_warnings_from_werror(self):
        # kotlinc 2.4.21 CLICompiler.kt:139 filters warnings for -nowarn only
        # without -Werror; the CLI then fails the -Werror check (exit 1).
        report = self._report(
            [_record("WARNING", "UNUSED_VARIABLE")],
            rc=1,
            extra=["--werror", "--nowarn"],
        )
        self.assertEqual(report["exit_code"], 1)
        self.assertNotIn("tool_error", report)

    def test_werror_failure_without_records_is_a_failed_check(self):
        # An argument warning is no record, but -Werror still fails on it
        # (rokoko-cli: the argument warning of args.rs, failed in main.rs).
        report = self._report([], rc=1, extra=["--werror"])
        self.assertEqual(report["exit_code"], 1)
        self.assertNotIn("tool_error", report)

    def test_failure_with_an_empty_report_and_no_werror_is_a_tool_error(self):
        report = self._report([], rc=1)
        self.assertEqual(report["exit_code"], 2)
        self.assertIn("no error diagnostics", report["tool_error"])

    def test_record_with_a_bool_line_is_a_tool_error(self):
        report = self._report([_record("ERROR", "X", line=True)], rc=1)
        self.assertEqual(report["exit_code"], 2)
        self.assertIn("without a JSON report", report["tool_error"])

    def test_warning_without_werror_is_clean(self):
        report = self._report([_record("WARNING", "UNUSED_VARIABLE")])
        self.assertEqual(report["exit_code"], 0)
        self.assertNotIn("tool_error", report)

    def test_crash_without_report_is_a_tool_error(self):
        report = self._run("", rc=101)
        self.assertSchema(report)
        self.assertEqual(report["exit_code"], 2)
        self.assertEqual(report["cli_exit_code"], 101)
        self.assertEqual(report["command_mode"], "check_json")
        self.assertEqual(report["diagnostics"], [])
        self.assertIn("tool_error", report)

    def test_exit_0_without_report_is_a_tool_error(self):
        report = self._run("", rc=0)
        self.assertEqual(report["exit_code"], 2)
        self.assertIn("without a JSON report", report["tool_error"])

    def test_non_json_output_is_a_tool_error(self):
        report = self._run("A.kt:3:5: ERROR: UNRESOLVED_REFERENCE\n", rc=1)
        self.assertSchema(report)
        self.assertEqual(report["exit_code"], 2)
        self.assertEqual(report["diagnostics"], [])
        self.assertIn("without a JSON report", report["tool_error"])

    def test_partial_report_then_crash_keeps_the_stderr(self):
        self.cli.write_text(
            self.cli.read_text().replace(
                'exit "$(cat', 'echo "thread main panicked" >&2\nexit "$(cat'
            )
        )
        report = self._run('{"diagnostics": [', rc=101)
        self.assertEqual(report["exit_code"], 2)
        self.assertIn("without a JSON report", report["tool_error"])
        self.assertIn("thread main panicked", report["tool_error"])

    def test_record_without_column_is_a_tool_error(self):
        record = _record("ERROR", "X")
        del record["column"]
        report = self._report([record], rc=1)
        self.assertEqual(report["exit_code"], 2)
        self.assertIn("without a JSON report", report["tool_error"])

    def test_nonzero_exit_without_error_diagnostics_is_a_tool_error(self):
        report = self._report([_record("WARNING", "UNUSED_VARIABLE")], rc=1)
        self.assertEqual(report["exit_code"], 2)
        self.assertIn("no error diagnostics", report["tool_error"])

    def test_argfile_has_no_dump_flag(self):
        captured = {}

        def fake_run(cmd, **kwargs):
            captured["cmd"] = cmd
            captured["argfile"] = pathlib.Path(cmd[-1][1:]).read_text()
            captured["kwargs"] = kwargs
            return subprocess.CompletedProcess(cmd, 0, '{"diagnostics":[]}', "")

        with mock.patch.object(typechecker.subprocess, "run", fake_run):
            report = self._run("")
        self.assertEqual(captured["cmd"][1:3], ["check", "--format=json"])
        self.assertNotIn("--dump-diagnostics", captured["argfile"])
        self.assertIn(str(self.src), captured["argfile"].split("\n"))
        self.assertEqual(captured["kwargs"]["timeout"], 120)
        self.assertEqual(report["exit_code"], 0)

    def test_cli_logs_no_telemetry_of_its_own(self):
        self._report([])
        self.assertEqual((self.dir / "telemetry_parent").read_text(), "buck_typecheck")

    def test_timeout_is_120s(self):
        def timeout(cmd, **kwargs):
            raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])

        with mock.patch.object(typechecker.subprocess, "run", timeout):
            report = self._run("")
        self.assertSchema(report)
        self.assertEqual(report["exit_code"], 2)
        self.assertIsNone(report["cli_exit_code"])
        self.assertEqual(report["tool_error"], "type checker timed out after 120s")
        self.assertEqual(report["command_mode"], "check_json")

    def test_custom_timeout_flag_overrides_subprocess_timeout_and_message(self):
        captured = {}

        def fake_run(cmd, **kwargs):
            captured["timeout"] = kwargs["timeout"]
            return subprocess.CompletedProcess(cmd, 0, '{"diagnostics":[]}', "")

        with mock.patch.object(typechecker.subprocess, "run", fake_run):
            report = self._run("", extra=["--timeout", "1800"])
        self.assertEqual(captured["timeout"], 1800)
        self.assertEqual(report["exit_code"], 0)

        def timeout(cmd, **kwargs):
            raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])

        with mock.patch.object(typechecker.subprocess, "run", timeout):
            report = self._run("", extra=["--timeout", "900"])
        self.assertSchema(report)
        self.assertEqual(report["exit_code"], 2)
        self.assertIsNone(report["cli_exit_code"])
        self.assertEqual(report["tool_error"], "type checker timed out after 900s")
        self.assertEqual(report["command_mode"], "check_json")

    def test_non_positive_timeout_writes_crash_report(self):
        for bad in ("0", "-5"):
            report = self._run("", extra=["--timeout", bad])
            self.assertSchema(report)
            self.assertEqual(report["exit_code"], 2)
            self.assertIn("--timeout must be positive", report["tool_error"])
            self.assertNotIn("command_mode", report)

    def test_reports_that_run_no_checker_carry_no_command_mode(self):
        argv = [
            "typechecker.py",
            "--typechecker-binary",
            str(self.cli),
            "--classpath-file",
            str(self.dir / "classpath"),
            "--srcs",
            "--output",
            str(self.output),
        ]
        with mock.patch.object(sys, "argv", argv):
            typechecker.main()
        no_sources = json.loads(self.output.read_text())
        self.assertSchema(no_sources)
        self.assertNotIn("command_mode", no_sources)

        report = self._run("", extra=["--jdk-required"])
        self.assertSchema(report)
        self.assertEqual(report["tool_error"], "JDK unavailable; target unchecked")
        self.assertNotIn("command_mode", report)

    def test_wrapper_exits_0_on_a_failed_check(self):
        (self.dir / "stdout").write_text("")
        (self.dir / "rc").write_text("101")
        proc = subprocess.run(
            [
                sys.executable,
                typechecker.__file__,
                "--typechecker-binary",
                str(self.cli),
                "--classpath-file",
                str(self.dir / "classpath"),
                "--srcs",
                str(self.src),
                "--output",
                str(self.output),
            ],
            capture_output=True,
            text=True,
            env=dict(os.environ),
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(json.loads(self.output.read_text())["exit_code"], 2)
