# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import argparse
import concurrent.futures
import contextlib
import errno
import logging
import os
import shutil
import stat
import subprocess
import tempfile
import time
import zipfile
import zlib
from collections.abc import Iterator
from pathlib import Path
from typing import Any, NamedTuple

from apple.tools.re_compatibility_utils.writable import make_dir_recursively_writable

logger: logging.Logger = logging.getLogger(__name__)

_ZIP_UNIX_SYSTEM = 3  # PKWARE APPNOTE 4.4.2.2 (UNIX)
_ZIP_DOS_DIR_ATTR = 0x10

# Parallel block-deflate tuning parameters, calibrated on a 246 MiB real-binary
# iOS bundle (140 MiB main binary + 10x 8 MiB frameworks + 10 MiB .zst + 1,500
# plists):
# - 1 MiB blocks split the largest Mach-O binary across workers while keeping
#   per-block Z_FULL_FLUSH overhead to +0.14% vs serial zlib at level 6 (6.1x
#   faster at level 1 and 9.5x faster at level 6 vs legacy serial zip).
# - Up to 8 workers captures the multi-core speedup on RE workers and laptops
#   without oversubscribing CPU.
# - Streaming in `workers * _BLOCK_SIZE` chunks bounds peak memory to ~16 MiB
#   instead of reading entire binaries into RAM.
_BLOCK_SIZE = 1024 * 1024
_MAX_WORKERS = 8
_STORED_COPY_BUFFER_SIZE = 4 * 1024 * 1024


class _FileEntry(NamedTuple):
    arcname: str
    path: Path
    mode: int
    mtime: float
    size: int
    is_dir: bool


# --- Legacy single-threaded path (default when --parallel is not passed) ---


def _copy_ipa_contents(ipa_contents_dir: Path, output_dir: Path) -> None:
    if os.path.exists(output_dir):
        shutil.rmtree(output_dir, ignore_errors=False)
    shutil.copytree(ipa_contents_dir, output_dir, symlinks=True, dirs_exist_ok=False)


def _delete_empty_SwiftSupport_dir(output_dir: Path) -> None:
    swiftSupportDir = output_dir / "SwiftSupport"
    if not swiftSupportDir.exists():
        return

    swiftSupportDirHasFiles = False
    for _, _, files in os.walk(swiftSupportDir):
        if files:
            swiftSupportDirHasFiles = True
            break

    if not swiftSupportDirHasFiles:
        shutil.rmtree(swiftSupportDir)


def _package_ipa_contents_legacy(
    ipa_contents_dir: Path,
    ipa_output_path: Path,
    compression_level: int,
) -> None:
    with tempfile.TemporaryDirectory() as processed_package_dir:
        processed_package_dir_path = Path(processed_package_dir)
        _copy_ipa_contents(ipa_contents_dir, processed_package_dir_path)

        # Apple requires SwiftSupport dir to be non-empty
        _delete_empty_SwiftSupport_dir(processed_package_dir_path)

        # Apple requires all executable files in an `.ipa` to be _writable_, otherwise App Store validation fails with:
        #   "Asset validation failed (90711) Invalid executable permissions. The executable $X does not have its writable bit set."
        # Furthermore, there's additional internal infra that needs certain files to be writable.
        #
        # In normal development outside Meta, all files in an .ipa will be user writable, so let's just the sensible thing
        # and mirror behavior which Apple expects, so we're future-proof.
        make_dir_recursively_writable(str(processed_package_dir_path))

        with open(ipa_output_path, "wb") as ipa_file:
            zip_cmd = [
                "zip",
                "-X",
                "-n",
                "zst",  # avoid deflating already compressed files
                "-r",
                f"-{compression_level}",
                "-",
                ".",
            ]
            subprocess.run(
                zip_cmd,
                # .ipa zip file requires to be created relative to the package dir,
                # zip command has no way to express apart from changing cwd
                cwd=processed_package_dir_path,
                stdout=ipa_file,
                check=True,
            )


