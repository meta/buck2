# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

from __future__ import annotations

import logging
import os
import struct
from dataclasses import dataclass
from pathlib import Path
from typing import BinaryIO

_LOGGER: logging.Logger = logging.getLogger(__name__)

_BE_U32 = struct.Struct(">I")

# Thin Mach-O header magics, read in big-endian byte order (`>I`). Because
# Mach-O stores `magic` in the slice's own endianness, big-endian slices start
# with `MH_MAGIC`/`MH_MAGIC_64` while little-endian slices start with the
# byte-swapped `MH_CIGAM`/`MH_CIGAM_64`.
# 32-bit big-endian Mach-O (`0xFEEDFACE` -> bytes `fe ed fa ce`):
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L65
_MH_MAGIC = 0xFEEDFACE
# 32-bit little-endian Mach-O (`NXSwapInt(MH_MAGIC)` -> bytes `ce fa ed fe`, e.g. i386/armv7):
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L66
_MH_CIGAM = 0xCEFAEDFE
# 64-bit big-endian Mach-O (`0xFEEDFACF` -> bytes `fe ed fa cf`):
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L84
_MH_MAGIC_64 = 0xFEEDFACF
# 64-bit little-endian Mach-O (`NXSwapInt(MH_MAGIC_64)` -> bytes `cf fa ed fe`, e.g. arm64/x86_64):
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L85
_MH_CIGAM_64 = 0xCFFAEDFE

# Universal (fat) headers are always written/read big-endian on disk (`>I`), so
# the host-swapped `FAT_CIGAM`/`FAT_CIGAM_64` values never appear as on-disk bytes:
# https://github.com/apple-oss-distributions/cctools/blob/cctools-1035.1.102/include/mach-o/fat.h#L36-L37
# 32-bit universal (`fat_arch`) header (`0xCAFEBABE` -> bytes `ca fe ba be`):
# https://github.com/apple-oss-distributions/cctools/blob/cctools-1035.1.102/include/mach-o/fat.h#L54
_FAT_MAGIC = 0xCAFEBABE
# 64-bit universal (`fat_arch_64`) header (`0xCAFEBABF` -> bytes `ca fe ba bf`):
# https://github.com/apple-oss-distributions/cctools/blob/cctools-1035.1.102/include/mach-o/fat.h#L77
_FAT_MAGIC_64 = 0xCAFEBABF
# `struct fat_header` (`magic`, `nfat_arch` = 8 B):
# https://github.com/apple-oss-distributions/cctools/blob/cctools-1035.1.102/include/mach-o/fat.h#L57-L60
_FAT_HEADER_SIZE = 2 * _BE_U32.size
# `struct fat_arch` (20 B, skips cputype/cpusubtype and align; unpacks (offset, size)):
# https://github.com/apple-oss-distributions/cctools/blob/cctools-1035.1.102/include/mach-o/fat.h#L62-L68
_FAT_ARCH_STRUCT = struct.Struct(">8xII4x")
# `struct fat_arch_64` (32 B, skips cputype/cpusubtype and align/reserved; unpacks (offset, size)):
# https://github.com/apple-oss-distributions/cctools/blob/cctools-1035.1.102/include/mach-o/fat.h#L80-L87
_FAT_ARCH_64_STRUCT = struct.Struct(">8xQQ8x")
_FAT_ARCH_STRUCTS: dict[int, struct.Struct] = {
    _FAT_MAGIC: _FAT_ARCH_STRUCT,
    _FAT_MAGIC_64: _FAT_ARCH_64_STRUCT,
}
# Local sanity cap (not an Apple header constant) to bound fat_arch reads on
# malformed files and reject Java `.class` files sharing the 0xCAFEBABE magic
# (Java major versions start at 45; LLVM uses < 43).
_MAX_FAT_ARCHES = 42

