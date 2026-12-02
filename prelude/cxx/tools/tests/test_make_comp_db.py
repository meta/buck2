# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import json
import os
import tempfile
import unittest
from argparse import Namespace

import make_comp_db


class GenBatchTest(unittest.TestCase):
    def test_gen_batch_writes_what_gen_and_merge_write(self) -> None:
        cmd = ["clang++", "-c"]
        # A "\r" inside an argument and an empty last argument both reach gen intact
        # through argv.
        own = ["-DX=a\rb", "src/foo.cpp", ""]
        with tempfile.TemporaryDirectory() as tmp:
            # As Buck's write action writes it: lines joined with "\n", none after
            # the last.
            batch = os.path.join(tmp, "batch.txt")
            lines = [
                make_comp_db.GEN_BATCH_CMD_SEPARATOR,
                *cmd,
                make_comp_db.GEN_BATCH_ENTRY_SEPARATOR,
                "0",
                "out/foo.cpp.json",
                "foo.cpp",
                "src",
                *own,
            ]
            with open(batch, "w", encoding="utf-8", newline="") as f:
                f.write("\n".join(lines))
            entry = os.path.join(tmp, "entries", "out", "foo.cpp.json")
            db = os.path.join(tmp, "db.json")
            make_comp_db.gen_batch(Namespace(batch=batch, anchor_entry=entry, db=db))

            gen_entry = os.path.join(tmp, "gen.json")
            make_comp_db.gen(
                Namespace(
                    output=open(gen_entry, "w"),
                    filename="foo.cpp",
                    directory="src",
                    arguments=cmd + own,
                )
            )
            merge_db = os.path.join(tmp, "merge.json")
            make_comp_db.merge(
                Namespace(output=open(merge_db, "w"), entries=[gen_entry])
            )

            with open(entry) as f:
                self.assertEqual(json.load(f)["arguments"], cmd + own)
            for got, want in ((entry, gen_entry), (db, merge_db)):
                with open(got, "rb") as g, open(want, "rb") as w:
                    self.assertEqual(g.read(), w.read())
