# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# pyre-strict

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

CREATE_MANIFEST: Path = (
    Path(__file__).resolve().parent.parent / "create_manifest_for_source_dir.py"
)


class CreateManifestForSourceDirTest(unittest.TestCase):
    def test_module_in_a_symlinked_directory(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)
            pkg = tmp / "pkg"
            pkg.mkdir()
            (pkg / "__init__.py").touch()
            src = tmp / "src"
            src.mkdir()
            (src / "linked").symlink_to(pkg, target_is_directory=True)
            manifest = tmp / "manifest.json"
            subprocess.run(
                [
                    sys.executable,
                    str(CREATE_MANIFEST),
                    "--output",
                    str(manifest),
                    str(src),
                ],
                check=True,
            )
            module = os.path.join("linked", "__init__.py")
            self.assertEqual(
                json.loads(manifest.read_text()),
                [[module, str(src / module)]],
            )
