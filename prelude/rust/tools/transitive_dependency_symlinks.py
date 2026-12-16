#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# A tool to produce a directory structure compatible with rustc's `-Ldependency`
# flag for simple and dynamically named crates.
#
# Rustc needs all the .rlib files which are transitive dependencies of the crate
# being built. Importantly, the filename for each rlib must contain the correct
# crate name or else rustc won't find the file.
#
# Most crates have a crate name determined during analysis: value of the `crate`
# attribute, or derived using a simple heuristic from the rust_library target's
# `name` attribute. For these it's easy to give the rlib a correct filename up
# front and use buck's `ctx.actions.symlinked_dir` to collect them into a
# directory. These do not go through this tool.
#
# Crates that use `crate_dynamic` have a crate name computed at build time, for
# example by extracting the name from a .thrift file. Buck needs a filename at
# analysis time for all artifacts, so we name those rlib files using a
# provisional name and then this tool at build time will symlink them under the
# real crate name that rustc will recognize.
#
# Example:
#
#     transitive_dependency_symlinks.py \
#         --out-dir path/to/out \
#         --artifacts path/to/artifacts.json
#
# The input file artifacts.json has two arrays of pairs, "crates" and "proc_macros".
# The first element is the path of an artifact, the second element is an optional path to a file
# containing the build-time crate name for that artifact. An entry of "crates" is null if there
# is no artifact: the crate was not built in the form that was asked for, or the entry is for
# something in the dependency graph that is not a crate.
#
#     {
#         "crates": [
#             [ "../../libprovisional.rlib", "path/to/cratename" ],
#             [ "../../libfoo.rlib", null ],
#             null,
#             ...
#         ],
#         "proc_macros": [
#             [ "../../libbar.so", null ],
#             ...
#         ]
#     }
#
# The tool reads the crate name from the file at "path/to/cratename". Suppose it's
# "thriftgenerated". It symlinks the given artifact as "0/libthriftgenerated.rlib"
# within the specified output directory. In the event of collisions, there might
# be multiple dirs created.
#
# If the cratename is null, then the artifact is simply symlinked from the basename
# (e.g., "0/libprovisional.rlib").
#
# The file "dirs" in the output directory lists the dirs as -Ldependency flags,
# for rustc to read as "@path/to/out/dirs". It holds the path that the output
# directory was created at, so the directory cannot be used from anywhere else.
#
# --flat puts every symlink in the output directory itself, which is then the
# one -Ldependency dir, and writes no "dirs". On a collision, the later artifact
# gets a counter before its extension (e.g., "libthriftgenerated-1.rlib"): rustc
# takes every file with the crate's "lib<cratename>" prefix and the extension as
# a candidate for the crate, and picks among them by what is in their metadata.

import argparse
import json
import os
from pathlib import Path
from typing import IO, NamedTuple


class Args(NamedTuple):
    name: str
    out_dir: Path
    flat: bool
    artifacts: IO[str]


def symlink_relative(link: Path, target: Path) -> None:
    """Create a symlink from link_name to target.

    The link is created by constructing a path to the target that is relative to link_name's parent.
    """
    target_relative = os.path.relpath(target, start=os.path.dirname(link))
    os.symlink(target_relative, link)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--out-dir",
        type=Path,
        required=True,
    )
    parser.add_argument(
        "--flat",
        action="store_true",
    )
    parser.add_argument(
        "--artifacts",
        type=argparse.FileType(),
        required=True,
    )
    parser.add_argument(
        "--name",
        type=str,
        required=True,
    )
    args = Args(**vars(parser.parse_args()))

    args.out_dir.mkdir(exist_ok=True)

    # Add as many -Ldependency dirs as we need to avoid name conflicts
    deps_dirs = [{}]

    artifacts = json.load(args.artifacts)
    for entry in artifacts["crates"] + artifacts["proc_macros"]:
        if entry is None:
            continue
        artifact, crate_name = entry
        is_dynamic = crate_name is not None
        if is_dynamic:
            crate_name = Path(crate_name).read_text().strip()
            original_filename = os.path.basename(artifact)
            new_filename = "lib{}-{}".format(
                crate_name,
                original_filename.rsplit("-", 1)[1],
            )
            filename = new_filename
        else:
            filename = os.path.basename(artifact)

        if args.flat:
            stem, extension = os.path.splitext(filename)
            counter = 0
            while filename in deps_dirs[0]:
                counter += 1
                filename = "{}-{}{}".format(stem, counter, extension)
        elif filename in deps_dirs[-1]:
            deps_dirs.append({})
        deps_dirs[-1][filename] = artifact

    if args.flat:
        for filename, artifact in deps_dirs[0].items():
            symlink_relative(args.out_dir.joinpath(filename), artifact)
        return

    flags = ""

    for idx, srcs in enumerate(deps_dirs):
        if srcs:
            directory = args.out_dir.joinpath(str(idx))
            directory.mkdir()

            flags += "-Ldependency={}\n".format(directory)
            for filename, artifact in srcs.items():
                symlink_relative(directory.joinpath(filename), artifact)

    args.out_dir.joinpath("dirs").write_text(flags)


if __name__ == "__main__":
    main()
