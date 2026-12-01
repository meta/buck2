#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

#
# Neutral variant of hmap_wrapper.py for construction toolchains: the
# headermap writer is inlined (adapted from LLVM's hmaptool, Apache-2.0
# with LLVM exceptions) so the tool needs no config-bound file dependency
# and can resolve under an unspecified exec platform.

import argparse
import itertools
import json
import os
import shlex
import struct
import sys
import tempfile


def _hmap_hash(s: str) -> int:
    return sum((ord(c.lower()) * 13 for c in s), 0)


class _StringTable:
    def __init__(self) -> None:
        self.table = "\0"
        self.offsets = {}

    def add(self, string: str) -> int:
        offset = self.offsets.get(string)
        if offset:
            return offset
        offset = len(self.table)
        self.table += string + "\0"
        self.offsets[string] = offset
        return offset


def _next_power_of_two(value: int) -> int:
    return 1 if value == 0 else 2 ** (value - 1).bit_length()


def _write_hmap(mappings: dict, output_path: str) -> None:
    num_buckets = _next_power_of_two(len(mappings) * 3)
    table = [(0, 0, 0) for _ in range(num_buckets)]
    max_value_len = 0
    strtable = _StringTable()
    for key, value in mappings.items():
        max_value_len = max(max_value_len, len(value))
        key_idx = strtable.add(key)
        prefix, suffix = os.path.split(value)
        prefix += value[len(prefix) : len(value) - len(suffix)]
        prefix_idx = strtable.add(prefix)
        suffix_idx = strtable.add(suffix)
        h = _hmap_hash(key)
        for i in range(num_buckets):
            idx = (h + i) % num_buckets
            if table[idx][0] == 0:
                table[idx] = (key_idx, prefix_idx, suffix_idx)
                break
        else:
            raise RuntimeError("headermap hash table full")

    header_fmt = "<HHIIII"
    header_size = struct.calcsize(header_fmt)
    bucket_fmt = "<III"
    bucket_size = struct.calcsize(bucket_fmt)
    strtable_offset = 4 + header_size + num_buckets * bucket_size
    header = (1, 0, strtable_offset, len(mappings), num_buckets, max_value_len)
    with open(output_path, "wb") as f:
        f.write(b"pamh")
        f.write(struct.pack(header_fmt, *header))
        for bucket in table:
            f.write(struct.pack(bucket_fmt, *bucket))
        f.write(strtable.table.encode())


def main(argv) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", required=True)
    parser.add_argument("--mappings-file", required=True)
    parser.add_argument("--project-root-file", required=False)
    args = parser.parse_args(argv[1:])

    with open(args.mappings_file, "r") as argsfile:
        mapping_args = shlex.split(argsfile.read())

    if len(mapping_args) % 2 != 0:
        parser.error("mappings must be dest-source pairs")

    mappings = {}
    for src, dst in itertools.zip_longest(*([iter(mapping_args)] * 2)):
        mappings[src] = dst
        mappings[dst] = dst

    with tempfile.TemporaryDirectory() as td:
        output_filename = os.path.join(td, "output")
        with open(output_filename, mode="w") as tf:
            json.dump({"mappings": mappings}, tf, sort_keys=True, indent=2)
        with open(output_filename, "r") as tf:
            data = json.load(tf)
        _write_hmap(data["mappings"], args.output)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
