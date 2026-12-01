/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Which build of retrace this is, for `--version` and the Help menu's About page.
//!
//! A build is known by the source revision it was given at compile time, in `BUCK_SCM_REV` or
//! `VERGEN_GIT_SHA`. A build that was given none is known by the file that holds its code: by
//! the first twelve hex digits of that file's SHA-1, which `shasum` or `sha1sum` prints for the
//! same file. Two programs that print the same digits are the same code, and a rebuild that
//! changed the code prints other digits.
//!
//! The file is the program file, except in a build that keeps retrace's code in a shared
//! library, as Buck's development modes do. There the program file is the same from one build
//! to the next, and the library is what tells them apart. A change that is confined to another
//! shared library changes neither file, and so not the digits.
//!
//! The digits are of what is in the file, not of its date: a file's date says when it was
//! written or fetched on this machine, not what it was built from.
//!
//! The file is read only where it can be told to be the one this code was loaded from. A
//! rebuild can put another file at the same path while this code is still running, and that
//! file's digits would pass this code off as the newer build. On Linux the file is told by its
//! inode in `/proc/self/maps`, and on macOS by the image's header and load commands in memory,
//! which carry the UUID the linker gave the image. A file that is not the one leaves the build
//! unidentified. On other systems the program file is read as it is found.

use std::fs::File;
use std::io::ErrorKind;
use std::io::Read;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use sha1::Digest as _;

/// How many hex digits of a revision, or of a file's SHA-1, a build is known by.
const DIGITS: usize = 12;

/// The first of `given` that says anything, cut to the digits a build is known by. A name
/// that was set to nothing says nothing.
fn first_given(given: [Option<&str>; 2]) -> Option<String> {
    given
        .into_iter()
        .flatten()
        .find(|revision| !revision.is_empty())
        .map(|revision| revision.chars().take(DIGITS).collect())
}

/// The source revision this build was given at compile time, if it was given one.
fn revision() -> Option<String> {
    first_given([option_env!("BUCK_SCM_REV"), option_env!("VERGEN_GIT_SHA")])
}

/// The first twelve hex digits of the SHA-1 of everything there is to read from `file`.
pub fn digits_of(mut file: impl Read) -> std::io::Result<String> {
    let mut hash = sha1::Sha1::new();
    let mut buffer = vec![0; 1 << 16];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hash.update(&buffer[..read]),
            // a read that a signal cut short is to be made again
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok(hex[..DIGITS].to_owned())
}

/// Why the file this code was loaded from is not to be read: another file is at its path now.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn replaced(path: &Path) -> std::io::Error {
    std::io::Error::other(format!(
        "{} is not the file this code was loaded from",
        path.display()
    ))
}

/// One line of `/proc/self/maps`: where in this process a file is mapped, and which file.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq)]
struct Mapping<'a> {
    start: usize,
    end: usize,
    inode: u64,
    path: &'a str,
}

#[cfg(target_os = "linux")]
impl<'a> Mapping<'a> {
    /// Reads a line such as `7f3a1c000000-7f3a1c021000 r-xp 00001000 fd:01 264318   /lib/x.so`.
    /// `None` for a line that maps no file.
    fn parse(line: &'a str) -> Option<Self> {
        let mut fields = line.splitn(6, ' ');
        let (range, _access, _offset, _device, inode) = (
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
        );
        let path = fields.next()?.trim_start();
        let (start, end) = range.split_once('-')?;
        let inode = inode.parse().ok().filter(|inode| *inode != 0)?;
        (!path.is_empty()).then_some(Self {
            start: usize::from_str_radix(start, 16).ok()?,
            end: usize::from_str_radix(end, 16).ok()?,
            inode,
            path,
        })
    }
}

/// The file at `path`, when it is the file with `inode` that this code was loaded from. A
/// rebuild puts another file at the path, with another inode: the one that is mapped here
/// keeps its own for as long as it is mapped.
#[cfg(target_os = "linux")]
fn library_at(path: &Path, inode: u64) -> std::io::Result<File> {
    use std::os::unix::fs::MetadataExt as _;

    let library = File::open(path)?;
    if library.metadata()?.ino() != inode {
        return Err(replaced(path));
    }
    Ok(library)
}

