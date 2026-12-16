# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

from __future__ import annotations

import argparse
import json
import os
import sys
import zipfile
from collections.abc import Iterable

from class_to_source_map import write_source_jar_entry

_SOURCE_EXTENSIONS = (".java", ".kt")


def _is_ident_start(ch: str) -> bool:
    return ch == "_" or ch == "$" or ch.isalpha()


def _is_ident_part(ch: str) -> bool:
    return ch == "_" or ch == "$" or ch.isalnum()


def _skip_block_comment(source: str, i: int, is_kotlin: bool) -> int:
    n, i, depth = len(source), i + 2, 1
    if not is_kotlin and type(source) is str:
        return end + 2 if (end := source.find("*/", i)) != -1 else n
    while i < n and depth > 0:
        if is_kotlin and source.startswith("/*", i):
            depth += 1
            i += 2
        elif source.startswith("*/", i):
            depth -= 1
            i += 2
        else:
            i += 1
    return i


def _skip_ws_and_comments(source: str, i: int, is_kotlin: bool) -> int:
    n = len(source)
    while i < n:
        if source[i].isspace():
            i += 1
        elif source.startswith("//", i):
            nl = source.find("\n", i + 2)
            i = n if nl == -1 else nl + 1
        elif source.startswith("/*", i):
            i = _skip_block_comment(source, i, is_kotlin)
        else:
            break
    return i


def _skip_string_literal(source: str, i: int, is_kotlin: bool) -> int:
    n = len(source)
    if is_kotlin and source.startswith('"""', i):
        end = source.find('"""', i + 3)
        return n if end == -1 else end + 3
    quote = source[i]
    i += 1
    while i < n:
        if source[i] == "\\":
            i += 2
        elif source[i] == quote:
            return i + 1
        else:
            i += 1
    return n


def _skip_balanced(
    source: str, i: int, open_ch: str, close_ch: str, is_kotlin: bool
) -> int:
    n = len(source)
    if i >= n or source[i] != open_ch:
        return i
    depth = 1
    i += 1
    while i < n and depth > 0:
        ch = source[i]
        if ch in ('"', "'"):
            i = _skip_string_literal(source, i, is_kotlin)
        elif source.startswith("//", i):
            nl = source.find("\n", i + 2)
            i = n if nl == -1 else nl + 1
        elif source.startswith("/*", i):
            i = _skip_block_comment(source, i, is_kotlin)
        elif ch == open_ch:
            depth += 1
            i += 1
        elif ch == close_ch:
            depth -= 1
            i += 1
        else:
            i += 1
    return i


def _read_ident(source: str, i: int, is_kotlin: bool) -> tuple[str | None, int, bool]:
    n = len(source)
    if i >= n:
        return None, i, False
    if is_kotlin and source[i] == "`":
        end = source.find("`", i + 1)
        if end == -1:
            return None, n, True
        return source[i + 1 : end], end + 1, True
    if not _is_ident_start(source[i]):
        return None, i, False
    start = i
    i += 1
    while i < n and _is_ident_part(source[i]):
        i += 1
    return source[start:i], i, False


def _skip_qualified_name(source: str, i: int, is_kotlin: bool) -> int:
    ident, i, _ = _read_ident(source, i, is_kotlin)
    if ident is None:
        return i
    while True:
        nxt = _skip_ws_and_comments(source, i, is_kotlin)
        if nxt >= len(source) or source[nxt] != ".":
            return i
        nxt = _skip_ws_and_comments(source, nxt + 1, is_kotlin)
        seg, after, _ = _read_ident(source, nxt, is_kotlin)
        if seg is None:
            return i
        i = after


def _skip_annotation(source: str, i: int, is_kotlin: bool) -> int:
    # Advance past `@` and either `@file:[...]` or `@[target:]QualifiedName[<...>][(...)]`.
    i = _skip_ws_and_comments(source, i + 1, is_kotlin)
    i = _skip_qualified_name(source, i, is_kotlin)
    i = _skip_ws_and_comments(source, i, is_kotlin)
    if is_kotlin and i < len(source) and source[i] == ":":
        i = _skip_ws_and_comments(source, i + 1, is_kotlin)
        if i < len(source) and source[i] == "[":
            return _skip_balanced(source, i, "[", "]", is_kotlin)
        i = _skip_qualified_name(source, i, is_kotlin)
        i = _skip_ws_and_comments(source, i, is_kotlin)
    if i < len(source) and source[i] == "<":
        i = _skip_balanced(source, i, "<", ">", is_kotlin)
        i = _skip_ws_and_comments(source, i, is_kotlin)
    if i < len(source) and source[i] == "(":
        i = _skip_balanced(source, i, "(", ")", is_kotlin)
    return i


def parse_package(source: str, *, is_kotlin: bool) -> str:
    """Return the declared package name of a Java or Kotlin file, or '' if none."""
    i = 1 if source.startswith("\ufeff") else 0
    n = len(source)
    while i < n:
        i = _skip_ws_and_comments(source, i, is_kotlin)
        if i >= n:
            return ""
        if source[i] == "@":
            nxt = _skip_annotation(source, i, is_kotlin)
            if nxt <= i:
                return ""
            i = nxt
            continue
        break

    keyword, i, escaped = _read_ident(source, i, is_kotlin)
    if keyword != "package" or escaped:
        return ""

    i = _skip_ws_and_comments(source, i, is_kotlin)
    first, i, _ = _read_ident(source, i, is_kotlin)
    if first is None:
        return ""

    segments = [first]
    while True:
        nxt = _skip_ws_and_comments(source, i, is_kotlin)
        if nxt >= n or source[nxt] != ".":
            break
        nxt = _skip_ws_and_comments(source, nxt + 1, is_kotlin)
        seg, after, _ = _read_ident(source, nxt, is_kotlin)
        if seg is None:
            break
        segments.append(seg)
        i = after
    return ".".join(segments)


def _archive_path_for_source(source_path: str) -> str:
    is_kotlin = source_path.endswith(".kt")
    with open(source_path, encoding="utf-8", errors="replace") as f:
        package = parse_package(f.read(), is_kotlin=is_kotlin)
    package_dir = package.replace(".", "/")
    source_name = os.path.basename(source_path)
    return f"{package_dir}/{source_name}" if package_dir else source_name


def generate_sources_jar(
    source_paths: Iterable[str],
    output: str,
    *,
    source_map: str | None = None,
) -> None:
    seen_sources: set[str] = set()
    written_archives: set[str] = set()
    entries: list[dict[str, str]] = []

    with zipfile.ZipFile(output, "w") as sources_jar:
        for source_path in source_paths:
            if not source_path.endswith(_SOURCE_EXTENSIONS):
                continue
            normalized = os.path.normpath(source_path).replace("\\", "/")
            if normalized in seen_sources:
                continue
            seen_sources.add(normalized)
            archive_path = _archive_path_for_source(source_path)
            entries.append({"archivePath": archive_path, "srcPath": source_path})
            if archive_path not in written_archives:
                written_archives.add(archive_path)
                write_source_jar_entry(sources_jar, archive_path, source_path)

    if source_map is not None:
        with open(source_map, "w", encoding="utf-8") as f:
            json.dump({"sources": entries}, f)
            f.write("\n")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(fromfile_prefix_chars="@")
    parser.add_argument("--output", "-o", required=True)
    parser.add_argument("--source-map", required=False)
    parser.add_argument("sources", nargs="*")
    args = parser.parse_args(argv[1:])
    generate_sources_jar(args.sources, args.output, source_map=args.source_map)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
