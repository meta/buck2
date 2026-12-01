# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.


import sys

with open(sys.argv[1]) as f:
    content = f.read().strip()
if content != sys.argv[2]:
    sys.exit("`{}` holds `{}`, not `{}`".format(sys.argv[1], content, sys.argv[2]))