# --- Parallel streaming path (opt-in via --parallel) ---


def _zip_date_time(mtime: float) -> tuple[int, int, int, int, int, int]:
    # Info-ZIP rounds odd seconds up to the next even 2-second DOS tick.
    sec = int(mtime)
    lt = time.localtime(sec + (sec & 1))
    if lt.tm_year < 1980:
        return (1980, 1, 1, 0, 0, 0)
    if lt.tm_year > 2107:
        return (2107, 12, 31, 23, 59, 58)
    return (lt.tm_year, lt.tm_mon, lt.tm_mday, lt.tm_hour, lt.tm_min, lt.tm_sec)


def _should_skip_empty_swift_support(ipa_contents_dir: Path) -> bool:
    # Apple requires SwiftSupport dir to be non-empty if present in an .ipa.
    swift_support_dir = ipa_contents_dir / "SwiftSupport"
    if not swift_support_dir.exists():
        return False
    for _, _, files in os.walk(swift_support_dir, followlinks=True):
        if files:
            return False
    return True


def _walk_entries(
    current_dir: str,
    rel_root: str,
    ancestors: frozenset[tuple[int, int]],
    skip_swift_support: bool,
    dir_entries: list[_FileEntry],
    file_entries: list[_FileEntry],
) -> None:
    with os.scandir(current_dir) as it:
        names = sorted(entry.name for entry in it)

    for name in names:
        if skip_swift_support and not rel_root and name == "SwiftSupport":
            continue

        fp = os.path.join(current_dir, name)
        try:
            st = os.stat(fp)
        except OSError as e:
            # Match `zip -r` and skip dangling or self-looping symlinks
            # (e.g. stripped framework Headers or ELOOP symlink cycles).
            if e.errno in (errno.ENOENT, errno.ELOOP) and os.path.islink(fp):
                logger.warning("skipping unresolvable symlink %s: %s", fp, e)
                continue
            raise

        rel_path = name if not rel_root else f"{rel_root}/{name}"
        # Apple validation error 90711 requires executables (and internal infra requires
        # bundle files) to carry the user-writable bit (S_IWUSR).
        writable_mode = st.st_mode | stat.S_IWUSR

        if stat.S_ISDIR(st.st_mode):
            dir_key = (st.st_dev, st.st_ino)
            if dir_key in ancestors:
                continue
            dir_entries.append(
                _FileEntry(
                    arcname=f"{rel_path}/",
                    path=Path(fp),
                    mode=writable_mode,
                    mtime=st.st_mtime,
                    size=0,
                    is_dir=True,
                )
            )
            _walk_entries(
                fp,
                rel_path,
                ancestors | {dir_key},
                False,
                dir_entries,
                file_entries,
            )
        else:
            file_entries.append(
                _FileEntry(
                    arcname=rel_path,
                    path=Path(fp),
                    mode=writable_mode,
                    mtime=st.st_mtime,
                    size=st.st_size,
                    is_dir=False,
                )
            )


def _collect_entries(
    ipa_contents_dir: Path,
) -> tuple[list[_FileEntry], list[_FileEntry]]:
    """Walk ipa_contents_dir (dereferencing symlinks like `zip -r`) and return (dirs, files)."""
    skip_swift_support = _should_skip_empty_swift_support(ipa_contents_dir)
    root_path = str(ipa_contents_dir)
    root_stat = os.stat(root_path)
    dir_entries: list[_FileEntry] = []
    file_entries: list[_FileEntry] = []

    _walk_entries(
        root_path,
        "",
        frozenset({(root_stat.st_dev, root_stat.st_ino)}),
        skip_swift_support,
        dir_entries,
        file_entries,
    )

    dir_entries.sort(key=lambda e: e.arcname)
    file_entries.sort(key=lambda e: e.arcname)
    return dir_entries, file_entries


