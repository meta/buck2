# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import io
import json
import os
import shlex
import tempfile
import unittest
from argparse import Namespace
from pathlib import Path

import make_comp_db
from make_comp_db import BatchEntry, main, write_batch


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


class BatchCompilationDatabaseTest(unittest.TestCase):
    def test_matches_gen_and_merge_with_nested_response_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            nested = root / "generated flags"
            nested.write_text("'-Igenerated headers'\n'-DVALUE=two words'\n")
            argsfile = root / "outer.args"
            argsfile.write_text(shlex.quote(f"@{nested}") + "\n-DFEATURE=1\n")
            rows: list[BatchEntry] = [
                {
                    "filename": name,
                    "directory": ["generated sources"],
                    "arguments": ["clang++", f"@{argsfile}", "-c", name],
                }
                for name in ("first.cpp", "second.cpp")
            ]
            parts = []
            for i, row in enumerate(rows):
                entry = root / f"entry_{i}.json"
                parts.append(str(entry))
                main(
                    [
                        "make_comp_db",
                        "gen",
                        f"--output={entry}",
                        row["filename"],
                        *row["directory"],
                        "--",
                        *row["arguments"],
                    ]
                )
            stock = root / "stock.json"
            main(["make_comp_db", "merge", f"--output={stock}", *parts])
            manifest = root / "entries.json"
            manifest.write_text(json.dumps(rows))
            output = root / "batch.json"
            self.assertEqual(
                0, main(["make_comp_db", "batch", f"--output={output}", str(manifest)])
            )
            batch = output.read_text()
            self.assertEqual(stock.read_text(), batch)
            self.assertEqual(
                json.loads(batch)[0]["arguments"],
                [
                    "clang++",
                    "-Igenerated headers",
                    "-DVALUE=two words",
                    "-DFEATURE=1",
                    "-c",
                    "first.cpp",
                ],
            )

    def test_invalid_response_file_does_not_publish_partial_database(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            loop = Path(tmp) / "recursive.args"
            loop.write_text(shlex.quote(f"@{loop}") + "\n")
            output = io.StringIO()
            with self.assertRaisesRegex(ValueError, "recursive compiler argument file"):
                write_batch(
                    [
                        {
                            "filename": "first.cpp",
                            "directory": ["."],
                            "arguments": ["-c"],
                        },
                        {
                            "filename": "second.cpp",
                            "directory": ["."],
                            "arguments": [f"@{loop}"],
                        },
                    ],
                    output,
                )
            self.assertEqual(output.getvalue(), "")
