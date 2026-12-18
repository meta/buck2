# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""typechecker.py — run the typechecker as a kotlin_library sub-target action.

Reads the compiling classpath from a file, unzips kotlinc-style source
archives (.src.zip, -sources.jar), checks every .kt source with the
typechecker CLI (`check --format=json`), and forwards .java sources as
declaration stubs (their top-level types resolve imports; they are never
checked).

Result contract:
- The report (`--output`) is the result. It records the check exit code
  (0 clean, 1 type errors or -Werror, 2 tool error / not checked) plus the
  facts that let readers tell not-checked from clean.
- Deterministic verdicts (report exit code 0 or 1) exit 0, so Buck materializes
  the report and can cache and reuse the result in the Action Cache.
- Transient or operational tool errors (report exit code 2: timeout, exec
  failure, missing required JDK, malformed/non-JSON output, ICE/panic/signal
  kill, bad args, or wrapper crash) write the report, print a concise
  `[typecheck] NOT CHECKED: ERROR: ...` line to stderr, and exit 2 so Buck
  fails the action and never uploads the failure to the Action Cache.
- When the check fails with diagnostics (report exit code 1), the action prints
  a short summary to stderr: the counts and the first blocking diagnostics as
  `file:line:col: severity: CODE: message`. A clean check prints nothing. The
  summary is a pure function of the report, so a cached result replays the same
  text.
- The report's `telemetry` object holds one telemetry row for this action in
  the field names of the rokoko telemetry wrapper payload. The action only
  writes it: it makes no network call and reads no host or user state. The
  process that reads the report (for example rokoko-check) ships the row.
