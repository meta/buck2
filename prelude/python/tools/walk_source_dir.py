# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# pyre-strict

from __future__ import annotations

import os
from typing import Iterator


def walk_source_dir(top: str) -> Iterator[tuple[str, list[str], list[str]]]:
    """
    Walks `top` like `os.walk` and descends into symlinks to directories. A
    symlink that leads back to a directory on the path being walked is listed,
    and the walk does not descend into it.
    """
    # The resolved directories from `top` down to each directory still to walk.
    resolved_path = {top: (os.path.realpath(top),)}
    for root, dirs, files in os.walk(top, followlinks=True):
        yield root, dirs, files
        parents = resolved_path.pop(root)
        descend = []
        for name in dirs:
            path = os.path.join(root, name)
            resolved = os.path.realpath(path)
            if resolved not in parents:
                resolved_path[path] = (*parents, resolved)
                descend.append(name)
        dirs[:] = descend