class _StreamingParallelDeflate:
    """Drop-in `zipfile` raw-DEFLATE compressor using block-parallel `zlib`."""

    # Raw DEFLATE (wbits=-15) is mandated by the ZIP/IPA format (APPNOTE 6.3.10).
    def __init__(
        self,
        level: int,
        block_size: int,
        executor: concurrent.futures.ThreadPoolExecutor | None,
    ) -> None:
        self._level = level
        self._block_size = block_size
        self._executor = executor
        self._single: zlib._Compress | None = None
        self._used_parallel = False

    def _compress_block(self, data: bytes | memoryview) -> bytes:
        compressor = zlib.compressobj(self._level, zlib.DEFLATED, -15)
        return compressor.compress(data) + compressor.flush(zlib.Z_FULL_FLUSH)

    def compress(self, data: bytes | bytearray | memoryview) -> bytes:
        if not data:
            return b""
        if not self._used_parallel and len(data) <= self._block_size:
            if self._single is None:
                self._single = zlib.compressobj(self._level, zlib.DEFLATED, -15)
            return self._single.compress(data)

        prefix = b""
        if self._single is not None:
            prefix = self._single.flush(zlib.Z_FULL_FLUSH)
            self._single = None
        self._used_parallel = True

        mv = memoryview(data)
        if len(mv) <= self._block_size:
            return prefix + self._compress_block(mv)
        blocks = [
            mv[i : i + self._block_size] for i in range(0, len(mv), self._block_size)
        ]
        if self._executor is not None:
            return prefix + b"".join(self._executor.map(self._compress_block, blocks))
        return prefix + b"".join(self._compress_block(block) for block in blocks)

    def flush(self) -> bytes:
        if self._single is not None:
            out = self._single.flush(zlib.Z_FINISH)
            self._single = None
            return out
        return zlib.compressobj(self._level, zlib.DEFLATED, -15).flush(zlib.Z_FINISH)


@contextlib.contextmanager
def _parallel_deflate_compressor(
    executor: concurrent.futures.ThreadPoolExecutor | None,
    block_size: int,
    default_compresslevel: int,
) -> Iterator[None]:
    """Temporarily hook `zipfile._get_compressor` for block-parallel DEFLATE."""
    zipfile_mod: Any = zipfile
    if not hasattr(zipfile_mod, "_get_compressor"):
        logger.warning(
            "zipfile._get_compressor unavailable; falling back to serial deflate"
        )
        yield
        return

    orig_get_compressor = zipfile_mod._get_compressor

    def _get_compressor(compress_type: int, compresslevel: int | None = None) -> object:
        if compress_type == zipfile.ZIP_DEFLATED:
            level = default_compresslevel if compresslevel is None else compresslevel
            return _StreamingParallelDeflate(level, block_size, executor)
        return orig_get_compressor(compress_type, compresslevel)

    zipfile_mod._get_compressor = _get_compressor
    try:
        yield
    finally:
        zipfile_mod._get_compressor = orig_get_compressor


def _build_zipinfo(
    entry: _FileEntry,
    compress_type: int,
    compress_level: int | None = None,
) -> zipfile.ZipInfo:
    info = zipfile.ZipInfo(
        filename=entry.arcname,
        date_time=_zip_date_time(entry.mtime),
    )
    info.compress_type = compress_type
    if compress_type == zipfile.ZIP_DEFLATED and compress_level is not None:
        # `ZipFile.open(info, "w")` reads `info._compresslevel` instead of
        # copying `ZipFile.compresslevel` onto a caller-supplied `ZipInfo`.
        info_any: Any = info
        info_any._compresslevel = compress_level
    info.create_system = _ZIP_UNIX_SYSTEM
    info.external_attr = ((entry.mode & 0xFFFF) << 16) | (
        _ZIP_DOS_DIR_ATTR if entry.is_dir else 0
    )
    return info


