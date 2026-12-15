# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import importlib.resources
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


def _read_sitecustomize_bytes() -> bytes:
    assert __package__ is not None
    return (
        importlib.resources.files(__package__)
        .joinpath("sitecustomize.py.src")
        .read_bytes()
    )


class SitecustomizePassthroughTest(unittest.TestCase):
    def test_passthrough_skips_symlink_alias_and_preserves_chained_subprocess_env(
        self,
    ) -> None:
        lib_var = "DYLD_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
        expected_lib_path = "/fake/par/lib_dir"

        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            real_dir = root / "real_unpack"
            real_dir.mkdir()
            (real_dir / "sitecustomize.py").write_bytes(_read_sitecustomize_bytes())

            link_dir = root / "link_unpack"
            file_link_dir = root / "file_link_tree"
            file_link_dir.mkdir()
            try:
                link_dir.symlink_to(real_dir)
                (file_link_dir / "sitecustomize.py").symlink_to(
                    real_dir / "sitecustomize.py"
                )
            except OSError:
                if sys.platform == "win32":
                    self.skipTest("symlinks unavailable on this Windows host")
                raise

            downstream_dir = root / "downstream"
            downstream_dir.mkdir()
            (downstream_dir / "sitecustomize.py").write_text(
                "import os\n"
                "count = int(os.environ.get('TEST_DOWNSTREAM_COUNT', '0'))\n"
                "os.environ['TEST_DOWNSTREAM_COUNT'] = str(count + 1)\n",
                encoding="utf8",
            )

            # Pass the real directory, a directory-symlink alias (mirroring
            # macOS /private/tmp vs /tmp), and a separate directory containing a
            # file-level symlink to the same sitecustomize.py before downstream.
            env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith(("FB_SAVED_", "FB_PAR_", "PAR_"))
                and k
                not in (
                    "PYTHONPATH",
                    "PYTHONHOME",
                    "LD_LIBRARY_PATH",
                    "LD_PRELOAD",
                    "DYLD_LIBRARY_PATH",
                    "DYLD_INSERT_LIBRARIES",
                    "TEST_DOWNSTREAM_COUNT",
                )
            }
            env["PYTHONPATH"] = os.pathsep.join(
                [str(real_dir), str(link_dir), str(file_link_dir), str(downstream_dir)]
            )
            env[lib_var] = expected_lib_path

            child_code = (
                "import json, os, subprocess, sys; "
                f"lib_var = {lib_var!r}; "
                "gc = subprocess.run("
                "[sys.executable, '-S', '-c', f'import os; print(os.environ.get({lib_var!r}, \"\"))'], "
                "capture_output=True, text=True, check=True); "
                "print(json.dumps({"
                "'child_env_lib': os.environ.get(lib_var), "
                "'downstream_count': os.environ.get('TEST_DOWNSTREAM_COUNT'), "
                "'grandchild_env_lib': gc.stdout.strip()"
                "}))"
            )

            proc = subprocess.run(
                [sys.executable, "-c", child_code],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            result = json.loads(proc.stdout)
            self.assertIsNone(result["child_env_lib"])
            self.assertEqual(result["downstream_count"], "1")
            self.assertEqual(result["grandchild_env_lib"], expected_lib_path)
