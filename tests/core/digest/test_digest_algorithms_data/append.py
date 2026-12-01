# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.


import os
import sys

out = sys.argv[1]
previous = ""
if os.path.exists(out):
    with open(out) as f:
        previous = f.read()
with open(out, "w") as f:
    f.write(previous + "run\n")
