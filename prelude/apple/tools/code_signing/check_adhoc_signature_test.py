# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

from __future__ import annotations

import struct
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

from .check_adhoc_signature import read_signature_info

_CS_ADHOC = 0x0002
_CS_LINKER_SIGNED = 0x00020000
_CS_RUNTIME = 0x00010000


def _pad16(name: bytes) -> bytes:
    return name.ljust(16, b"\x00")[:16]


def _make_segment_cmd(
    segname: bytes,
    sections: list[bytes],
    *,
    fileoff: int = 0,
    filesize: int = 0,
    endian: str = "<",
    is_64: bool = True,
) -> bytes:
    if is_64:
        sect_bytes = b"".join(
            _pad16(s) + _pad16(segname) + b"\x00" * 48 for s in sections
        )
        cmdsize = 72 + len(sect_bytes)
        hdr = struct.pack(
            f"{endian}II16sQQQQIIII",
            0x19,  # LC_SEGMENT_64
            cmdsize,
            _pad16(segname),
            0,
            filesize,
            fileoff,
            filesize,
            0,
            0,
            len(sections),
            0,
        )
        return hdr + sect_bytes
    sect_bytes = b"".join(_pad16(s) + _pad16(segname) + b"\x00" * 36 for s in sections)
    cmdsize = 56 + len(sect_bytes)
    hdr = struct.pack(
        f"{endian}II16sIIIIIIII",
        0x01,  # LC_SEGMENT
        cmdsize,
        _pad16(segname),
        0,
        filesize,
        fileoff,
        filesize,
        0,
        0,
        len(sections),
        0,
    )
    return hdr + sect_bytes


def _make_codedirectory(
    cd_flags: int,
    *,
    cd_magic: int = 0xFADE0C02,
    ident: bytes = b"com.example.Foo",
) -> bytes:
    # Full CS_CodeDirectory v0x20400 (88-byte fixed header + NUL-terminated ident).
    ident_bytes = ident + b"\x00"
    ident_offset = 88
    hash_offset = ident_offset + len(ident_bytes)
    hdr = struct.pack(
        ">IIIIIIIIIBBBBIIIIQQQQ",
        cd_magic,
        hash_offset,  # length (0 special slots, 0 code slots)
        0x20400,  # version
        cd_flags,
        hash_offset,
        ident_offset,
        0,  # nSpecialSlots
        0,  # nCodeSlots
        0,  # codeLimit
        32,  # hashSize (SHA-256)
        2,  # hashType (SHA-256)
        0,  # platform
        12,  # pageSize (2^12 = 4096)
        0,  # spare2
        0,  # scatterOffset
        0,  # teamOffset
        0,  # spare3
        0,  # codeLimit64
        0,  # execSegBase
        0,  # execSegLimit
        0,  # execSegFlags
    )
    return hdr + ident_bytes


def _make_superblob(
    cd_flags: int | None = None,
    include_cd_slot: bool = True,
    sb_magic: int = 0xFADE0CC0,
    cd_magic: int = 0xFADE0C02,
) -> bytes:
    if not include_cd_slot:
        return struct.pack(">III", sb_magic, 12, 0)
    assert cd_flags is not None
    cd = _make_codedirectory(cd_flags, cd_magic=cd_magic)
    # 12-byte SuperBlob header + 8-byte BlobIndex entry = offset 20.
    sb_len = 20 + len(cd)
    return struct.pack(">IIIII", sb_magic, sb_len, 1, 0, 20) + cd


def _make_thin_macho(
    *,
    endian: str = "<",
    is_64: bool = True,
    segments: list[tuple[bytes, list[bytes]]] | None = None,
    superblob: bytes | None = None,
) -> bytes:
    if is_64:
        magic = b"\xcf\xfa\xed\xfe" if endian == "<" else b"\xfe\xed\xfa\xcf"
        hdr_size = 32
        linkedit_cmd_size = 72
    else:
        magic = b"\xce\xfa\xed\xfe" if endian == "<" else b"\xfe\xed\xfa\xce"
        hdr_size = 28
        linkedit_cmd_size = 56

    cmds = [
        _make_segment_cmd(seg, sects, endian=endian, is_64=is_64)
        for seg, sects in (segments or [])
    ]
    has_linkedit = any(seg == b"__LINKEDIT" for seg, _ in (segments or []))
    add_linkedit = superblob is not None and not has_linkedit
    ncmds = len(cmds) + (1 if add_linkedit else 0) + (1 if superblob is not None else 0)
    sizeofcmds = (
        sum(len(c) for c in cmds)
        + (linkedit_cmd_size if add_linkedit else 0)
        + (16 if superblob is not None else 0)
    )
    dataoff = hdr_size + sizeofcmds
    if add_linkedit:
        assert superblob is not None
        cmds.append(
            _make_segment_cmd(
                b"__LINKEDIT",
                [],
                fileoff=dataoff,
                filesize=len(superblob),
                endian=endian,
                is_64=is_64,
            )
        )
    if superblob is not None:
        cmds.append(struct.pack(f"{endian}IIII", 0x1D, 16, dataoff, len(superblob)))

    if is_64:
        hdr = magic + struct.pack(f"{endian}IIIIIII", 0, 0, 2, ncmds, sizeofcmds, 0, 0)
    else:
        hdr = magic + struct.pack(f"{endian}IIIIII", 0, 0, 2, ncmds, sizeofcmds, 0)

    return hdr + b"".join(cmds) + (superblob or b"")