# 32-bit segment load command (`struct segment_command`):
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L264
_LC_SEGMENT = 0x01
# 64-bit segment load command (`struct segment_command_64`):
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L295
_LC_SEGMENT_64 = 0x19
# Embedded code signature location (`struct linkedit_data_command`):
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L300
_LC_CODE_SIGNATURE = 0x1D

# `struct section` (68 B, unpacks `sectname[16]`):
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L435-L447
_SECTION_32_STRUCT = struct.Struct("16s52x")
# `struct section_64` (80 B, unpacks `sectname[16]`):
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L449-L462
_SECTION_64_STRUCT = struct.Struct("16s64x")


@dataclass(frozen=True)
class _MachOStructs:
    # `struct load_command` (8 B, unpacks (cmd, cmdsize)):
    # https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L247-L250
    load_command: struct.Struct
    # `struct linkedit_data_command` (16 B, unpacks (dataoff, datasize)):
    # https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L1192-L1202
    linkedit_data: struct.Struct
    # `struct segment_command` (56 B, unpacks (segname[16], nsects)):
    # https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L355-L367
    segment_32: struct.Struct
    # `struct segment_command_64` (72 B, unpacks (segname[16], nsects)):
    # https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L375-L387
    segment_64: struct.Struct


@dataclass(frozen=True)
class _ThinHeaderFormat:
    # `struct mach_header` (28 B, `#L54-L62`) or `struct mach_header_64` (32 B,
    # `#L72-L81`); unpacks (ncmds, sizeofcmds).
    header: struct.Struct
    structs: _MachOStructs


_LE_STRUCTS = _MachOStructs(
    load_command=struct.Struct("<II"),
    linkedit_data=struct.Struct("<8xII"),
    segment_32=struct.Struct("<8x16s24xI4x"),
    segment_64=struct.Struct("<8x16s40xI4x"),
)
_BE_STRUCTS = _MachOStructs(
    load_command=struct.Struct(">II"),
    linkedit_data=struct.Struct(">8xII"),
    segment_32=struct.Struct(">8x16s24xI4x"),
    segment_64=struct.Struct(">8x16s40xI4x"),
)

# `struct mach_header` (28 B):
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L54-L62
_MACH_HEADER_32_LE = struct.Struct("<16xII4x")
_MACH_HEADER_32_BE = struct.Struct(">16xII4x")
# `struct mach_header_64` (32 B):
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/EXTERNAL_HEADERS/mach-o/loader.h#L72-L81
_MACH_HEADER_64_LE = struct.Struct("<16xII8x")
_MACH_HEADER_64_BE = struct.Struct(">16xII8x")
_MACH_HEADER_SIZE = _MACH_HEADER_32_LE.size
_MACH_HEADER_64_SIZE = _MACH_HEADER_64_LE.size

# Big-endian thin magic word -> header and load-command struct descriptors.
_THIN_MAGICS: dict[int, _ThinHeaderFormat] = {
    _MH_CIGAM: _ThinHeaderFormat(_MACH_HEADER_32_LE, _LE_STRUCTS),
    _MH_MAGIC: _ThinHeaderFormat(_MACH_HEADER_32_BE, _BE_STRUCTS),
    _MH_CIGAM_64: _ThinHeaderFormat(_MACH_HEADER_64_LE, _LE_STRUCTS),
    _MH_MAGIC_64: _ThinHeaderFormat(_MACH_HEADER_64_BE, _BE_STRUCTS),
}

