# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//utils:buckconfig.bzl", "read_string")

_IS_FULL_META_REPO = read_string("buck2", "is_full_meta_repo", root_cell = True, logging = False) == "true"

def is_full_meta_repo() -> bool:
    return _IS_FULL_META_REPO
