/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! A picture of the window as a PNG file, for a program that drives the window: it is handed
//! what the person at the window sees.
//!
//! No crate that retrace builds with writes images, so the file is written here, and simply.
//! Each row is its difference from the row above. The rows are then packed into one deflate
//! block with the fixed codes, in which a run of one byte is that byte followed by "the same
//! again". A window is mostly flat color, which this packs to a few hundredths of its size.

use std::io;
use std::path::Path;

/// Colors, three bytes a pixel, row by row from the top.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    width: usize,
    height: usize,
    rgb: Vec<u8>,
}

impl Picture {
    /// The picture that is `width` by `height` pixels of `rgb`. There is none of no pixels, or
    /// of a number of bytes that is not what the pixels take.
    pub fn new(width: usize, height: usize, rgb: Vec<u8>) -> Option<Self> {
        let bytes = width.checked_mul(height)?.checked_mul(3)?;
        (bytes > 0
            && bytes == rgb.len()
            && u32::try_from(width).is_ok()
            && u32::try_from(height).is_ok())
        .then_some(Self { width, height, rgb })
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    /// The red, green and blue of the pixel that is `across` from the left edge and `down`
    /// from the top, where the picture has one there.
    pub fn color_at(&self, across: usize, down: usize) -> Option<[u8; 3]> {
        if across >= self.width {
            return None;
        }
        let from = (down * self.width + across) * 3;
        self.rgb.get(from..from + 3)?.try_into().ok()
    }

    /// The picture at `width` by `height` pixels: each of them is the average of what it
    /// covers of this one. A screen that draws two pixels to a point gives a picture twice
    /// the size of the window. At the window's size in points, a place in the picture is the
    /// same place in the window.
    pub fn scaled_to(&self, width: usize, height: usize) -> Self {
        if width == 0 || height == 0 || (width, height) == (self.width, self.height) {
            return self.clone();
        }
        let across = spans(self.width, width);
        let down = spans(self.height, height);
        let mut rgb = Vec::with_capacity(width * height * 3);
        for tall in &down {
            for wide in &across {
                let whole = tall.whole * wide.whole;
                for channel in 0..3 {
                    let mut sum = 0;
                    for (row, rows) in tall.parts.iter().enumerate() {
                        let from = (tall.first + row) * self.width + wide.first;
                        for (column, columns) in wide.parts.iter().enumerate() {
                            let color = self.rgb[(from + column) * 3 + channel];
                            sum += rows * columns * u64::from(color);
                        }
                    }
                    // rounded to the nearest
                    rgb.push(((sum + whole / 2) / whole) as u8);
                }
            }
        }
        Self { width, height, rgb }
    }

    /// The picture as a PNG file.
    pub fn png(&self) -> Vec<u8> {
        let stride = self.width * 3;
        // every row as its difference from the row above, after the byte that says so
        let mut rows = Vec::with_capacity((stride + 1) * self.height);
        let nothing = vec![0; stride];
        let mut above = nothing.as_slice();
        for row in self.rgb.chunks_exact(stride) {
            rows.push(FILTER_UP);
            rows.extend(
                row.iter()
                    .zip(above)
                    .map(|(here, over)| here.wrapping_sub(*over)),
            );
            above = row;
        }
        let mut packed = ZLIB_HEADER.to_vec();
        packed.extend(deflated(&rows));
        packed.extend(adler32(&rows).to_be_bytes());

        let mut header = Vec::with_capacity(13);
        // `new` saw to it that both fit
        header.extend((self.width as u32).to_be_bytes());
        header.extend((self.height as u32).to_be_bytes());
        header.extend(EIGHT_BIT_RGB);

        let mut file = SIGNATURE.to_vec();
        file.extend(chunk(*b"IHDR", &header));
        // In parts, so that no part's length can outgrow the 32 bits it is written in.
        for part in packed.chunks(MOST_IN_A_PART) {
            file.extend(chunk(*b"IDAT", part));
        }
        file.extend(chunk(*b"IEND", &[]));
        file
    }
}

/// Puts `bytes` in `file` whole or not at all: they are written to a file beside it, which
/// is then moved over it. What was in `file` is still there, all of it, if they cannot be
/// written: on a disk that fills up, say.
pub fn put_in(file: &Path, bytes: &[u8]) -> io::Result<()> {
    moved_into_place(file, |beside| std::fs::write(beside, bytes))
}

/// Has `write` write a file beside `file`, and moves that over `file` once it is written.
/// A link is written through, and a file that was there keeps its permissions. Nothing is
/// left beside `file` either way.
fn moved_into_place(file: &Path, write: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let file = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_owned());
    let mut beside = file.clone().into_os_string();
    beside.push(format!(".{}.part", std::process::id()));
    let beside = Path::new(&beside);
    let moved = write(beside)
        .and_then(|()| match std::fs::metadata(&file) {
            Ok(there) => std::fs::set_permissions(beside, there.permissions()),
            Err(none) if none.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(why) => Err(why),
        })
        .and_then(|()| std::fs::rename(beside, &file));
    if moved.is_err() {
        // nothing is left behind of a picture that did not get there
        std::fs::remove_file(beside).ok();
    }
    moved
}

