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
import sys
import tempfile
import unittest
import zipfile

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
                    (out_dir / "com/example/Abi.class").read_bytes(), b"CAFEBABE"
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
                (out_dir / "com/example/Fallback.class").read_bytes(), b"FALLBACK_CLASS"
            )
            self.assertEqual(dep_file.read_text(encoding="utf-8"), "art/fb.jar\n")

            # Compilation error (1) and internal error (2) propagate without fallback.
            self.assertEqual(_run_with_exit_code(1), 1)
            self.assertFalse(fallback_marker.exists())
            self.assertEqual(_run_with_exit_code(2), 2)
            self.assertFalse(fallback_marker.exists())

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
import pathlib, sys, zipfile
args = pathlib.Path(sys.argv[1][1:]).read_text().splitlines()
assert any(a.endswith("com/example/Gen.kt") for a in args), f"missing generated kt in {args}"
assert not any("kosabi_stub.android.Skip.kt" in a for a in args), f"android stub leaked into {args}"
out_jar = pathlib.Path(args[args.index("-d") + 1])
out_jar.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(out_jar, "w") as zf:
    zf.writestr("com/example/Gen.class", b"GENCLASS")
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


if __name__ == "__main__":
    unittest.main()
