#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""Fails links whose `#[global_allocator]` would serve only part of the program.

Every Rust module carries weak fallbacks for `__rust_alloc` and its kin, so a
`#[global_allocator]` serves only the module it is linked into, unless
`--forwarded` says the fallbacks forward to it (an executable on ELF).

`scan` writes a file that is empty unless a crate's metadata says it declares a
`#[global_allocator]`. `check` reads the scans of the crates in a link.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

HAS_GLOBAL_ALLOCATOR = re.compile(r"\bhas_global_allocator (true|false)\b")
# rustc also reports the allocator shims, which define the fallbacks, as
# declaring one. See `allocator_shim.rs`.
SHIM = re.compile(r"\bBUCK2_ALLOCATOR_SHIM\b")


def ls(rustc: list[str], kind: str, metadata: Path) -> str:
    return subprocess.run(
        [*rustc, f"-Zls={kind}", str(metadata)],
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    ).stdout


def declares(rustc: list[str], metadata: Path) -> bool:
    found = HAS_GLOBAL_ALLOCATOR.search(ls(rustc, "root", metadata))
    if not found:
        sys.exit(f"error: no `has_global_allocator` in `rustc -Zls=root {metadata}`")
    if found.group(1) == "false":
        return False
    return not SHIM.search(ls(rustc, "items", metadata))


def check(args: argparse.Namespace) -> str | None:
    static = [label for label, scan in args.static_lib if Path(scan).read_text()]
    shared = [label for label, scan in args.shared_lib if Path(scan).read_text()]
    if len(static + shared) > 1:
        return (
            f"{args.label} links more than one `#[global_allocator]`: "
            f"{', '.join(static + shared)}. A program can have only one."
        )

    if static and not args.forwarded:
        libs = [label for label, _ in args.shared_lib]
        example = next((label for label in libs if label.endswith(":std")), libs[0])
        if args.kind == "library":
            fix = "Declare the `#[global_allocator]` in the binary instead."
        else:
            fix = f'Link {args.label} statically (`link_style = "static"`).'
        return (
            f"{static[0]} declares a `#[global_allocator]`, but {args.label} links other "
            f"Rust libraries as shared libraries, like {example}, which keep their own "
            f"fallback allocator. {fix}"
        )

    if shared and args.kind != "library":
        fix = (
            f"Declare it in {args.label}, or link" if args.kind == "binary" else "Link"
        )
        return (
            f"{shared[0]} declares a `#[global_allocator]` in its shared library, "
            f"which the Rust code linked into {args.label} doesn't use. {fix} "
            f'{args.label} statically (`link_style = "static"`).'
        )
    return None


def main() -> None:
    parser = argparse.ArgumentParser()
    modes = parser.add_subparsers(dest="mode", required=True)

    scan_args = modes.add_parser("scan")
    scan_args.add_argument("--out", type=Path, required=True)
    scan_args.add_argument("--metadata", type=Path, required=True)
    scan_args.add_argument("rustc", nargs=argparse.REMAINDER)

    check_args = modes.add_parser("check")
    check_args.add_argument("--out", type=Path, required=True)
    check_args.add_argument("--label", required=True)
    check_args.add_argument(
        "--kind", choices=["binary", "library", "extension"], required=True
    )
    check_args.add_argument("--forwarded", action="store_true")
    # The crates linked statically into this module, and those linked as shared
    # libraries.
    for flag in ["--static-lib", "--shared-lib"]:
        check_args.add_argument(
            flag, nargs=2, metavar=("LABEL", "SCAN"), action="append", default=[]
        )

    args = parser.parse_args()
    if args.mode == "scan":
        args.out.write_text("true\n" if declares(args.rustc, args.metadata) else "")
        return

    error = check(args)
    if error:
        sys.exit("error: " + error)
    args.out.write_text("")


if __name__ == "__main__":
    main()