/// What one pixel of a scaled picture covers of a row, or of a column, of the picture it is
/// scaled from: from the pixel `first` on, this much of each, in parts of which `whole` is
/// all that it covers.
struct Span {
    first: usize,
    parts: Vec<u64>,
    whole: u64,
}

/// What each of `to` pixels covers of a row of `from` pixels.
fn spans(from: usize, to: usize) -> Vec<Span> {
    // Measured so that a pixel of the row is `to` long, and one of the scaled row `from`.
    (0..to)
        .map(|pixel| {
            let (start, end) = (pixel * from, (pixel + 1) * from);
            let (first, last) = (start / to, (end - 1) / to);
            let parts = (first..=last)
                .map(|covered| (end.min((covered + 1) * to) - start.max(covered * to)) as u64)
                .collect();
            Span {
                first,
                parts,
                whole: from as u64,
            }
        })
        .collect()
}

/// What every PNG file starts with.
const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// The end of a PNG header: 8 bits a channel, of red, green and blue, with nothing else chosen.
const EIGHT_BIT_RGB: [u8; 5] = [8, 2, 0, 0, 0];
/// Says of a row that each of its bytes is the difference from the byte above it.
const FILTER_UP: u8 = 2;
/// What a zlib stream starts with: deflate, with a window of 32 KiB, packed fast.
const ZLIB_HEADER: [u8; 2] = [0x78, 0x01];
/// The most bytes of a packed picture that go into one part of the file.
const MOST_IN_A_PART: usize = 1 << 16;

/// One part of a PNG file: its length, its kind, what it holds, and a check of the last two.
fn chunk(kind: [u8; 4], holds: &[u8]) -> Vec<u8> {
    let mut checked = kind.to_vec();
    checked.extend(holds);
    let mut out = Vec::with_capacity(holds.len() + 12);
    // a part holds at most `MOST_IN_A_PART` bytes
    out.extend((holds.len() as u32).to_be_bytes());
    out.extend(&checked);
    out.extend(crc32(&checked).to_be_bytes());
    out
}

/// The check that PNG makes of each of its parts.
fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(u32::MAX, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            }
        })
    })
}

/// The check that zlib makes of what it packed.
fn adler32(data: &[u8]) -> u32 {
    const MODULUS: u32 = 65521;
    // the most bytes whose sums stay within 32 bits before they are brought under the modulus
    const AT_ONCE: usize = 5552;
    let (mut low, mut high) = (1u32, 0u32);
    for some in data.chunks(AT_ONCE) {
        for byte in some {
            low += u32::from(*byte);
            high += low;
        }
        low %= MODULUS;
        high %= MODULUS;
    }
    (high << 16) | low
}

/// Bits, written the lowest first into bytes, as deflate has them.
#[derive(Default)]
struct Bits {
    out: Vec<u8>,
    held: u32,
    count: u32,
}