# Code signing blobs (cs_blobs.h) store all integers in network byte order
# (big-endian) on disk so blobs are byte-order independent:
# https://github.com/apple-oss-distributions/Security/blob/Security-61901.120.67/OSX/libsecurity_utilities/lib/blob.h#L32-L40
# Embedded code signature SuperBlob magic:
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/cs_blobs.h#L95
_CSMAGIC_EMBEDDED_SIGNATURE = 0xFADE0CC0
# CodeDirectory blob magic:
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/cs_blobs.h#L94
_CSMAGIC_CODEDIRECTORY = 0xFADE0C02
# Slot index for the primary CodeDirectory in `CS_SuperBlob.index`:
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/cs_blobs.h#L110
_CSSLOT_CODEDIRECTORY = 0
# Ad-hoc signature flag bit in `CS_CodeDirectory.flags`:
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/cs_blobs.h#L37
_CS_ADHOC = 0x0002
# Fixed prefix of `CS_SuperBlob` (12 B: magic, length, count):
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/cs_blobs.h#L276-L279
_SUPERBLOB_STRUCT = struct.Struct(">III")
# `CS_BlobIndex` entry (8 B: type, offset):
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/cs_blobs.h#L270-L273
_BLOB_INDEX_STRUCT = struct.Struct(">II")
# Fixed prefix of `CS_CodeDirectory` read here (16 B: magic, length, version, flags):
# https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/cs_blobs.h#L212-L216
_CODEDIRECTORY_HEADER_STRUCT = struct.Struct(">IIII")


def read_signature_info(
    binary: Path,
    check_entitlements: bool,
) -> tuple[bool, bool] | None:
    """Inspects a Mach-O's embedded code signature directly via header seeks.

    Returns ``(is_adhoc, has_entitlements_section)`` on success, or ``None``
    if the file cannot be opened or is not a valid Mach-O.

    ``is_adhoc`` is True only when every Mach-O slice's CodeDirectory carries
    the ``CS_ADHOC`` flag (matching macOS ``codesign -d -v`` checking
    ``Signature=adhoc``). Universal (fat) binaries have one slice per
    architecture, and all of them must qualify.

    ``has_entitlements_section`` reports presence of a ``__TEXT,__entitlements``
    Mach-O section in every slice. Only checked when ``check_entitlements=True``;
    callers pass False for framework paths that have no entitlements concern.
    """
    try:
        with binary.open("rb") as f:
            file_size = os.fstat(f.fileno()).st_size
            slices = _read_slices(f, file_size)
            if slices is None:
                _LOGGER.info(f"  could not parse Mach-O header for `{binary}`")
                return None

            all_adhoc = True
            all_entitlements = check_entitlements
            for slice_offset, slice_size in slices:
                info = _inspect_slice(f, slice_offset, slice_size, check_entitlements)
                if info is None:
                    _LOGGER.info(
                        f"  could not parse Mach-O slice at offset {slice_offset} for `{binary}`"
                    )
                    return None
                slice_adhoc, slice_entitlements = info
                if not slice_adhoc:
                    all_adhoc = False
                if not slice_entitlements:
                    all_entitlements = False

            return (all_adhoc, all_entitlements)
    except OSError as e:
        _LOGGER.info(f"  could not read `{binary}`: {e}")
        return None


def _read_exact(f: BinaryIO, size: int) -> bytes | None:
    data = f.read(size)
    return data if len(data) == size else None


def _read_u32_be(f: BinaryIO) -> int | None:
    data = _read_exact(f, _BE_U32.size)
    if data is None:
        return None
    return _BE_U32.unpack(data)[0]


def _read_slices(f: BinaryIO, file_size: int) -> list[tuple[int, int]] | None:
    """Returns ``(offset, size)`` byte ranges for each Mach-O slice in ``f``.

    A thin Mach-O yields ``[(0, file_size)]``; a universal (fat) Mach-O yields
    one entry per architecture slice. Returns ``None`` if ``f`` is not a valid
    thin or universal Mach-O header.
    """
    magic = _read_u32_be(f)
    if magic is None:
        return None
    if magic in _THIN_MAGICS:
        return [(0, file_size)]
    arch_struct = _FAT_ARCH_STRUCTS.get(magic)
    if arch_struct is None:
        return None
    return _read_fat_slices(f, file_size, arch_struct)