def _make_fat_macho(slices: list[bytes], is_64: bool = False) -> bytes:
    magic = b"\xca\xfe\xba\xbf" if is_64 else b"\xca\xfe\xba\xbe"
    arch_size = 32 if is_64 else 20
    offset = 8 + len(slices) * arch_size
    arch_entries = []
    for s in slices:
        if is_64:
            arch_entries.append(struct.pack(">IIQQII", 0, 0, offset, len(s), 0, 0))
        else:
            arch_entries.append(struct.pack(">IIIII", 0, 0, offset, len(s), 0))
        offset += len(s)
    return (
        magic
        + struct.pack(">I", len(slices))
        + b"".join(arch_entries)
        + b"".join(slices)
    )


def _bin_thin_adhoc_linker() -> bytes:
    return _make_thin_macho(superblob=_make_superblob(_CS_ADHOC | _CS_LINKER_SIGNED))


def _bin_thin_adhoc_only() -> bytes:
    return _make_thin_macho(superblob=_make_superblob(_CS_ADHOC))


def _bin_thin_not_adhoc() -> bytes:
    return _make_thin_macho(superblob=_make_superblob(_CS_RUNTIME))


def _bin_fat_both_adhoc() -> bytes:
    return _make_fat_macho([_bin_thin_adhoc_linker(), _bin_thin_adhoc_only()])


def _bin_fat_one_not_adhoc() -> bytes:
    return _make_fat_macho([_bin_thin_adhoc_linker(), _bin_thin_not_adhoc()])


def _bin_no_signature() -> bytes:
    return _make_thin_macho(superblob=None)


def _bin_segments_with_entitlements() -> bytes:
    return _make_thin_macho(
        segments=[
            (b"__PAGEZERO", []),
            (b"__TEXT", [b"__text", b"__entitlements"]),
            (b"__DATA", [b"__got"]),
        ],
        superblob=_make_superblob(_CS_ADHOC),
    )


def _bin_segments_without_entitlements() -> bytes:
    return _make_thin_macho(
        segments=[
            (b"__PAGEZERO", []),
            (b"__TEXT", [b"__text", b"__eh_frame"]),
            (b"__DATA", [b"__got"]),
        ],
        superblob=_make_superblob(_CS_ADHOC),
    )


