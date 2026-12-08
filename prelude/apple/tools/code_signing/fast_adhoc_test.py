# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

from __future__ import annotations

import os
import plistlib
import tempfile
import unittest
from pathlib import Path

from .apple_platform import ApplePlatform
from .fast_adhoc import _find_executable_for_signed_path


def _write_plist(path: Path, payload: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "wb") as file:
        plistlib.dump(payload, file)


class FindExecutableForSignedPathTest(unittest.TestCase):
    def test_regular_file_returns_path(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            for name in ("libfoo.dylib", "StandaloneBinary"):
                binary = Path(directory) / name
                binary.write_bytes(b"")
                self.assertEqual(
                    binary,
                    _find_executable_for_signed_path(
                        binary, ApplePlatform.ios_simulator
                    ),
                )
                self.assertEqual(
                    binary,
                    _find_executable_for_signed_path(binary, ApplePlatform.macos),
                )

    def test_missing_path_returns_none(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            self.assertIsNone(
                _find_executable_for_signed_path(
                    Path(directory) / "missing.framework", ApplePlatform.macos
                )
            )
            self.assertIsNone(
                _find_executable_for_signed_path(
                    Path(directory) / "missing.dylib", ApplePlatform.ios_simulator
                )
            )

    def test_bundle_without_executable_returns_none(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            for name, payload in (
                ("Empty.app", {}),
                ("Blank.app", {"CFBundleExecutable": ""}),
                ("List.app", ["not-a-dict"]),
            ):
                app = Path(directory) / name
                _write_plist(app / "Info.plist", payload)
                self.assertIsNone(
                    _find_executable_for_signed_path(app, ApplePlatform.ios_simulator)
                )

            corrupt = Path(directory) / "Corrupt.app"
            corrupt.mkdir()
            (corrupt / "Info.plist").write_bytes(b"not a plist")
            self.assertIsNone(
                _find_executable_for_signed_path(corrupt, ApplePlatform.ios_simulator)
            )

    def test_ios_bundles_with_executable_return_binary_path(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            for ext in (
                ".app",
                ".appex",
                ".framework",
                ".xpc",
                ".bundle",
                ".qlgenerator",
            ):
                bundle = Path(directory) / f"Demo{ext}"
                _write_plist(bundle / "Info.plist", {"CFBundleExecutable": "Demo"})
                self.assertEqual(
                    bundle / "Demo",
                    _find_executable_for_signed_path(
                        bundle, ApplePlatform.ios_simulator
                    ),
                )

    def test_desktop_non_framework_bundles_resolve_contents_macos(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            for ext in (".app", ".appex", ".xpc", ".bundle", ".qlgenerator", ".xctest"):
                bundle = Path(directory) / f"Demo{ext}"
                _write_plist(
                    bundle / "Contents" / "Info.plist", {"CFBundleExecutable": "Demo"}
                )
                for platform in (ApplePlatform.macos, ApplePlatform.mac_catalyst):
                    self.assertEqual(
                        bundle / "Contents" / "MacOS" / "Demo",
                        _find_executable_for_signed_path(bundle, platform),
                    )

    def test_unversioned_desktop_framework_resolves_root_binary(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            framework = Path(directory) / "Demo.framework"
            _write_plist(
                framework / "Resources" / "Info.plist", {"CFBundleExecutable": "Demo"}
            )
            for platform in (ApplePlatform.macos, ApplePlatform.mac_catalyst):
                self.assertEqual(
                    framework / "Demo",
                    _find_executable_for_signed_path(framework, platform),
                )

    def test_flat_desktop_framework_resolves_root_binary(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            framework = Path(directory) / "Flat.framework"
            _write_plist(framework / "Info.plist", {"CFBundleExecutable": "Flat"})
            for platform in (ApplePlatform.macos, ApplePlatform.mac_catalyst):
                self.assertEqual(
                    framework / "Flat",
                    _find_executable_for_signed_path(framework, platform),
                )

    def test_versioned_desktop_framework_resolves_current_version(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            for version_name in ("A", "B"):
                framework = Path(directory) / f"Sparkle{version_name}.framework"
                _write_plist(
                    framework / "Versions" / version_name / "Resources" / "Info.plist",
                    {"CFBundleExecutable": "Sparkle"},
                )
                os.symlink(version_name, framework / "Versions" / "Current")
                for platform in (ApplePlatform.macos, ApplePlatform.mac_catalyst):
                    self.assertEqual(
                        framework / "Versions" / "Current" / "Sparkle",
                        _find_executable_for_signed_path(framework, platform),
                    )

    def test_versioned_macos_framework_without_current_symlink_returns_none(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as directory:
            framework = Path(directory) / "Sparkle.framework"
            _write_plist(
                framework / "Versions" / "A" / "Resources" / "Info.plist",
                {"CFBundleExecutable": "Sparkle"},
            )
            self.assertIsNone(
                _find_executable_for_signed_path(framework, ApplePlatform.macos)
            )
