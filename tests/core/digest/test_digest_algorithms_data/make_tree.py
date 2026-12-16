# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.


import os
import shutil
import sys

src, constant, out = sys.argv[1:]
os.makedirs(os.path.join(out, "sub"))
shutil.copyfile(src, os.path.join(out, "a"))
shutil.copyfile(constant, os.path.join(out, "sub", "b"))
