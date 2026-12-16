# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""Extract the ProGuard consumer rules library jars ship for their users.

Library jars carry them under `META-INF/com.android.tools/<shrinker>/` or, in the legacy
layout, `META-INF/proguard/`. As in the Android Gradle Plugin, a jar that has any
`META-INF/com.android.tools/` entry provides only its `proguard/` files, otherwise its
`META-INF/proguard/` files. They are concatenated, jar by jar in the order given, into one
output, empty when there are none.
"""

import argparse
import zipfile
from collections.abc import Sequence

_ANDROID_TOOLS = "META-INF/com.android.tools/"
_PROGUARD_SPECIFIC = _ANDROID_TOOLS + "proguard/"
_GENERIC = "META-INF/proguard/"


def _rules(jar: str) -> bytes:
    with zipfile.ZipFile(jar) as z:
        names = sorted(z.namelist())
        prefix = (
            _PROGUARD_SPECIFIC
            if any(n.startswith(_ANDROID_TOOLS) for n in names)
            else _GENERIC
        )
        return b"".join(
            f"# From {name}\n".encode() + z.read(name) + b"\n"
            for name in names
            if name.startswith(prefix) and not name.endswith("/")
        )


def extract(jars: Sequence[str], output: str) -> None:
    with open(output, "wb") as out:
        for jar in jars:
            out.write(_rules(jar))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, fromfile_prefix_chars="@")
    parser.add_argument("--jar", action="append", required=True)
    parser.add_argument("--output", required=True)
    args = parser.parse_args()
    extract(args.jar, args.output)


if __name__ == "__main__":
    main()
