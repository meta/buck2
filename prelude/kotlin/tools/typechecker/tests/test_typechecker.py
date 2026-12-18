#!/usr/bin/env fbpython
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import contextlib
import io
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
    "has_processors": (bool, type(None)),
    "generated_sources_source": (str, type(None)),
    "kotlin_plugins": (list,),
    "telemetry": (dict,),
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
printf '%s' "$ROKOKO_TELEMETRY_PHASE_OUT" > "{dir}/phase_out"
if [ -f "{dir}/phase" ]; then cp "{dir}/phase" "$ROKOKO_TELEMETRY_PHASE_OUT"; fi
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
        return self._run_with_stderr(stdout, rc, extra)[0]

    def _run_with_stderr(self, stdout, rc=0, extra=()):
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
        stderr = io.StringIO()
        with mock.patch.object(sys, "argv", argv), contextlib.redirect_stderr(stderr):
            self.last_rc = typechecker.main()
        return json.loads(self.output.read_text()), stderr.getvalue()

    def _run_subprocess(self, stdout, rc=0, extra=(), binary=None):
        (self.dir / "stdout").write_text(stdout)
        (self.dir / "rc").write_text(str(rc))
        return subprocess.run(
            [
                sys.executable,
                typechecker.__file__,
                "--typechecker-binary",
                str(binary if binary is not None else self.cli),
                "--classpath-file",
                str(self.dir / "classpath"),
                "--srcs",
                str(self.src),
                "--output",
                str(self.output),
                "--language-version",
                "2.4",
                *extra,
            ],
            capture_output=True,
            text=True,
            env=dict(os.environ),
        )

    def _report(self, diagnostics, rc=0, extra=()):
        return self._run(json.dumps({"diagnostics": diagnostics}), rc, extra)

    def _report_with_stderr(self, diagnostics, rc=0, extra=()):
        return self._run_with_stderr(
            json.dumps({"diagnostics": diagnostics}), rc, extra
        )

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

    def test_wrapper_process_exits_0_on_clean_pass(self):
        proc = self._run_subprocess(json.dumps({"diagnostics": []}), rc=0)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(json.loads(self.output.read_text())["exit_code"], 0)
        self.assertEqual(proc.stderr, "")

    def test_wrapper_process_exits_0_on_diagnostic_failure(self):
        proc = self._run_subprocess(
            json.dumps(
                {
                    "diagnostics": [
                        _record(
                            "ERROR",
                            "UNRESOLVED_REFERENCE",
                            message="Unresolved reference 'x'.",
                        )
                    ]
                }
            ),
            rc=1,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(json.loads(self.output.read_text())["exit_code"], 1)
        self.assertIn("[typecheck] FAILED: 1 error;", proc.stderr)
        self.assertIn(typechecker._SUMMARY_REPORT_HINT, proc.stderr)

    def test_wrapper_process_exits_0_on_werror_failure(self):
        proc = self._run_subprocess(
            json.dumps({"diagnostics": [_record("WARNING", "UNUSED_VARIABLE")]}),
            rc=1,
            extra=["--werror"],
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(json.loads(self.output.read_text())["exit_code"], 1)
        self.assertIn("[typecheck] FAILED:", proc.stderr)

    def test_wrapper_process_exits_2_on_cli_crash_and_ice(self):
        proc = self._run_subprocess("", rc=101)
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertEqual(json.loads(self.output.read_text())["exit_code"], 2)
        self.assertIn("[typecheck] NOT CHECKED: ERROR: ", proc.stderr)
        self.assertNotIn(typechecker._SUMMARY_REPORT_HINT, proc.stderr)

        # Even if the CLI emitted an ERROR diagnostic before an ICE (rc=2),
        # treat it as an uncacheable tool error.
        proc_ice = self._run_subprocess(
            json.dumps({"diagnostics": [_record("ERROR", "UNRESOLVED_REFERENCE")]}),
            rc=2,
        )
        self.assertEqual(proc_ice.returncode, 2, proc_ice.stderr)
        report_ice = json.loads(self.output.read_text())
        self.assertEqual(report_ice["exit_code"], 2)
        self.assertEqual(report_ice["telemetry"]["outcome"], "unexpected_error")
        self.assertIn(
            "[typecheck] NOT CHECKED: ERROR: checker exited 2", proc_ice.stderr
        )

    def test_wrapper_process_exits_2_on_non_json_output(self):
        proc = self._run_subprocess("not json output\n", rc=1)
        self.assertEqual(proc.returncode, 2, proc.stderr)
        report = json.loads(self.output.read_text())
        self.assertEqual(report["exit_code"], 2)
        self.assertEqual(report["telemetry"]["outcome"], "non_json_output")
        self.assertIn(
            "[typecheck] NOT CHECKED: ERROR: checker exited 1 without a JSON report",
            proc.stderr,
        )
        self.assertNotIn(typechecker._SUMMARY_REPORT_HINT, proc.stderr)

    def test_wrapper_process_exits_2_on_timeout(self):
        slow_cli = self.dir / "slow_cli"
        slow_cli.write_text("#!/bin/sh\nsleep 5\n")
        slow_cli.chmod(0o755)
        proc = self._run_subprocess("", extra=["--timeout", "1"], binary=slow_cli)
        self.assertEqual(proc.returncode, 2, proc.stderr)
        report = json.loads(self.output.read_text())
        self.assertEqual(report["exit_code"], 2)
        self.assertEqual(report["tool_error"], "type checker timed out after 1s")
        self.assertEqual(
            proc.stderr.splitlines(),
            ["[typecheck] NOT CHECKED: ERROR: type checker timed out after 1s"],
        )

    def test_wrapper_process_exits_2_on_missing_jdk(self):
        proc = self._run_subprocess("", extra=["--jdk-required"])
        self.assertEqual(proc.returncode, 2, proc.stderr)
        report = json.loads(self.output.read_text())
        self.assertEqual(report["exit_code"], 2)
        self.assertEqual(report["tool_error"], "JDK unavailable; target unchecked")
        self.assertEqual(
            proc.stderr.splitlines(),
            ["[typecheck] NOT CHECKED: ERROR: JDK unavailable; target unchecked"],
        )

    def test_wrapper_process_exits_2_on_missing_binary_oserror(self):
        proc = self._run_subprocess("", binary=self.dir / "does_not_exist")
        self.assertEqual(proc.returncode, 2, proc.stderr)
        report = json.loads(self.output.read_text())
        self.assertEqual(report["exit_code"], 2)
        self.assertIn("FileNotFoundError", report["tool_error"])
        self.assertIn("[typecheck] NOT CHECKED: ERROR: wrapper crash:", proc.stderr)
        self.assertNotIn(typechecker._SUMMARY_REPORT_HINT, proc.stderr)

    def test_wrapper_process_exits_2_on_bad_args(self):
        proc = self._run_subprocess("", extra=["--generated-sources-source", "bogus"])
        self.assertEqual(proc.returncode, 2, proc.stderr)
        report = json.loads(self.output.read_text())
        self.assertEqual(report["exit_code"], 2)
        self.assertEqual(report["telemetry"]["outcome"], "bad_args")
        self.assertIn(
            "[typecheck] NOT CHECKED: ERROR: wrapper crash: argument parsing failed",
            proc.stderr,
        )

    def test_wrapper_process_exits_2_on_unwritable_output(self):
        # Passing a directory (or missing parent dir) as --output makes
        # open(output, "w") fail with OSError; the wrapper must still print
        # `[typecheck] NOT CHECKED: ERROR: ...` and exit 2 (never 1).
        unwritable = self.dir / "missing_parent" / "report.json"
        for extra in ((), ("--generated-sources-source", "bogus")):
            (self.dir / "stdout").write_text(json.dumps({"diagnostics": []}))
            (self.dir / "rc").write_text("0")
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
                    str(unwritable),
                    "--language-version",
                    "2.4",
                    *extra,
                ],
                capture_output=True,
                text=True,
                env=dict(os.environ),
            )
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertIn("[typecheck] NOT CHECKED: ERROR: wrapper crash:", proc.stderr)
            self.assertNotIn(typechecker._SUMMARY_REPORT_HINT, proc.stderr)

    def test_signal_killed_checker_with_diagnostics_is_a_tool_error(self):
        def killed(cmd, **kwargs):
            return subprocess.CompletedProcess(
                cmd,
                -11,
                json.dumps({"diagnostics": [_record("ERROR", "UNRESOLVED_REFERENCE")]}),
                "segfault",
            )

        with mock.patch.object(typechecker.subprocess, "run", killed):
            report, stderr = self._run_with_stderr("")
        self.assertEqual(self.last_rc, 2)
        self.assertEqual(report["exit_code"], 2)
        self.assertEqual(report["cli_exit_code"], -11)
        self.assertIn("checker killed by signal 11", report["tool_error"])
        self.assertIn(
            "[typecheck] NOT CHECKED: ERROR: checker killed by signal 11", stderr
        )

    # The stderr summary (UX contract).

    def test_failed_check_prints_counts_and_file_line_col(self):
        report, stderr = self._report_with_stderr(
            [
                _record(
                    "ERROR", "UNRESOLVED_REFERENCE", message="Unresolved reference 'x'."
                )
            ],
            rc=1,
        )
        self.assertEqual(report["exit_code"], 1)
        self.assertEqual(
            stderr.splitlines(),
            [
                "[typecheck] FAILED: 1 error; 1 source files checked",
                "A.kt:3:5: error: UNRESOLVED_REFERENCE: Unresolved reference 'x'.",
                typechecker._SUMMARY_REPORT_HINT,
            ],
        )

    def test_clean_check_prints_nothing(self):
        _report, stderr = self._report_with_stderr([])
        self.assertEqual(stderr, "")

    def test_warning_without_werror_prints_nothing(self):
        report, stderr = self._report_with_stderr(
            [_record("WARNING", "UNUSED_VARIABLE")]
        )
        self.assertEqual(report["exit_code"], 0)
        self.assertEqual(stderr, "")

    def test_summary_lists_errors_not_warnings(self):
        _report, stderr = self._report_with_stderr(
            [
                _record("WARNING", "DEPRECATION", line=1),
                _record("ERROR", "TYPE_MISMATCH", line=2),
            ],
            rc=1,
        )
        self.assertIn("[typecheck] FAILED: 1 error; ", stderr)
        self.assertIn("A.kt:2:5: error: TYPE_MISMATCH: m", stderr)
        self.assertNotIn("DEPRECATION", stderr)

    def test_werror_summary_lists_warnings(self):
        _report, stderr = self._report_with_stderr(
            [_record("WARNING", "UNUSED_VARIABLE")], rc=1, extra=["--werror"]
        )
        self.assertIn("[typecheck] FAILED: 0 errors, 1 warning (-Werror); ", stderr)
        self.assertIn("A.kt:3:5: warning: UNUSED_VARIABLE: m", stderr)

    def test_werror_failure_without_records_says_so(self):
        _report, stderr = self._report_with_stderr([], rc=1, extra=["--werror"])
        self.assertIn("-Werror failed on a warning that has no location", stderr)

    def test_summary_lists_at_most_10_diagnostics(self):
        records = [_record("ERROR", "E", line=i) for i in range(1, 13)]
        _report, stderr = self._report_with_stderr(records, rc=1)
        lines = stderr.splitlines()
        self.assertEqual(
            lines[0], "[typecheck] FAILED: 12 errors; 1 source files checked"
        )
        self.assertEqual(len([ln for ln in lines if ln.startswith("A.kt:")]), 10)
        self.assertIn("... 2 more", lines)

    def test_summary_keeps_the_first_message_line(self):
        _report, stderr = self._report_with_stderr(
            [_record("ERROR", "E", message="first line\nsecond line")], rc=1
        )
        self.assertIn("A.kt:3:5: error: E: first line", stderr)
        self.assertNotIn("second line", stderr)

    def test_timeout_prints_not_checked(self):
        def timeout(cmd, **kwargs):
            raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])

        with mock.patch.object(typechecker.subprocess, "run", timeout):
            _report, stderr = self._run_with_stderr("")
        self.assertEqual(self.last_rc, 2)
        self.assertEqual(
            stderr.splitlines(),
            ["[typecheck] NOT CHECKED: ERROR: type checker timed out after 120s"],
        )

    def test_not_checked_does_not_print_a_fragment_of_cut_output(self):
        def crash(cmd, **kwargs):
            trace = "\n".join(f"\tat a.B.c(B.java:{i})" for i in range(300))
            return subprocess.CompletedProcess(cmd, 3, "", "Boom\n" + trace)

        with mock.patch.object(typechecker.subprocess, "run", crash):
            report, stderr = self._run_with_stderr("")
        self.assertEqual(self.last_rc, 2)
        self.assertEqual(len(report["tool_error"]), typechecker._TOOL_ERROR_MAX_CHARS)
        self.assertEqual(
            stderr.splitlines(),
            [
                "[typecheck] NOT CHECKED: ERROR: missing_report (cli exit 3); "
                "the start of the checker output was cut"
            ],
        )

    def test_long_stderr_preserves_signal_and_exit_prefix_in_summary(self):
        trace = "\n".join(f"\tat a.B.c(B.java:{i})" for i in range(300))

        def oom_with_diags(cmd, **kwargs):
            return subprocess.CompletedProcess(
                cmd,
                -9,
                json.dumps({"diagnostics": [_record("ERROR", "E")]}),
                "Boom\n" + trace,
            )

        with mock.patch.object(typechecker.subprocess, "run", oom_with_diags):
            report, stderr = self._run_with_stderr("")
        self.assertEqual(self.last_rc, 2)
        self.assertLessEqual(
            len(report["tool_error"]), typechecker._TOOL_ERROR_MAX_CHARS
        )
        self.assertTrue(report["tool_error"].startswith("checker killed by signal 9: "))
        self.assertEqual(
            stderr.splitlines(),
            [
                "[typecheck] NOT CHECKED: ERROR: "
                "checker killed by signal 9: ...(truncated)"
            ],
        )

        def ice_with_diags(cmd, **kwargs):
            return subprocess.CompletedProcess(
                cmd,
                2,
                json.dumps({"diagnostics": [_record("ERROR", "E")]}),
                "Boom\n" + trace,
            )

        with mock.patch.object(typechecker.subprocess, "run", ice_with_diags):
            report, stderr = self._run_with_stderr("")
        self.assertEqual(self.last_rc, 2)
        self.assertTrue(report["tool_error"].startswith("checker exited 2: "))
        self.assertEqual(
            stderr.splitlines(),
            ["[typecheck] NOT CHECKED: ERROR: checker exited 2: ...(truncated)"],
        )

        def oom_without_stdout(cmd, **kwargs):
            return subprocess.CompletedProcess(cmd, -9, "", "Boom\n" + trace)

        with mock.patch.object(typechecker.subprocess, "run", oom_without_stdout):
            report, stderr = self._run_with_stderr("")
        self.assertEqual(self.last_rc, 2)
        self.assertTrue(report["tool_error"].startswith("checker killed by signal 9: "))
        self.assertEqual(
            stderr.splitlines(),
            [
                "[typecheck] NOT CHECKED: ERROR: "
                "checker killed by signal 9: ...(truncated)"
            ],
        )

    def test_signal_kill_without_report_and_empty_stderr_names_signal(self):
        def oom_silent(cmd, **kwargs):
            return subprocess.CompletedProcess(cmd, -9, "", "")

        with mock.patch.object(typechecker.subprocess, "run", oom_silent):
            report, stderr = self._run_with_stderr("")
        self.assertEqual(self.last_rc, 2)
        self.assertEqual(report["exit_code"], 2)
        self.assertEqual(report["cli_exit_code"], -9)
        self.assertEqual(report["tool_error"], "checker killed by signal 9: no output")
        self.assertEqual(
            stderr.splitlines(),
            ["[typecheck] NOT CHECKED: ERROR: checker killed by signal 9: no output"],
        )

        # Silent non-zero exit without JSON report also names the exit code.
        report_crash, stderr_crash = self._run_with_stderr("", rc=101)
        self.assertEqual(self.last_rc, 2)
        self.assertEqual(
            report_crash["tool_error"], "checker exited 101 with no output"
        )
        self.assertEqual(
            stderr_crash.splitlines(),
            ["[typecheck] NOT CHECKED: ERROR: checker exited 101 with no output"],
        )

    def test_summary_is_the_same_on_every_run(self):
        # A cached result replays the stderr of the run that produced it, so
        # the summary must not carry run-dependent values such as durations.
        records = [_record("ERROR", "TYPE_MISMATCH")]
        first = self._report_with_stderr(records, rc=1)[1]
        second = self._report_with_stderr(records, rc=1)[1]
        self.assertEqual(first, second)

    # Rule-reported facts.

    def test_rule_facts_are_null_when_the_rule_omits_them(self):
        report = self._report([])
        self.assertSchema(report)
        self.assertIsNone(report["has_processors"])
        self.assertIsNone(report["generated_sources_source"])
        self.assertIsNone(report["telemetry"]["has_processors"])
        self.assertNotIn(
            "generated_sources_source", report["telemetry"]["client_metadata"]
        )

    def test_rule_facts_are_recorded(self):
        for flag, expected in (
            ("--has-processors", True),
            ("--no-has-processors", False),
        ):
            for source in ("typecheck_ksp", "kotlincd", "none", "degraded"):
                report = self._report(
                    [], extra=[flag, "--generated-sources-source", source]
                )
                self.assertIs(report["has_processors"], expected)
                self.assertEqual(report["generated_sources_source"], source)
                self.assertIs(report["telemetry"]["has_processors"], expected)
                self.assertEqual(
                    report["telemetry"]["client_metadata"]["generated_sources_source"],
                    source,
                )

    def test_unknown_generated_sources_source_is_a_crash_report(self):
        report, stderr = self._run_with_stderr(
            "", extra=["--generated-sources-source", "bogus"]
        )
        self.assertEqual(self.last_rc, 2)
        self.assertSchema(report)
        self.assertEqual(report["exit_code"], 2)
        self.assertIn("argument parsing failed", report["tool_error"])
        self.assertEqual(report["telemetry"]["outcome"], "bad_args")
        self.assertIn("[typecheck] NOT CHECKED: ERROR: wrapper crash", stderr)

    # The telemetry row.

    def test_telemetry_row_of_a_failed_check(self):
        report = self._report(
            [_record("ERROR", "TYPE_MISMATCH")],
            rc=1,
            extra=["--has-processors", "--generated-sources-source", "kotlincd"],
        )
        row = report["telemetry"]
        self.assertEqual(row["surface"], "buck_typecheck")
        self.assertEqual(row["outcome"], "type_error")
        self.assertEqual(row["tool_error_category"], "none")
        self.assertIsNone(row["tool_error_message"])
        self.assertEqual(row["exit_code"], 1)
        self.assertEqual(row["cli_exit_code"], 1)
        self.assertEqual(row["language_version"], "2.4")
        self.assertEqual(row["kt_file_count"], 1)
        self.assertEqual(row["java_file_count"], 0)
        self.assertEqual(row["checked_file_count"], 1)
        self.assertEqual(row["classpath_jar_count"], 1)
        self.assertEqual(row["plugin_count"], 0)
        self.assertEqual(row["friend_count"], 0)
        self.assertIsInstance(row["typecheck_ms"], int)
        self.assertEqual(row["diagnostics"], report["diagnostics"])
        self.assertEqual(row["client_metadata"]["plugins_unchecked"], "false")

    def test_telemetry_outcomes(self):
        def timeout(cmd, **kwargs):
            raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])

        with mock.patch.object(typechecker.subprocess, "run", timeout):
            row = self._run("")["telemetry"]
        self.assertEqual(
            (row["outcome"], row["tool_error_category"]), ("timeout", "timeout")
        )
        self.assertEqual(row["tool_error_message"], "type checker timed out after 120s")
        cases = (
            (([], 0, ()), ("pass", "none")),
            (([_record("WARNING", "W")], 1, ("--werror",)), ("werror", "none")),
            (([_record("WARNING", "W")], 1, ()), ("unexpected_error", "cli")),
        )
        for (records, rc, extra), expected in cases:
            row = self._report(records, rc, extra)["telemetry"]
            self.assertEqual((row["outcome"], row["tool_error_category"]), expected)
        row = self._run("", rc=101)["telemetry"]
        self.assertEqual(
            (row["outcome"], row["tool_error_category"]), ("missing_report", "cli")
        )
        row = self._run("not json", rc=1)["telemetry"]
        self.assertEqual(
            (row["outcome"], row["tool_error_category"]),
            ("non_json_output", "parse_output"),
        )
        row = self._run("", extra=["--jdk-required"])["telemetry"]
        self.assertEqual(
            (row["outcome"], row["tool_error_category"]), ("jdk_unavailable", "jdk")
        )

    def test_telemetry_of_a_target_without_sources(self):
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
        row = json.loads(self.output.read_text())["telemetry"]
        self.assertEqual((row["outcome"], row["kt_file_count"]), ("empty_sources", 0))

    def test_telemetry_caps_diagnostics_and_messages(self):
        records = [
            _record("ERROR", "E", line=i, message="x" * 900) for i in range(1, 61)
        ]
        report = self._report(records, rc=1)
        self.assertEqual(len(report["diagnostics"]), 60)
        row = report["telemetry"]
        self.assertEqual(len(row["diagnostics"]), 50)
        self.assertEqual(len(row["diagnostics"][0]["message"]), 500)
        self.assertEqual(len(report["diagnostics"][0]["message"]), 900)

    def test_telemetry_folds_the_cli_phase_timings(self):
        (self.dir / "phase").write_text(
            json.dumps(
                {
                    "classpath_load_ms": 11,
                    "raw_fir_ms": 22,
                    "resolve_ms": 33,
                    "checkers_ms": 44,
                    "rokoko_version": "0.1.0",
                }
            )
        )
        row = self._report([])["telemetry"]
        self.assertEqual(
            [
                row["classpath_load_ms"],
                row["raw_fir_ms"],
                row["resolve_ms"],
                row["checkers_ms"],
            ],
            [11, 22, 33, 44],
        )
        self.assertEqual(row["rokoko_version"], "0.1.0")
        # The handoff file lives in the action's temporary directory, never
        # next to the declared output.
        phase_out = pathlib.Path((self.dir / "phase_out").read_text())
        self.assertEqual(phase_out.name, "phase.json")
        self.assertNotEqual(phase_out.parent, self.output.parent)
        self.assertFalse(phase_out.exists())

    def test_telemetry_ignores_phase_values_that_are_not_integers(self):
        (self.dir / "phase").write_text(
            json.dumps({"resolve_ms": True, "checkers_ms": "7", "rokoko_version": 1})
        )
        row = self._report([])["telemetry"]
        self.assertNotIn("resolve_ms", row)
        self.assertNotIn("checkers_ms", row)
        self.assertNotIn("rokoko_version", row)

    def test_telemetry_without_phase_timings_has_no_phase_fields(self):
        row = self._report([])["telemetry"]
        for field in ("classpath_load_ms", "raw_fir_ms", "resolve_ms", "checkers_ms"):
            self.assertNotIn(field, row)

    def test_report_records_kotlin_plugins_list(self):
        report = self._report(
            [],
            extra=[
                "--plugins",
                "--kotlin-plugin",
                "compose-compiler-plugin.jar",
                "--kotlin-plugin",
                "kotlinx-serialization-compiler-plugin.jar",
            ],
        )
        self.assertSchema(report)
        self.assertEqual(
            report["kotlin_plugins"],
            [
                "compose-compiler-plugin.jar",
                "kotlinx-serialization-compiler-plugin.jar",
            ],
        )
        row = report["telemetry"]
        self.assertEqual(row["plugin_count"], 2)
        self.assertEqual(
            row["client_metadata"]["kotlin_plugins"],
            "compose-compiler-plugin.jar,kotlinx-serialization-compiler-plugin.jar",
        )

    def test_kosabi_applicability_classpath_file_non_empty(self):
        kosabi_cp = self.dir / "kosabi_cp"
        kosabi_cp.write_text("abi1.jar:abi2.jar\n")
        captured = {}

        def fake_run(cmd, **kwargs):
            captured["argfile"] = pathlib.Path(cmd[-1][1:]).read_text().splitlines()
            return subprocess.CompletedProcess(cmd, 0, '{"diagnostics":[]}', "")

        with mock.patch.object(typechecker.subprocess, "run", fake_run):
            report = self._run(
                "",
                extra=[
                    "--kotlin-plugin",
                    "applicability.jar",
                    "--kosabi-applicability-classpath-file",
                    str(kosabi_cp),
                ],
            )
        self.assertEqual(report["exit_code"], 0)
        lines = captured["argfile"]
        self.assertIn("-Xplugin=applicability.jar", lines)
        idx = lines.index("-P")
        self.assertEqual(
            lines[idx + 1],
            "plugin:com.facebook.kotlin.compilerplugins.kosabiapplicability:"
            "source-only-abi-classpath=abi1.jar:abi2.jar",
        )

    def test_kosabi_applicability_classpath_file_empty_still_passes_option(self):
        kosabi_cp = self.dir / "kosabi_cp_empty"
        kosabi_cp.write_text("  \n")
        captured = {}

        def fake_run(cmd, **kwargs):
            captured["argfile"] = pathlib.Path(cmd[-1][1:]).read_text().splitlines()
            return subprocess.CompletedProcess(cmd, 0, '{"diagnostics":[]}', "")

        with mock.patch.object(typechecker.subprocess, "run", fake_run):
            report = self._run(
                "",
                extra=[
                    "--kotlin-plugin",
                    "applicability.jar",
                    "--kosabi-applicability-classpath-file",
                    str(kosabi_cp),
                ],
            )
        self.assertEqual(report["exit_code"], 0)
        lines = captured["argfile"]
        idx = lines.index("-P")
        self.assertEqual(
            lines[idx + 1],
            "plugin:com.facebook.kotlin.compilerplugins.kosabiapplicability:"
            "source-only-abi-classpath=",
        )

    def test_kosabi_applicability_classpath_file_omitted_writes_no_plugin_option(self):
        captured = {}

        def fake_run(cmd, **kwargs):
            captured["argfile"] = pathlib.Path(cmd[-1][1:]).read_text()
            return subprocess.CompletedProcess(cmd, 0, '{"diagnostics":[]}', "")

        with mock.patch.object(typechecker.subprocess, "run", fake_run):
            report = self._run("")
        self.assertEqual(report["exit_code"], 0)
        self.assertNotIn("kosabiapplicability", captured["argfile"])

    def test_kosabi_applicability_classpath_file_whitespace_is_crash_report(self):
        kosabi_cp = self.dir / "kosabi_cp_space"
        kosabi_cp.write_text("abi1.jar:bad path.jar")
        report = self._run(
            "",
            extra=["--kosabi-applicability-classpath-file", str(kosabi_cp)],
        )
        self.assertEqual(self.last_rc, 2)
        self.assertEqual(report["exit_code"], 2)
        self.assertIn("argfile argument contains whitespace", report["tool_error"])

    def test_kosabi_applicability_unchecked_recorded_in_report(self):
        def fake_run(cmd, **kwargs):
            return subprocess.CompletedProcess(cmd, 0, '{"diagnostics":[]}', "")

        with mock.patch.object(typechecker.subprocess, "run", fake_run):
            report = self._run("", extra=["--kosabi-applicability-unchecked"])
        self.assertEqual(report["exit_code"], 0)
        self.assertTrue(report["plugins_unchecked"])
        self.assertTrue(report["kosabi_applicability_unchecked"])
