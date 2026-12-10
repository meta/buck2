# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# Extensions of files that rules put at content-based paths by default, so the
# actions that read them can be shared across configurations.
_CONTENT_BASED_EXTENSIONS = [
    # C, C++, Objective-C and CUDA headers.
    ".h",
    ".hpp",
    ".hh",
    ".h++",
    ".hxx",
    ".cuh",
    ".inc",
    ".tcc",
]

def is_content_based_by_default(path: str) -> bool:
    for ext in _CONTENT_BASED_EXTENSIONS:
        if path.endswith(ext):
            return True
    return False