"""

import argparse
import json
import os
import pathlib
import subprocess
import sys
import time
import zipfile
from tempfile import TemporaryDirectory


_DEFAULT_TIMEOUT_S = 120

# Where the generated sources that the action checks come from, as the rule
# reports it with --generated-sources-source: the typecheck_ksp action, the
# kotlincd jar action, no generated sources, or a degraded source (the rule
# could not supply the real generated sources). Omitted: the rule does not
# say, and the report records null.
_GENERATED_SOURCES_SOURCES = ("typecheck_ksp", "kotlincd", "none", "degraded")

# The summary lists at most this many blocking diagnostics.
# `tool_error` keeps the tail of a longer message, up to this many characters.
_TOOL_ERROR_MAX_CHARS = 2000
_SUMMARY_MAX_DIAGNOSTICS = 10
_SUMMARY_MAX_MESSAGE_CHARS = 300
# The action cannot print the report's final path: Buck can write the output
# under a placeholder path and move it afterwards.
_SUMMARY_REPORT_HINT = (
    "[typecheck] all diagnostics: typecheck_report.json "
    "(buck2 build --show-full-output prints its path)"
)

# Limits of the telemetry row; the rokoko telemetry crate applies the same
# limits to the rows that it ships.
_TELEMETRY_MAX_DIAGNOSTICS = 50
_TELEMETRY_MAX_MESSAGE_CHARS = 500
_TELEMETRY_PHASE_FIELDS = (
    "classpath_load_ms",
    "raw_fir_ms",
    "resolve_ms",
    "checkers_ms",
)


def _parse_args():
    p = argparse.ArgumentParser()
    p.add_argument("--typechecker-binary", required=True, help="typechecker CLI binary")
    p.add_argument(
        "--classpath-file", required=True, help="file with the -classpath value"
    )
    p.add_argument(
        "--kosabi-applicability-classpath-file",
        default=None,
        help="file with the reduced source-only ABI classpath for Kosabi applicability",
    )
    p.add_argument(
        "--srcs", nargs="*", default=[], help=".kt files and source archives"
    )
    p.add_argument(
        "--generated",
        action="append",
        default=None,
        help="generated-sources dir (repeatable)",
    )
    p.add_argument("--output", required=True, help="report output path")
    p.add_argument(
        "--werror",
        action="store_true",
        help="escalate warnings to exit 1 (also forwarded to the checker)",
    )
    p.add_argument(
        "--nowarn",
        action="store_true",
        help="suppress the werror escalation (also forwarded to the checker)",
    )
    p.add_argument(
        "--warning-level",
        action="append",
        default=[],
        help="NAME:LEVEL, forwarded as -Xwarning-level (repeatable)",
    )
    p.add_argument(
        "--kotlinc-arg",
        action="append",
        default=[],
        help="kotlinc argument, forwarded to the checker in the given order (repeatable)",
    )
    p.add_argument(
        "--plugins", action="store_true", help="target uses compiler plugins"
    )
    p.add_argument(
        "--kosabi-applicability-unchecked",
        action="store_true",
        help="Kosabi applicability was skipped for this source_only target (e.g. processor target)",
    )
    p.add_argument(
        "--kotlin-plugin",
        action="append",
        default=[],
        help="compiler plugin jar, forwarded as -Xplugin= (repeatable)",
    )
    p.add_argument(
        "--friend-path",
        action="append",
        default=[],
        help="friend module jar, forwarded in -Xfriend-paths= (repeatable)",
    )
    p.add_argument(
        "--java-sources-skipped",
        type=int,
        default=0,
        help="count of skipped .java sources (mixed targets)",
    )
    p.add_argument(
        "--language-version",
        default=None,
        help="forwarded as -language-version (selects the CLI version profile)",
    )
    p.add_argument(
        "--jdk-base",
        default=None,
        help="hermetic java.base jar, forwarded as -jdk-home",
    )
    p.add_argument(
        "--jdk-required",
        action="store_true",
        help="fail loud (target unchecked) when --jdk-base is missing",
    )
    p.add_argument(
        "--timeout",
        type=int,
        default=_DEFAULT_TIMEOUT_S,
        help="typechecker CLI timeout in seconds",
    )
    p.add_argument(
        "--has-processors",
        action=argparse.BooleanOptionalAction,
        default=None,
        help="the target runs annotation processors (recorded; omitted: null)",
    )
    p.add_argument(
        "--generated-sources-source",
        choices=_GENERATED_SOURCES_SOURCES,
        default=None,
        help="origin of the --generated dirs (recorded; omitted: null)",
    )
    return p.parse_args()


# Archive suffixes mirror the bzl-side filter (zip_srcs in
# _typecheck_subtarget): keep both lists in sync.
_ARCHIVE_SUFFIXES = (".src.zip", "-sources.jar")


def _collect_sources(srcs, generated_dirs, tmp):
    out = []
    for i, s in enumerate(srcs):
        if s.endswith(_ARCHIVE_SUFFIXES):
            # Per-archive index (not len(out)): an archive yielding no .kt
            # must not collide with the next archive's destination.
            dest = f"{tmp}/{i}"
            with zipfile.ZipFile(s) as z:
                z.extractall(dest)
            out.extend(
                str(p)
                for p in sorted(pathlib.Path(dest).rglob("*"))
                if p.name.endswith((".kt", ".java"))
            )
        elif s.endswith(".kt") or s.endswith(".java"):
            # .java rides along for declaration stubs (the CLI scans
            # top-level types for import resolution; it never checks them).
            out.append(s)
    for generated in generated_dirs or []:
        out.extend(str(p) for p in sorted(pathlib.Path(generated).rglob("*.kt")))
        out.extend(str(p) for p in sorted(pathlib.Path(generated).rglob("*.java")))
    return out


# The CLI invocation of a report that ran the checker; reports that ran no
# checker (no sources, no JDK, wrapper crash) carry no command_mode.
_COMMAND_MODE = "check_json"


def _record_field(record, key, typ):
    value = record[key]
    if type(value) is not typ:
        raise ValueError(f"record field {key!r} is {value!r}")
    return value


def _parse_check_json(stdout, returncode):
    # `check --format=json` prints one object, also when it finds nothing:
    # {"diagnostics": [{"file", "line", "column", "severity", "code", "message"}]}.
    # Report records keep the `col` key, so readers of
    # file/line/col/severity/code see the same fields as before. Returns None
    # for empty stdout after a nonzero exit (a crash before the report);
    # raises ValueError for any other output that is not such a report.
    if not stdout.strip() and returncode != 0:
        return None
    parsed = json.loads(stdout)
    records = parsed.get("diagnostics") if isinstance(parsed, dict) else None
    if not isinstance(records, list):
        raise ValueError("no diagnostics list")
    return [
        {
            "file": _record_field(r, "file", str),
            "line": _record_field(r, "line", int),
            "col": _record_field(r, "column", int),
            "severity": _record_field(r, "severity", str),
            "code": _record_field(r, "code", str),
            "message": _record_field(r, "message", str),
        }
        for r in records
    ]


def _tool_error(prefix, stderr):
    detail = stderr.strip() or "no output"
    budget = _TOOL_ERROR_MAX_CHARS - len(prefix) - 2
    if budget <= 0:
        return prefix[:_TOOL_ERROR_MAX_CHARS]
    if len(detail) > budget:
        marker = "...(truncated)\n"
        if budget > len(marker):
            detail = marker + detail[-(budget - len(marker)) :]
        else:
            detail = detail[-budget:]
    return f"{prefix}: {detail}"


def _classify_exit(returncode, stderr, diagnostics, werror):
    # Derive the report exit code from the checker result: 1 when error
    # diagnostics (or werror-escalated warnings) were recorded, or when a
    # reported check failed its -Werror check on warnings that are not
    # records (argument warnings); 2 when the checker failed otherwise, else
    # 0. -nowarn does not hide warnings from -Werror (kotlinc 2.4.21
    # CLICompiler.kt:139). `diagnostics` is None when the checker wrote no
    # report.
    # Severity vocabulary is ERROR/WARNING/INFO; compare case-insensitively
    # so a non-uppercase emitter cannot slip an error past as exit 0.
    if returncode < 0:
        return 2, _tool_error(f"checker killed by signal {-returncode}", stderr)
    if diagnostics is None:
        if not stderr.strip():
            return 2, f"checker exited {returncode} with no output"
        return 2, stderr.strip()[-_TOOL_ERROR_MAX_CHARS:]
    if returncode not in (0, 1):
        return 2, _tool_error(f"checker exited {returncode}", stderr)
    has_error = any(d["severity"].upper() == "ERROR" for d in diagnostics)
    has_warning = any(d["severity"].upper() == "WARNING" for d in diagnostics)
    if has_error or (werror and has_warning) or (werror and returncode == 1):
        return 1, None
    if returncode != 0:
        return 2, _tool_error(
            f"checker exited {returncode} with no error diagnostics", stderr
        )
    return 0, None


def _run(args, t0):  # noqa: C901
    with open(args.classpath_file) as f:
        classpath = f.read().strip()
    kosabi_cp = None
    if args.kosabi_applicability_classpath_file is not None:
        with open(args.kosabi_applicability_classpath_file) as f:
            kosabi_cp = f.read().strip()
    with TemporaryDirectory(prefix="typechecker_") as tmp:
        sources = _collect_sources(args.srcs, args.generated, tmp)
        if not sources:
            # Nothing to check (e.g. a java-only target): report clean with
            # zero sources rather than invoking the CLI with no inputs
            # (which it rejects, producing a bogus tool_error).
            _write_report(
                args.output,
                {
                    "exit_code": 0,
                    "cli_exit_code": None,
                    "plugins_unchecked": args.plugins,
                    "werror": args.werror,
                    "nowarn": args.nowarn,
                    "language_version": args.language_version,
                    "java_sources_skipped": args.java_sources_skipped,
                    "sources_checked": 0,
                    "duration_s": round(time.time() - t0, 2),
                    "diagnostics": [],
                },
                args,
                outcome="empty_sources",
                category="none",
            )
            return 0
        # All CLI args go through an argfile: fleet classpaths exceed the
        # 128KB single-argument OS limit.
        #
        # Argfile contract (the CLI splits on ASCII whitespace with no quote
        # handling): fail loud on a whitespace-bearing path instead of
        # silently checking nonexistent split tokens.
        if args.jdk_required and not args.jdk_base:
            _write_crash_report(
                args.output,
                "JDK unavailable; target unchecked",
                round(time.time() - t0, 2),
                args,
                outcome="jdk_unavailable",
                category="jdk",
            )
            return 2
        arg_paths = [classpath] if classpath else []
        if kosabi_cp:
            arg_paths.append(kosabi_cp)
        if args.jdk_base:
            arg_paths.append(args.jdk_base)
        arg_paths += args.kotlin_plugin + args.friend_path
        for p in arg_paths + sources + args.kotlinc_arg:
            if any(c in " \t\n\r\x0b\x0c" for c in p):
                raise ValueError(f"argfile argument contains whitespace: {p!r}")
        argfile = tmp + "/args.txt"
        with open(argfile, "w") as f:
            if classpath:
                f.write("-classpath\n" + classpath + "\n")
            if args.jdk_base:
                f.write("-jdk-home\n" + args.jdk_base + "\n")
            if args.werror:
                f.write("-Werror\n")
            for level in args.warning_level:
                f.write("-Xwarning-level=" + level + "\n")
            for plugin in args.kotlin_plugin:
                f.write("-Xplugin=" + plugin + "\n")
            if kosabi_cp is not None:
                f.write(
                    "-P\n"
                    "plugin:com.facebook.kotlin.compilerplugins.kosabiapplicability:"
                    "source-only-abi-classpath=" + kosabi_cp + "\n"
                )
            if args.friend_path:
                f.write("-Xfriend-paths=" + ",".join(args.friend_path) + "\n")
            if args.nowarn:
                f.write("-nowarn\n")
            if args.language_version:
                f.write("-language-version\n" + args.language_version + "\n")
            for kotlinc_arg in args.kotlinc_arg:
                f.write(kotlinc_arg + "\n")
            f.write("\n".join(sources))
        if args.timeout <= 0:
            raise ValueError(f"--timeout must be positive, got {args.timeout}")
        # The report is the record of this run: the CLI logs no telemetry of
        # its own here. It only writes its phase timings to a file in this
        # action's temporary directory, for the report's telemetry row.
        phase_out = tmp + "/phase.json"
        env = dict(
            os.environ,
            ROKOKO_TELEMETRY_PARENT="buck_typecheck",
            ROKOKO_TELEMETRY_PHASE_OUT=phase_out,
        )
        try:
            proc = subprocess.run(
                [args.typechecker_binary, "check", "--format=json", "@" + argfile],
                capture_output=True,
                text=True,
                timeout=args.timeout,
                env=env,
            )
            cli_exit_code = proc.returncode
            try:
                diagnostics = _parse_check_json(proc.stdout, proc.returncode)
            except (ValueError, KeyError, TypeError) as e:
                diagnostics = []
                exit_code = 2
                tool_error = _tool_error(
                    f"checker exited {proc.returncode} without a JSON report ({e!r})",
                    proc.stderr,
                )
                outcome, category = "non_json_output", "parse_output"
            else:
                outcome, category = _outcome(diagnostics, proc.returncode, args.werror)
                exit_code, tool_error = _classify_exit(
                    proc.returncode, proc.stderr, diagnostics, args.werror
                )
                diagnostics = diagnostics or []
        except subprocess.TimeoutExpired:
            cli_exit_code = None
            exit_code = 2
            diagnostics = []
            tool_error = f"type checker timed out after {args.timeout}s"
            outcome, category = "timeout", "timeout"
        report = {
            "exit_code": exit_code,
            "cli_exit_code": cli_exit_code,
            "plugins_unchecked": args.plugins or args.kosabi_applicability_unchecked,
            "werror": args.werror,
            "nowarn": args.nowarn,
            "language_version": args.language_version,
            "java_sources_skipped": args.java_sources_skipped,
            "sources_checked": len(sources),
            "duration_s": round(time.time() - t0, 2),
            "diagnostics": diagnostics,
            "command_mode": _COMMAND_MODE,
        }
        if args.kosabi_applicability_unchecked:
            report["kosabi_applicability_unchecked"] = True
        if tool_error:
            report["tool_error"] = tool_error
        _write_report(
            args.output,
            report,
            args,
            outcome=outcome,
            category=category,
            sources=sources,
            classpath=classpath,
            phases=_read_phases(phase_out),
        )
        return 0 if exit_code in (0, 1) else 2


def _outcome(diagnostics, returncode, werror):
    # The telemetry outcome and tool_error_category of a check that ran, in
    # the vocabulary of the rokoko telemetry rows. `diagnostics` is None when
    # the checker wrote no report. Mirrors _classify_exit.
    if diagnostics is None:
        return "missing_report", "cli"
    if returncode not in (0, 1):
        return "unexpected_error", "cli"
    if any(d["severity"].upper() == "ERROR" for d in diagnostics):
        return "type_error", "none"
    has_warning = any(d["severity"].upper() == "WARNING" for d in diagnostics)
    if (werror and has_warning) or (werror and returncode == 1):
        return "werror", "none"
    if returncode != 0:
        return "unexpected_error", "cli"
    return "pass", "none"


def _read_phases(path):
    # The CLI's phase-timing handoff, or {} when it wrote none (a crash, a
    # timeout, or a CLI built without telemetry).
    try:
        with open(path) as f:
            parsed = json.load(f)
    except (OSError, ValueError):
        return {}
    return parsed if isinstance(parsed, dict) else {}


def _blocking(report):
    # The diagnostics that make the report fail: errors, plus warnings under
    # -Werror.
    severities = ("ERROR", "WARNING") if report["werror"] else ("ERROR",)
    return [d for d in report["diagnostics"] if d["severity"].upper() in severities]


def _telemetry_row(report, args, outcome, category, sources, classpath, phases):
    # One telemetry row in the field names of the rokoko telemetry wrapper
    # payload. Every value comes from this action's inputs and results.
    diagnostics = [
        dict(d, message=(d.get("message") or "")[:_TELEMETRY_MAX_MESSAGE_CHARS])
        for d in report["diagnostics"][:_TELEMETRY_MAX_DIAGNOSTICS]
    ]
    row = {
        "surface": "buck_typecheck",
        "language_version": report["language_version"],
        "werror": report["werror"],
        "nowarn": report["nowarn"],
        "has_processors": report["has_processors"],
        "kt_file_count": sum(1 for s in sources if s.endswith(".kt")),
        "java_file_count": sum(1 for s in sources if s.endswith(".java")),
        "checked_file_count": report["sources_checked"],
        "classpath_jar_count": len([e for e in classpath.split(os.pathsep) if e]),
        "plugin_count": len(args.kotlin_plugin) if args else 0,
        "friend_count": len(args.friend_path) if args else 0,
        "exit_code": report["exit_code"],
        "cli_exit_code": report["cli_exit_code"],
        "outcome": outcome,
        "tool_error_category": category,
        "tool_error_message": report.get("tool_error"),
        "typecheck_ms": int(round(report["duration_s"] * 1000)),
        "diagnostics": diagnostics,
        "client_metadata": {
            "plugins_unchecked": str(report["plugins_unchecked"]).lower(),
        },
    }
    if report["generated_sources_source"] is not None:
        row["client_metadata"]["generated_sources_source"] = report[
            "generated_sources_source"
        ]
    if args and args.kotlin_plugin:
        row["client_metadata"]["kotlin_plugins"] = ",".join(args.kotlin_plugin)
    for field in _TELEMETRY_PHASE_FIELDS:
        if type(phases.get(field)) is int:
            row[field] = phases[field]
    if isinstance(phases.get("rokoko_version"), str):
        row["rokoko_version"] = phases["rokoko_version"]
    return row


def _summary_lines(report):
    # The stderr summary of a report that failed (exit 1) or did not check
    # (exit 2). A clean report has no summary.
    if report["exit_code"] == 0:
        return []
    if report["exit_code"] != 1:
        reason = (report.get("tool_error") or "unknown error").strip()
        first = reason.splitlines()[0] if reason else "unknown error"
        if len(reason) >= _TOOL_ERROR_MAX_CHARS and not reason.startswith(
            ("checker ", "wrapper crash:")
        ):
            # The start of a cut raw-stderr message is a fragment, not the reason.
            outcome = report.get("telemetry", {}).get("outcome", "unknown")
            cli_rc = report.get("cli_exit_code")
            if isinstance(cli_rc, int) and cli_rc < 0:
                first = f"{outcome} (signal {-cli_rc}); the start of the checker output was cut"
            elif isinstance(cli_rc, int):
                first = f"{outcome} (cli exit {cli_rc}); the start of the checker output was cut"
            else:
                first = f"{outcome}; the start of the checker output was cut"
        return [
            f"[typecheck] NOT CHECKED: ERROR: {first[:_SUMMARY_MAX_MESSAGE_CHARS]}",
        ]
    blocking = _blocking(report)
    errors = sum(1 for d in blocking if d["severity"].upper() == "ERROR")
    warnings = len(blocking) - errors
    counts = f"{errors} error{'' if errors == 1 else 's'}"
    if warnings:
        counts += f", {warnings} warning{'' if warnings == 1 else 's'} (-Werror)"
    if not blocking:
        counts = "-Werror failed on a warning that has no location"
    lines = [
        f"[typecheck] FAILED: {counts}; "
        f"{report['sources_checked']} source files checked"
    ]
    for d in blocking[:_SUMMARY_MAX_DIAGNOSTICS]:
        message = (d.get("message") or "").strip().splitlines()
        message = message[0][:_SUMMARY_MAX_MESSAGE_CHARS] if message else ""
        lines.append(
            f"{d['file']}:{d['line']}:{d['col']}: {d['severity'].lower()}: "
            f"{d['code']}: {message}"
        )
    if len(blocking) > _SUMMARY_MAX_DIAGNOSTICS:
        lines.append(f"... {len(blocking) - _SUMMARY_MAX_DIAGNOSTICS} more")
    lines.append(_SUMMARY_REPORT_HINT)
    return lines


def _write_report(
    output,
    report,
    args,
    outcome,
    category,
    sources=(),
    classpath="",
    phases=None,
):
    # Adds the rule-reported facts and the telemetry row, writes the report,
    # then prints the summary of a failed report to stderr.
    report["has_processors"] = args.has_processors if args else None
    report["generated_sources_source"] = args.generated_sources_source if args else None
    report["kotlin_plugins"] = list(args.kotlin_plugin) if args else []
    report["telemetry"] = _telemetry_row(
        report, args, outcome, category, sources, classpath, phases or {}
    )
    with open(output, "w") as f:
        json.dump(report, f)
    for line in _summary_lines(report):
        print(line, file=sys.stderr)


def _write_crash_report(
    output,
    tool_error,
    duration_s,
    args=None,
    outcome="wrapper_crash",
    category="wrapper",
):
    report = {
        "exit_code": 2,
        "cli_exit_code": None,
        "plugins_unchecked": args.plugins if args else False,
        "werror": args.werror if args else False,
        "nowarn": args.nowarn if args else False,
        "language_version": args.language_version if args else None,
        "java_sources_skipped": args.java_sources_skipped if args else 0,
        # Crash reports check nothing, so the count is always 0 (even
        # when sources were already collected before the crash).
        "sources_checked": 0,
        "duration_s": duration_s,
        "diagnostics": [],
        "tool_error": tool_error,
    }
    try:
        _write_report(output, report, args, outcome=outcome, category=category)
    except OSError:
        # Output path itself is unwritable: still surface the diagnostic on
        # stderr so callers see the failure reason and we exit 2 cleanly.
        for line in _summary_lines(report):
            print(line, file=sys.stderr)


def _output_from_argv(argv):
    # Best-effort --output recovery when argparse itself fails: the bzl
    # always passes a literal `--output <path>` pair.
    for i, a in enumerate(argv):
        if a == "--output" and i + 1 < len(argv):
            return argv[i + 1]
    return None


def main():
    t0 = time.time()
    try:
        args = _parse_args()
    except SystemExit as e:
        if e.code == 0:
            return 0
        # argparse failure (e.g. a value starting with `-`): recover --output
        # from argv to record the crash report before exiting 2 (uncacheable);
        # without --output, re-raise so a broken bzl invocation fails loud.
        output = _output_from_argv(sys.argv)
        if output is None:
            raise
        _write_crash_report(
            output,
            f"wrapper crash: argument parsing failed (exit {e.code})",
            round(time.time() - t0, 2),
            outcome="bad_args",
            category="args",
        )
        return 2
    try:
        return _run(args, t0)
    except Exception as e:
        _write_crash_report(
            args.output,
            _tool_error("wrapper crash", repr(e)),
            round(time.time() - t0, 2),
            args,
        )
        return 2


if __name__ == "__main__":
    sys.exit(main())
