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
from unittest import mock

from .apple_platform import ApplePlatform
from .check_adhoc_signature_test import (
    _CS_ADHOC,
    _CS_LINKER_SIGNED,
    _CS_RUNTIME,
    _make_superblob,
    _make_thin_macho,
)
from .fast_adhoc import (
    _find_executable_for_signed_path,
    is_fast_adhoc_codesign_allowed,
    should_skip_adhoc_signing_path,
)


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


class IsFastAdhocCodesignAllowedTest(unittest.TestCase):
    def test_darwin_always_allowed(self) -> None:
        with mock.patch("apple.tools.code_signing.fast_adhoc.sys.platform", "darwin"):
            self.assertTrue(is_fast_adhoc_codesign_allowed(probe_enabled=False))
            self.assertTrue(is_fast_adhoc_codesign_allowed(probe_enabled=True))

    def test_non_darwin_respects_probe_enabled(self) -> None:
        with mock.patch("apple.tools.code_signing.fast_adhoc.sys.platform", "linux"):
            self.assertTrue(is_fast_adhoc_codesign_allowed(probe_enabled=True))
            self.assertFalse(is_fast_adhoc_codesign_allowed(probe_enabled=False))


class ShouldSkipAdhocSigningPathTest(unittest.TestCase):
    def test_skips_adhoc_signed_ios_and_desktop_bundles(self) -> None:
        adhoc_bin = _make_thin_macho(
            superblob=_make_superblob(_CS_ADHOC | _CS_LINKER_SIGNED)
        )
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            ios_fw = root / "IosFw.framework"
            _write_plist(ios_fw / "Info.plist", {"CFBundleExecutable": "IosFw"})
            (ios_fw / "IosFw").write_bytes(adhoc_bin)
            self.assertTrue(
                should_skip_adhoc_signing_path(
                    ios_fw, "-", None, ApplePlatform.ios_simulator
                )
            )

            versioned_fw = root / "Versioned.framework"
            _write_plist(
                versioned_fw / "Versions" / "A" / "Resources" / "Info.plist",
                {"CFBundleExecutable": "Versioned"},
            )
            (versioned_fw / "Versions" / "A" / "Versioned").write_bytes(adhoc_bin)
            os.symlink("A", versioned_fw / "Versions" / "Current")
            self.assertTrue(
                should_skip_adhoc_signing_path(
                    versioned_fw, "-", None, ApplePlatform.macos
                )
            )

            unversioned_fw = root / "Unversioned.framework"
            _write_plist(
                unversioned_fw / "Resources" / "Info.plist",
                {"CFBundleExecutable": "Unversioned"},
            )
            (unversioned_fw / "Unversioned").write_bytes(adhoc_bin)
            self.assertTrue(
                should_skip_adhoc_signing_path(
                    unversioned_fw, "-", None, ApplePlatform.macos
                )
            )

            for ext in (".xpc", ".bundle", ".qlgenerator"):
                bundle = root / f"Helper{ext}"
                _write_plist(
                    bundle / "Contents" / "Info.plist", {"CFBundleExecutable": "Helper"}
                )
                exe = bundle / "Contents" / "MacOS" / "Helper"
                exe.parent.mkdir(parents=True, exist_ok=True)
                exe.write_bytes(adhoc_bin)
                self.assertTrue(
                    should_skip_adhoc_signing_path(
                        bundle, "-", None, ApplePlatform.macos
                    )
                )

            dylib = root / "libswiftCore.dylib"
            dylib.write_bytes(adhoc_bin)
            self.assertTrue(
                should_skip_adhoc_signing_path(dylib, "-", None, ApplePlatform.macos)
            )

    def test_does_not_skip_non_adhoc_sanitizer_unsigned_or_non_macho(self) -> None:
        adhoc_bin = _make_thin_macho(superblob=_make_superblob(_CS_ADHOC))
        cert_bin = _make_thin_macho(superblob=_make_superblob(_CS_RUNTIME))
        unsigned_bin = _make_thin_macho(superblob=None)

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            adhoc_file = root / "adhoc.dylib"
            adhoc_file.write_bytes(adhoc_bin)
            self.assertFalse(
                should_skip_adhoc_signing_path(
                    adhoc_file, "DEADBEEF", None, ApplePlatform.ios_simulator
                )
            )

            sanitizer = root / "libclang_rt.asan_iossim_dynamic.dylib"
            sanitizer.write_bytes(adhoc_bin)
            self.assertFalse(
                should_skip_adhoc_signing_path(
                    sanitizer, "-", None, ApplePlatform.ios_simulator
                )
            )

            cert_file = root / "cert.dylib"
            cert_file.write_bytes(cert_bin)
            self.assertFalse(
                should_skip_adhoc_signing_path(
                    cert_file, "-", None, ApplePlatform.ios_simulator
                )
            )

            unsigned_file = root / "unsigned.dylib"
            unsigned_file.write_bytes(unsigned_bin)
            self.assertFalse(
                should_skip_adhoc_signing_path(
                    unsigned_file, "-", None, ApplePlatform.ios_simulator
                )
            )

            script = root / "helper.sh"
            script.write_text("#!/bin/sh\n")
            self.assertFalse(
                should_skip_adhoc_signing_path(script, "-", None, ApplePlatform.macos)
            )

            resource_bundle = root / "Resources.bundle"
            _write_plist(resource_bundle / "Contents" / "Info.plist", {})
            self.assertFalse(
                should_skip_adhoc_signing_path(
                    resource_bundle, "-", None, ApplePlatform.macos
                )
            )

    def test_entitlements_section_required_when_entitlements_path_provided(
        self,
    ) -> None:
        with_ent = _make_thin_macho(
            segments=[(b"__TEXT", [b"__entitlements"])],
            superblob=_make_superblob(_CS_ADHOC | _CS_LINKER_SIGNED),
        )
        without_ent = _make_thin_macho(
            segments=[(b"__TEXT", [b"__text"])],
            superblob=_make_superblob(_CS_ADHOC | _CS_LINKER_SIGNED),
        )
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            ent_plist = root / "Entitlements.plist"
            ent_plist.write_text("<plist/>")

            app = root / "App.app"
            _write_plist(app / "Info.plist", {"CFBundleExecutable": "App"})
            (app / "App").write_bytes(with_ent)
            self.assertTrue(
                should_skip_adhoc_signing_path(
                    app, "-", ent_plist, ApplePlatform.ios_simulator
                )
            )

            (app / "App").write_bytes(without_ent)
            self.assertFalse(
                should_skip_adhoc_signing_path(
                    app, "-", ent_plist, ApplePlatform.ios_simulator
                )
            )
