# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

from __future__ import annotations

import logging
import plistlib
import sys
from pathlib import Path
from xml.parsers.expat import ExpatError

from .apple_platform import ApplePlatform
from .check_adhoc_signature import read_signature_info

_LOGGER: logging.Logger = logging.getLogger(__name__)


def _bundle_plist_and_executable_dir(
    path: Path, platform: ApplePlatform
) -> tuple[Path, Path]:
    """Returns ``(info_plist_path, executable_dir)`` rooted at ``path`` (not bundle-relative).

    Matches Apple bundle layouts (see ``apple_bundle_destination.bzl``).
    """
    if platform.is_desktop():
        if path.suffix == ".framework":
            current_version = path / "Versions" / "Current"
            if current_version.is_dir():
                return (current_version / "Resources" / "Info.plist", current_version)
            if (path / "Resources" / "Info.plist").is_file():
                return (path / "Resources" / "Info.plist", path)
            return (path / "Info.plist", path)
        return (path / "Contents" / "Info.plist", path / "Contents" / "MacOS")
    return (path / "Info.plist", path)


def _find_executable_for_signed_path(
    path: Path, platform: ApplePlatform
) -> Path | None:
    if not path.is_dir():
        return path if path.is_file() else None

    # Bundles without a readable CFBundleExecutable (e.g. resource-only
    # bundles, synthetic test bundles, or versioned frameworks lacking
    # Versions/Current) cannot be proven pre-signed, so callers fall back
    # to the normal signing path.
    info_plist_path, executable_dir = _bundle_plist_and_executable_dir(path, platform)
    try:
        with open(info_plist_path, "rb") as file:
            plist = plistlib.load(file)
    except (OSError, plistlib.InvalidFileException, ExpatError, ValueError):
        return None
    if not isinstance(plist, dict):
        return None
    executable_name = plist.get("CFBundleExecutable")
    if not isinstance(executable_name, str) or not executable_name:
        return None

    return executable_dir / executable_name


def is_fast_adhoc_codesign_allowed(probe_enabled: bool) -> bool:
    if sys.platform == "darwin" or probe_enabled:
        return True
    _LOGGER.info(f"Running on {sys.platform}, fast adhoc signing not allowed")
    return False


def should_skip_adhoc_signing_path(
    path: Path,
    identity_fingerprint: str,
    entitlements_path: Path | None,
    platform: ApplePlatform,
) -> bool:
    _LOGGER.info(
        f"Checking if should skip adhoc signing path `{path}` with identity `{identity_fingerprint}` and entitlements `{entitlements_path}` for platform `{platform}`"
    )

    if identity_fingerprint != "-":
        # Non-adhoc environments _always_ code sign
        _LOGGER.info("  Requested non-adhoc signing, not adhoc skipping signing")
        return False

    if "libclang_rt" in str(path):
        # Sanitizer runtime dylibs require re-signing, even though they're already pre-signed.
        # Otherwise, `codesign` fails to sign the top-level bundle (as the adhoc pre-signed
        # sanitizer dylibs have been signed within a different context).
        return False

    binary = _find_executable_for_signed_path(path, platform)
    if binary is None:
        _LOGGER.info(
            f"  Could not find an executable for `{path}`, not skipping adhoc signing"
        )
        return False

    info = read_signature_info(binary, check_entitlements=entitlements_path is not None)
    if info is None:
        _LOGGER.info("  Could not read signature info, not skipping adhoc signing")
        return False

    is_adhoc, has_entitlements_section = info
    if not is_adhoc:
        _LOGGER.info("  Path is not adhoc signed, not skipping adhoc signing")
        return False

    # The entitlements file can be ignored under adhoc signing because:
    #
    # - Frameworks/dylibs do not need entitlements (they operate under the entitlements of their loading binary)
    # - Apps (+ app extensions) have binaries which embed the entitlements via __entitlements section at link time
    #
    # Note that certain features require non-adhoc signing (e.g., app groups) while other features like keychain
    # and "Sign in with Apple" just need the entitlements present in the binary (which it will per the above).
    if entitlements_path and not has_entitlements_section:
        _LOGGER.info(
            f"  Binary path `{binary}` does not contain entitlements, not skipping adhoc signing"
        )
        return False

    _LOGGER.info(f"  All checks passed for `{path}`, skipping adhoc signing")
    return True
