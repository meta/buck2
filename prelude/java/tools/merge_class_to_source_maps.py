# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import argparse
import io
import json
import os
import pathlib
import re
import sys


_LEADING_JAR_PATH_RE = re.compile(rb'^\{\s*"jarPath"\s*:\s*"([^"\\]*)"')


def read_jar_paths(path):
    jar_paths = {}
    with open(path) as f:
        for line in f:
            line = line.rstrip("\n")
            if line:
                original, replacement = line.split("\t", 1)
                jar_paths[original] = replacement
    return jar_paths


def _is_pure_parent_relpath(rel_dir, sep):
    return all(part == ".." for part in rel_dir.split(sep))


def _make_relpath_fn(relative_to):
    base_abs = os.path.abspath(relative_to)
    sep = os.path.sep
    altsep = os.path.altsep
    # Maps parent directory -> cached relative path, or None when the directory is
    # a strict ancestor of base_abs (where appending a child could step toward base_abs).
    dir_cache = {}

    def fast_relpath(path):
        if altsep and altsep in path:
            return os.path.relpath(path, base_abs)
        head, tail = os.path.split(path)
        if not head or not tail or tail in (".", ".."):
            return os.path.relpath(path, base_abs)
        if head in dir_cache:
            rel_dir = dir_cache[head]
        else:
            computed = os.path.relpath(head, base_abs)
            rel_dir = None if _is_pure_parent_relpath(computed, sep) else computed
            dir_cache[head] = rel_dir
        if rel_dir is None:
            return os.path.relpath(path, base_abs)
        if rel_dir == ".":
            return tail
        return rel_dir + sep + tail

    return fast_relpath


def _is_binary_stream(output):
    return isinstance(output, (io.RawIOBase, io.BufferedIOBase))


def _write_line_bytes(output, data, binary):
    if binary:
        output.write(data)
        output.write(b"\n")
    else:
        output.write(data.decode("utf-8"))
        output.write("\n")


def _is_canonical_single_line_map(data):
    # Producers (`gen_class_to_source_map.py`, `compiler_class_to_source_map.py`) emit a single
    # ASCII JSON line via `json.dump` starting with `{"jarPath": "`. Checking prefix, suffix,
    # single-line, and ASCII ensures empty, BOM, non-UTF-8, or truncated inputs fall back to
    # `json.loads` and fail immediately as before.
    return (
        data.startswith(b'{"jarPath": "')
        and data.endswith(b"}")
        and b"\n" not in data
        and data.isascii()
    )


def _merge_raw(mappings, output, binary):
    loads = json.loads
    dumps = json.dumps
    for mapping in mappings:
        with open(mapping, "rb") as f:
            data = f.read().rstrip(b"\r\n")
        if not _is_canonical_single_line_map(data):
            data = dumps(loads(data.decode("utf-8"))).encode("ascii")
        _write_line_bytes(output, data, binary)


def _merge_jar_paths_only(mappings, output, jar_paths, binary):
    loads = json.loads
    dumps = json.dumps
    for mapping in mappings:
        with open(mapping, "rb") as f:
            data = f.read().rstrip(b"\r\n")
        if _is_canonical_single_line_map(data):
            m = _LEADING_JAR_PATH_RE.match(data)
            if m is not None:
                replacement = jar_paths.get(m.group(1).decode("ascii"))
                if replacement is None:
                    _write_line_bytes(output, data, binary)
                    continue
                spliced = (
                    data[: m.start(1)]
                    + dumps(replacement)[1:-1].encode("ascii")
                    + data[m.end(1) :]
                )
                _write_line_bytes(output, spliced, binary)
                continue
        obj = loads(data.decode("utf-8"))
        obj["jarPath"] = jar_paths.get(obj["jarPath"], obj["jarPath"])
        _write_line_bytes(output, dumps(obj).encode("ascii"), binary)


def _merge_relativized(mappings, output, relative_to, jar_paths, binary):
    loads = json.loads
    dumps = json.dumps
    relpath = _make_relpath_fn(relative_to)
    for mapping in mappings:
        with open(mapping, "rb") as f:
            obj = loads(f.read())
        if jar_paths:
            obj["jarPath"] = jar_paths.get(obj["jarPath"], obj["jarPath"])
        obj["jarPath"] = relpath(obj["jarPath"])
        for class_entry in obj["classes"]:
            src_path = class_entry.get("srcPath")
            if src_path is not None:
                class_entry["srcPath"] = relpath(src_path)
        _write_line_bytes(output, dumps(obj).encode("utf-8"), binary)


def merge_class_to_source_maps(mappings, output, relative_to=None, jar_paths=None):
    binary = _is_binary_stream(output)
    if relative_to is None and not jar_paths:
        _merge_raw(mappings, output, binary)
    elif relative_to is None:
        _merge_jar_paths_only(mappings, output, jar_paths, binary)
    else:
        _merge_relativized(mappings, output, relative_to, jar_paths, binary)


def main(argv):
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", "-o", type=pathlib.Path)
    parser.add_argument(
        "--relative-to",
    )
    parser.add_argument("--mappings", "-m", type=pathlib.Path, required=True)
    parser.add_argument(
        "--jar-paths",
        type=pathlib.Path,
        help="Tab-separated `original replacement` jar paths, one pair per line",
    )
    args = parser.parse_args(argv[1:])

    with open(args.mappings) as f:
        mappings = [line.rstrip("\r\n") for line in f if line.rstrip("\r\n")]
    jar_paths = read_jar_paths(args.jar_paths) if args.jar_paths else None
    if args.output is not None:
        with open(args.output, "wb", buffering=1024 * 1024) as output:
            merge_class_to_source_maps(mappings, output, args.relative_to, jar_paths)
    else:
        merge_class_to_source_maps(
            mappings, sys.stdout.buffer, args.relative_to, jar_paths
        )


if __name__ == "__main__":
    sys.exit(main(sys.argv))