/// The file this code was loaded from: the program file, or the shared library a build keeps
/// the code in. It is an error when that file cannot be told from another that a rebuild has
/// since put at its path, whose digits would not be this code's.
#[cfg(target_os = "linux")]
fn code_file() -> std::io::Result<File> {
    let here = code_file as *const () as usize;
    let maps = std::fs::read_to_string("/proc/self/maps")?;
    let mapping = maps
        .lines()
        .filter_map(Mapping::parse)
        .find(|mapping| (mapping.start..mapping.end).contains(&here))
        .ok_or_else(|| std::io::Error::other("this code is in no file that is mapped here"))?;
    // `/proc/self/exe` is the running program itself, whatever has become of the file at its
    // path.
    let program = std::fs::read_link("/proc/self/exe")?;
    if program.as_os_str() == mapping.path {
        return File::open("/proc/self/exe");
    }
    library_at(Path::new(mapping.path), mapping.inode)
}

/// Whether the file that starts with `on_disk` is the image whose header and load commands,
/// as they are in memory, are `loaded`. Those carry the UUID the linker gave the image, so two
/// builds do not share them. A universal file holds its images further in, where this does
/// not look, and is taken to be the one.
#[cfg(target_os = "macos")]
fn same_image(loaded: &[u8], on_disk: &[u8]) -> bool {
    const UNIVERSAL: [[u8; 4]; 2] = [[0xca, 0xfe, 0xba, 0xbe], [0xca, 0xfe, 0xba, 0xbf]];
    UNIVERSAL.iter().any(|magic| on_disk.starts_with(magic)) || loaded == on_disk
}

/// Whether a Mach-O header identifies the image as the program rather than a shared library.
#[cfg(target_os = "macos")]
fn is_program(loaded: &[u8]) -> bool {
    const MH_EXECUTE: u32 = 2;
    loaded.get(12..16) == Some(MH_EXECUTE.to_ne_bytes().as_slice())
}

/// The header and load commands of the 64-bit Mach-O image that starts at `base`.
///
/// # Safety
///
/// `base` is where a loaded image starts, and the image stays loaded for the call.
#[cfg(target_os = "macos")]
unsafe fn loaded_header(base: *const u8) -> Option<Vec<u8>> {
    const HEADER: usize = 32;
    const MAGIC_64: u32 = 0xfeed_facf;
    // SAFETY: every image starts with a header of this size.
    let header = unsafe { std::slice::from_raw_parts(base, HEADER) };
    let word = |at: usize| u32::from_ne_bytes(header[at..at + 4].try_into().expect("four bytes"));
    if word(0) != MAGIC_64 {
        return None;
    }
    // SAFETY: the header's sixth word is the size of the load commands that follow it, which
    // are mapped with it.
    Some(unsafe { std::slice::from_raw_parts(base, HEADER + word(20) as usize) }.to_vec())
}

/// The file this code was loaded from: the program file, or the shared library a build keeps
/// the code in. It is an error when that file cannot be told from another that a rebuild has
/// since put at its path, whose digits would not be this code's.
#[cfg(target_os = "macos")]
fn code_file() -> std::io::Result<File> {
    use std::io::Seek as _;
    use std::os::unix::ffi::OsStrExt as _;

    let here = code_file as *const libc::c_void;
    let mut found = std::mem::MaybeUninit::<libc::Dl_info>::uninit();
    // SAFETY: `dladdr` reads nothing through `here`, which it only compares with what is
    // loaded, and it has filled `found` whenever it returns non-zero.
    let found = unsafe {
        if libc::dladdr(here, found.as_mut_ptr()) == 0 {
            return Err(std::io::Error::other(
                "this code is in no image the loader knows",
            ));
        }
        found.assume_init()
    };
    if found.dli_fname.is_null() || found.dli_fbase.is_null() {
        return Err(std::io::Error::other(
            "the loader does not say where this code is from",
        ));
    }
    // SAFETY: `dli_fbase` is where the image that holds this code starts, and the image is
    // loaded for as long as this code runs.
    let loaded = unsafe { loaded_header(found.dli_fbase as *const u8) }
        .ok_or_else(|| std::io::Error::other("this code is in no 64-bit Mach-O image"))?;
    let path = if is_program(&loaded) {
        // The loader names the program by however it was started, which need not be a path
        // that leads anywhere from here.
        std::env::current_exe()?
    } else {
        // SAFETY: a `dli_fname` that is not null is a NUL-terminated string that the loader
        // keeps for as long as its image stays loaded.
        let name = unsafe { std::ffi::CStr::from_ptr(found.dli_fname) };
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes()))
    };
    let mut file = File::open(&path)?;
    let mut on_disk = vec![0; loaded.len()];
    file.read_exact(&mut on_disk)?;
    if !same_image(&loaded, &on_disk) {
        return Err(replaced(&path));
    }
    file.rewind()?;
    Ok(file)
}

