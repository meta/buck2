# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import contextlib
import json
import os
import pathlib
import sys
import tempfile
import unittest
import zipfile
import zlib
from unittest import mock

import kosabi_runner


def _write_script(path: pathlib.Path, body: str) -> pathlib.Path:
    path.write_text(body, encoding="utf-8")
    return path


class KosabiRunnerTest(unittest.TestCase):
    def test_write_dep_file_maps_jars_and_filters_external_paths(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)
            usage1 = root / "kosabi_usage.txt"
            usage2 = root / "ksp_usage.txt"
            usage1.write_text(
                "\n".join(
                    [
                        f"jar:file://{root}/art/depA.jar!/com/example/Foo.class",
                        f"jar:file://{root}/art/depA.jar!/com/example/Bar.class",
                        f"jar:file://{root}/art/unmapped.jar!/com/example/Raw.class",
                        "jar:file:///usr/lib/jvm/java.base.jmod!/java/lang/Object.class",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            usage2.write_text(
                f"jar:file://{root}/art/depA.jar!/com/example/Foo.class\n"
                f"jar:file://{root}/art/depB.jar!/com/example/KspUsed.class\n",
                encoding="utf-8",
            )
            jar_map = root / "jar_map.json"
            jar_map.write_text(
                json.dumps(
                    [
                        "art/depA.jar",
                        "art/depA-dir",
                        "art/depB.jar",
                        "art/depB-dir",
                        "art/unmapped.jar",
                        "",
                    ]
                ),
                encoding="utf-8",
            )
            dep_out = root / "dep-file.txt"
            used_json = root / "used-classes.json"

            kosabi_runner.write_dep_file(
                report_paths=[usage1, usage2],
                jar_to_jar_dir_map_path=jar_map,
                dep_file_output=dep_out,
                used_classes_json_output=used_json,
                project_root=root,
            )

            self.assertEqual(
                dep_out.read_text(encoding="utf-8").splitlines(),
                [
                    "art/depA-dir/com/example/Bar.class",
                    "art/depA-dir/com/example/Foo.class",
                    "art/depB-dir/com/example/KspUsed.class",
                    "art/unmapped.jar",
                ],
            )
            self.assertEqual(
                json.loads(used_json.read_text(encoding="utf-8")),
                {
                    "art/depA.jar": [
                        "com/example/Bar.class",
                        "com/example/Foo.class",
                    ],
                    "art/depB.jar": ["com/example/KspUsed.class"],
                    "art/unmapped.jar": ["com/example/Raw.class"],
                },
            )

    def test_tier1_native_writes_jar_dir_and_dep_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)
            orig_cwd = os.getcwd()
            os.chdir(root)
            try:
                mock_kosabi = _write_script(
                    root / "mock_kosabi.py",
                    """
import pathlib, sys, zipfile
argfile = pathlib.Path(sys.argv[1][1:])
args = argfile.read_text().splitlines()
assert "-classpath=" not in args, f"empty -classpath= should be stripped: {args}"
assert "Sample.kt" in args, f"Sample.kt missing from {args}"
out_jar = pathlib.Path(args[args.index("-d") + 1])
out_jar.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(out_jar, "w") as zf:
    zf.writestr("com/example/Abi.class", b"CAFEBABE")
for idx, tok in enumerate(args):
    if tok == "-P" and args[idx + 1].startswith("plugin:buck_deps_tracker:out="):
        report = pathlib.Path(args[idx + 1].split("=", 1)[1])
        report.write_text(f"jar:file://{pathlib.Path.cwd()}/art/lib.jar!/com/example/Dep.class\\n")
""",
                )
                kosabi_cmd = root / "kosabi_cmd.json"
                kosabi_cmd.write_text(
                    json.dumps([sys.executable, str(mock_kosabi)]), encoding="utf-8"
                )
                out_jar = root / "out" / "abi.jar"
                out_dir = root / "out" / "abi_dir"
                dep_file = root / "out" / "dep.txt"
                argfile = root / "kosabi.args"
                argfile.write_text(
                    f"-d\n{out_jar}\n-classpath=\nSample.kt\n", encoding="utf-8"
                )
                jar_map = root / "jar_map.txt"
                jar_map.write_text("art/lib.jar art/lib-dir\n", encoding="utf-8")

                rc = kosabi_runner.run(
                    [
                        "--kosabi-cmd-file",
                        str(kosabi_cmd),
                        "--kosabi-argfile",
                        str(argfile),
                        "--output-jar",
                        str(out_jar),
                        "--output-dir",
                        str(out_dir),
                        "--dep-file",
                        str(dep_file),
                        "--jar-to-jar-dir-map",
                        str(jar_map),
                    ]
                )
                self.assertEqual(rc, 0)
                self.assertTrue(out_jar.is_file())
                self.assertEqual(
                    (out_dir / "com/example/Abi.class").read_bytes(),
                    f"{zlib.crc32(b'CAFEBABE') & 0xFFFFFFFF:x}".encode("ascii"),
                )
                self.assertEqual(
                    dep_file.read_text(encoding="utf-8").splitlines(),
                    ["art/lib-dir/com/example/Dep.class"],
                )
            finally:
                os.chdir(orig_cwd)

    def test_missing_kosabi_usage_report_fails_loudly(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)
            mock_kosabi = _write_script(
                root / "no_report_kosabi.py",
                """
import pathlib, sys, zipfile
args = pathlib.Path(sys.argv[1][1:]).read_text().splitlines()
out_jar = pathlib.Path(args[args.index("-d") + 1])
out_jar.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(out_jar, "w") as zf:
    zf.writestr("com/example/Abi.class", b"CAFEBABE")
""",
            )
            kosabi_cmd = root / "kosabi_cmd.json"
            kosabi_cmd.write_text(
                json.dumps([sys.executable, str(mock_kosabi)]), encoding="utf-8"
            )
            out_jar = root / "out" / "abi.jar"
            dep_file = root / "out" / "dep.txt"
            argfile = root / "kosabi.args"
            argfile.write_text(f"-d\n{out_jar}\nSample.kt\n", encoding="utf-8")

            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--dep-file",
                    str(dep_file),
                ]
            )
            self.assertEqual(rc, 2)
            self.assertFalse(dep_file.exists())

    def test_tier1_fallback_runs_only_on_refusal_exit_code_3(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)
            out_jar = root / "abi.jar"
            out_dir = root / "abi_dir"
            dep_file = root / "dep.txt"
            fallback_marker = root / "fallback_ran.txt"

            def _run_with_exit_code(code: int) -> int:
                fallback_marker.unlink(missing_ok=True)
                out_jar.unlink(missing_ok=True)
                dep_file.unlink(missing_ok=True)
                if out_dir.exists():
                    for p in out_dir.rglob("*"):
                        if p.is_file():
                            p.unlink()
                mock_kosabi = _write_script(
                    root / f"kosabi_{code}.py",
                    f"import sys\nsys.exit({code})\n",
                )
                mock_fallback = _write_script(
                    root / "fallback.py",
                    f"""
import pathlib, sys, zipfile
pathlib.Path({str(fallback_marker)!r}).write_text("yes")
jar_dest = pathlib.Path(sys.argv[1])
dep_dest = pathlib.Path(sys.argv[2])
with zipfile.ZipFile(jar_dest, "w") as zf:
    zf.writestr("com/example/Fallback.class", b"FALLBACK_CLASS")
dep_dest.write_text("art/fb.jar\\n", encoding="utf-8")
""",
                )
                kosabi_cmd = root / "kosabi_cmd.json"
                kosabi_cmd.write_text(
                    json.dumps([sys.executable, str(mock_kosabi)]), encoding="utf-8"
                )
                fb_cmd = root / "fb_cmd.json"
                fb_cmd.write_text(
                    json.dumps(
                        [
                            sys.executable,
                            str(mock_fallback),
                            "__KOSABI_OUTPUT_JAR__",
                            "__KOSABI_DEP_FILE__",
                        ]
                    ),
                    encoding="utf-8",
                )
                argfile = root / "kosabi.args"
                argfile.write_text(f"-d\n{out_jar}\n", encoding="utf-8")
                return kosabi_runner.run(
                    [
                        "--kosabi-cmd-file",
                        str(kosabi_cmd),
                        "--kosabi-argfile",
                        str(argfile),
                        "--output-jar",
                        str(out_jar),
                        "--output-dir",
                        str(out_dir),
                        "--dep-file",
                        str(dep_file),
                        "--fallback-cmd-file",
                        str(fb_cmd),
                    ]
                )

            # Exit code 3 triggers fallback cleanly and populates output_jar, output_dir, and dep_file.
            self.assertEqual(_run_with_exit_code(3), 0)
            self.assertTrue(fallback_marker.is_file())
            self.assertEqual(
                (out_dir / "com/example/Fallback.class").read_bytes(),
                f"{zlib.crc32(b'FALLBACK_CLASS') & 0xFFFFFFFF:x}".encode("ascii"),
            )
            self.assertEqual(dep_file.read_text(encoding="utf-8"), "art/fb.jar\n")

            # Compilation error (1) without frontend marker and internal error (2) propagate without fallback.
            self.assertEqual(_run_with_exit_code(1), 1)
            self.assertFalse(fallback_marker.exists())
            self.assertEqual(_run_with_exit_code(2), 2)
            self.assertFalse(fallback_marker.exists())

    def test_frontend_error_fallback_is_narrow_and_isolated(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)
            out_jar = root / "out" / "abi.jar"
            out_dir = root / "out" / "abi_dir"
            dep_file = root / "out" / "dep.txt"
            fallback_marker = root / "fallback_ran.txt"

            mock_fallback = _write_script(
                root / "fallback.py",
                f"""
import pathlib, sys, zipfile
pathlib.Path({str(fallback_marker)!r}).write_text("yes")
jar_dest = pathlib.Path(sys.argv[1])
dep_dest = pathlib.Path(sys.argv[2])
jar_dest.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(jar_dest, "w") as zf:
    zf.writestr("com/example/AuthFallback.class", b"AUTH")
dep_dest.write_text("art/auth.jar\\n", encoding="utf-8")
""",
            )
            fb_cmd = root / "fb_cmd.json"
            fb_cmd.write_text(
                json.dumps(
                    [
                        sys.executable,
                        str(mock_fallback),
                        "__KOSABI_OUTPUT_JAR__",
                        "__KOSABI_DEP_FILE__",
                    ]
                ),
                encoding="utf-8",
            )
            argfile = root / "kosabi.args"
            argfile.write_text(f"-d\n{out_jar}\nSample.kt\n", encoding="utf-8")

            # Case 1: KosabiError::Frontend (exit 1 + exact marker) + corrupt scratch jar -> isolated fallback succeeds.
            frontend_kosabi = _write_script(
                root / "frontend_kosabi.py",
                """
import pathlib, sys
args = pathlib.Path(sys.argv[1][1:]).read_text().splitlines()
scratch_jar = pathlib.Path(args[args.index("-d") + 1])
assert any(a.startswith("--refusal-json=") for a in args), f"missing --refusal-json in {args}"
scratch_jar.parent.mkdir(parents=True, exist_ok=True)
scratch_jar.write_bytes(b"PARTIAL_CORRUPT_NOT_A_ZIP")
sys.stderr.write("error: frontend errors:\\nSample.kt:1:1: unresolved reference\\n")
sys.exit(1)
""",
            )
            kosabi_cmd = root / "kosabi_cmd.json"
            kosabi_cmd.write_text(
                json.dumps([sys.executable, str(frontend_kosabi)]), encoding="utf-8"
            )
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--output-dir",
                    str(out_dir),
                    "--dep-file",
                    str(dep_file),
                    "--fallback-cmd-file",
                    str(fb_cmd),
                    "--fallback-on-frontend-error",
                ]
            )
            self.assertEqual(rc, 0)
            self.assertTrue(fallback_marker.is_file())
            self.assertEqual(
                (out_dir / "com/example/AuthFallback.class").read_bytes(),
                f"{zlib.crc32(b'AUTH') & 0xFFFFFFFF:x}".encode("ascii"),
            )

            # Case 2: Non-compile exit 1 (including I/O path containing `A.kt: parse error:`) must NOT trigger fallback.
            fallback_marker.unlink()
            out_jar.unlink()
            dep_file.unlink()
            io_kosabi = _write_script(
                root / "io_kosabi.py",
                """
import sys
sys.stderr.write("error: cannot read project/A.kt: parse error: Sample.kt: No such file or directory\\n")
sys.exit(1)
""",
            )
            kosabi_cmd.write_text(
                json.dumps([sys.executable, str(io_kosabi)]), encoding="utf-8"
            )
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--output-dir",
                    str(out_dir),
                    "--dep-file",
                    str(dep_file),
                    "--fallback-cmd-file",
                    str(fb_cmd),
                    "--fallback-on-frontend-error",
                ]
            )
            self.assertEqual(rc, 1)
            self.assertFalse(fallback_marker.exists())
            self.assertFalse(out_jar.exists())

            # Case 3: Lowering error, loose `.kt: parse error:`, and declared source-archive
            # `<archive>!/<entry.kt>: parse error:` DO trigger fallback; undeclared archives do NOT.
            argfile.write_text(
                f"-d\n{out_jar}\nSample.kt\ngen.src.zip\n", encoding="utf-8"
            )
            for label, err_line in [
                ("lowering", "error: lowering errors:\nSample.kt:1:1: bad\n"),
                ("parse", "error: Sample.kt: parse error: expected expression\n"),
                (
                    "archive_parse",
                    "error: gen.src.zip!/com/example/Gen.kt: parse error: unexpected token\n",
                ),
            ]:
                if fallback_marker.exists():
                    fallback_marker.unlink()
                if out_jar.exists():
                    out_jar.unlink()
                if dep_file.exists():
                    dep_file.unlink()
                err_kosabi = _write_script(
                    root / f"{label}_kosabi.py",
                    f"import sys\nsys.stderr.write({err_line!r})\nsys.exit(1)\n",
                )
                kosabi_cmd.write_text(
                    json.dumps([sys.executable, str(err_kosabi)]), encoding="utf-8"
                )
                rc = kosabi_runner.run(
                    [
                        "--kosabi-cmd-file",
                        str(kosabi_cmd),
                        "--kosabi-argfile",
                        str(argfile),
                        "--output-jar",
                        str(out_jar),
                        "--output-dir",
                        str(out_dir),
                        "--dep-file",
                        str(dep_file),
                        "--fallback-cmd-file",
                        str(fb_cmd),
                        "--fallback-on-frontend-error",
                    ]
                )
                self.assertEqual(rc, 0, f"{label} error must trigger fallback")
                self.assertTrue(fallback_marker.is_file())

            # Undeclared source archive member parse error must NOT trigger fallback.
            fallback_marker.unlink()
            out_jar.unlink()
            dep_file.unlink()
            bad_arc_kosabi = _write_script(
                root / "bad_arc_kosabi.py",
                'import sys\nsys.stderr.write("error: undeclared.src.zip!/A.kt: parse error: bad\\n")\nsys.exit(1)\n',
            )
            kosabi_cmd.write_text(
                json.dumps([sys.executable, str(bad_arc_kosabi)]), encoding="utf-8"
            )
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--output-dir",
                    str(out_dir),
                    "--dep-file",
                    str(dep_file),
                    "--fallback-cmd-file",
                    str(fb_cmd),
                    "--fallback-on-frontend-error",
                ]
            )
            self.assertEqual(rc, 1)
            self.assertFalse(fallback_marker.exists())

    def test_timeout_triggers_fallback_or_returns_124(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)
            out_jar = root / "abi.jar"
            argfile = root / "kosabi.args"
            argfile.write_text(f"-d\n{out_jar}\n", encoding="utf-8")
            slow_kosabi = _write_script(
                root / "slow_kosabi.py",
                "import time\ntime.sleep(5)\n",
            )
            kosabi_cmd = root / "kosabi_cmd.json"
            kosabi_cmd.write_text(
                json.dumps([sys.executable, str(slow_kosabi)]), encoding="utf-8"
            )

            # Without fallback: returns 124 and leaves no jar.
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--kosabi-timeout-ms",
                    "100",
                ]
            )
            self.assertEqual(rc, kosabi_runner.TIMEOUT_EXIT_CODE)
            self.assertFalse(out_jar.exists())

            # With fallback: routes cleanly to fallback and validates output.
            mock_fallback = _write_script(
                root / "fb.py",
                """
import pathlib, sys, zipfile
with zipfile.ZipFile(pathlib.Path(sys.argv[1]), "w") as zf:
    zf.writestr("com/example/Ok.class", b"OK")
""",
            )
            fb_cmd = root / "fb_cmd.json"
            fb_cmd.write_text(
                json.dumps(
                    [sys.executable, str(mock_fallback), "__KOSABI_OUTPUT_JAR__"]
                ),
                encoding="utf-8",
            )
            # Default timeout does NOT fall back (prevents nondeterministic cache poisoning).
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--fallback-cmd-file",
                    str(fb_cmd),
                    "--kosabi-timeout-ms",
                    "100",
                ]
            )
            self.assertEqual(rc, kosabi_runner.TIMEOUT_EXIT_CODE)
            self.assertFalse(out_jar.exists())

            # Explicit --fallback-on-timeout opts non-cacheable callers into fallback.
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--fallback-cmd-file",
                    str(fb_cmd),
                    "--kosabi-timeout-ms",
                    "100",
                    "--fallback-on-timeout",
                ]
            )
            self.assertEqual(rc, 0)
            self.assertTrue(zipfile.is_zipfile(out_jar))

    def test_invalid_or_missing_outputs_fail_loudly_without_empty_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)
            out_jar = root / "out" / "abi.jar"
            out_dir = root / "out" / "abi_dir"
            argfile = root / "kosabi.args"
            argfile.write_text(f"-d\n{out_jar}\n", encoding="utf-8")
            empty_kosabi = _write_script(
                root / "empty_kosabi.py", "import sys\nsys.exit(0)\n"
            )
            kosabi_cmd = root / "kosabi_cmd.json"
            kosabi_cmd.write_text(
                json.dumps([sys.executable, str(empty_kosabi)]), encoding="utf-8"
            )
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--output-dir",
                    str(out_dir),
                ]
            )
            self.assertEqual(rc, 2)
            self.assertFalse(out_jar.exists())
            self.assertFalse(out_dir.exists())

    def test_stage_specific_fallback_codes_do_not_conflate_ksp2_and_kosabi(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)
            out_jar = root / "abi.jar"
            fallback_marker = root / "fb.txt"
            argfile = root / "kosabi.args"
            argfile.write_text(f"-d\n{out_jar}\n", encoding="utf-8")
            fail_ksp2 = _write_script(
                root / "fail_ksp2.py", "import sys\nsys.exit(3)\n"
            )
            mock_kosabi = _write_script(
                root / "ok_kosabi.py", "import sys\nsys.exit(0)\n"
            )
            mock_fb = _write_script(
                root / "fb.py",
                f"""
import pathlib, sys, zipfile
pathlib.Path({str(fallback_marker)!r}).write_text("ran")
with zipfile.ZipFile(pathlib.Path(sys.argv[1]), "w") as zf:
    zf.writestr("com/example/Fb.class", b"FB")
""",
            )
            ksp2_cmd = root / "ksp2_cmd.json"
            ksp2_cmd.write_text(
                json.dumps([sys.executable, str(fail_ksp2)]), encoding="utf-8"
            )
            kosabi_cmd = root / "kosabi_cmd.json"
            kosabi_cmd.write_text(
                json.dumps([sys.executable, str(mock_kosabi)]), encoding="utf-8"
            )
            fb_cmd = root / "fb_cmd.json"
            fb_cmd.write_text(
                json.dumps([sys.executable, str(mock_fb), "__KOSABI_OUTPUT_JAR__"]),
                encoding="utf-8",
            )
            # Default --ksp2-fallback-exit-codes is empty: KSP2 exit 3 must NOT invoke NK fallback.
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--ksp2-cmd-file",
                    str(ksp2_cmd),
                    "--fallback-cmd-file",
                    str(fb_cmd),
                ]
            )
            self.assertEqual(rc, 3)
            self.assertFalse(fallback_marker.exists())

            # Explicit --ksp2-fallback-exit-codes=3 opts KSP2 into fallback cleanly.
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--ksp2-cmd-file",
                    str(ksp2_cmd),
                    "--ksp2-fallback-exit-codes",
                    "3",
                    "--fallback-cmd-file",
                    str(fb_cmd),
                ]
            )
            self.assertEqual(rc, 0)
            self.assertTrue(fallback_marker.is_file())

    def test_tier2_ksp2_native_single_action_pipeline(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)
            orig_cwd = os.getcwd()
            os.chdir(root)
            try:
                mock_stubgen = _write_script(
                    root / "mock_stubgen.py",
                    """
import pathlib, sys
stubs_dir = pathlib.Path(sys.argv[1])
(stubs_dir / "Stub.class").write_bytes(b"STUB")
""",
                )
                mock_ksp2 = _write_script(
                    root / "mock_ksp2.py",
                    """
import os, pathlib, sys, zipfile
assert os.environ.get("TEST_KSP2_ENV") == "ok"
cp_file = pathlib.Path(sys.argv[1])
gen_zip = pathlib.Path(sys.argv[2])
classes_out = pathlib.Path(sys.argv[3])
dep_out = pathlib.Path(sys.argv[4])
cp_lines = cp_file.read_text().splitlines()
assert any(pathlib.Path(line, "Stub.class").is_file() for line in cp_lines), f"stub dir missing in {cp_lines}"
with zipfile.ZipFile(gen_zip, "w") as zf:
    zf.writestr("com/example/Gen.kt", "package com.example\\nclass Gen\\n")
    zf.writestr("com/example/kosabi_stub.android.Skip.kt", "package com.example\\nclass Skip\\n")
(classes_out / "META-INF").mkdir(parents=True, exist_ok=True)
(classes_out / "META-INF/sample.ultm").write_bytes(b"ULTM_DATA")
dep_out.write_text(f"jar:file://{pathlib.Path.cwd()}/art/ksp_dep.jar!/com/example/KspDep.class\\n")
""",
                )
                mock_kosabi = _write_script(
                    root / "mock_kosabi_t2.py",
                    """
import os, pathlib, sys, zipfile
args = pathlib.Path(sys.argv[1][1:]).read_text().splitlines()
assert any(a.endswith("com/example/Gen.kt") for a in args), f"missing generated kt in {args}"
assert not any("kosabi_stub.android.Skip.kt" in a for a in args), f"android stub leaked into {args}"
extra_dirs = [pathlib.Path(a.split("=", 1)[1]) for a in args if a.startswith("--extra-output-dir=")]
assert len(extra_dirs) == 1, f"expected --extra-output-dir in {args}"
cp_args = [a.split("=", 1)[1] for a in args if a.startswith("-classpath=")]
assert cp_args and cp_args[0].split(":")[0] == str(extra_dirs[0]), f"KSP classes/resources dir must be prepended first on -classpath=: {cp_args}"
out_jar = pathlib.Path(args[args.index("-d") + 1])
out_jar.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(out_jar, "w") as zf:
    info = zipfile.ZipInfo("com/example/Gen.class", date_time=(1985, 2, 1, 0, 0, 0))
    zf.writestr(info, b"GENCLASS")
    for extra_dir in extra_dirs:
        for walk_root, _, files in os.walk(extra_dir):
            for fname in sorted(files):
                full = pathlib.Path(walk_root) / fname
                rel = full.relative_to(extra_dir).as_posix()
                einfo = zipfile.ZipInfo(rel, date_time=(1985, 2, 1, 0, 0, 0))
                zf.writestr(einfo, full.read_bytes())
for idx, tok in enumerate(args):
    if tok == "-P" and args[idx + 1].startswith("plugin:buck_deps_tracker:out="):
        pathlib.Path(args[idx + 1].split("=", 1)[1]).write_text(
            f"jar:file://{pathlib.Path.cwd()}/art/abi_dep.jar!/com/example/AbiDep.class\\n"
        )
""",
                )

                stubgen_cmd = root / "stubgen_cmd.json"
                stubgen_cmd.write_text(
                    json.dumps(
                        [sys.executable, str(mock_stubgen), "__KOSABI_STUBS_DIR__"]
                    )
                )
                ksp2_cp = root / "base_cp.txt"
                ksp2_cp.write_text("art/base.jar\n")
                ksp2_cmd = root / "ksp2_cmd.json"
                ksp2_cmd.write_text(
                    json.dumps(
                        [
                            sys.executable,
                            str(mock_ksp2),
                            "__KSP2_CLASSPATH_FILE__",
                            "__KSP2_GENERATED_ZIP__",
                            "__KSP2_CLASSES_OUT__",
                            "__KSP2_DEP_FILE__",
                        ]
                    )
                )
                ksp2_env = root / "ksp2_env.json"
                ksp2_env.write_text(json.dumps({"TEST_KSP2_ENV": "ok"}))
                kosabi_cmd = root / "kosabi_cmd.json"
                kosabi_cmd.write_text(json.dumps([sys.executable, str(mock_kosabi)]))
                out_jar = root / "out" / "t2_abi.jar"
                dep_file = root / "out" / "t2_dep.txt"
                argfile = root / "kosabi.args"
                argfile.write_text(f"-d\n{out_jar}\nOrig.kt\n")
                jar_map = root / "jar_map.txt"
                jar_map.write_text(
                    "art/ksp_dep.jar art/ksp_dep-dir\nart/abi_dep.jar art/abi_dep-dir\n"
                )

                rc = kosabi_runner.run(
                    [
                        "--kosabi-cmd-file",
                        str(kosabi_cmd),
                        "--kosabi-argfile",
                        str(argfile),
                        "--output-jar",
                        str(out_jar),
                        "--dep-file",
                        str(dep_file),
                        "--jar-to-jar-dir-map",
                        str(jar_map),
                        "--stubgen-cmd-file",
                        str(stubgen_cmd),
                        "--ksp2-cmd-file",
                        str(ksp2_cmd),
                        "--ksp2-env-file",
                        str(ksp2_env),
                        "--ksp2-classpath-file",
                        str(ksp2_cp),
                    ]
                )
                self.assertEqual(rc, 0)
                with zipfile.ZipFile(out_jar, "r") as zf:
                    self.assertEqual(
                        sorted(zf.namelist()),
                        ["META-INF/sample.ultm", "com/example/Gen.class"],
                    )
                    self.assertEqual(zf.read("META-INF/sample.ultm"), b"ULTM_DATA")
                    self.assertEqual(zf.read("com/example/Gen.class"), b"GENCLASS")
                    for info in zf.infolist():
                        self.assertEqual(info.date_time, kosabi_runner.ZIP_FIXED_TIME)
                self.assertEqual(
                    dep_file.read_text(encoding="utf-8").splitlines(),
                    [
                        "art/abi_dep-dir/com/example/AbiDep.class",
                        "art/ksp_dep-dir/com/example/KspDep.class",
                    ],
                )
            finally:
                os.chdir(orig_cwd)

    def test_split_ksp2_handoff_keeps_native_dep_file_independent(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, contextlib.chdir(tmp):
            root = pathlib.Path(tmp)
            out_jar = root / "abi.jar"
            dep_file = root / "dep-file.txt"
            generated = root / "generated.src.zip"
            with zipfile.ZipFile(generated, "w") as zf:
                zf.writestr("Generated.kt", "class Generated\n")
            classes = root / "classes"
            classes.mkdir()
            (classes / "resource.txt").write_bytes(b"resource")
            usage = root / "ksp-usage.txt"
            usage.write_text("jar:file:///ksp-only.jar!/KspOnly.class\n")
            mock = _write_script(
                root / "mock_kosabi.py",
                """
import pathlib, sys, zipfile
args = pathlib.Path(sys.argv[1][1:]).read_text().splitlines()
assert any(a.endswith("/Generated.kt") for a in args), args
classes = next(pathlib.Path(a.split("=", 1)[1]) for a in args if a.startswith("--extra-output-dir="))
assert next(a for a in args if a.startswith("-classpath=")).split("=", 1)[1].split(":")[0] == str(classes)
with zipfile.ZipFile(args[args.index("-d") + 1], "w") as out:
    out.write(classes / "resource.txt", "resource.txt")
usage = next(pathlib.Path(a.split("=", 1)[1]) for a in args if a.startswith("plugin:buck_deps_tracker:out="))
usage.write_text("jar:file://" + str(pathlib.Path.cwd() / "art/native.jar") + "!/Native.class\\n")
""",
            )
            cmd = root / "cmd.json"
            cmd.write_text(json.dumps([sys.executable, str(mock)]))
            argfile = root / "kosabi.argfile"
            argfile.write_text(f"-d\n{out_jar}\n-classpath=art/native.jar\nMain.kt\n")
            native_dir = root / "art/native-dir"
            native_dir.mkdir(parents=True)
            (native_dir / "Native.class").write_bytes(b"class")
            with zipfile.ZipFile(root / "art/native.jar", "w") as jar:
                jar.writestr("Native.class", b"class")
            jar_map = root / "jar-map.txt"
            jar_map.write_text("art/native.jar art/native-dir\n")
            argv = [
                "--kosabi-cmd-file",
                str(cmd),
                "--kosabi-argfile",
                str(argfile),
                "--output-jar",
                str(out_jar),
                "--dep-file",
                str(dep_file),
                "--jar-to-jar-dir-map",
                str(jar_map),
                "--prepared-ksp2-sources",
                str(generated),
                "--prepared-ksp2-classes",
                str(classes),
                "--prepared-ksp2-usage",
                str(usage),
            ]
            self.assertEqual(kosabi_runner.run(argv), 0)
            self.assertEqual(dep_file.read_text(), "art/native-dir/Native.class\n")
            with zipfile.ZipFile(out_jar) as zf:
                self.assertEqual(zf.read("resource.txt"), b"resource")
            out_jar.unlink()
            usage.unlink()
            self.assertNotEqual(kosabi_runner.run(argv), 0)
            self.assertFalse(out_jar.exists())

    def test_native_absence_guard_pins_whole_jar_but_keeps_other_selectors(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            for name in ("guarded", "precise"):
                with zipfile.ZipFile(root / f"{name}.jar", "w") as jar:
                    jar.writestr("Present.class", b"class")
                tree = root / f"{name}-dir"
                tree.mkdir()
                (tree / "Present.class").write_bytes(b"class")
            report = root / "usage.txt"
            report.write_text(
                f"jar:file://{root}/guarded.jar!/Present.class\n"
                f"jar:file://{root}/guarded.jar!/Absent.class\n"
                f"jar:file://{root}/precise.jar!/Present.class\n"
            )
            jar_map = root / "jar-map.json"
            jar_map.write_text(
                json.dumps(["guarded.jar", "guarded-dir", "precise.jar", "precise-dir"])
            )
            depfile = root / "dep-file.txt"
            with self.assertRaisesRegex(ValueError, "missing abi_dir entry"):
                kosabi_runner.write_dep_file([report], jar_map, depfile, None, root)
            kosabi_runner.write_dep_file(
                [report], jar_map, depfile, None, root, native_absence_guards=True
            )
            self.assertEqual(
                depfile.read_text(),
                "guarded-dir/Present.class\nguarded.jar\nprecise-dir/Present.class\n",
            )

            # A class present in the JAR but missing from the exploded ABI is corruption,
            # not a negative guard. Do not turn this into a successful action.
            with zipfile.ZipFile(root / "guarded.jar", "a") as jar:
                jar.writestr("Absent.class", b"class")
            with self.assertRaisesRegex(ValueError, "missing abi_dir entry"):
                kosabi_runner.write_dep_file(
                    [report], jar_map, depfile, None, root, native_absence_guards=True
                )

    def test_split_requires_materialized_mapped_inputs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            report = root / "usage.txt"
            report.write_text(f"jar:file://{root}/missing.jar!/Present.class\n")
            jar_map = root / "jar-map.txt"
            jar_map.write_text("missing.jar missing-dir\n")
            depfile = root / "dep-file.txt"
            with self.assertRaisesRegex(ValueError, "mapped ABI JAR.*does not exist"):
                kosabi_runner.write_dep_file(
                    [report], jar_map, depfile, None, root, native_absence_guards=True
                )
            self.assertFalse(depfile.exists())
            kosabi_runner.write_dep_file([report], jar_map, depfile, None, root)
            self.assertEqual(depfile.read_text(), "missing-dir/Present.class\n")

    def test_crc_corruption_zip_slip_and_duplicate_entries_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)

            # Corrupt CRC inside otherwise valid ZIP header.
            bad_crc = root / "bad_crc.jar"
            with zipfile.ZipFile(bad_crc, "w") as zf:
                zf.writestr("A.class", b"PAYLOAD")
            bad_crc.write_bytes(bad_crc.read_bytes().replace(b"PAYLOAD", b"DAMAGE!"))
            self.assertTrue(zipfile.is_zipfile(bad_crc))
            with self.assertRaises(ValueError):
                kosabi_runner._validate_jar(bad_crc)

            # Path traversal entry rejected.
            slip_jar = root / "slip.jar"
            with zipfile.ZipFile(slip_jar, "w") as zf:
                zf.writestr("../escape.class", b"BAD")
            with self.assertRaises(ValueError):
                kosabi_runner._validate_jar(slip_jar)

            # Duplicate entry rejected.
            dup_jar = root / "dup.jar"
            with zipfile.ZipFile(dup_jar, "w") as zf:
                zf.writestr("A.class", b"1")
                zf.writestr("A.class", b"2")
            with self.assertRaises(ValueError):
                kosabi_runner._validate_jar(dup_jar)

    def test_malformed_usage_report_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)
            report = root / "bad_usage.txt"
            report.write_text("not-a-valid-uri-line\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                kosabi_runner.parse_usage_report([report], root)

    def test_fallback_output_dir_mismatch_and_missing_used_classes_json_fail(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)
            out_jar = root / "out" / "abi.jar"
            out_dir = root / "out" / "abi_dir"
            used_json = root / "out" / "used-classes.json"
            argfile = root / "kosabi.args"
            argfile.write_text(f"-d\n{out_jar}\n", encoding="utf-8")
            refuse = _write_script(root / "refuse.py", "import sys\nsys.exit(3)\n")
            bad_fb = _write_script(
                root / "bad_fb.py",
                """
import pathlib, sys, zipfile
jar = pathlib.Path(sys.argv[1])
out_dir = pathlib.Path(sys.argv[2])
jar.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(jar, "w") as zf:
    zf.writestr("A.class", b"A")
out_dir.mkdir(parents=True, exist_ok=True)
(out_dir / "WRONG.class").write_bytes(b"W")
""",
            )
            kosabi_cmd = root / "kosabi_cmd.json"
            kosabi_cmd.write_text(json.dumps([sys.executable, str(refuse)]))
            fb_cmd = root / "fb_cmd.json"
            fb_cmd.write_text(
                json.dumps(
                    [
                        sys.executable,
                        str(bad_fb),
                        "__KOSABI_OUTPUT_JAR__",
                        "__KOSABI_OUTPUT_DIR__",
                    ]
                )
            )
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--output-dir",
                    str(out_dir),
                    "--fallback-cmd-file",
                    str(fb_cmd),
                ]
            )
            self.assertEqual(rc, 2)
            self.assertFalse(out_jar.exists())
            self.assertFalse(out_dir.exists())

            # Matching dir but missing requested --used-classes-json also fails closed.
            ok_jar_fb = _write_script(
                root / "ok_jar_fb.py",
                """
import pathlib, sys, zipfile
jar = pathlib.Path(sys.argv[1])
jar.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(jar, "w") as zf:
    zf.writestr("A.class", b"A")
""",
            )
            fb_cmd.write_text(
                json.dumps([sys.executable, str(ok_jar_fb), "__KOSABI_OUTPUT_JAR__"])
            )
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--used-classes-json",
                    str(used_json),
                    "--fallback-cmd-file",
                    str(fb_cmd),
                ]
            )
            self.assertEqual(rc, 2)
            self.assertFalse(out_jar.exists())

    def test_cp_flag_prepending_and_signal_exit_normalization(self) -> None:
        self.assertEqual(kosabi_runner._normalize_exit_code(-9), 137)
        self.assertEqual(kosabi_runner._normalize_exit_code(-15), 143)
        self.assertEqual(kosabi_runner._normalize_exit_code(3), 3)
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)
            base = root / "base.args"
            dest = root / "dest.args"
            base.write_text(
                "-d\nout.jar\n-cp\na.jar:b.jar\n-cp=c.jar\n", encoding="utf-8"
            )
            kosabi_runner._build_kosabi_argfile(
                base_argfile=base,
                dest_argfile=dest,
                scratch_output_jar=root / "scratch.jar",
                refusal_json_path=None,
                usage_report_path=None,
                extra_sources=[],
                prepend_classpath_dir=pathlib.Path("/ksp/out"),
            )
            lines = dest.read_text(encoding="utf-8").splitlines()
            self.assertIn("/ksp/out:a.jar:b.jar", lines)
            self.assertIn("-cp=/ksp/out:c.jar", lines)

    def test_usage_rejects_control_chars_and_undeclared_inputs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)
            newline_report = root / "nl_usage.txt"
            newline_report.write_text(
                f"jar:file://{root}/art/a.jar!/pkg/A%0aB.class\n", encoding="utf-8"
            )
            with self.assertRaises(ValueError):
                kosabi_runner.parse_usage_report([newline_report], root)

            undeclared_report = root / "undeclared.txt"
            undeclared_report.write_text(
                f"jar:file://{root}/art/ghost.jar!/pkg/G.class\n", encoding="utf-8"
            )
            jar_map = root / "jar_map.json"
            jar_map.write_text(json.dumps(["art/declared.jar", "art/declared-dir"]))
            with self.assertRaises(ValueError):
                kosabi_runner.write_dep_file(
                    report_paths=[undeclared_report],
                    jar_to_jar_dir_map_path=jar_map,
                    dep_file_output=root / "dep.txt",
                    used_classes_json_output=None,
                    project_root=root,
                )

            # Even an existing checkout file outside declared inputs must be rejected.
            stray = root / "art" / "stray.jar"
            stray.parent.mkdir(parents=True, exist_ok=True)
            stray.write_bytes(b"stray")
            stray_report = root / "stray.txt"
            stray_report.write_text(
                f"jar:file://{stray}!/pkg/S.class\n", encoding="utf-8"
            )
            with self.assertRaises(ValueError):
                kosabi_runner.write_dep_file(
                    report_paths=[stray_report],
                    jar_to_jar_dir_map_path=jar_map,
                    dep_file_output=root / "dep.txt",
                    used_classes_json_output=None,
                    project_root=root,
                )

            # Missing mapped abi_dir when the jar exists on disk must be rejected.
            existing_jar = root / "art" / "declared.jar"
            existing_jar.parent.mkdir(parents=True, exist_ok=True)
            existing_jar.write_bytes(b"jar")
            missing_entry_report = root / "missing_entry.txt"
            missing_entry_report.write_text(
                f"jar:file://{existing_jar}!/pkg/NoSuch.class\n",
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                kosabi_runner.write_dep_file(
                    report_paths=[missing_entry_report],
                    jar_to_jar_dir_map_path=jar_map,
                    dep_file_output=root / "dep.txt",
                    used_classes_json_output=None,
                    project_root=root,
                )

            # Missing entry inside an existing mapped abi_dir must be rejected.
            declared_dir = root / "art" / "declared-dir"
            declared_dir.mkdir(parents=True, exist_ok=True)
            with self.assertRaises(ValueError):
                kosabi_runner.write_dep_file(
                    report_paths=[missing_entry_report],
                    jar_to_jar_dir_map_path=jar_map,
                    dep_file_output=root / "dep.txt",
                    used_classes_json_output=None,
                    project_root=root,
                )

    def test_fallback_stages_command_file_verifies_bytes_and_rolls_back_on_error(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            root = pathlib.Path(tmp_str)
            out_jar = root / "out" / "abi.jar"
            out_dir = root / "out" / "abi_dir"
            dep_file = root / "out" / "dep.txt"
            used_json = out_jar.parent / "used-classes.json"
            argfile = root / "kosabi.args"
            argfile.write_text(f"-d\n{out_jar}\n", encoding="utf-8")
            refuse = _write_script(root / "refuse.py", "import sys\nsys.exit(3)\n")
            kosabi_cmd = root / "kosabi_cmd.json"
            kosabi_cmd.write_text(json.dumps([sys.executable, str(refuse)]))

            # Real kotlincd-shaped --command-file JSON must be rewritten into staging, never final paths,
            # including when --used-classes-json sits beside output_jar as used-classes.json.
            proto = root / "jar_command.proto.json"
            proto.write_text(
                json.dumps(
                    {
                        "postBuildParams": {
                            "abiJar": str(out_jar),
                            "abiOutputDir": str(out_dir),
                            "depFile": str(dep_file),
                            "usedClasses": [str(used_json)],
                        }
                    }
                )
            )
            staged_kotlincd = _write_script(
                root / "staged_kotlincd.py",
                f"""
import json, pathlib, sys, zipfile, zlib
proto_path = pathlib.Path(sys.argv[sys.argv.index("--command-file") + 1])
p = json.loads(proto_path.read_text())["postBuildParams"]
assert p["abiJar"] != {str(out_jar)!r}, f"fallback wrote directly to final jar: {{p}}"
assert p["abiOutputDir"] != {str(out_dir)!r}, f"fallback wrote directly to final dir: {{p}}"
assert p["depFile"] != {str(dep_file)!r}, f"fallback wrote directly to final dep: {{p}}"
assert p["usedClasses"][0] != {str(used_json)!r}, f"fallback wrote directly to final used-classes: {{p}}"
jar = pathlib.Path(p["abiJar"])
out_d = pathlib.Path(p["abiOutputDir"])
dep = pathlib.Path(p["depFile"])
used = pathlib.Path(p["usedClasses"][0])
jar.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(jar, "w") as zf:
    zf.writestr("A.class", b"BYTES_OK")
out_d.mkdir(parents=True, exist_ok=True)
(out_d / "A.class").write_bytes(f"{{zlib.crc32(b'BYTES_OK') & 0xFFFFFFFF:x}}".encode("ascii"))
dep.write_text("art/Dep.class\\n")
used.parent.mkdir(parents=True, exist_ok=True)
used.write_text(json.dumps({{"art/dep.jar": ["com/example/Dep.class"]}}))
""",
            )
            fb_cmd = root / "fb_cmd.json"
            fb_cmd.write_text(
                json.dumps(
                    [sys.executable, str(staged_kotlincd), "--command-file", str(proto)]
                )
            )
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--output-dir",
                    str(out_dir),
                    "--dep-file",
                    str(dep_file),
                    "--used-classes-json",
                    str(used_json),
                    "--fallback-cmd-file",
                    str(fb_cmd),
                ]
            )
            self.assertEqual(rc, 0)
            self.assertEqual(
                (out_dir / "A.class").read_bytes(),
                f"{zlib.crc32(b'BYTES_OK') & 0xFFFFFFFF:x}".encode("ascii"),
            )
            self.assertEqual(
                json.loads(used_json.read_text()),
                {"art/dep.jar": ["com/example/Dep.class"]},
            )

            # Same filename A.class with different bytes in output_dir must fail closed.
            bad_bytes_fb = _write_script(
                root / "bad_bytes_fb.py",
                """
import pathlib, sys, zipfile
jar = pathlib.Path(sys.argv[1])
out_d = pathlib.Path(sys.argv[2])
jar.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(jar, "w") as zf:
    zf.writestr("A.class", b"REAL")
out_d.mkdir(parents=True, exist_ok=True)
(out_d / "A.class").write_bytes(b"TAMPERED")
""",
            )
            fb_cmd.write_text(
                json.dumps(
                    [
                        sys.executable,
                        str(bad_bytes_fb),
                        "__KOSABI_OUTPUT_JAR__",
                        "__KOSABI_OUTPUT_DIR__",
                    ]
                )
            )
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--output-dir",
                    str(out_dir),
                    "--fallback-cmd-file",
                    str(fb_cmd),
                ]
            )
            self.assertEqual(rc, 2)
            self.assertFalse(out_jar.exists())
            self.assertFalse(out_dir.exists())

            # Symlink inside output_dir must be rejected.
            symlink_fb = _write_script(
                root / "symlink_fb.py",
                """
import os, pathlib, sys, zipfile
jar = pathlib.Path(sys.argv[1])
out_d = pathlib.Path(sys.argv[2])
jar.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(jar, "w") as zf:
    zf.writestr("A.class", b"REAL")
target = jar.parent / "real_a"
target.write_bytes(b"REAL")
out_d.mkdir(parents=True, exist_ok=True)
os.symlink(target, out_d / "A.class")
""",
            )
            fb_cmd.write_text(
                json.dumps(
                    [
                        sys.executable,
                        str(symlink_fb),
                        "__KOSABI_OUTPUT_JAR__",
                        "__KOSABI_OUTPUT_DIR__",
                    ]
                )
            )
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--output-dir",
                    str(out_dir),
                    "--fallback-cmd-file",
                    str(fb_cmd),
                ]
            )
            self.assertEqual(rc, 2)
            self.assertFalse(out_jar.exists())
            self.assertFalse(out_dir.exists())

            # Bad used_classes_json value types must be rejected.
            bad_json_fb = _write_script(
                root / "bad_json_fb.py",
                """
import json, pathlib, sys, zipfile
jar = pathlib.Path(sys.argv[1])
used = pathlib.Path(sys.argv[2])
jar.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(jar, "w") as zf:
    zf.writestr("A.class", b"REAL")
used.write_text(json.dumps({"art/a.jar": "not-a-list"}))
""",
            )
            fb_cmd.write_text(
                json.dumps(
                    [
                        sys.executable,
                        str(bad_json_fb),
                        "__KOSABI_OUTPUT_JAR__",
                        "__KOSABI_USED_CLASSES_JSON__",
                    ]
                )
            )
            rc = kosabi_runner.run(
                [
                    "--kosabi-cmd-file",
                    str(kosabi_cmd),
                    "--kosabi-argfile",
                    str(argfile),
                    "--output-jar",
                    str(out_jar),
                    "--used-classes-json",
                    str(used_json),
                    "--fallback-cmd-file",
                    str(fb_cmd),
                ]
            )
            self.assertEqual(rc, 2)
            self.assertFalse(out_jar.exists())
            self.assertFalse(used_json.exists())

            # Fault injection: OSError mid-publication rolls back already-published final outputs.
            fb_cmd.write_text(
                json.dumps(
                    [sys.executable, str(staged_kotlincd), "--command-file", str(proto)]
                )
            )
            real_replace = kosabi_runner._replace_file_same_fs
            calls = [0]

            def failing_replace(src: pathlib.Path, dst: pathlib.Path) -> None:
                calls[0] += 1
                if calls[0] == 2:
                    raise OSError("injected publication failure")
                real_replace(src, dst)

            with mock.patch.object(
                kosabi_runner, "_replace_file_same_fs", side_effect=failing_replace
            ):
                rc = kosabi_runner.run(
                    [
                        "--kosabi-cmd-file",
                        str(kosabi_cmd),
                        "--kosabi-argfile",
                        str(argfile),
                        "--output-jar",
                        str(out_jar),
                        "--output-dir",
                        str(out_dir),
                        "--dep-file",
                        str(dep_file),
                        "--fallback-cmd-file",
                        str(fb_cmd),
                    ]
                )
            self.assertEqual(rc, 2)
            self.assertFalse(out_jar.exists())
            self.assertFalse(out_dir.exists())
            self.assertFalse(dep_file.exists())

            # Fallback dep-file naming an existing undeclared checkout file (e.g. AGENTS.md) must fail closed.
            orig_cwd = os.getcwd()
            os.chdir(root)
            try:
                (root / "AGENTS.md").write_text("stray checkout file", encoding="utf-8")
                stray_dep_fb = _write_script(
                    root / "stray_dep_fb.py",
                    """
import pathlib, sys, zipfile
jar = pathlib.Path(sys.argv[1])
dep = pathlib.Path(sys.argv[2])
jar.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(jar, "w") as zf:
    zf.writestr("A.class", b"OK")
dep.write_text("AGENTS.md\\n")
""",
                )
                argfile_cp = root / "kosabi_cp.args"
                argfile_cp.write_text(f"-d\n{out_jar}\n-classpath=art/declared.jar\n")
                fb_cmd.write_text(
                    json.dumps(
                        [
                            sys.executable,
                            str(stray_dep_fb),
                            "__KOSABI_OUTPUT_JAR__",
                            "__KOSABI_DEP_FILE__",
                        ]
                    )
                )
                rc = kosabi_runner.run(
                    [
                        "--kosabi-cmd-file",
                        str(kosabi_cmd),
                        "--kosabi-argfile",
                        str(argfile_cp),
                        "--output-jar",
                        str(out_jar),
                        "--dep-file",
                        str(dep_file),
                        "--fallback-cmd-file",
                        str(fb_cmd),
                    ]
                )
                self.assertEqual(rc, 2)
                self.assertFalse(out_jar.exists())
                self.assertFalse(dep_file.exists())
            finally:
                os.chdir(orig_cwd)


if __name__ == "__main__":
    unittest.main()
