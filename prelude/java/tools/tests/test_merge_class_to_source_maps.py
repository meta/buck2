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