impl Bits {
    /// `count` bits of `value`, the lowest first. At most 16 at a time.
    fn put(&mut self, value: u32, count: u32) {
        self.held |= value << self.count;
        self.count += count;
        while self.count >= 8 {
            self.out.push(self.held as u8);
            self.held >>= 8;
            self.count -= 8;
        }
    }

    /// A code of `count` bits, which deflate writes the highest bit first.
    fn code(&mut self, code: u32, count: u32) {
        self.put(code.reverse_bits() >> (32 - count), count);
    }

    fn done(mut self) -> Vec<u8> {
        if self.count > 0 {
            self.out.push(self.held as u8);
        }
        self.out
    }
}

/// How deflate says a length: the shortest length of each of its 29 codes, from code 257
/// on, with how many more bits say how much longer.
const LENGTHS: [(u32, u32); 29] = [
    (3, 0),
    (4, 0),
    (5, 0),
    (6, 0),
    (7, 0),
    (8, 0),
    (9, 0),
    (10, 0),
    (11, 1),
    (13, 1),
    (15, 1),
    (17, 1),
    (19, 2),
    (23, 2),
    (27, 2),
    (31, 2),
    (35, 3),
    (43, 3),
    (51, 3),
    (59, 3),
    (67, 4),
    (83, 4),
    (99, 4),
    (115, 4),
    (131, 5),
    (163, 5),
    (195, 5),
    (227, 5),
    (258, 0),
];
/// The first of the codes for a length.
const FIRST_LENGTH: u32 = 257;
/// The code that ends a block.
const END: u32 = 256;
/// The longest that deflate lets "the same again" be, and the shortest.
const LONGEST: usize = 258;
const SHORTEST: usize = 3;

/// A byte, a length or the end of the block, in deflate's fixed codes.
fn symbol(bits: &mut Bits, symbol: u32) {
    match symbol {
        0..=143 => bits.code(0x30 + symbol, 8),
        144..=255 => bits.code(0x190 + symbol - 144, 9),
        256..=279 => bits.code(symbol - 256, 7),
        _ => bits.code(0xc0 + symbol - 280, 8),
    }
}

/// `length` more of the byte before: from [`SHORTEST`] to [`LONGEST`].
fn again(bits: &mut Bits, length: usize) {
    let length = length as u32;
    let code = LENGTHS
        .iter()
        .rposition(|(shortest, _)| *shortest <= length)
        .unwrap_or(0);
    let (shortest, more_bits) = LENGTHS[code];
    symbol(bits, FIRST_LENGTH + code as u32);
    bits.put(length - shortest, more_bits);
    // the fixed code, of five bits, for "one byte back"
    bits.code(0, 5);
}

