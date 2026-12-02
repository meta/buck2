# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# Sanitizers are part of Meta's build modes, which open source does not have.

def _get_sanitizer_v2():
    return None

sanitizers = struct(
    get_sanitizer_v2 = _get_sanitizer_v2,
)