/// The program file. Nothing here says whether it is still the file this program was started
/// from.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn code_file() -> std::io::Result<File> {
    File::open(std::env::current_exe()?)
}

/// What `file` makes of this build.
fn known_by(file: std::io::Result<File>) -> String {
    match file.and_then(digits_of) {
        Ok(digits) => format!("build {digits}"),
        Err(_) => "unidentified build".to_owned(),
    }
}

/// What the file that holds this code makes of this build, once the file has been read.
static BY_FILE: OnceLock<String> = OnceLock::new();

/// Whether [`identify_in_background`] has set about reading the file.
static ASKED: AtomicBool = AtomicBool::new(false);

/// What this build is known by, as far as that is known by now: at once for a build that was
/// given its revision, and otherwise once the file that holds this code has been read. `None`
/// until then.
pub fn known() -> Option<String> {
    revision().or_else(|| BY_FILE.get().cloned())
}

/// Reads the file that holds this code for [`known`], on a thread of its own: the file can be
/// hundreds of megabytes, and a window is not to wait for it. Asking a second time does
/// nothing more.
pub fn identify_in_background() {
    if revision().is_some() || ASKED.swap(true, Ordering::AcqRel) {
        return;
    }
    // Looked for before the thread starts: the sooner, the less likely that a rebuild has put
    // another file in its place, which leaves the build unidentified.
    let file = code_file();
    std::thread::spawn(move || {
        BY_FILE.get_or_init(|| known_by(file));
    });
}

/// Whether a window that [`known`] told `build` is to ask again soon: it was told nothing, and
/// [`identify_in_background`] is reading the file. Nothing wakes a window when the reading
/// ends, so one that shows what the build is known by has to look again.
///
/// This goes by what the window was told. Asking a second time whether the reading is over
/// would not do: the reading can end between the two answers, and the window would then have
/// neither the build nor a reason to look again.
pub fn ask_again(build: Option<&str>) -> bool {
    build.is_none() && ASKED.load(Ordering::Acquire)
}

