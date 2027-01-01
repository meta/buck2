#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.


import argparse
import json
import os
import re
import sys

from walk_source_dir import walk_source_dir


def main(argv: list[str]) -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", type=argparse.FileType("w"), default=sys.stdout)
    parser.add_argument("--origin", help="description of source origin")
    parser.add_argument("--prefix", help="prefix to prepend to destinations")
    parser.add_argument("--exclude", help="RE pattern to exclude files")
    parser.add_argument("extracted", help="path to directory of sources")
    args = parser.parse_args(argv[1:])

    exclude = None
    if args.exclude:
        exclude = re.compile(args.exclude)

    entries = []
    for root, dirs, files in walk_source_dir(args.extracted):
        # Ensure a consistent iteration order.
        # Sorting dirs in place affects the future iteration
        # order of walk_source_dir.
        dirs.sort()
        files.sort()
        for name in files:
            path = os.path.join(root, name)
            if exclude is not None and exclude.search(path):
                continue
            dest = os.path.relpath(path, args.extracted)
            if args.prefix is not None:
                dest = os.path.join(args.prefix, dest)
            entry = [dest, path]
            if args.origin is not None:
                entry.append(args.origin)
            entries.append(entry)

    json.dump(entries, args.output, indent=2)
    args.output.close()


sys.exit(main(sys.argv))
