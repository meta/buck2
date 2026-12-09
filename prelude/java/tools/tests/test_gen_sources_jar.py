# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import json
import os
import pathlib
import stat
import tempfile
import unittest
import zipfile

from gen_sources_jar import generate_sources_jar, main, parse_package


class GenSourcesJarTest(unittest.TestCase):
    def test_parse_package_java_and_kotlin_basics(self):
        self.assertEqual(
            parse_package("package com.example.app;\nclass A {}\n", is_kotlin=False),
            "com.example.app",
        )
        self.assertEqual(
            parse_package("package com.example.app\nclass A\n", is_kotlin=True),
            "com.example.app",
        )
        self.assertEqual(
            parse_package(
                "import java.util.List;\nclass DefaultPkg {}\n", is_kotlin=False
            ),
            "",
        )
        self.assertEqual(
            parse_package("class DefaultPkg\n", is_kotlin=True),
            "",
        )

    def test_parse_package_comments_and_bom(self):
        self.assertEqual(
            parse_package(
                "\ufeff// header\n/* outer /* nested */ still comment */\npackage com.foo.bar\n",
                is_kotlin=True,
            ),
            "com.foo.bar",
        )
        self.assertEqual(
            parse_package(
                "/* package fake.pkg; */\n// package fake2;\npackage real.pkg;\n",
                is_kotlin=False,
            ),
            "real.pkg",
        )

    def test_parse_package_file_annotations_and_backticks(self):
        self.assertEqual(
            parse_package(
                '@file:Suppress("package fake", """/* fake */""")\n'
                '@file:[OptIn(Experimental::class) JvmName("Helper")]\n'
                "package com.meta.`in`.`object`\n\n"
                "fun helper() = 1\n",
                is_kotlin=True,
            ),
            "com.meta.in.object",
        )
        self.assertEqual(
            parse_package(
                "@Deprecated\n"
                "@javax.annotation.ParametersAreNonnullByDefault\n"
                "package com.example.annotated;\n",
                is_kotlin=False,
            ),
            "com.example.annotated",
        )

    def test_parse_package_multiline_dotted_name(self):
        self.assertEqual(
            parse_package(
                "package com.example\n    /* mid */ .sub.pkg\nimport kotlin.Unit\n",
                is_kotlin=True,
            ),
            "com.example.sub.pkg",
        )

    def test_generate_sources_jar_layout_and_determinism(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            kt_src = root / "theme" / "SettingRow.kt"
            kt_src.parent.mkdir(parents=True)
            kt_src.write_text("package com.example.components\nclass SettingRow\n")

            java_src = root / "Default.java"
            java_src.write_text("class Default {}\n")

            non_src = root / "gen.src.zip"
            non_src.write_bytes(b"not-a-source")

            os.utime(kt_src, (1_700_000_000, 1_700_000_000))
            os.chmod(kt_src, 0o755)

            out_a = root / "a-sources.jar"
            map_a = root / "a-map.json"
            generate_sources_jar(
                [str(kt_src), str(java_src), str(non_src), str(kt_src)],
                str(out_a),
                source_map=str(map_a),
            )

            with zipfile.ZipFile(out_a) as archive:
                self.assertEqual(
                    archive.namelist(),
                    ["com/example/components/SettingRow.kt", "Default.java"],
                )
                info = archive.getinfo("com/example/components/SettingRow.kt")
                self.assertEqual(info.date_time, (1985, 2, 1, 0, 0, 0))
                self.assertEqual(info.create_system, 3)
                self.assertEqual(info.external_attr >> 16, stat.S_IFREG | 0o644)
                self.assertEqual(
                    archive.read("com/example/components/SettingRow.kt"),
                    kt_src.read_bytes(),
                )

            source_map = json.loads(map_a.read_text())
            self.assertEqual(
                source_map,
                {
                    "sources": [
                        {
                            "archivePath": "com/example/components/SettingRow.kt",
                            "srcPath": str(kt_src),
                        },
                        {
                            "archivePath": "Default.java",
                            "srcPath": str(java_src),
                        },
                    ]
                },
            )

            # Re-writing with different mtime and mode yields byte-identical output.
            os.utime(kt_src, (1_800_000_000, 1_800_000_000))
            os.chmod(kt_src, 0o600)
            out_b = root / "b-sources.jar"
            generate_sources_jar([str(kt_src), str(java_src)], str(out_b))
            self.assertEqual(out_a.read_bytes(), out_b.read_bytes())

    def test_duplicate_archive_path_is_deduped_in_jar_and_preserved_in_source_map(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            first = root / "a" / "Dup.kt"
            second = root / "b" / "Dup.kt"
            first.parent.mkdir()
            second.parent.mkdir()
            first.write_text("package com.example\nval x = 1\n")
            second.write_text("package com.example\nval y = 2\n")

            out_jar = root / "dup-sources.jar"
            out_map = root / "dup-map.json"
            exit_code = main(
                [
                    "gen_sources_jar",
                    "-o",
                    str(out_jar),
                    "--source-map",
                    str(out_map),
                    str(first),
                    str(second),
                ]
            )
            self.assertEqual(exit_code, 0)
            with zipfile.ZipFile(out_jar) as archive:
                self.assertEqual(archive.namelist(), ["com/example/Dup.kt"])
            entries = json.loads(out_map.read_text())["sources"]
            self.assertEqual(
                entries,
                [
                    {"archivePath": "com/example/Dup.kt", "srcPath": str(first)},
                    {"archivePath": "com/example/Dup.kt", "srcPath": str(second)},
                ],
            )