/// What this build is known by, reading the file that holds this code first if that has yet to
/// be done.
pub fn identify() -> String {
    revision().unwrap_or_else(|| BY_FILE.get_or_init(|| known_by(code_file())).clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_is_known_by_the_first_revision_it_was_given() {
        assert_eq!(first_given([None, None]), None);
        assert_eq!(
            first_given([Some("0123456789abcdef"), Some("fedcba")]).as_deref(),
            Some("0123456789ab")
        );
        assert_eq!(
            first_given([None, Some("fedcba")]).as_deref(),
            Some("fedcba")
        );
        // a name that was set to nothing does not hide the other
        assert_eq!(
            first_given([Some(""), Some("fedcba")]).as_deref(),
            Some("fedcba")
        );
        assert_eq!(first_given([Some(""), Some("")]), None);
    }

    #[test]
    fn the_digits_are_the_start_of_the_files_sha1() {
        // the SHA-1 standard's own examples
        assert_eq!(digits_of(&b"abc"[..]).unwrap(), "a9993e364706");
        assert_eq!(digits_of(std::io::empty()).unwrap(), "da39a3ee5e6b");
        // more than one buffer's worth is read to its end
        let long = vec![b'a'; 1_000_000];
        assert_eq!(digits_of(&long[..]).unwrap(), "34aa973cd4c4");
    }

    /// Gives its bytes, but not before a read that a signal cut short.
    struct CutShort<'a> {
        cut_short: bool,
        rest: &'a [u8],
    }

    impl Read for CutShort<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if !std::mem::replace(&mut self.cut_short, true) {
                return Err(ErrorKind::Interrupted.into());
            }
            self.rest.read(buffer)
        }
    }

    struct Broken;

    impl Read for Broken {
        fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("the disk is gone"))
        }
    }

    #[test]
    fn a_read_that_a_signal_cut_short_is_made_again() {
        let file = CutShort {
            cut_short: false,
            rest: b"abc",
        };
        assert_eq!(digits_of(file).unwrap(), "a9993e364706");
        assert!(digits_of(Broken).is_err(), "any other failure is one");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_line_of_the_maps_file_says_which_file_is_mapped_where() {
        assert_eq!(
            Mapping::parse(
                "7f3a1c000000-7f3a1c021000 r-xp 00001000 fd:01 264318                    /usr/lib/x.so"
            ),
            Some(Mapping {
                start: 0x7f3a_1c00_0000,
                end: 0x7f3a_1c02_1000,
                inode: 264318,
                path: "/usr/lib/x.so",
            })
        );
        // a path with a space in it, and the mark the kernel puts on a file that is gone
        let gone =
            "55d0c0a00000-55d0c0a21000 r-xp 00000000 00:2c 77 /tmp/my build/retrace (deleted)";
        assert_eq!(
            Mapping::parse(gone).map(|mapping| mapping.path),
            Some("/tmp/my build/retrace (deleted)")
        );
        // memory that is no file's
        for line in [
            "7ffd5c3f1000-7ffd5c412000 rw-p 00000000 00:00 0                          [stack]",
            "7f3a1c021000-7f3a1c022000 rw-p 00000000 00:00 0 ",
            "",
        ] {
            assert_eq!(Mapping::parse(line), None, "{line}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_library_that_a_rebuild_replaced_is_not_read() {
        use std::os::unix::fs::MetadataExt as _;

        let dir = std::env::temp_dir().join(format!("retrace-build-id-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("libretrace.so");
        std::fs::write(&path, b"the build that is loaded").unwrap();
        // Held open, as a mapping holds a library, so that no other file is given its inode.
        let loaded = File::open(&path).unwrap();
        let inode = loaded.metadata().unwrap().ino();
        let found = library_at(&path, inode).expect("should still be the file that was loaded");
        assert_eq!(found.metadata().unwrap().ino(), inode);

        let rebuilt = dir.join("libretrace.so.rebuilt");
        std::fs::write(&rebuilt, b"a newer build").unwrap();
        std::fs::rename(&rebuilt, &path).unwrap();
        let refused = library_at(&path, inode).expect_err("another file is at the path now");
        assert!(
            refused
                .to_string()
                .ends_with("is not the file this code was loaded from"),
            "{refused}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_image_header_tells_the_program_from_a_shared_library() {
        let mut header = [0; 32];
        header[12..16].copy_from_slice(&2u32.to_ne_bytes());
        assert!(is_program(&header));
        for file_type in [6u32, 8] {
            header[12..16].copy_from_slice(&file_type.to_ne_bytes());
            assert!(
                !is_program(&header),
                "a library or bundle is not the program"
            );
        }
        assert!(
            !is_program(&header[..15]),
            "a short header has no file type"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_file_is_the_loaded_image_when_it_starts_as_the_image_does() {
        let loaded = [0xcf, 0xfa, 0xed, 0xfe, 1, 2, 3, 4];
        assert!(same_image(&loaded, &loaded));
        assert!(
            !same_image(&loaded, &[0xcf, 0xfa, 0xed, 0xfe, 1, 2, 3, 5]),
            "a rebuild's file starts otherwise"
        );
        // a universal file is taken as it is
        assert!(same_image(&loaded, &[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 2]));
        assert!(same_image(&loaded, &[0xca, 0xfe, 0xba, 0xbf, 0, 0, 0, 2]));
    }

    #[test]
    fn a_build_that_was_given_no_revision_is_known_by_the_file_that_holds_its_code() {
        if revision().is_some() {
            return;
        }
        let said = identify();
        let digits = said
            .strip_prefix("build ")
            .expect("should be known by a file");
        // these tests are built into their own program, so that is the file
        let program = File::open(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(digits, digits_of(program).unwrap());
        assert_eq!(
            known().as_deref(),
            Some(said.as_str()),
            "once the file has been read, it need not be read again"
        );
    }

    #[test]
    fn reading_in_the_background_ends_with_the_build_known() {
        if revision().is_some() {
            return;
        }
        identify_in_background();
        // asking again starts no second reading
        identify_in_background();
        let patience = std::time::Instant::now() + std::time::Duration::from_secs(120);
        // what a window does: it asks, and asks again for as long as it is told to
        let build = loop {
            let build = known();
            if !ask_again(build.as_deref()) {
                break build;
            }
            assert!(
                std::time::Instant::now() < patience,
                "the program file should have been read by now"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert!(build.is_some_and(|build| build.starts_with("build ")));
        assert!(
            !ask_again(Some("build a9993e364706")),
            "a window that has the build has nothing to ask again for"
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_leaves_the_build_unidentified() {
        let unreadable = Err(std::io::Error::other("no such file"));
        assert_eq!(known_by(unreadable), "unidentified build");
    }
}
