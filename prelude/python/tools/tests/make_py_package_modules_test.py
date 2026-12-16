# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.


import argparse
import tempfile
import unittest
from pathlib import Path

from make_py_package_modules import create_pyc_hash_dict, replace_pyc_hash_placeholder


class BytecodePathsTest(unittest.TestCase):
    def _mapping(self, *artifacts: str) -> dict[str, str]:
        with tempfile.TemporaryDirectory() as tmpdir:
            path = Path(tmpdir) / "artifacts.txt"
            path.write_text("\n".join(artifacts) + "\n")
            return create_pyc_hash_dict(
                argparse.Namespace(bytecode_artifacts=[str(path)])
            )

    def test_multiple_outputs_from_one_target(self) -> None:
        outputs = {
            "bytecode_CHECKED_HASH": "1111111111111111",
            "bytecode_UNCHECKED_HASH": "2222222222222222",
            "bytecode_manifest_CHECKED_HASH": "3333333333333333",
            "bytecode_manifest-placeholder_CHECKED_HASH": "4444444444444444",
        }
        mapping = self._mapping(
            *(f"buck-out/target/{digest}/{name}" for name, digest in outputs.items())
        )
        for name, digest in outputs.items():
            with self.subTest(name=name):
                self.assertEqual(
                    replace_pyc_hash_placeholder(
                        f"buck-out/target/output_artifacts/{name}/pkg/app.pyc", mapping
                    ),
                    f"buck-out/target/{digest}/{name}/pkg/app.pyc",
                )

    def test_artifact_paths_with_suffixes(self) -> None:
        for name in (
            "bytecode_CHECKED_HASH",
            "bytecode_UNCHECKED_HASH",
            "bytecode_manifest_CHECKED_HASH",
        ):
            resolved = f"buck-out/target/0123456789abcdef/{name}"
            placeholder = f"buck-out/target/output_artifacts/{name}"
            for suffix in ("", "/", "/pkg/module.pyc", "/pkg/bytecode_helper.pyc"):
                with self.subTest(name=name, suffix=suffix):
                    mapping = self._mapping(resolved + suffix)
                    self.assertEqual(mapping, {placeholder: resolved})
                    self.assertEqual(
                        replace_pyc_hash_placeholder(
                            f"{placeholder}/pkg/app.pyc", mapping
                        ),
                        f"{resolved}/pkg/app.pyc",
                    )

    def test_other_paths_are_unchanged(self) -> None:
        for path in (
            "src/app.py",
            "buck-out/target/bytecode_CHECKED_HASH/app.pyc",
            "buck-out/target/1111111111111111/bytecode_CHECKED_HASH/app.pyc",
            "buck-out/target/output_artifacts/generated_src/app.py",
        ):
            with self.subTest(path=path):
                self.assertEqual(replace_pyc_hash_placeholder(path, {}), path)
