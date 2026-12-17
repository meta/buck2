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
//! The `image` crate writes the file, with its own choice of settings, which packs fast
//! rather than small. A window is mostly flat color, which this packs to a few hundredths
//! of its size. Colors that do not pack are written as they are, so no file is much larger
//! than its colors.

use std::io;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::ExtendedColorType;
use image::ImageEncoder as _;
use image::codecs::png::PngEncoder;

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
        let mut file = Vec::new();
        // `new` saw to it that both fit
        let (width, height) = (self.width as u32, self.height as u32);
        PngEncoder::new(&mut file)
            .write_image(&self.rgb, width, height, ExtendedColorType::Rgb8)
            .expect("should write into memory any picture that has pixels");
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

/// `bytes` as text, in base64: how a picture goes in a line of JSON.
pub fn base64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// The bytes that `text` is the base64 of, when it is the base64 of any.
pub fn from_base64(text: &str) -> Option<Vec<u8>> {
    STANDARD.decode(text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_of(width: usize, height: usize, rgb: Vec<u8>) -> Vec<u8> {
        Picture::new(width, height, rgb)
            .expect("the bytes are what the pixels take")
            .png()
    }

    /// The picture that a PNG reader reads `file` as.
    fn read_back(file: &[u8]) -> Picture {
        let read =
            image::load_from_memory_with_format(file, image::ImageFormat::Png).expect("a PNG file");
        assert_eq!(read.color(), image::ColorType::Rgb8);
        let (width, height) = (read.width() as usize, read.height() as usize);
        Picture::new(width, height, read.into_rgb8().into_raw()).expect("a picture of a size")
    }

    /// Bytes with no pattern to them, which do not pack.
    fn noise(bytes: usize) -> Vec<u8> {
        let mut state = 1u32;
        (0..bytes)
            .map(|_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12345) & 0x7fff_ffff;
                (state >> 16) as u8
            })
            .collect()
    }

    /// A PNG reader reads each file back as the picture that it was written from: one
    /// pixel, two rows that are all but the same, flat color, runs of every length up to
    /// seven, bytes that seldom repeat in a picture of an odd width and height, and noise.
    #[test]
    fn a_picture_is_read_back_from_its_file_as_it_was() {
        let two_rows = vec![
            255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 0, 0, 0, 255, 0, 9, 9, 9,
        ];
        let runs: Vec<u8> = (0..2000usize)
            .flat_map(|n| std::iter::repeat_n((n % 251) as u8, n % 7 + 1))
            .take(3600)
            .collect();
        let mixed: Vec<u8> = (0..17 * 9 * 3usize)
            .map(|i| ((i * 37 + i / 7) % 256) as u8)
            .collect();
        for (width, height, rgb) in [
            (1, 1, vec![10, 20, 30]),
            (3, 2, two_rows),
            (40, 30, [27, 27, 27].repeat(1200)),
            (300, 4, runs),
            (17, 9, mixed),
            (200, 150, noise(200 * 150 * 3)),
        ] {
            let picture = Picture::new(width, height, rgb).expect("as many bytes as it takes");
            assert!(read_back(&picture.png()) == picture, "{width} by {height}");
        }
    }

    /// A window is mostly flat color, which packs to very little.
    #[test]
    fn a_picture_of_one_color_is_small() {
        let colors = 300 * 200 * 3;
        let file = png_of(300, 200, [27, 64, 200].repeat(300 * 200));
        assert!(
            file.len() < colors / 50,
            "180,000 bytes of one color: {}",
            file.len()
        );
    }

    /// The most bytes that the file of a picture of `width` by `height` pixels comes to:
    /// its colors as they are and one byte more for each row, five more for every 65,535
    /// of those, and under a hundred more.
    fn most(width: usize, height: usize) -> usize {
        let rows = (width * 3 + 1) * height;
        rows + rows.div_ceil(65535) * 5 + 100
    }

    /// The most that a picture comes to. Noise does not pack, and what does not pack is
    /// written as it is: three bytes for each pixel, and little more. As text, that is four
    /// bytes for each pixel, which is what the manual's section on `shot` says an answer
    /// can come to.
    #[test]
    fn a_picture_that_does_not_pack_comes_to_three_bytes_for_each_pixel() {
        for (width, height) in [(17, 9), (300, 200)] {
            let file = png_of(width, height, noise(width * height * 3));
            let colors = width * height * 3;
            assert!(
                (colors..=most(width, height)).contains(&file.len()),
                "{width} by {height}: {}",
                file.len()
            );
        }
        let pixels = 300 * 200;
        let text = base64(&png_of(300, 200, noise(pixels * 3))).len();
        assert!(
            (pixels * 4..pixels * 4 + pixels / 100).contains(&text),
            "four bytes a pixel, and under a hundredth of one more: {text}"
        );

        let megabytes = |width, height| (most(width, height).div_ceil(3) * 4) as f64 / 1e6;
        let says = format!(
            "At the very most it is about four bytes for each point of the window: {:.1} MB \
             for that window, and {:.0} MB for one of 3840 by 2160 points.",
            megabytes(1500, 950),
            megabytes(3840, 2160)
        );
        let manual = crate::drive::manual_in_a_line();
        assert!(manual.contains(&says), "docs/driving.md: {says}");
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

    /// The names of what is in `dir`.
    fn holds(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A picture is written beside the file that it is for, and moved over it once it is
    /// all written. One that cannot be written whole leaves what was there, and nothing
    /// beside it.
    #[test]
    fn a_picture_that_cannot_be_written_whole_leaves_the_file_that_was_there() {
        let (dir, _scratch) = crate::scratch_dir();
        let file = dir.join("window.png");
        put_in(&file, b"the picture before").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"the picture before");
        assert_eq!(holds(&dir), ["window.png"]);

        // The disk fills up half way through.
        let why = moved_into_place(&file, |at| {
            std::fs::write(at, b"half a pic")?;
            Err(io::Error::other("no room is left"))
        })
        .expect_err("not written");
        assert_eq!(why.to_string(), "no room is left");
        assert_eq!(std::fs::read(&file).unwrap(), b"the picture before");
        assert_eq!(holds(&dir), ["window.png"], "nothing is left beside it");

        put_in(&file, b"the picture after").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"the picture after");
        assert_eq!(holds(&dir), ["window.png"]);

        // Where there is no folder to write in, nothing is written.
        let nowhere = dir.join("no-such-folder").join("window.png");
        assert!(put_in(&nowhere, b"a picture").is_err());
        assert_eq!(holds(&dir), ["window.png"]);
    }

    /// A file that is a link to another stays a link: the picture goes into the file that
    /// it names. And a file that only its owner may read stays one.
    #[cfg(unix)]
    #[test]
    fn a_picture_is_written_through_a_link_and_keeps_the_files_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let (dir, _scratch) = crate::scratch_dir();
        let kept = dir.join("kept.png");
        std::fs::write(&kept, b"before").unwrap();
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("latest.png");
        std::os::unix::fs::symlink(&kept, &link).unwrap();

        put_in(&link, b"after").unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read(&kept).unwrap(), b"after");
        let mode = std::fs::metadata(&kept).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(holds(&dir), ["kept.png", "latest.png"]);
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

    /// The text is base64 as most programs read it: with `+` and `/`, and filled out with
    /// `=`.
    #[test]
    fn bytes_go_into_base64_and_come_back() {
        assert_eq!(base64(&[0xfb, 0xff]), "+/8=");
        assert_eq!(from_base64("+/8="), Some(vec![0xfb, 0xff]));
        let every: Vec<u8> = (0..=255).collect();
        assert_eq!(from_base64(&base64(&every)), Some(every));
        for wrong in [
            "+/8", "+", "+===", "-_8=", "+/8=+/8=", "+/8*", "=/8=", "+/=8",
        ] {
            assert_eq!(from_base64(wrong), None, "{wrong}");
        }
    }
}