/// `data` as one deflate block with the fixed codes. A run of one byte is that byte, and
/// then "the same again" for the rest of the run.
fn deflated(data: &[u8]) -> Vec<u8> {
    let mut bits = Bits::default();
    // the last block, and it uses the fixed codes
    bits.put(1, 1);
    bits.put(1, 2);
    let mut rest = data;
    while let Some((&byte, after)) = rest.split_first() {
        let run = 1 + after.iter().take_while(|next| **next == byte).count();
        symbol(&mut bits, u32::from(byte));
        let mut left = run - 1;
        while left >= SHORTEST {
            let mut take = left.min(LONGEST);
            if (1..SHORTEST).contains(&(left - take)) {
                // what would be left is too short to be said as a length: with three fewer
                // now, it is not
                take = left - SHORTEST;
            }
            again(&mut bits, take);
            left -= take;
        }
        for _ in 0..left {
            symbol(&mut bits, u32::from(byte));
        }
        rest = &rest[run..];
    }
    symbol(&mut bits, END);
    bits.done()
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `bytes` as text, in base64: how a picture goes in a line of JSON.
pub fn base64(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for three in bytes.chunks(3) {
        let all = three.iter().enumerate().fold(0u32, |all, (at, byte)| {
            all | (u32::from(*byte) << (16 - 8 * at))
        });
        for sixth in 0..4 {
            if sixth <= three.len() {
                text.push(BASE64[(all >> (18 - 6 * sixth) & 63) as usize] as char);
            } else {
                text.push('=');
            }
        }
    }
    text
}

/// The bytes that `text` is the base64 of, when it is the base64 of any.
pub fn from_base64(text: &str) -> Option<Vec<u8>> {
    let text = text.as_bytes();
    if !text.len().is_multiple_of(4) {
        return None;
    }
    let mut bytes = Vec::with_capacity(text.len() / 4 * 3);
    let groups = text.len() / 4;
    for (index, four) in text.chunks(4).enumerate() {
        // only the last group is filled out, and with one or two marks
        let filled = four.iter().rev().take_while(|byte| **byte == b'=').count();
        if filled > 2 || (filled > 0 && index + 1 != groups) {
            return None;
        }
        let mut all = 0u32;
        for byte in &four[..4 - filled] {
            let sixth = BASE64.iter().position(|known| known == byte)?;
            all = (all << 6) | sixth as u32;
        }
        all <<= 6 * filled;
        bytes.extend(&all.to_be_bytes()[1..4 - filled]);
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use sha1::Digest as _;

    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn sha1_of(bytes: &[u8]) -> String {
        hex(&sha1::Sha1::digest(bytes))
    }

    fn png_of(width: usize, height: usize, rgb: Vec<u8>) -> Vec<u8> {
        Picture::new(width, height, rgb)
            .expect("the bytes are what the pixels take")
            .png()
    }

    /// Each file here is read back, by zlib and by a PNG reader, as the colors it was
    /// written from.
    #[test]
    fn a_picture_is_written_as_the_png_file_that_readers_read_it_from() {
        assert_eq!(
            hex(&png_of(1, 1, vec![10, 20, 30])),
            "89504e470d0a1a0a0000000d4948445200000001000000010802000000907753de\
             0000000c49444154780163e2129103000070003f9446a4c6\
             0000000049454e44ae426082"
        );
        // two rows, the second all but the same as the first
        let two_rows = vec![
            255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 0, 0, 0, 255, 0, 9, 9, 9,
        ];
        assert_eq!(
            hex(&png_of(3, 2, two_rows)),
            "89504e470d0a1a0a0000000d49484452000000030000000208020000001216f14d\
             0000001949444154780163facfc0c0f09f8181e13f13031870727201002d5a031ecdf6285b\
             0000000049454e44ae426082"
        );
    }

    /// Flat color, runs of every length up to seven, and bytes that seldom repeat.
    #[test]
    fn larger_pictures_are_written_as_readers_read_them() {
        let flat = png_of(40, 30, [27, 27, 27].repeat(1200));
        assert_eq!(
            flat.len(),
            188,
            "3,600 bytes of one color pack to very little"
        );
        assert_eq!(sha1_of(&flat), "45396ef91ff31cf7f8b3f34a168d4e9297376a26");

        let runs: Vec<u8> = (0..2000usize)
            .flat_map(|n| std::iter::repeat_n((n % 251) as u8, n % 7 + 1))
            .take(3600)
            .collect();
        assert_eq!(
            sha1_of(&png_of(300, 4, runs)),
            "01bccce279e6e0f78d70e1417e38d7cc1c484dbf"
        );

        let mixed: Vec<u8> = (0..17 * 9 * 3usize)
            .map(|i| ((i * 37 + i / 7) % 256) as u8)
            .collect();
        assert_eq!(
            sha1_of(&png_of(17, 9, mixed)),
            "8d3480ad9bbf2c0e0f984001914dafb9f28f7a66"
        );
    }

    /// Noise does not pack: this picture comes to more than one part of a file holds, and is
    /// written in two.
    #[test]
    fn a_picture_that_packs_to_more_than_a_part_holds_is_written_in_parts() {
        let mut state = 1u32;
        let noise: Vec<u8> = (0..200 * 150 * 3)
            .map(|_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12345) & 0x7fff_ffff;
                (state >> 16) as u8
            })
            .collect();
        assert_eq!(noise[..4], [198, 126, 129, 107]);
        let file = png_of(200, 150, noise);
        assert_eq!(file.len(), 95195);
        // after the signature and the header: a part as long as a part gets
        assert_eq!(file[33..41], *b"\x00\x01\x00\x00IDAT");
        assert_eq!(sha1_of(&file), "4cd4856cb41c235257a3ba168965c225617464e5");
    }

    /// Runs of every length from 1 to 300, of two bytes in turn: every way that deflate has
    /// of saying a length is used.
    #[test]
    fn every_length_of_run_is_said_as_readers_read_it() {
        let runs: Vec<u8> = (1..=300usize)
            .flat_map(|length| std::iter::repeat_n(if length % 2 == 1 { 7 } else { 9 }, length))
            .collect();
        assert_eq!(runs.len(), 45150);
        let file = png_of(runs.len() / 3, 1, runs);
        assert_eq!(file.len(), 1036);
        assert_eq!(sha1_of(&file), "279eccd87228174d544903f4bf6911dbd6899e58");
    }

    /// Each row is one less than the row above, so every byte that is packed is 255: the
    /// sums of zlib's check run high, over 24,040 bytes.
    #[test]
    fn the_check_of_what_is_packed_holds_where_its_sums_run_high() {
        let rgb: Vec<u8> = (0..40usize)
            .flat_map(|row| std::iter::repeat_n((255 - row) as u8, 600))
            .collect();
        assert_eq!(
            sha1_of(&png_of(200, 40, rgb)),
            "4f06cc6e86d34345502c99544fa611b46bdce342"
        );
    }

    /// The check as zlib defines it: both sums are brought under the modulus after every
    /// byte, so neither can outgrow anything.
    fn adler32_byte_by_byte(data: &[u8]) -> u32 {
        let (low, high) = data.iter().fold((1u32, 0u32), |(low, high), byte| {
            let low = (low + u32::from(*byte)) % 65521;
            (low, (high + low) % 65521)
        });
        (high << 16) | low
    }

    /// As many bytes as the check takes in at once, which leave its first sum one under the
    /// modulus, and then as many of 255: the second sum gets as far as it can before it is
    /// brought under the modulus again.
    fn runs_high(at_once: usize) -> Vec<u8> {
        let mut data = vec![0; at_once];
        // 256 times 255 and 239 are 65,519: with the 1 that the sum starts at, 65,520
        data[..256].fill(255);
        data[256] = 239;
        data.extend(std::iter::repeat_n(255, at_once));
        data
    }

    /// The check takes in 5,552 bytes before it brings its sums under the modulus: the most
    /// that its second sum has room for in 32 bits. One byte more at once, and the data of
    /// that length here is one that it has no room for.
    #[test]
    fn the_check_takes_in_no_more_at_once_than_its_sums_have_room_for() {
        // as zlib has them
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
        assert_eq!(adler32(&runs_high(5552)), 0xb97f_9b8a);
        assert_eq!(adler32(&runs_high(5553)), 0x5616_9c89);
        assert_eq!(adler32(&[255; 6000]), 0xa497_59ea);
        assert_eq!(adler32_byte_by_byte(&runs_high(5803)), 0x5774_959e);
        // From 5,804 bytes at once on, 6,000 bytes of 255 are too many. Up to there, the
        // data made for each length is.
        for at_once in 5552..=5803 {
            let data = runs_high(at_once);
            assert_eq!(
                adler32(&data),
                adler32_byte_by_byte(&data),
                "data that runs high for {at_once} bytes at once"
            );
        }
    }

    /// The most that a picture comes to. No byte is the same as the one before it, so
    /// nothing is said as "the same again", and every byte differs from the one above it by
    /// 144 or more, which takes the longest code there is: nine bits. As text, that is
    /// four and a half bytes for each pixel, which is what the manual's section on `shot`
    /// says an answer can come to.
    #[test]
    fn a_picture_comes_to_no_more_than_nine_bits_for_each_byte_of_color() {
        let (width, height) = (300, 200);
        let stride = width * 3;
        let mut rgb: Vec<u8> = Vec::with_capacity(stride * height);
        for at in 0..stride * height {
            let above = if at >= stride { rgb[at - stride] } else { 0 };
            rgb.push(above.wrapping_add(144 + (at % 112) as u8));
        }
        let file = png_of(width, height, rgb);
        let colors = stride * height;
        assert!(file.len() > colors * 9 / 8, "{}", file.len());
        let most = width * height * 9 / 2;
        let text = base64(&file).len();
        assert!(
            (most..most + most / 500).contains(&text),
            "four and a half bytes a pixel, and a fifth of a hundredth: {text}"
        );
        // the manual's lines are broken where they are full
        let manual = crate::drive::MANUAL.replace('\n', " ");
        assert!(manual.contains("about four and a half bytes for each point of the window"));
    }

    /// "The same again" is said for at most 258 bytes and at least 3: a run is cut so that
    /// no cut leaves one or two bytes over.
    #[test]
    fn a_run_of_any_length_is_cut_into_lengths_that_deflate_can_say() {
        for (run, file) in [
            (255, "c6c9a5a1428986258520ff99711dce2684ecd11b"),
            (258, "8e7dfdaf603ffaea042b645a31d0b58570b8f209"),
            (261, "798d81c52ec76e92bf4610e502f3600c220d000d"),
            (516, "0792d94361b7b313a8acf46ca3c8143384fd8767"),
            (519, "29d1c6ebf9ac54b29959ee2bf94a88970086c107"),
            (777, "af8ebec6bf6f59c3ca0f058134324f85f5a8ef22"),
        ] {
            let mut row = vec![7; 3];
            row.extend(std::iter::repeat_n(9, run));
            row.extend([7; 3]);
            assert_eq!(
                sha1_of(&png_of(row.len() / 3, 1, row)),
                file,
                "a run of {run}"
            );
        }
    }

    #[test]
    fn there_is_no_picture_of_no_pixels_or_of_the_wrong_number_of_bytes() {
        assert!(Picture::new(0, 4, Vec::new()).is_none());
        assert!(Picture::new(4, 0, Vec::new()).is_none());
        assert!(Picture::new(2, 2, vec![0; 11]).is_none());
        assert!(Picture::new(2, 2, vec![0; 13]).is_none());
        let picture = Picture::new(2, 3, vec![0; 18]).unwrap();
        assert_eq!((picture.width(), picture.height()), (2, 3));
    }

    #[test]
    fn a_pixel_is_found_by_how_far_across_and_how_far_down_it_is() {
        let picture = Picture::new(3, 2, (1..=18).collect()).unwrap();
        assert_eq!(picture.color_at(0, 0), Some([1, 2, 3]));
        assert_eq!(picture.color_at(2, 0), Some([7, 8, 9]));
        assert_eq!(picture.color_at(0, 1), Some([10, 11, 12]));
        assert_eq!(picture.color_at(2, 1), Some([16, 17, 18]));
        assert_eq!(
            picture.color_at(3, 0),
            None,
            "not the first of the next row"
        );
        assert_eq!(picture.color_at(0, 2), None);
    }

    /// A directory of the test's own, removed when dropped.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("retrace-picture-{}-{name}", std::process::id()));
            drop(std::fs::remove_dir_all(&dir));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// The names of what is in it.
        fn holds(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    /// A picture is written beside the file that it is for, and moved over it once it is
    /// all written. One that cannot be written whole leaves what was there, and nothing
    /// beside it.
    #[test]
    fn a_picture_that_cannot_be_written_whole_leaves_the_file_that_was_there() {
        let scratch = Scratch::new("whole");
        let file = scratch.0.join("window.png");
        put_in(&file, b"the picture before").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"the picture before");
        assert_eq!(scratch.holds(), ["window.png"]);

        // The disk fills up half way through.
        let why = moved_into_place(&file, |at| {
            std::fs::write(at, b"half a pic")?;
            Err(io::Error::other("no room is left"))
        })
        .expect_err("not written");
        assert_eq!(why.to_string(), "no room is left");
        assert_eq!(std::fs::read(&file).unwrap(), b"the picture before");
        assert_eq!(scratch.holds(), ["window.png"], "nothing is left beside it");

        put_in(&file, b"the picture after").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"the picture after");
        assert_eq!(scratch.holds(), ["window.png"]);

        // Where there is no folder to write in, nothing is written.
        let nowhere = scratch.0.join("no-such-folder").join("window.png");
        assert!(put_in(&nowhere, b"a picture").is_err());
        assert_eq!(scratch.holds(), ["window.png"]);
    }

    /// A file that is a link to another stays a link: the picture goes into the file that
    /// it names. And a file that only its owner may read stays one.
    #[cfg(unix)]
    #[test]
    fn a_picture_is_written_through_a_link_and_keeps_the_files_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let scratch = Scratch::new("link");
        let kept = scratch.0.join("kept.png");
        std::fs::write(&kept, b"before").unwrap();
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = scratch.0.join("latest.png");
        std::os::unix::fs::symlink(&kept, &link).unwrap();

        put_in(&link, b"after").unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read(&kept).unwrap(), b"after");
        let mode = std::fs::metadata(&kept).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(scratch.holds(), ["kept.png", "latest.png"]);
    }

    #[test]
    fn a_scaled_picture_is_the_average_of_what_each_of_its_pixels_covers() {
        // 4 by 2: a block of two reds over two greens... side by side, then a block of grays
        #[rustfmt::skip]
        let rgb = vec![
            255, 0, 0,   0, 255, 0,   10, 10, 10,   20, 20, 20,
            255, 0, 0,   0, 255, 0,   30, 30, 30,   41, 41, 41,
        ];
        let picture = Picture::new(4, 2, rgb).unwrap();
        let half = picture.scaled_to(2, 1);
        assert_eq!((half.width(), half.height()), (2, 1));
        // 127.5 is rounded up, and 25.25 down
        assert_eq!(half.rgb, [128, 128, 0, 25, 25, 25]);
        assert_eq!(
            picture.scaled_to(4, 2),
            picture,
            "at its own size, as it is"
        );
        assert_eq!(
            picture.scaled_to(0, 2),
            picture,
            "there is none of no pixels"
        );

        // Three pixels to two: each covers one pixel and half of the middle one.
        let three = Picture::new(3, 1, vec![1, 1, 1, 3, 3, 3, 200, 200, 200]).unwrap();
        // (2 * 1 + 3) / 3 is 1.67, and (3 + 2 * 200) / 3 is 134.33
        assert_eq!(three.scaled_to(2, 1).rgb, [2, 2, 2, 134, 134, 134]);

        // Larger, every pixel is of the one it is in.
        let two = Picture::new(2, 1, vec![9, 8, 7, 100, 110, 120]).unwrap();
        let larger = two.scaled_to(4, 2);
        assert_eq!((larger.width(), larger.height()), (4, 2));
        assert_eq!(
            larger.rgb,
            [9, 8, 7, 9, 8, 7, 100, 110, 120, 100, 110, 120].repeat(2)
        );

        // Flat color stays flat, whatever the sizes.
        let flat = Picture::new(7, 5, [27, 64, 200].repeat(35)).unwrap();
        assert_eq!(flat.scaled_to(3, 2).rgb, [27, 64, 200].repeat(6));
    }

    #[test]
    fn bytes_go_into_base64_and_come_back() {
        for (bytes, text) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(bytes.as_bytes()), text);
            assert_eq!(from_base64(text).as_deref(), Some(bytes.as_bytes()));
        }
        let every: Vec<u8> = (0..=255).collect();
        assert_eq!(from_base64(&base64(&every)), Some(every));
        assert_eq!(base64(&[0xfb, 0xff]), "+/8=");
        for wrong in ["Zg=", "Z", "Zg==Zg==", "Z===", "Zm9*", "=m9v", "Zm=v"] {
            assert_eq!(from_base64(wrong), None, "{wrong}");
        }
    }
}