def _read_fat_slices(
    f: BinaryIO, file_size: int, arch_struct: struct.Struct
) -> list[tuple[int, int]] | None:
    """Returns ``(offset, size)`` byte ranges for each slice in a universal Mach-O.

    Returns ``None`` if the fat header or architecture table is truncated,
    empty, exceeds ``_MAX_FAT_ARCHES``, or names a slice outside ``file_size``
    or smaller than ``_MACH_HEADER_SIZE``.
    """
    # `_read_slices` already consumed `fat_header.magic`, leaving `f` at
    # `fat_header.nfat_arch` (big-endian count of following arch entries):
    # https://github.com/apple-oss-distributions/cctools/blob/cctools-1035.1.102/include/mach-o/fat.h#L57-L60
    nfat = _read_u32_be(f)
    if nfat is None or nfat == 0 or nfat > _MAX_FAT_ARCHES:
        return None
    table_size = nfat * arch_struct.size
    if _FAT_HEADER_SIZE + table_size > file_size:
        return None
    arch_bytes = _read_exact(f, table_size)
    if arch_bytes is None:
        return None

    slices: list[tuple[int, int]] = []
    for offset, size in arch_struct.iter_unpack(arch_bytes):
        if size < _MACH_HEADER_SIZE or offset + size > file_size:
            return None
        slices.append((offset, size))
    return slices


def _inspect_slice(
    f: BinaryIO,
    slice_offset: int,
    slice_size: int,
    check_entitlements: bool,
) -> tuple[bool, bool] | None:
    """Returns ``(is_adhoc, has_entitlements)`` for one Mach-O slice, or ``None`` if malformed.

    ``is_adhoc`` is ``True`` when the slice carries an embedded ``CS_CodeDirectory``
    with ``CS_ADHOC`` set (``False`` if unsigned or non-adhoc).
    ``has_entitlements`` is ``True`` only when ``check_entitlements`` is set
    and the slice has a ``__TEXT,__entitlements`` section.
    """
    f.seek(slice_offset)
    hdr = f.read(_MACH_HEADER_64_SIZE)
    if len(hdr) < _MACH_HEADER_SIZE:
        return None
    (magic,) = _BE_U32.unpack_from(hdr, 0)
    fmt = _THIN_MAGICS.get(magic)
    if fmt is None:
        return None
    hdr_size = fmt.header.size
    if len(hdr) < hdr_size or slice_size < hdr_size:
        return None

    ncmds, sizeofcmds = fmt.header.unpack_from(hdr, 0)
    if hdr_size + sizeofcmds > slice_size:
        return None

    f.seek(slice_offset + hdr_size)
    cmds = _read_exact(f, sizeofcmds)
    if cmds is None:
        return None

    parsed = _parse_load_commands(cmds, ncmds, fmt.structs, check_entitlements)
    if parsed is None:
        return None
    code_sig, has_entitlements = parsed
    if code_sig is None:
        return (False, has_entitlements)

    dataoff, datasize = code_sig
    is_adhoc = _read_code_directory_is_adhoc(
        f, slice_offset, slice_size, dataoff, datasize
    )
    if is_adhoc is None:
        return None
    return (is_adhoc, has_entitlements)


def _parse_load_commands(
    cmds: bytes,
    ncmds: int,
    structs: _MachOStructs,
    check_entitlements: bool,
) -> tuple[tuple[int, int] | None, bool] | None:
    """Returns ``(code_sig, has_entitlements)``, or ``None`` if load commands are malformed.

    ``code_sig`` is ``(dataoff, datasize)`` relative to the slice start from
    ``LC_CODE_SIGNATURE``, or ``None`` if the slice has no code-signature load
    command. ``has_entitlements`` is ``True`` only when ``check_entitlements``
    is set and a ``__TEXT,__entitlements`` section is present.
    """
    code_sig: tuple[int, int] | None = None
    has_entitlements = False
    pos = 0
    total = len(cmds)
    lc_size = structs.load_command.size

    for _ in range(ncmds):
        if pos + lc_size > total:
            return None
        cmd, cmdsize = structs.load_command.unpack_from(cmds, pos)
        if cmdsize < lc_size or pos + cmdsize > total:
            return None

        if cmd == _LC_CODE_SIGNATURE:
            if cmdsize < structs.linkedit_data.size:
                return None
            dataoff, datasize = structs.linkedit_data.unpack_from(cmds, pos)
            code_sig = (dataoff, datasize)
        elif (
            check_entitlements
            and not has_entitlements
            and cmd in (_LC_SEGMENT, _LC_SEGMENT_64)
        ):
            is_64 = cmd == _LC_SEGMENT_64
            found = _segment_has_entitlements(
                cmds,
                pos,
                cmdsize,
                seg_struct=structs.segment_64 if is_64 else structs.segment_32,
                sect_struct=_SECTION_64_STRUCT if is_64 else _SECTION_32_STRUCT,
            )
            if found is None:
                return None
            has_entitlements = found

        pos += cmdsize

    return (code_sig, has_entitlements)


