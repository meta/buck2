# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# pyre-strict

import os
import tempfile
import unittest
from pathlib import Path

from walk_source_dir import walk_source_dir


def _files(top: Path) -> list[str]:
    return sorted(
        os.path.relpath(os.path.join(root, name), top)
        for root, _dirs, files in walk_source_dir(str(top))
        for name in files
    )


class WalkSourceDirTest(unittest.TestCase):
    def setUp(self) -> None:
        tmpdir = tempfile.TemporaryDirectory()
        self.addCleanup(tmpdir.cleanup)
        self.top: Path = Path(tmpdir.name)

    def test_two_links_to_one_directory_are_both_walked(self) -> None:
        (self.top / "pkg").mkdir()
        (self.top / "pkg" / "m.py").touch()
        (self.top / "first").symlink_to("pkg", target_is_directory=True)
        (self.top / "second").symlink_to("pkg", target_is_directory=True)
        self.assertEqual(
            _files(self.top),
            [os.path.join(d, "m.py") for d in ("first", "pkg", "second")],
        )

    def test_links_to_their_own_directory_are_not_walked(self) -> None:
        (self.top / "m.py").touch()
        (self.top / "a").symlink_to(".", target_is_directory=True)
        (self.top / "b").symlink_to(".", target_is_directory=True)
        self.assertEqual(_files(self.top), ["m.py"])

    def test_directories_that_link_to_each_other_are_walked_once_per_path(
        self,
    ) -> None:
        for name, other in (("a", "b"), ("b", "a")):
            (self.top / name).mkdir()
            (self.top / name / f"{name}.py").touch()
            (self.top / name / "link").symlink_to(
                Path("..") / other, target_is_directory=True
            )
        self.assertEqual(
            _files(self.top),
            [
                os.path.join("a", "a.py"),
                os.path.join("a", "link", "b.py"),
                os.path.join("b", "b.py"),
                os.path.join("b", "link", "a.py"),
            ],
        )

    def test_a_link_to_its_own_directory_is_listed(self) -> None:
        (self.top / "include").symlink_to(".", target_is_directory=True)
        _root, dirs, _files = next(walk_source_dir(str(self.top)))
        self.assertEqual(dirs, ["include"])
