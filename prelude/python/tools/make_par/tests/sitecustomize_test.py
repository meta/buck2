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


def _clean_env() -> dict[str, str]:
    return {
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
            env = _clean_env()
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


class SitecustomizeSubprocessRunEnvTest(unittest.TestCase):
    def _run_child_with_sitecustomize(
        self, expected_lib_path: str, child_code: str
    ) -> tuple[str, dict[str, object]]:
        lib_var = "DYLD_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
        with tempfile.TemporaryDirectory() as tmpdir:
            par_dir = Path(tmpdir) / "par"
            par_dir.mkdir()
            (par_dir / "sitecustomize.py").write_bytes(_read_sitecustomize_bytes())

            env = _clean_env()
            env["PYTHONPATH"] = str(par_dir)
            env[lib_var] = expected_lib_path

            proc = subprocess.run(
                [sys.executable, "-c", child_code],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            return str(par_dir), json.loads(proc.stdout)

    def _probe_code(self, lib_var: str) -> str:
        return (
            "import json, os; "
            "print(json.dumps({"
            "'pythonpath': os.environ.get('PYTHONPATH'), "
            "'pythonhome': os.environ.get('PYTHONHOME'), "
            f"'lib': os.environ.get({lib_var!r}), "
            "'marker': os.environ.get('CUSTOM_MARKER'), "
            "}))"
        )

    def test_subprocess_run_does_not_mutate_caller_env(self) -> None:
        lib_var = "DYLD_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
        expected_lib_path = "/fake/par/lib_dir"
        probe = self._probe_code(lib_var)

        child_code = (
            "import json, os, subprocess, sys\n"
            f"lib_var = {lib_var!r}\n"
            f"probe = {probe!r}\n"
            "def run_probe(call_env):\n"
            "    p = subprocess.run(\n"
            "        [sys.executable, '-S', '-c', probe],\n"
            "        env=call_env,\n"
            "        capture_output=True,\n"
            "        text=True,\n"
            "        check=True,\n"
            "    )\n"
            "    return json.loads(p.stdout)\n"
            "custom_env = dict(os.environ)\n"
            "custom_env['CUSTOM_MARKER'] = '1'\n"
            "gc_custom = run_probe(custom_env)\n"
            "custom_leaked = [k for k in ('PYTHONPATH', 'PYTHONHOME', lib_var) if k in custom_env]\n"
            "gc_environ = run_probe(os.environ)\n"
            "environ_leaked = [k for k in ('PYTHONPATH', 'PYTHONHOME', lib_var) if k in os.environ]\n"
            "print(json.dumps({\n"
            "    'prefix': sys.prefix,\n"
            "    'gc_custom': gc_custom,\n"
            "    'custom_leaked': custom_leaked,\n"
            "    'gc_environ': gc_environ,\n"
            "    'environ_leaked': environ_leaked,\n"
            "}))\n"
        )

        par_dir, result = self._run_child_with_sitecustomize(
            expected_lib_path, child_code
        )
        self.assertEqual(result["custom_leaked"], [])
        self.assertEqual(result["environ_leaked"], [])

        for key in ("gc_custom", "gc_environ"):
            gc = result[key]
            assert isinstance(gc, dict)
            self.assertIn(par_dir, (gc["pythonpath"] or "").split(os.pathsep))
            self.assertEqual(gc["pythonhome"], result["prefix"])
            self.assertEqual(gc["lib"], expected_lib_path)

        gc_custom = result["gc_custom"]
        assert isinstance(gc_custom, dict)
        self.assertEqual(gc_custom["marker"], "1")

    def test_subprocess_run_accepts_readonly_mapping(self) -> None:
        lib_var = "DYLD_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
        expected_lib_path = "/fake/par/lib_dir"
        probe = self._probe_code(lib_var)

        child_code = (
            "import json, os, subprocess, sys\n"
            "from types import MappingProxyType\n"
            f"probe = {probe!r}\n"
            "readonly_env = MappingProxyType({**os.environ, 'CUSTOM_MARKER': '1'})\n"
            "p = subprocess.run(\n"
            "    [sys.executable, '-S', '-c', probe],\n"
            "    env=readonly_env,\n"
            "    capture_output=True,\n"
            "    text=True,\n"
            "    check=True,\n"
            ")\n"
            "print(json.dumps({'prefix': sys.prefix, 'gc': json.loads(p.stdout)}))\n"
        )

        par_dir, result = self._run_child_with_sitecustomize(
            expected_lib_path, child_code
        )
        gc = result["gc"]
        assert isinstance(gc, dict)
        self.assertIn(par_dir, (gc["pythonpath"] or "").split(os.pathsep))
        self.assertEqual(gc["pythonhome"], result["prefix"])
        self.assertEqual(gc["lib"], expected_lib_path)
        self.assertEqual(gc["marker"], "1")
