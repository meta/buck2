# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""
Handle labels used to make genrules prefer local execution
"""

load("@prelude//:genrule_local_labels.bzl", "resolved_genrule_labels_require_local")

# Some rules prefer to be run locally for various reasons listed next to the label.
_GENRULE_PREFER_LOCAL_LABELS = set([
    # Used for rules that just copy large files and will be faster to do locally
    "large_copy",
    # Used for rules that often run longer than the remote execution
    # platform's maximum action timeout: a remote attempt that times out spends
    # the whole timeout without producing a result
    "exceeds_re_timeout",
])

def resolved_genrule_labels_prefer_local(labels: list[str]) -> bool:
    """
    Whether `labels` make a genrule prefer local execution. Labels that require
    local execution win, so such a genrule runs local-only: actions reject
    `local_only` and `prefer_local` together.
    """
    for label in labels:
        if label in _GENRULE_PREFER_LOCAL_LABELS:
            return not resolved_genrule_labels_require_local(labels)
    return False