class ReadSignatureInfoUnitTest(unittest.TestCase):
    def _write_and_read(
        self, data: bytes, check_entitlements: bool = False
    ) -> tuple[bool, bool] | None:
        with TemporaryDirectory() as directory:
            path = Path(directory) / "binary"
            path.write_bytes(data)
            return read_signature_info(path, check_entitlements)

    def test_thin_adhoc_linker_signed_is_adhoc(self) -> None:
        self.assertEqual(self._write_and_read(_bin_thin_adhoc_linker()), (True, False))

    def test_thin_adhoc_only_is_adhoc(self) -> None:
        self.assertEqual(self._write_and_read(_bin_thin_adhoc_only()), (True, False))

    def test_thin_non_adhoc_is_not_adhoc(self) -> None:
        self.assertEqual(self._write_and_read(_bin_thin_not_adhoc()), (False, False))

    def test_thin_unsigned_is_not_adhoc(self) -> None:
        self.assertEqual(self._write_and_read(_bin_no_signature()), (False, False))

    def test_segments_with_entitlements(self) -> None:
        self.assertEqual(
            self._write_and_read(
                _bin_segments_with_entitlements(), check_entitlements=True
            ),
            (True, True),
        )

    def test_segments_without_entitlements(self) -> None:
        self.assertEqual(
            self._write_and_read(
                _bin_segments_without_entitlements(), check_entitlements=True
            ),
            (True, False),
        )

    def test_thin_32bit_and_big_endian_variants(self) -> None:
        for endian in ("<", ">"):
            for is_64 in (False, True):
                binary = _make_thin_macho(
                    endian=endian,
                    is_64=is_64,
                    segments=[(b"__TEXT", [b"__text", b"__entitlements"])],
                    superblob=_make_superblob(_CS_ADHOC),
                )
                self.assertEqual(
                    self._write_and_read(binary, check_entitlements=True),
                    (True, True),
                    f"endian={endian} is_64={is_64}",
                )

    def test_fat32_all_slices_adhoc(self) -> None:
        self.assertEqual(self._write_and_read(_bin_fat_both_adhoc()), (True, False))

    def test_fat64_all_slices_adhoc_with_entitlements(self) -> None:
        s0 = _make_thin_macho(
            segments=[(b"__TEXT", [b"__entitlements"])],
            superblob=_make_superblob(_CS_ADHOC),
        )
        s1 = _make_thin_macho(
            segments=[(b"__TEXT", [b"__text", b"__entitlements"])],
            superblob=_make_superblob(_CS_ADHOC),
        )
        self.assertEqual(
            self._write_and_read(
                _make_fat_macho([s0, s1], is_64=True), check_entitlements=True
            ),
            (True, True),
        )

    def test_fat_one_slice_not_adhoc_is_not_adhoc(self) -> None:
        self.assertEqual(self._write_and_read(_bin_fat_one_not_adhoc()), (False, False))

    def test_fat_one_slice_unsigned_is_not_adhoc(self) -> None:
        s0 = _make_thin_macho(superblob=None)
        s1 = _make_thin_macho(superblob=_make_superblob(_CS_ADHOC))
        self.assertEqual(
            self._write_and_read(_make_fat_macho([s0, s1])), (False, False)
        )

    def test_fat_entitlements_must_exist_in_all_slices(self) -> None:
        s0 = _make_thin_macho(
            segments=[(b"__TEXT", [b"__entitlements"])],
            superblob=_make_superblob(_CS_ADHOC),
        )
        s1 = _make_thin_macho(
            segments=[(b"__TEXT", [b"__text"])],
            superblob=_make_superblob(_CS_ADHOC),
        )
        self.assertEqual(
            self._write_and_read(_make_fat_macho([s0, s1]), check_entitlements=True),
            (True, False),
        )

    def test_entitlements_in_non_text_segment_ignored(self) -> None:
        binary = _make_thin_macho(
            segments=[
                (b"__TEXT", [b"__text"]),
                (b"__DATA", [b"__entitlements"]),
            ],
            superblob=_make_superblob(_CS_ADHOC),
        )
        self.assertEqual(
            self._write_and_read(binary, check_entitlements=True), (True, False)
        )

    def test_entitlements_not_checked_when_flag_false(self) -> None:
        binary = _make_thin_macho(
            segments=[(b"__TEXT", [b"__entitlements"])],
            superblob=_make_superblob(_CS_ADHOC),
        )
        self.assertEqual(
            self._write_and_read(binary, check_entitlements=False), (True, False)
        )

    def test_superblob_without_code_directory_is_not_adhoc(self) -> None:
        binary = _make_thin_macho(superblob=_make_superblob(include_cd_slot=False))
        self.assertEqual(self._write_and_read(binary), (False, False))

    def test_malformed_and_non_macho_return_none(self) -> None:
        # Empty, plain text, Java .class (shares 0xCAFEBABE magic), truncated headers,
        # bad SuperBlob/CodeDirectory magic, and out-of-bounds LC_CODE_SIGNATURE.
        java_class = b"\xca\xfe\xba\xbe\x00\x00\x00\x3d" + b"\x00" * 64
        bad_sb = _make_thin_macho(
            superblob=_make_superblob(_CS_ADHOC, sb_magic=0xDEADBEEF)
        )
        bad_cd = _make_thin_macho(
            superblob=_make_superblob(_CS_ADHOC, cd_magic=0xDEADBEEF)
        )
        overlapping_cd = _make_thin_macho(
            superblob=struct.pack(
                ">IIIIIIIII",
                0xFADE0CC0,
                36,
                1,
                0,
                12,  # points inside the BlobIndex instead of after it
                0xFADE0C02,
                16,
                0x20400,
                _CS_ADHOC,
            )
        )
        oob_sig = (
            b"\xcf\xfa\xed\xfe"
            + struct.pack("<IIIIIII", 0, 0, 2, 1, 16, 0, 0)
            + struct.pack("<IIII", 0x1D, 16, 4096, 64)
        )
        for sample in (
            b"",
            b"not a macho",
            java_class,
            b"\xcf\xfa\xed\xfe" + b"\x00" * 10,
            bad_sb,
            bad_cd,
            overlapping_cd,
            oob_sig,
        ):
            self.assertIsNone(self._write_and_read(sample))

    def test_directory_returns_none(self) -> None:
        with TemporaryDirectory() as directory:
            self.assertIsNone(read_signature_info(Path(directory), False))

    def test_sparse_large_macho_seeks_past_body(self) -> None:
        # Place the code signature at a 1 GiB offset in a sparse file so reading
        # the whole file would allocate 1 GiB; seek-based inspection stays O(1).
        superblob = _make_superblob(_CS_ADHOC | _CS_LINKER_SIGNED)
        sig_offset = 1024 * 1024 * 1024
        hdr = b"\xcf\xfa\xed\xfe" + struct.pack("<IIIIIII", 0, 0, 2, 1, 16, 0, 0)
        lc = struct.pack("<IIII", 0x1D, 16, sig_offset, len(superblob))
        with TemporaryDirectory() as directory:
            path = Path(directory) / "sparse_macho"
            with path.open("wb") as f:
                f.write(hdr + lc)
                f.seek(sig_offset)
                f.write(superblob)
            self.assertEqual(read_signature_info(path, False), (True, False))
