# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import os
import unittest

from buck2.tests.e2e_util.bxl_runner import run_bxl


class BxlTemplateTest(unittest.TestCase):
    # This is just a template test case for `bxl_test`. It does not need to be
    # edited for new `bxl_test`.

    def test_bxl(self) -> None:
        buck_args = os.environ.get("BUCK_ARGS")
        bxl_args = os.environ.get("BXL_ARGS")
        args = buck_args.split(" ") if buck_args else []
        if bxl_args:
            args += ["--"] + bxl_args.split(" ")
        run_bxl(self.id(), os.environ["BXL_MAIN"], *args)
