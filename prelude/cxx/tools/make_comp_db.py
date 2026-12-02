#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""
Utility to create compilation DBs

$ make_comp_db.py gen --output=entry.json foo.cpp -- g++ -c -fPIC
$ make_comp_db.py gen --output=entry2.json foo2.cpp -- g++ -c -fPIC
$ make_comp_db.py gen-batch --batch=b.txt --anchor-entry=out/foo.cpp.comp_db.json \\
    --db=comp_db.json
$ make_comp_db.py merge --output=comp_db.json entry.json entry2.json

gen-batch writes the same entries as one `gen` per source and, with --db, the same
compilation DB as `merge` of those entries in batch order. The batch file holds one
argument per line. A compile-command block is its separator line and the arguments
the sources of one extension share; a source's block is its separator line, the index
of its compile-command block, the entry's path under the entries' directory, the file
name, its directory and then its own arguments. --anchor-entry is the first entry's
full path; it ends with the first source block's path.
"""

import argparse
import json
import os
import shlex
import sys
from collections.abc import Sequence
from pathlib import Path
from typing import List, TextIO, TypedDict

GEN_BATCH_CMD_SEPARATOR = "--mk-comp-db-cmd"
GEN_BATCH_ENTRY_SEPARATOR = "--mk-comp-db-entry"


class BatchEntry(TypedDict):
    filename: str
    directory: list[str]
    arguments: list[str]


class ResponseFileExpansion:
    """Expand and memoize response files for one build action."""

    def __init__(self) -> None:
        self._expanded: dict[str, list[str]] = {}
        self._active: set[str] = set()

    def expand(self, arguments: Sequence[str]) -> list[str]:
        result: list[str] = []
        for arg in arguments:
            if not arg.startswith("@"):
                result.append(arg)
                continue
            result.extend(self._expand_file(arg[1:]))
        return result

    def _expand_file(self, filename: str) -> list[str]:
        if filename in self._expanded:
            return self._expanded[filename]
        if filename in self._active:
            raise ValueError(f"recursive compiler argument file: {filename}")
        self._active.add(filename)
        try:
            with open(filename) as argsfile:
                lines = [" ".join(shlex.split(line)) for line in argsfile]
            expanded = self.expand(lines)
            self._expanded[filename] = expanded
            return expanded
        finally:
            self._active.remove(filename)


def write_batch(rows: Sequence[BatchEntry], output: TextIO) -> None:
    expansion = ResponseFileExpansion()
    entries = []
    for row in rows:
        (directory,) = row["directory"]
        entries.append(
            {
                "file": directory + "/" + row["filename"],
                "directory": ".",
                "arguments": expansion.expand(row["arguments"]),
            }
        )
    json.dump(entries, output, indent=2)


def batch(args: argparse.Namespace) -> None:
    with Path(args.manifest).open() as manifest:
        write_batch(json.load(manifest), args.output)
    args.output.close()


def process_arguments(arguments: Sequence[str]) -> list[str]:
    """
    Process arguments to expand argsfiles.
    """

    combined_arguments = []
    for arg in arguments:
        if arg.startswith("@"):
            with open(arg[1:]) as argsfile:
                # The argsfile's arguments are separated by newlines; we
                # don't want those included in the argument list.
                lines = [" ".join(shlex.split(line)) for line in argsfile.readlines()]
                # Support nested argsfiles.
                combined_arguments.extend(process_arguments(lines))
        else:
            combined_arguments.append(arg)
    return combined_arguments


def gen(args: argparse.Namespace) -> None:
    """
    Generate a single compilation command in JSON form.
    """

    write_entry(args.output, args.filename, args.directory, args.arguments)


def write_entry(output, filename: str, directory: str, arguments: List[str]) -> dict:
    entry = {}
    entry["file"] = directory + "/" + filename
    entry["directory"] = "."
    entry["arguments"] = process_arguments(arguments)

    json.dump(entry, output, indent=2)
    output.close()
    return entry


def read_batch(path: str) -> tuple:
    """
    -> (compile-command blocks, source blocks) of a gen-batch batch file.
    """
    cmds = []
    blocks = []
    current = None
    # newline="": a "\r" inside an argument stays part of it, as on gen's argv. Buck's
    # write joins the lines with "\n" (on Windows too) and writes nothing after the last,
    # so an empty last line is an empty argument, which gen keeps.
    with open(path, encoding="utf-8", newline="") as batch:
        lines = batch.read().split("\n")
    for line in lines:
        if line == GEN_BATCH_CMD_SEPARATOR:
            cmds.append([])
            current = cmds[-1]
        elif line == GEN_BATCH_ENTRY_SEPARATOR:
            blocks.append([])
            current = blocks[-1]
        elif current is not None:
            current.append(line)
        elif line:
            raise ValueError(f"{path}: argument before the first separator")
    if not blocks or any(len(block) < 4 for block in blocks):
        raise ValueError(f"{path}: no entries, or an entry without its command or path")
    for block in blocks:
        if not block[0].isdigit() or int(block[0]) >= len(cmds):
            raise ValueError(
                f"{path}: entry {block[1]} names compile command {block[0]},"
                f" not one of {len(cmds)}"
            )
    return cmds, blocks


def gen_batch(args: argparse.Namespace) -> None:
    """
    Generate the compilation commands of several sources, one JSON file each, and with
    --db the compilation DB of them all.
    """
    cmds, blocks = read_batch(args.batch)
    # Buck may render the anchor with Windows separators; the entry paths use "/".
    anchor = args.anchor_entry.replace("\\", "/")
    suffix = "/" + blocks[0][1]
    if not anchor.endswith(suffix):
        raise ValueError(f"{anchor}: does not end with the first entry's path {suffix}")
    root = anchor[: -len(suffix)]

    # Every source of a compile-command block shares its argsfiles: expand them once.
    expanded_cmds = [process_arguments(cmd) for cmd in cmds]
    entries = []
    for block in blocks:
        output = os.path.join(root, block[1])
        os.makedirs(os.path.dirname(output), exist_ok=True)
        arguments = expanded_cmds[int(block[0])] + block[4:]
        entries.append(write_entry(open(output, "w"), block[2], block[3], arguments))
    if args.db:
        with open(args.db, "w") as db:
            json.dump(entries, db, indent=2)


def merge(args: argparse.Namespace) -> None:
    """
    Merge multiple compilation DB commands into a single DB.
    """

    entries = []
    for entry in args.entries:
        if entry.startswith("@"):
            with open(entry[1:]) as argsfile:
                sub_entries = map(str.strip, argsfile.readlines())

                for sub_entry in sub_entries:
                    with open(sub_entry) as g:
                        entries.append(json.load(g))
        else:
            with open(entry) as f:
                entries.append(json.load(f))

    json.dump(entries, args.output, indent=2)
    args.output.close()


def main(argv: Sequence[str]) -> int:
    parser = argparse.ArgumentParser()
    subparsers = parser.add_subparsers()

    parser_gen = subparsers.add_parser("gen")
    parser_gen.add_argument("--output", type=argparse.FileType("w"), default=sys.stdout)
    parser_gen.add_argument("filename")
    parser_gen.add_argument("directory")
    parser_gen.add_argument("arguments", nargs="*")
    parser_gen.set_defaults(func=gen)

    parser_gen_batch = subparsers.add_parser("gen-batch")
    parser_gen_batch.add_argument("--batch", required=True)
    parser_gen_batch.add_argument("--anchor-entry", required=True)
    parser_gen_batch.add_argument("--db")
    parser_gen_batch.set_defaults(func=gen_batch)

    parser_merge = subparsers.add_parser("merge")
    parser_merge.add_argument(
        "--output", type=argparse.FileType("w"), default=sys.stdout
    )
    parser_merge.add_argument("entries", nargs="*")
    parser_merge.set_defaults(func=merge)

    parser_batch = subparsers.add_parser("batch")
    parser_batch.add_argument(
        "--output", type=argparse.FileType("w"), default=sys.stdout
    )
    parser_batch.add_argument("manifest")
    parser_batch.set_defaults(func=batch)

    args = parser.parse_args(argv[1:])
    args.func(args)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
