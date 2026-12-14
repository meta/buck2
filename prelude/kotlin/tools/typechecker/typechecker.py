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
checked). Shadow mode: always exits 0. The report records the real exit code
plus some additional information so the dashboard distinguishes not-checked
from clean.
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


def _parse_args():
    p = argparse.ArgumentParser()
    p.add_argument("--typechecker-binary", required=True, help="typechecker CLI binary")
    p.add_argument(
        "--classpath-file", required=True, help="file with the -classpath value"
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
    if diagnostics is None:
        return 2, (stderr.strip() or "no output")[-2000:]
    has_error = any(d["severity"].upper() == "ERROR" for d in diagnostics)
    has_warning = any(d["severity"].upper() == "WARNING" for d in diagnostics)
    if has_error or (werror and has_warning) or (werror and returncode == 1):
        return 1, None
    if returncode != 0:
        msg = f"checker exited {returncode} with no error diagnostics: {stderr.strip() or 'no output'}"
        return 2, msg[-2000:]
    return 0, None


def _run(args, t0):  # noqa: C901
    with open(args.classpath_file) as f:
        classpath = f.read().strip()
    with TemporaryDirectory(prefix="typechecker_") as tmp:
        sources = _collect_sources(args.srcs, args.generated, tmp)
        if not sources:
            # Nothing to check (e.g. a java-only target): report clean with
            # zero sources rather than invoking the CLI with no inputs
            # (which it rejects, producing a bogus tool_error).
            with open(args.output, "w") as f:
                json.dump(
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
                    f,
                )
            return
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
                plugins=args.plugins,
                werror=args.werror,
                nowarn=args.nowarn,
                language_version=args.language_version,
                java_sources_skipped=args.java_sources_skipped,
            )
            return
        arg_paths = [classpath] if classpath else []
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
        # its own here.
        env = dict(os.environ, ROKOKO_TELEMETRY_PARENT="buck_typecheck")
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
                msg = f"checker exited {proc.returncode} without a JSON report ({e!r}): {proc.stderr.strip() or 'no output'}"
                tool_error = msg[-2000:]
            else:
                exit_code, tool_error = _classify_exit(
                    proc.returncode, proc.stderr, diagnostics, args.werror
                )
                diagnostics = diagnostics or []
        except subprocess.TimeoutExpired:
            cli_exit_code = None
            exit_code = 2
            diagnostics = []
            tool_error = f"type checker timed out after {args.timeout}s"
        report = {
            "exit_code": exit_code,
            "cli_exit_code": cli_exit_code,
            "plugins_unchecked": args.plugins,
            "werror": args.werror,
            "nowarn": args.nowarn,
            "language_version": args.language_version,
            "java_sources_skipped": args.java_sources_skipped,
            "sources_checked": len(sources),
            "duration_s": round(time.time() - t0, 2),
            "diagnostics": diagnostics,
            "command_mode": _COMMAND_MODE,
        }
        if tool_error:
            report["tool_error"] = tool_error
        with open(args.output, "w") as f:
            json.dump(report, f)


def _write_crash_report(
    output,
    tool_error,
    duration_s,
    plugins=False,
    werror=False,
    nowarn=False,
    language_version=None,
    java_sources_skipped=0,
):
    with open(output, "w") as f:
        json.dump(
            {
                "exit_code": 2,
                "cli_exit_code": None,
                "plugins_unchecked": plugins,
                "werror": werror,
                "nowarn": nowarn,
                "language_version": language_version,
                "java_sources_skipped": java_sources_skipped,
                # Crash reports check nothing, so the count is always 0 (even
                # when sources were already collected before the crash).
                "sources_checked": 0,
                "duration_s": duration_s,
                "diagnostics": [],
                "tool_error": tool_error,
            },
            f,
        )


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
        # argparse failure (e.g. a value starting with `-`): no args were
        # parsed, but the action must still succeed. Recover --output from
        # argv; without it there is nowhere to write, so re-raise (a broken
        # bzl invocation must fail loud).
        output = _output_from_argv(sys.argv)
        if output is None:
            raise
        _write_crash_report(
            output,
            f"wrapper crash: argument parsing failed (exit {e.code})",
            round(time.time() - t0, 2),
        )
        return
    try:
        _run(args, t0)
    except Exception as e:
        # Shadow integrity: the action never fails. Record the crash and exit 0.
        _write_crash_report(
            args.output,
            f"wrapper crash: {repr(e)[-2000:]}",
            round(time.time() - t0, 2),
            plugins=args.plugins,
            werror=args.werror,
            nowarn=args.nowarn,
            language_version=args.language_version,
            java_sources_skipped=args.java_sources_skipped,
        )


if __name__ == "__main__":
    main()
    sys.exit(0)
