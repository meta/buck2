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

import compile_and_package

_RECORDING_TOOL = """#!{python}
import json
import sys

with open({log!r}, "a") as log:
    log.write(json.dumps(sys.argv[1:]) + "\\n")
"""

_JVM_ARG = "-J--add-exports=jdk.compiler/com.sun.tools.javac.tree=ALL-UNNAMED"


def _write_tool(path: pathlib.Path, log: pathlib.Path) -> None:
    path.write_text(_RECORDING_TOOL.format(python=sys.executable, log=str(log)))
    os.chmod(path, 0o755)


class CompileAndPackageTest(unittest.TestCase):
    def test_every_javac_run_gets_the_jvm_args(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            root = pathlib.Path(temp_dir)
            (root / "A.java").write_text("class A {}\n")
            (root / "B.java").write_text("class B {}\n")
            javac_log = root / "javac.log"
            _write_tool(root / "javac", javac_log)
            _write_tool(root / "jar", root / "jar.log")
            (root / "javac_args").write_text(
                "-Xplugin:Plugin\n--release\n11\n{}".format(root / "A.java")
            )
            (root / "multi_release_args.java17").write_text(
                "-Xplugin:Plugin\n--release\n17\n{}".format(root / "B.java")
            )
            (root / "javac_jvm_args").write_text(_JVM_ARG)

            subprocess.run(
                [
                    sys.executable,
                    compile_and_package.__file__,
                    "--jar_builder_tool",
                    str(root / "jar"),
                    "--output",
                    str(root / "out.jar"),
                    "--javac_tool",
                    str(root / "javac"),
                    "--javac_args_file",
                    str(root / "javac_args"),
                    "--multi_release_args_file",
                    str(root / "multi_release_args.java17"),
                    "--javac_jvm_args_file",
                    str(root / "javac_jvm_args"),
                ],
                check=True,
                capture_output=True,
            )

            javac_runs = [
                json.loads(line) for line in javac_log.read_text().splitlines()
            ]
            self.assertEqual(len(javac_runs), 2)
            for javac_args in javac_runs:
                self.assertIn(_JVM_ARG, javac_args)


if __name__ == "__main__":
    unittest.main()
