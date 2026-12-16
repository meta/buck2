# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""Tests for combine_native_library_dirs.py."""

import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from android.tools.combine_native_library_dirs import main


class MetadataTest(unittest.TestCase):
    def test_metadata_lists_libraries_in_path_order(self) -> None:
        libraries = [
            Path(abi) / name
            for abi in ("arm64-v8a", "x86_64")
            for name in ("liba.so", "libb.so", "libc.so")
        ]
        glob = Path.glob

        def backwards_glob(self: Path, pattern: str) -> list[Path]:
            return sorted(glob(self, pattern), reverse=True)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for library in libraries:
                (root / "libs" / library).parent.mkdir(parents=True, exist_ok=True)
                (root / "libs" / library).write_bytes(library.name.encode())
            metadata = root / "metadata.txt"
            argv = [
                "combine_native_library_dirs",
                "--library-dirs",
                str(root / "libs"),
                "--output-dir",
                str(root / "out"),
                "--metadata-file",
                str(metadata),
            ]
            with (
                mock.patch.object(sys, "argv", argv),
                mock.patch.object(Path, "glob", backwards_glob),
            ):
                main()
            listed = [line.split(" ")[0] for line in metadata.read_text().splitlines()]

        self.assertEqual(listed, [str(library) for library in libraries])
