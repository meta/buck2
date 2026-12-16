# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//utils:buckconfig.bzl", "read_string")

_EXEC_PLATFORM_MARKER = read_string("build", "exec_platform_marker", "prelude//cfg/exec_platform/marker:is_exec_platform[true]", root_cell = True)

def get_exec_platform_marker() -> str:
    """Get the exec platform marker constraint value target from root buckconfig."""
    return _EXEC_PLATFORM_MARKER