def _write_entries_to_zip(
    zf: zipfile.ZipFile,
    dir_entries: list[_FileEntry],
    file_entries: list[_FileEntry],
    compression_level: int,
    deflate_chunk_size: int,
) -> None:
    for d_entry in dir_entries:
        zf.writestr(_build_zipinfo(d_entry, zipfile.ZIP_STORED), b"")

    for f_entry in file_entries:
        use_store = (
            compression_level == 0
            or f_entry.size == 0
            or f_entry.arcname.endswith("zst")
        )
        compress_type = zipfile.ZIP_STORED if use_store else zipfile.ZIP_DEFLATED
        info = _build_zipinfo(
            f_entry,
            compress_type,
            compress_level=None if use_store else compression_level,
        )
        if f_entry.size == 0:
            zf.writestr(info, b"")
            continue

        info.file_size = f_entry.size
        with (
            open(f_entry.path, "rb") as src,
            zf.open(
                info,
                "w",
                force_zip64=f_entry.size >= zipfile.ZIP64_LIMIT,
            ) as dst,
        ):
            if use_store:
                shutil.copyfileobj(src, dst, _STORED_COPY_BUFFER_SIZE)
            else:
                while True:
                    buf = src.read(deflate_chunk_size)
                    if not buf:
                        break
                    dst.write(buf)


def _package_ipa_contents_parallel(
    ipa_contents_dir: Path,
    ipa_output_path: Path,
    compression_level: int,
) -> None:
    dir_entries, file_entries = _collect_entries(ipa_contents_dir)
    max_workers = min(os.cpu_count() or 1, _MAX_WORKERS)
    has_large_deflated = compression_level > 0 and any(
        e.size > _BLOCK_SIZE and not e.arcname.endswith("zst") for e in file_entries
    )

    with contextlib.ExitStack() as stack:
        if has_large_deflated:
            executor = (
                stack.enter_context(
                    concurrent.futures.ThreadPoolExecutor(max_workers=max_workers)
                )
                if max_workers > 1
                else None
            )
            stack.enter_context(
                _parallel_deflate_compressor(executor, _BLOCK_SIZE, compression_level)
            )
            # Keep chunk reads at an integer multiple >= 2 of `_BLOCK_SIZE` so
            # block boundaries (and output bytes) do not depend on host CPU count.
            deflate_chunk_size = max(2, max_workers) * _BLOCK_SIZE
        else:
            deflate_chunk_size = _BLOCK_SIZE

        zf = stack.enter_context(
            zipfile.ZipFile(
                ipa_output_path,
                mode="w",
                compression=(
                    zipfile.ZIP_STORED
                    if compression_level == 0
                    else zipfile.ZIP_DEFLATED
                ),
                compresslevel=None if compression_level == 0 else compression_level,
                allowZip64=True,
            )
        )
        _write_entries_to_zip(
            zf, dir_entries, file_entries, compression_level, deflate_chunk_size
        )


def _package_ipa_contents(
    ipa_contents_dir: Path,
    ipa_output_path: Path,
    compression_level: int,
    *,
    parallel: bool = False,
) -> None:
    if parallel:
        _package_ipa_contents_parallel(
            ipa_contents_dir, ipa_output_path, compression_level
        )
    else:
        _package_ipa_contents_legacy(
            ipa_contents_dir, ipa_output_path, compression_level
        )


def _parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Tool to make an .ipa package file.")
    parser.add_argument(
        "--ipa-contents-dir",
        required=True,
        type=Path,
        help="The directory which has the contents of the .ipa file.",
    )
    parser.add_argument(
        "--ipa-output-path",
        required=True,
        type=Path,
        help="The path to the output .ipa file.",
    )
    parser.add_argument(
        "--compression-level",
        type=int,
        required=True,
        help="The compression level to use for 'zip'.",
    )
    parser.add_argument(
        "--parallel",
        action="store_true",
        default=False,
        help="Use streaming block-parallel packaging instead of staging copy + serial zip.",
    )
    return parser.parse_args(argv)


def main() -> None:
    args = _parse_args()
    _package_ipa_contents(
        args.ipa_contents_dir,
        args.ipa_output_path,
        args.compression_level,
        parallel=args.parallel,
    )


if __name__ == "__main__":
    main()
