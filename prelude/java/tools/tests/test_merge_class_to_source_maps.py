#!/usr/bin/env fbpython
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
import pathlib
import tempfile
import unittest

from merge_class_to_source_maps import merge_class_to_source_maps, read_jar_paths


class MergeClassToSourceMapsTest(unittest.TestCase):
    def test_relativizes_paths_and_preserves_owner_and_sourceless_classes(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            directory = pathlib.Path(temp_dir)
            mapping_path = directory / "mapping.json"
            mapping_path.write_text(
                json.dumps(
                    {
                        "jarPath": str(directory / "library.jar"),
                        "ownerTarget": "cell//package:library",
                        "classes": [
                            {
                                "className": "com.example.Sourceful",
                                "srcPath": str(directory / "Sourceful.java"),
                            },
                            {"className": "com.example.Generated"},
                        ],
                    }
                )
            )
            output = io.StringIO()

            merge_class_to_source_maps([str(mapping_path)], output, str(directory))

        self.assertEqual(
            json.loads(output.getvalue()),
            {
                "jarPath": "library.jar",
                "ownerTarget": "cell//package:library",
                "classes": [
                    {
                        "className": "com.example.Sourceful",
                        "srcPath": "Sourceful.java",
                    },
                    {"className": "com.example.Generated"},
                ],
            },
        )

    def test_replaces_jar_paths_before_relativizing(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            directory = pathlib.Path(temp_dir)
            mapping_path = directory / "mapping.json"
            mapping_path.write_text(
                json.dumps(
                    {
                        "jarPath": str(directory / "lib" / "library.jar"),
                        "classes": [{"className": "com.example.A"}],
                    }
                )
            )
            other_path = directory / "other.json"
            other_path.write_text(
                json.dumps({"jarPath": str(directory / "other.jar"), "classes": []})
            )
            output = io.StringIO()

            merge_class_to_source_maps(
                [str(mapping_path), str(other_path)],
                output,
                str(directory),
                {
                    str(directory / "lib" / "library.jar"): str(
                        directory / "flat" / "0_library.jar"
                    )
                },
            )

        self.assertEqual(
            [json.loads(line)["jarPath"] for line in output.getvalue().splitlines()],
            ["flat/0_library.jar", "other.jar"],
        )

    def test_reads_tab_separated_jar_paths(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            path = pathlib.Path(temp_dir) / "jar_paths.txt"
            path.write_text("a/x.jar\tflat/0_x.jar\nb/y.jar\tflat/1_y.jar\n")

            self.assertEqual(
                read_jar_paths(path),
                {"a/x.jar": "flat/0_x.jar", "b/y.jar": "flat/1_y.jar"},
            )

    def test_raw_copy_and_multiline_fallback_without_relative_to(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            directory = pathlib.Path(temp_dir)
            single_line = directory / "single.json"
            single_line.write_text(
                '{"jarPath": "a.jar", "classes": [{"className": "A", "srcPath": "A.java"}]}\n'
            )
            multi_line = directory / "multi.json"
            multi_line.write_text(
                json.dumps(
                    {
                        "jarPath": "b.jar",
                        "classes": [{"className": "B", "srcPath": "B.java"}],
                    },
                    indent=2,
                )
            )
            text_out = io.StringIO()
            merge_class_to_source_maps([str(single_line), str(multi_line)], text_out)
            bin_out = io.BytesIO()
            merge_class_to_source_maps([str(single_line), str(multi_line)], bin_out)

        expected = [
            {
                "jarPath": "a.jar",
                "classes": [{"className": "A", "srcPath": "A.java"}],
            },
            {
                "jarPath": "b.jar",
                "classes": [{"className": "B", "srcPath": "B.java"}],
            },
        ]
        expected_text = "".join(json.dumps(obj) + "\n" for obj in expected)
        self.assertEqual(text_out.getvalue(), expected_text)
        self.assertEqual(bin_out.getvalue(), expected_text.encode("utf-8"))

    def test_raw_copy_still_rejects_empty_and_malformed_inputs(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            directory = pathlib.Path(temp_dir)
            empty_file = directory / "empty.json"
            empty_file.write_text("")
            bad_file = directory / "bad.json"
            bad_file.write_text("not json")

            with self.assertRaises(json.JSONDecodeError):
                merge_class_to_source_maps([str(empty_file)], io.BytesIO())
            with self.assertRaises(json.JSONDecodeError):
                merge_class_to_source_maps([str(bad_file)], io.BytesIO())

    def test_relpath_edge_cases_match_os_path_relpath(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = pathlib.Path(temp_dir)
            cell = root / "cell"
            cell.mkdir()
            candidates = [
                str(cell),
                str(root),
                str(cell / "sub" / "A.java"),
                str(cell / "sub" / "B.java"),
                str(root / "other" / "C.java"),
                str(cell / "sub" / "."),
                str(cell / "sub" / ".."),
                "Main.java",
                "cell",
                "./x.java",
            ]
            mapping_path = root / "edge.json"
            mapping_path.write_text(
                json.dumps(
                    {
                        "jarPath": "Main.jar",
                        "classes": [
                            {"className": f"C{i}", "srcPath": p}
                            for i, p in enumerate(candidates)
                        ],
                    }
                )
            )
            orig_cwd = os.getcwd()
            try:
                os.chdir(root)
                for rel_base in (str(cell), "cell"):
                    output = io.StringIO()
                    merge_class_to_source_maps([str(mapping_path)], output, rel_base)
                    parsed = json.loads(output.getvalue())
                    self.assertEqual(
                        parsed["jarPath"], os.path.relpath("Main.jar", rel_base)
                    )
                    for entry, orig in zip(parsed["classes"], candidates):
                        self.assertEqual(
                            entry["srcPath"], os.path.relpath(orig, rel_base)
                        )
            finally:
                os.chdir(orig_cwd)

    def test_jar_paths_only_splices_and_falls_back_for_non_leading_or_escaped(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            directory = pathlib.Path(temp_dir)
            leading = directory / "leading.json"
            leading.write_text(
                '{"jarPath": "orig/a.jar", "classes": [{"className": "A"}]}\n'
            )
            non_leading = directory / "non_leading.json"
            non_leading.write_text(
                '{"classes": [{"className": "B"}], "jarPath": "orig/b.jar"}\n'
            )
            escaped = directory / "escaped.json"
            escaped.write_text(
                json.dumps({"jarPath": 'orig/q"u\\ote.jar', "classes": []}) + "\n"
            )
            unchanged = directory / "unchanged.json"
            unchanged.write_text('{"jarPath": "orig/c.jar", "classes": []}\n')
            bin_out = io.BytesIO()
            merge_class_to_source_maps(
                [str(leading), str(non_leading), str(escaped), str(unchanged)],
                bin_out,
                relative_to=None,
                jar_paths={
                    "orig/a.jar": "flat/0_a.jar",
                    "orig/b.jar": "flat/1_b.jar",
                    'orig/q"u\\ote.jar': "flat/2_q.jar",
                },
            )

        self.assertEqual(
            [
                json.loads(line)["jarPath"]
                for line in bin_out.getvalue().decode().splitlines()
            ],
            ["flat/0_a.jar", "flat/1_b.jar", "flat/2_q.jar", "orig/c.jar"],
        )
