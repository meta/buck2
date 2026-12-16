#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""Prepares a prebuilt Rust standard library for `prelude//toolchains/rust:sysroot.bzl`.

extract --out DIR ARCHIVE...
    Unpacks Rust distribution tarballs into one directory, dropping the
    `<package>-<version>-<triple>/<component>/` prefix of every entry.

crates --libdir DIR --out DIR --private FILE [--exclude CRATE...] CRATE...
    Copies the rlib and rmeta of each CRATE in DIR to `libCRATE.rlib` and
    `libCRATE.rmeta` in OUT, without the hash in their names, and lists the
    paths of the other rlibs in DIR, except those of --exclude, in FILE.

copy-sysroot --triple TRIPLE --out DIR -- RUSTC...
    Copies the rlibs and rmetas of the standard library for TRIPLE out of the
    sysroot of RUSTC into DIR, with rustup's layout.
"""

import argparse
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path


def _extract(out: Path, archives: list[Path]) -> None:
    for archive in archives:
        with tarfile.open(archive) as tar:
            members = []
            for member in tar:
                # Drop the `<package>-<version>-<triple>/<component>/` prefix.
                parts = member.name.split("/", 2)
                if len(parts) == 3:
                    member.name = parts[2]
                    members.append(member)
            tar.extractall(out, members)


def _crate_name(file_name: str) -> str:
    return file_name.removeprefix("lib").rsplit("-", 1)[0]


def _crates(
    libdir: Path, crates: list[str], exclude: list[str], out: Path, private: Path
) -> None:
    files = {}
    others = []
    for file in sorted(libdir.glob("lib*")):
        if file.suffix not in (".rlib", ".rmeta"):
            continue
        crate = _crate_name(file.name)
        files[(crate, file.suffix)] = file
        if file.suffix == ".rlib" and crate not in crates and crate not in exclude:
            others.append(file)
    out.mkdir(parents=True, exist_ok=True)
    for crate in crates:
        rlib = files.get((crate, ".rlib"))
        if rlib is None:
            sys.exit(f"{libdir} has no `{crate}` crate")
        shutil.copyfile(rlib, out / f"lib{crate}.rlib")
        # Standard libraries before 1.95 embed their metadata in the rlib.
        # rustc ignores an `.rmeta` that is really an rlib once it found the
        # metadata in the rlib.
        shutil.copyfile(files.get((crate, ".rmeta"), rlib), out / f"lib{crate}.rmeta")
    private.write_text("".join(f"{file.as_posix()}\n" for file in others))


def _copy_sysroot(rustc: list[str], triple: str, out: Path) -> None:
    sysroot = subprocess.run(
        [*rustc, "--print", "sysroot"], check=True, capture_output=True, text=True
    ).stdout.strip()
    relative = Path("lib", "rustlib", triple, "lib")
    libdir = Path(sysroot) / relative
    if not libdir.is_dir():
        sys.exit(
            f"The sysroot of `{' '.join(rustc)}`, {sysroot}, has no standard library "
            f"for `{triple}`. With rustup, install it with `rustup target add {triple}`."
        )
    (out / relative).mkdir(parents=True)
    for file in libdir.iterdir():
        if file.suffix in (".rlib", ".rmeta"):
            # A copy rather than a symlink, so that a different standard
            # library is a different input to the actions using it.
            shutil.copyfile(file, out / relative / file.name)


def main() -> None:
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    extract = commands.add_parser("extract")
    extract.add_argument("--out", type=Path, required=True)
    extract.add_argument("archives", type=Path, nargs="+")
    crates = commands.add_parser("crates")
    crates.add_argument("--libdir", type=Path, required=True)
    crates.add_argument("--out", type=Path, required=True)
    crates.add_argument("--private", type=Path, required=True)
    crates.add_argument("--exclude", action="append", default=[])
    crates.add_argument("crates", nargs="+")
    copy_sysroot = commands.add_parser("copy-sysroot")
    copy_sysroot.add_argument("--triple", required=True)
    copy_sysroot.add_argument("--out", type=Path, required=True)
    copy_sysroot.add_argument("rustc", nargs="+")
    args = parser.parse_args()

    if args.command == "extract":
        _extract(args.out, args.archives)
    elif args.command == "crates":
        _crates(args.libdir, args.crates, args.exclude, args.out, args.private)
    elif args.command == "copy-sysroot":
        _copy_sysroot(args.rustc, args.triple, args.out)


if __name__ == "__main__":
    main()
