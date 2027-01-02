import os
import runpy
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


class FromAnyDirTest(unittest.TestCase):
    def test_relative_interim_cwd_works_on_python_3_11(self) -> None:
        namespace = runpy.run_path(
            os.path.join(os.path.dirname(__file__), "from_any_dir.py")
        )
        relative_interim_cwd = namespace["relative_interim_cwd"]

        self.assertEqual(
            relative_interim_cwd(Path("/workspace/project"), Path("/workspace")),
            Path(".."),
        )

    @unittest.skipUnless(os.name == "posix", "requires the Unix exec path")
    def test_executes_bare_command_through_path(self) -> None:
        script = Path(__file__).with_name("from_any_dir.py").resolve()
        python = Path(sys.executable)
        env = {**os.environ, "PATH": str(python.parent)}
        with tempfile.TemporaryDirectory() as directory:
            work_dir = Path(directory) / "build script"
            work_dir.mkdir()
            result = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--cwd",
                    str(work_dir),
                    python.name,
                    "-c",
                    "import sys; print(sys.argv[1]); sys.exit(7)",
                    "one argument",
                ],
                cwd=directory,
                env=env,
                capture_output=True,
                text=True,
            )

        self.assertEqual(result.returncode, 7, result.stderr)
        self.assertEqual(result.stdout, "one argument\n")


if __name__ == "__main__":
    unittest.main()
