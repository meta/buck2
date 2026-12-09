#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# Runs an MSVC-style linker for rustc with the `symbols.o` from rustc's randomly
# named temp directory copied to `<out>.symbols.o`, so the PDB records a stable path.
#
#   link_stable_symbols.py <linker> <linker args...>

import os
import re
import shutil
import subprocess
import sys

_RUSTC_TEMP_DIR = r"[\\/]rustc[0-9A-Za-z]{6}[\\/]"
_SYMBOLS_OBJECT = re.compile(_RUSTC_TEMP_DIR + r"symbols\.o$")
_RESPONSE_FILE = re.compile(r"^@.*" + _RUSTC_TEMP_DIR + r"linker-arguments$")


def is_rustc_response_file(arg: str) -> bool:
    return _RESPONSE_FILE.search(arg) is not None


def read_response_file(arg: str) -> str:
    with open(arg[1:], encoding="utf-16", newline="") as f:
        return f.read()


def write_response_file(arg: str, text: str) -> None:
    with open(arg[1:], "w", encoding="utf-16", newline="") as f:
        f.write(text)


def expand_args(args: list[str]) -> list[str]:
    expanded = []
    for arg in args:
        if not is_rustc_response_file(arg):
            expanded.append(arg)
            continue
        for line in read_response_file(arg).splitlines():
            expanded.append(line.strip().strip('"'))
    return expanded


def find_output(args: list[str]) -> str | None:
    for arg in args:
        if arg.upper().startswith("/OUT:"):
            return arg[len("/OUT:") :]
    return None


def find_symbols_object(args: list[str]) -> str | None:
    for arg in args:
        if _SYMBOLS_OBJECT.search(arg):
            return arg
    return None


def replace_symbols_object(args: list[str], symbols: str, stable: str) -> list[str]:
    replaced = []
    for arg in args:
        if arg == symbols:
            replaced.append(stable)
            continue
        if is_rustc_response_file(arg):
            text = read_response_file(arg)
            write_response_file(arg, text.replace(symbols, stable))
        replaced.append(arg)
    return replaced


def main() -> int:
    linker, *args = sys.argv[1:]

    expanded = expand_args(args)
    output = find_output(expanded)
    symbols = find_symbols_object(expanded)
    if output is None or symbols is None:
        return subprocess.call([linker, *args])

    stable = output + ".symbols.o"
    shutil.copyfile(symbols, stable)
    try:
        args = replace_symbols_object(args, symbols, stable)
        return subprocess.call([linker, *args])
    finally:
        os.remove(stable)


if __name__ == "__main__":
    sys.exit(main())
