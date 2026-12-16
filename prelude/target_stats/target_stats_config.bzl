# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//utils:buckconfig.bzl", "read_bool")

# Read at load time: rule implementations cannot call read_config.
TARGET_STATS_ENABLED = read_bool("target_stats", "enabled", default = False, root_cell = True)
GLEAN_SNAPSHOTS = read_root_config("target_stats", "glean_snapshots", "")
