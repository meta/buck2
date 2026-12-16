# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import os
import shutil
import stat
import subprocess
import tempfile
import unittest
import zipfile
import zlib
from pathlib import Path
from typing import Any
from unittest import mock

import ipa_package_maker


class IpaPackageMakerTest(unittest.TestCase):
    def _create_sample_bundle(self, root: Path, *, include_swift_files: bool) -> None:
        app_dir = root / "Payload" / "Demo.app"
        app_dir.mkdir(parents=True)

        # Read-only executable binary (must become user-writable in the .ipa).
        exe = app_dir / "Demo"
        exe.write_bytes(b"macho-payload-" * 10000)
        os.chmod(exe, 0o555)

        # Read-only regular file.
        plist = app_dir / "Info.plist"
        plist.write_bytes(b"<plist>demo</plist>")
        os.chmod(plist, 0o444)

        # Already-compressed .zst file must be stored without re-deflating.
        zst_file = app_dir / "Localizable.strings.zst"
        zst_file.write_bytes(b"already-compressed-" * 500)

        # Empty file.
        (app_dir / "empty.txt").write_bytes(b"")

        # Non-ASCII, leading-dash, glob-metacharacter, and CR filenames.
        (app_dir / "café.txt").write_bytes(b"utf8-name-payload-" * 50)
        (app_dir / "-dash.txt").write_bytes(b"leading-dash-payload-" * 50)
        (app_dir / "icon[1].png").write_bytes(b"glob-char-filename-" * 50)
        (app_dir / "c\rd.txt").write_bytes(b"carriage-return-filename-" * 50)

        swift_dir = root / "SwiftSupport" / "iphoneos"
        swift_dir.mkdir(parents=True)
        if include_swift_files:
            dylib = swift_dir / "libswiftCore.dylib"
            dylib.write_bytes(b"swift-stdlib-" * 8000)
            os.chmod(dylib, 0o555)

    def test_cli_parallel_flag_defaults_off_and_opts_in(self) -> None:
        default_args = ipa_package_maker._parse_args(
            [
                "--ipa-contents-dir",
                "/tmp/in",
                "--ipa-output-path",
                "/tmp/out.ipa",
                "--compression-level",
                "6",
            ]
        )
        self.assertFalse(default_args.parallel)

        parallel_args = ipa_package_maker._parse_args(
            [
                "--ipa-contents-dir",
                "/tmp/in",
                "--ipa-output-path",
                "/tmp/out.ipa",
                "--compression-level",
                "6",
                "--parallel",
            ]
        )
        self.assertTrue(parallel_args.parallel)

    def test_legacy_default_path_preserved(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir) / "contents"
            self._create_sample_bundle(root, include_swift_files=False)
            out_ipa = Path(tmpdir) / "legacy.ipa"
            ipa_package_maker._package_ipa_contents(root, out_ipa, 1)

            with zipfile.ZipFile(out_ipa, "r") as zf:
                self.assertIsNone(zf.testzip())
                names = set(zf.namelist())
                self.assertFalse(any(n.startswith("SwiftSupport") for n in names))
                self.assertEqual(
                    zf.read("Payload/Demo.app/Demo"), b"macho-payload-" * 10000
                )
                exe_mode = zf.getinfo("Payload/Demo.app/Demo").external_attr >> 16
                self.assertTrue(exe_mode & stat.S_IWUSR)
                self.assertTrue(exe_mode & stat.S_IXUSR)

    def test_levels_0_1_6_writable_bits_zst_and_empty_swiftsupport(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir) / "contents"
            self._create_sample_bundle(root, include_swift_files=False)
            outside = Path(tmpdir) / "outside.txt"
            outside.write_bytes(b"symlink-contents-" * 100)
            os.symlink(outside, root / "Payload" / "Demo.app" / "linked.txt")

            for level in (0, 1, 6):
                out_ipa = Path(tmpdir) / f"out_l{level}.ipa"
                ipa_package_maker._package_ipa_contents(
                    root, out_ipa, level, parallel=True
                )

                with zipfile.ZipFile(out_ipa, "r") as zf:
                    self.assertIsNone(zf.testzip())
                    names = set(zf.namelist())
                    self.assertFalse(
                        any(n.startswith("SwiftSupport") for n in names),
                        f"Empty SwiftSupport should be omitted at level {level}",
                    )
                    self.assertEqual(
                        zf.read("Payload/Demo.app/Demo"), b"macho-payload-" * 10000
                    )
                    self.assertEqual(
                        zf.read("Payload/Demo.app/Info.plist"), b"<plist>demo</plist>"
                    )
                    self.assertEqual(zf.read("Payload/Demo.app/empty.txt"), b"")
                    self.assertEqual(
                        zf.read("Payload/Demo.app/café.txt"),
                        b"utf8-name-payload-" * 50,
                    )
                    self.assertEqual(
                        zf.read("Payload/Demo.app/-dash.txt"),
                        b"leading-dash-payload-" * 50,
                    )
                    self.assertEqual(
                        zf.read("Payload/Demo.app/icon[1].png"),
                        b"glob-char-filename-" * 50,
                    )
                    self.assertEqual(
                        zf.read("Payload/Demo.app/c\rd.txt"),
                        b"carriage-return-filename-" * 50,
                    )
                    self.assertEqual(
                        zf.read("Payload/Demo.app/linked.txt"),
                        b"symlink-contents-" * 100,
                    )

                    zst_info = zf.getinfo("Payload/Demo.app/Localizable.strings.zst")
                    self.assertEqual(zst_info.compress_type, zipfile.ZIP_STORED)

                    exe_info = zf.getinfo("Payload/Demo.app/Demo")
                    exe_mode = exe_info.external_attr >> 16
                    self.assertTrue(
                        exe_mode & stat.S_IWUSR,
                        f"Executable must be user-writable, got {oct(exe_mode)}",
                    )
                    self.assertTrue(
                        exe_mode & stat.S_IXUSR,
                        f"Executable bit must be preserved, got {oct(exe_mode)}",
                    )
                    if level > 0:
                        self.assertEqual(exe_info.compress_type, zipfile.ZIP_DEFLATED)
                    else:
                        self.assertEqual(exe_info.compress_type, zipfile.ZIP_STORED)

                    plist_mode = (
                        zf.getinfo("Payload/Demo.app/Info.plist").external_attr >> 16
                    )
                    self.assertTrue(plist_mode & stat.S_IWUSR)

    def test_non_empty_swiftsupport_preserved(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir) / "contents"
            self._create_sample_bundle(root, include_swift_files=True)
            out_ipa = Path(tmpdir) / "out.ipa"
            ipa_package_maker._package_ipa_contents(root, out_ipa, 6, parallel=True)

            with zipfile.ZipFile(out_ipa, "r") as zf:
                self.assertIsNone(zf.testzip())
                self.assertEqual(
                    zf.read("SwiftSupport/iphoneos/libswiftCore.dylib"),
                    b"swift-stdlib-" * 8000,
                )
                dylib_mode = (
                    zf.getinfo("SwiftSupport/iphoneos/libswiftCore.dylib").external_attr
                    >> 16
                )
                self.assertTrue(dylib_mode & stat.S_IWUSR)

    def test_multi_chunk_block_parallel_deflate_and_compressor_restored(self) -> None:
        # Exercise multiple streaming chunks (each > 8 * _BLOCK_SIZE) plus a
        # partial tail chunk and small files <= _BLOCK_SIZE in one archive.
        payload_a = bytes(range(256)) * 150 + b"tail-bytes"  # 38,410 bytes
        payload_b = b"framework-binary-" * 1800  # 30,600 bytes
        small_payload = b"<plist>small</plist>"
        zipfile_mod: Any = zipfile
        orig_get_compressor = zipfile_mod._get_compressor

        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir) / "contents"
            app = root / "Payload" / "Demo.app"
            app.mkdir(parents=True)
            (app / "big_a.bin").write_bytes(payload_a)
            (app / "big_b.bin").write_bytes(payload_b)
            (app / "small.plist").write_bytes(small_payload)

            for level in (1, 6, 9):
                out_ipa = Path(tmpdir) / f"block_parallel_l{level}.ipa"
                with mock.patch.object(ipa_package_maker, "_BLOCK_SIZE", 1024):
                    ipa_package_maker._package_ipa_contents(
                        root, out_ipa, level, parallel=True
                    )

                self.assertIs(zipfile_mod._get_compressor, orig_get_compressor)
                with zipfile.ZipFile(out_ipa, "r") as zf:
                    self.assertIsNone(zf.testzip())
                    self.assertEqual(zf.read("Payload/Demo.app/big_a.bin"), payload_a)
                    self.assertEqual(zf.read("Payload/Demo.app/big_b.bin"), payload_b)
                    self.assertEqual(
                        zf.read("Payload/Demo.app/small.plist"), small_payload
                    )
                    # Small files <= _BLOCK_SIZE should compress with standard
                    # single-shot zlib (no Z_FULL_FLUSH overhead).
                    expected_small = zlib.compressobj(level, zlib.DEFLATED, -15)
                    expected_small_len = len(
                        expected_small.compress(small_payload)
                        + expected_small.flush(zlib.Z_FINISH)
                    )
                    self.assertEqual(
                        zf.getinfo("Payload/Demo.app/small.plist").compress_size,
                        expected_small_len,
                    )
                if shutil.which("unzip"):
                    res = subprocess.run(
                        ["unzip", "-t", "-q", str(out_ipa)],
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(res.returncode, 0, res.stderr)

    def test_duplicate_non_cyclic_dir_symlinks_archived_under_all_paths(self) -> None:
        # Versioned framework layout (e.g. Sparkle.framework):
        # Versions/A/Resources/Info.plist, Versions/Current -> A,
        # Resources -> Versions/Current/Resources. All paths must be archived.
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir) / "contents"
            fw = root / "Payload" / "Demo.app" / "Frameworks" / "Foo.framework"
            ver_a_res = fw / "Versions" / "A" / "Resources"
            ver_a_res.mkdir(parents=True)
            (ver_a_res / "Info.plist").write_bytes(b"<plist>foo</plist>")
            os.symlink("A", fw / "Versions" / "Current")
            os.symlink("Versions/Current/Resources", fw / "Resources")

            for level in (0, 1, 6):
                out_ipa = Path(tmpdir) / f"versioned_l{level}.ipa"
                ipa_package_maker._package_ipa_contents(
                    root, out_ipa, level, parallel=True
                )

                with zipfile.ZipFile(out_ipa, "r") as zf:
                    self.assertIsNone(zf.testzip())
                    names = set(zf.namelist())
                    for expected in (
                        "Payload/Demo.app/Frameworks/Foo.framework/Versions/A/Resources/Info.plist",
                        "Payload/Demo.app/Frameworks/Foo.framework/Versions/Current/Resources/Info.plist",
                        "Payload/Demo.app/Frameworks/Foo.framework/Resources/Info.plist",
                    ):
                        self.assertIn(expected, names)
                        self.assertEqual(zf.read(expected), b"<plist>foo</plist>")

    def test_cyclic_dir_symlink_does_not_loop(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir) / "contents"
            app_dir = root / "Payload" / "Demo.app"
            app_dir.mkdir(parents=True)
            (app_dir / "file.txt").write_bytes(b"ok")
            os.symlink(str(app_dir), app_dir / "self_loop")

            out_ipa = Path(tmpdir) / "cyclic.ipa"
            ipa_package_maker._package_ipa_contents(root, out_ipa, 1, parallel=True)

            with zipfile.ZipFile(out_ipa, "r") as zf:
                self.assertIsNone(zf.testzip())
                self.assertEqual(zf.read("Payload/Demo.app/file.txt"), b"ok")

    def test_dangling_symlink_skipped_without_failing(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir) / "contents"
            fw = root / "Payload" / "Demo.app" / "Frameworks" / "Foo.framework"
            fw.mkdir(parents=True)
            (fw / "Foo").write_bytes(b"binary")
            os.symlink("Versions/Current/Headers", fw / "Headers")

            out_ipa = Path(tmpdir) / "dangling.ipa"
            ipa_package_maker._package_ipa_contents(root, out_ipa, 1, parallel=True)

            with zipfile.ZipFile(out_ipa, "r") as zf:
                self.assertIsNone(zf.testzip())
                self.assertIn(
                    "Payload/Demo.app/Frameworks/Foo.framework/Foo", zf.namelist()
                )
                self.assertNotIn(
                    "Payload/Demo.app/Frameworks/Foo.framework/Headers", zf.namelist()
                )

    def test_symlink_loop_eloop_skipped_without_failing(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir) / "contents"
            app_dir = root / "Payload" / "Demo.app"
            app_dir.mkdir(parents=True)
            (app_dir / "ok.txt").write_bytes(b"ok")
            os.symlink("loop_b", app_dir / "loop_a")
            os.symlink("loop_a", app_dir / "loop_b")

            out_ipa = Path(tmpdir) / "eloop.ipa"
            ipa_package_maker._package_ipa_contents(root, out_ipa, 1, parallel=True)

            with zipfile.ZipFile(out_ipa, "r") as zf:
                self.assertIsNone(zf.testzip())
                names = set(zf.namelist())
                self.assertIn("Payload/Demo.app/ok.txt", names)
                self.assertNotIn("Payload/Demo.app/loop_a", names)
                self.assertNotIn("Payload/Demo.app/loop_b", names)

    def test_zip64_headers_validated_by_zipfile_and_unzip(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir) / "contents"
            app_dir = root / "Payload" / "Demo.app"
            app_dir.mkdir(parents=True)
            (app_dir / "a.bin").write_bytes(b"zip64-payload-alpha-" * 200)
            (app_dir / "b.bin").write_bytes(b"zip64-payload-beta-" * 200)
            (app_dir / "c.zst").write_bytes(b"zip64-stored-zst-" * 200)

            for level in (0, 6):
                out_ipa = Path(tmpdir) / f"zip64_l{level}.ipa"
                with (
                    mock.patch.object(ipa_package_maker, "_BLOCK_SIZE", 512),
                    mock.patch.object(zipfile, "ZIP64_LIMIT", 512),
                ):
                    ipa_package_maker._package_ipa_contents(
                        root, out_ipa, level, parallel=True
                    )

                with zipfile.ZipFile(out_ipa, "r") as zf:
                    self.assertIsNone(zf.testzip())
                    self.assertEqual(
                        zf.read("Payload/Demo.app/a.bin"),
                        b"zip64-payload-alpha-" * 200,
                    )
                    self.assertEqual(
                        zf.read("Payload/Demo.app/b.bin"),
                        b"zip64-payload-beta-" * 200,
                    )
                    self.assertEqual(
                        zf.read("Payload/Demo.app/c.zst"),
                        b"zip64-stored-zst-" * 200,
                    )
                if shutil.which("unzip"):
                    res = subprocess.run(
                        ["unzip", "-t", "-q", str(out_ipa)],
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(res.returncode, 0, res.stderr)

    def test_deterministic_output(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir) / "contents"
            self._create_sample_bundle(root, include_swift_files=True)
            for level in (0, 1, 6):
                out1 = Path(tmpdir) / f"a_l{level}.ipa"
                out2 = Path(tmpdir) / f"b_l{level}.ipa"
                with mock.patch.object(ipa_package_maker, "_BLOCK_SIZE", 4096):
                    ipa_package_maker._package_ipa_contents(
                        root, out1, level, parallel=True
                    )
                    ipa_package_maker._package_ipa_contents(
                        root, out2, level, parallel=True
                    )
                self.assertEqual(out1.read_bytes(), out2.read_bytes())

    def test_compression_level_propagated_for_small_and_large_entries(self) -> None:
        # Use semi-structured data whose compressed size strictly varies between
        # zlib levels 1 and 9 (unlike trivial short strings).
        base = b"".join(
            f"sym_{i % 97:03d}_payload_{i % 53:02d}_objc_msgSend_".encode()
            for i in range(6000)
        )
        small_data = base[:20000]
        large_data = base  # > 100 KiB

        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir) / "contents"
            app_dir = root / "Payload" / "Demo.app"
            app_dir.mkdir(parents=True)
            (app_dir / "small.bin").write_bytes(small_data)
            (app_dir / "large.bin").write_bytes(large_data)

            sizes_by_level: dict[int, tuple[int, int]] = {}
            for level in (1, 6, 9):
                out_ipa = Path(tmpdir) / f"lvl_{level}.ipa"
                with mock.patch.object(ipa_package_maker, "_BLOCK_SIZE", 32768):
                    ipa_package_maker._package_ipa_contents(
                        root, out_ipa, level, parallel=True
                    )
                with zipfile.ZipFile(out_ipa, "r") as zf:
                    self.assertIsNone(zf.testzip())
                    small_info = zf.getinfo("Payload/Demo.app/small.bin")
                    large_info = zf.getinfo("Payload/Demo.app/large.bin")
                    # Exact match against zlib at the requested level for <= _BLOCK_SIZE.
                    ref = zlib.compressobj(level, zlib.DEFLATED, -15)
                    ref_len = len(ref.compress(small_data) + ref.flush(zlib.Z_FINISH))
                    self.assertEqual(small_info.compress_size, ref_len)
                    sizes_by_level[level] = (
                        small_info.compress_size,
                        large_info.compress_size,
                    )

            # Both single-block and multi-block entries must compress tighter at L9 than L1.
            self.assertLess(sizes_by_level[9][0], sizes_by_level[1][0])
            self.assertLess(sizes_by_level[9][1], sizes_by_level[1][1])

            # Also test archive with ONLY small files (no _parallel_deflate_compressor hook).
            small_only_root = Path(tmpdir) / "small_only"
            (small_only_root / "Payload" / "Demo.app").mkdir(parents=True)
            (small_only_root / "Payload" / "Demo.app" / "small.bin").write_bytes(
                small_data
            )
            small_only_l1 = Path(tmpdir) / "small_only_l1.ipa"
            small_only_l9 = Path(tmpdir) / "small_only_l9.ipa"
            ipa_package_maker._package_ipa_contents(
                small_only_root, small_only_l1, 1, parallel=True
            )
            ipa_package_maker._package_ipa_contents(
                small_only_root, small_only_l9, 9, parallel=True
            )
            with (
                zipfile.ZipFile(small_only_l1, "r") as z1,
                zipfile.ZipFile(small_only_l9, "r") as z9,
            ):
                self.assertLess(
                    z9.getinfo("Payload/Demo.app/small.bin").compress_size,
                    z1.getinfo("Payload/Demo.app/small.bin").compress_size,
                )

    def test_output_independent_of_host_cpu_count(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir) / "contents"
            self._create_sample_bundle(root, include_swift_files=True)
            outputs: list[bytes] = []
            for cpus in (1, 2, 8):
                out_ipa = Path(tmpdir) / f"cpu_{cpus}.ipa"
                with (
                    mock.patch.object(ipa_package_maker, "_BLOCK_SIZE", 4096),
                    mock.patch.object(os, "cpu_count", return_value=cpus),
                ):
                    ipa_package_maker._package_ipa_contents(
                        root, out_ipa, 1, parallel=True
                    )
                outputs.append(out_ipa.read_bytes())
            self.assertEqual(outputs[0], outputs[1])
            self.assertEqual(outputs[1], outputs[2])