def _segment_has_entitlements(
    cmds: bytes,
    pos: int,
    cmdsize: int,
    seg_struct: struct.Struct,
    sect_struct: struct.Struct,
) -> bool | None:
    if cmdsize < seg_struct.size:
        return None

    # `segname` and `sectname` are fixed 16-byte C strings (`char[16]`); stop at
    # the first NUL byte to match `strncmp(..., 16)` even if padding is non-zero.
    segname_raw, nsects = seg_struct.unpack_from(cmds, pos)
    if segname_raw.split(b"\x00", 1)[0] != b"__TEXT":
        return False

    sections_start = pos + seg_struct.size
    sections_size = nsects * sect_struct.size
    if seg_struct.size + sections_size > cmdsize:
        return None

    sections_view = memoryview(cmds)[sections_start : sections_start + sections_size]
    for (sectname_raw,) in sect_struct.iter_unpack(sections_view):
        if sectname_raw.split(b"\x00", 1)[0] == b"__entitlements":
            return True
    return False


def _find_codedirectory_offset(idx_bytes: bytes) -> int | None:
    for slot_type, offset in _BLOB_INDEX_STRUCT.iter_unpack(idx_bytes):
        if slot_type == _CSSLOT_CODEDIRECTORY:
            return offset
    return None


def _read_code_directory_is_adhoc(
    f: BinaryIO,
    slice_offset: int,
    slice_size: int,
    dataoff: int,
    datasize: int,
) -> bool | None:
    if dataoff + datasize > slice_size:
        return None
    if datasize == 0:
        return False
    if datasize < _SUPERBLOB_STRUCT.size:
        return None

    sig_start = slice_offset + dataoff
    f.seek(sig_start)
    sb_hdr = _read_exact(f, _SUPERBLOB_STRUCT.size)
    if sb_hdr is None:
        return None
    sb_magic, sb_length, blob_count = _SUPERBLOB_STRUCT.unpack(sb_hdr)
    idx_size = blob_count * _BLOB_INDEX_STRUCT.size
    if sb_magic != _CSMAGIC_EMBEDDED_SIGNATURE or not (
        _SUPERBLOB_STRUCT.size + idx_size <= sb_length <= datasize
    ):
        return None

    idx_bytes = _read_exact(f, idx_size)
    if idx_bytes is None:
        return None

    cd_offset = _find_codedirectory_offset(idx_bytes)
    if cd_offset is None:
        return False
    if not (
        _SUPERBLOB_STRUCT.size + idx_size
        <= cd_offset
        <= sb_length - _CODEDIRECTORY_HEADER_STRUCT.size
    ):
        return None

    f.seek(sig_start + cd_offset)
    cd_hdr = _read_exact(f, _CODEDIRECTORY_HEADER_STRUCT.size)
    if cd_hdr is None:
        return None
    cd_magic, cd_length, _cd_version, cd_flags = _CODEDIRECTORY_HEADER_STRUCT.unpack(
        cd_hdr
    )
    if cd_magic != _CSMAGIC_CODEDIRECTORY or not (
        _CODEDIRECTORY_HEADER_STRUCT.size <= cd_length <= sb_length - cd_offset
    ):
        return None

    return bool(cd_flags & _CS_ADHOC)
