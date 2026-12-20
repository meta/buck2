/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! O(1) unprivileged physical disk-usage reader for isolated directories.
//!
//! Measures post-compression on-disk space without walking the directory tree:
//! - Linux: reads btrfs simple-quota (`squota`) sysfs counters when the target
//!   directory is itself a btrfs subvolume root.
//! - macOS: queries `ATTR_VOL_SPACEUSED` via `getattrlist` when the target
//!   directory is itself the mount point of a dedicated APFS volume.
//! - Other platforms: returns `None`.

use crate::paths::abs_path::AbsPath;

/// Point-in-time physical disk usage of a dedicated subvolume or volume root.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PhysicalSizeReading {
    /// Committed physical bytes on disk after filesystem compression, counting
    /// shared intra-volume extents once (includes btrfs metadata on Linux).
    pub physical_bytes: u64,
    /// Pending uncommitted data bytes reserved in memory (btrfs `rsv_data`,
    /// uncompressed) before the next filesystem transaction commit.
    pub uncommitted_bytes: Option<u64>,
}

/// Cached handle for O(1) physical-size reads on a verified subvolume/volume root.
#[derive(Clone, Debug)]
pub struct PhysicalSizeProbe {
    inner: ProbeImpl,
}

#[derive(Clone, Debug)]
enum ProbeImpl {
    #[cfg(target_os = "linux")]
    BtrfsSquota {
        qgroups_dir: std::path::PathBuf,
        subvol_id: u64,
    },
    #[cfg(target_os = "macos")]
    ApfsVolume {
        path: std::ffi::CString,
        expected_dev: libc::dev_t,
    },
}

impl PhysicalSizeProbe {
    /// Probes whether `dir` is itself an isolated btrfs subvolume root (Linux)
    /// or dedicated APFS volume mount point (macOS).
    ///
    /// Returns `None` whenever `dir` does not qualify so callers never read an
    /// enclosing volume's usage.
    pub fn probe<P: AsRef<AbsPath>>(dir: P) -> Option<Self> {
        probe_impl(dir.as_ref()).map(|inner| Self { inner })
    }

    /// Reads the current physical size in O(1) without walking `dir`.
    ///
    /// Returns `None` when accounting is disabled or unreadable (never `0` on
    /// probe or I/O failure).
    pub fn read(&self) -> Option<PhysicalSizeReading> {
        #[cfg(target_os = "linux")]
        {
            match &self.inner {
                ProbeImpl::BtrfsSquota {
                    qgroups_dir,
                    subvol_id,
                } => linux::read_btrfs_squota_from_sysfs(qgroups_dir, *subvol_id),
            }
        }
        #[cfg(target_os = "macos")]
        {
            match &self.inner {
                ProbeImpl::ApfsVolume { path, expected_dev } => {
                    macos::read_apfs_space_used(path, *expected_dev)
                }
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            match self.inner {}
        }
    }
}

#[cfg(target_os = "linux")]
fn probe_impl(dir: &AbsPath) -> Option<ProbeImpl> {
    linux::probe_btrfs_subvolume(dir)
}

#[cfg(target_os = "macos")]
fn probe_impl(dir: &AbsPath) -> Option<ProbeImpl> {
    macos::probe_apfs_volume(dir)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn probe_impl(_dir: &AbsPath) -> Option<ProbeImpl> {
    None
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::fs::OpenOptions;
    use std::mem::MaybeUninit;
    use std::mem::size_of;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;
    use std::path::PathBuf;

    use super::PhysicalSizeReading;
    use super::ProbeImpl;
    use crate::paths::abs_path::AbsPath;

    const BTRFS_SUPER_MAGIC: i128 = 0x9123_683e;
    const BTRFS_FS_TREE_OBJECTID: u64 = 5;
    const BTRFS_FIRST_FREE_OBJECTID: u64 = 256;
    const BTRFS_IOCTL_MAGIC: u8 = 0x94;

    #[repr(C)]
    struct BtrfsIoctlFsInfoArgs {
        max_id: u64,
        num_devices: u64,
        fsid: [u8; 16],
        nodesize: u32,
        sectorsize: u32,
        clone_alignment: u32,
        csum_type: u16,
        csum_size: u16,
        flags: u64,
        generation: u64,
        metadata_uuid: [u8; 16],
        reserved: [u8; 944],
    }

    const _: () = assert!(size_of::<BtrfsIoctlFsInfoArgs>() == 1024);

    #[repr(C)]
    struct BtrfsIoctlInoLookupArgs {
        treeid: u64,
        objectid: u64,
        name: [u8; 4080],
    }

    const _: () = assert!(size_of::<BtrfsIoctlInoLookupArgs>() == 4096);

    const BTRFS_IOC_FS_INFO: nix::sys::ioctl::ioctl_num_type =
        nix::request_code_read!(BTRFS_IOCTL_MAGIC, 31, size_of::<BtrfsIoctlFsInfoArgs>());
    const BTRFS_IOC_INO_LOOKUP: nix::sys::ioctl::ioctl_num_type =
        nix::request_code_readwrite!(BTRFS_IOCTL_MAGIC, 18, size_of::<BtrfsIoctlInoLookupArgs>());

    pub(super) fn probe_btrfs_subvolume(dir: &AbsPath) -> Option<ProbeImpl> {
        let canonical = fs::canonicalize(dir.as_maybe_relativized()).ok()?;
        let _parent = canonical.parent()?;

        // Reject plain directories before opening so non-subvolume hosts never
        // issue an `open(O_DIRECTORY)` syscall on `buck-out`.
        if fs::metadata(&canonical).ok()?.ino() != BTRFS_FIRST_FREE_OBJECTID {
            return None;
        }

        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOCTTY)
            .open(&canonical)
            .ok()?;

        let metadata = file.metadata().ok()?;
        if metadata.ino() != BTRFS_FIRST_FREE_OBJECTID {
            return None;
        }

        let fd = file.as_raw_fd();
        let mut statfs = MaybeUninit::<libc::statfs>::zeroed();
        // SAFETY: `fd` is a valid open directory descriptor and `statfs` is valid for writes.
        if unsafe { libc::fstatfs(fd, statfs.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: `fstatfs` returned 0, so `statfs` is initialized.
        let statfs = unsafe { statfs.assume_init() };
        if i128::from(statfs.f_type) != BTRFS_SUPER_MAGIC {
            return None;
        }

        let mut fs_info: BtrfsIoctlFsInfoArgs =
            // SAFETY: All-zero bit pattern is valid for `BtrfsIoctlFsInfoArgs` (pure integers/bytes).
            unsafe { MaybeUninit::zeroed().assume_init() };
        // SAFETY: `BTRFS_IOC_FS_INFO` is an unprivileged read-only ioctl filling `fs_info`.
        if unsafe { libc::ioctl(fd, BTRFS_IOC_FS_INFO, &mut fs_info) } != 0 {
            return None;
        }

        let mut ino_lookup: BtrfsIoctlInoLookupArgs =
            // SAFETY: All-zero bit pattern is valid for `BtrfsIoctlInoLookupArgs` (pure integers/bytes).
            unsafe { MaybeUninit::zeroed().assume_init() };
        ino_lookup.treeid = 0;
        ino_lookup.objectid = BTRFS_FIRST_FREE_OBJECTID;
        // SAFETY: `BTRFS_IOC_INO_LOOKUP` with `treeid = 0` and `objectid = 256` is unprivileged
        // and populates `treeid` with the subvolume ID of `fd`.
        if unsafe { libc::ioctl(fd, BTRFS_IOC_INO_LOOKUP, &mut ino_lookup) } != 0 {
            return None;
        }

        if ino_lookup.treeid == 0 || ino_lookup.treeid == BTRFS_FS_TREE_OBJECTID {
            return None;
        }

        let fsid = format_uuid_lower(&fs_info.fsid);
        let qgroups_dir = PathBuf::from("/sys/fs/btrfs").join(fsid).join("qgroups");
        Some(ProbeImpl::BtrfsSquota {
            qgroups_dir,
            subvol_id: ino_lookup.treeid,
        })
    }

    pub(super) fn read_btrfs_squota_from_sysfs(
        qgroups_dir: &Path,
        subvol_id: u64,
    ) -> Option<PhysicalSizeReading> {
        let mode = fs::read_to_string(qgroups_dir.join("mode")).ok()?;
        if mode.trim() != "squota" {
            return None;
        }

        let qgroup_dir = qgroups_dir.join(format!("0_{subvol_id}"));
        let physical_bytes = parse_sysfs_u64(&qgroup_dir.join("exclusive"))?;
        let uncommitted_bytes = parse_sysfs_u64(&qgroup_dir.join("rsv_data"));
        Some(PhysicalSizeReading {
            physical_bytes,
            uncommitted_bytes,
        })
    }

    pub(super) fn format_uuid_lower(bytes: &[u8; 16]) -> String {
        format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            bytes[0],
            bytes[1],
            bytes[2],
            bytes[3],
            bytes[4],
            bytes[5],
            bytes[6],
            bytes[7],
            bytes[8],
            bytes[9],
            bytes[10],
            bytes[11],
            bytes[12],
            bytes[13],
            bytes[14],
            bytes[15],
        )
    }

    fn parse_sysfs_u64(path: &Path) -> Option<u64> {
        fs::read_to_string(path).ok()?.trim().parse::<u64>().ok()
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::CStr;
    use std::ffi::CString;
    use std::fs;
    use std::mem::MaybeUninit;
    use std::mem::offset_of;
    use std::mem::size_of;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    use super::PhysicalSizeReading;
    use super::ProbeImpl;
    use crate::paths::abs_path::AbsPath;

    /// `getattrlist(2)` packs returned attributes on 4-byte boundaries after
    /// the header (`length` + `returned`). Storing `space_used` as `[u8; 8]`
    /// avoids unaligned `u64` accesses at offset 28.
    #[repr(C)]
    struct VolSpaceUsedBuf {
        length: u32,
        returned: libc::attribute_set_t,
        dev: libc::dev_t,
        space_used: [u8; 8],
    }

    const _: () = assert!(size_of::<VolSpaceUsedBuf>() == 36);
    const _: () = assert!(offset_of!(VolSpaceUsedBuf, dev) == 24);
    const _: () = assert!(offset_of!(VolSpaceUsedBuf, space_used) == 28);

    pub(super) fn probe_apfs_volume(dir: &AbsPath) -> Option<ProbeImpl> {
        let canonical = fs::canonicalize(dir.as_maybe_relativized()).ok()?;
        let parent = canonical.parent()?;

        let dir_meta = fs::metadata(&canonical).ok()?;
        let parent_meta = fs::metadata(parent).ok()?;
        if dir_meta.dev() == parent_meta.dev() {
            return None;
        }

        let path_c = CString::new(canonical.as_os_str().as_bytes()).ok()?;
        let mut statfs = MaybeUninit::<libc::statfs>::zeroed();
        // SAFETY: `path_c` is NUL-terminated and `statfs` is valid for writes.
        if unsafe { libc::statfs(path_c.as_ptr(), statfs.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: `statfs` returned 0, so the struct is initialized.
        let statfs = unsafe { statfs.assume_init() };

        // SAFETY: `f_fstypename` and `f_mntonname` are NUL-terminated fixed C buffers from the kernel.
        let fstype = unsafe { CStr::from_ptr(statfs.f_fstypename.as_ptr()) };
        if fstype.to_bytes() != b"apfs" {
            return None;
        }
        // SAFETY: `f_mntonname` is a NUL-terminated C string populated by `statfs`.
        let mnt_on = unsafe { CStr::from_ptr(statfs.f_mntonname.as_ptr()) };
        if Path::new(std::ffi::OsStr::from_bytes(mnt_on.to_bytes())) != canonical {
            return None;
        }

        let expected_dev = libc::dev_t::try_from(dir_meta.dev()).ok()?;
        Some(ProbeImpl::ApfsVolume {
            path: path_c,
            expected_dev,
        })
    }

    pub(super) fn read_apfs_space_used(
        path: &CStr,
        expected_dev: libc::dev_t,
    ) -> Option<PhysicalSizeReading> {
        let mut attr_list = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: libc::ATTR_CMN_DEVID | libc::ATTR_CMN_RETURNED_ATTRS,
            volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_SPACEUSED,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        };
        let mut buf: VolSpaceUsedBuf =
            // SAFETY: All-zero bit pattern is valid for `VolSpaceUsedBuf`.
            unsafe { MaybeUninit::zeroed().assume_init() };
        // SAFETY: `path` is NUL-terminated, `attr_list` requests `ATTR_CMN_RETURNED_ATTRS`,
        // `ATTR_CMN_DEVID`, and `ATTR_VOL_SPACEUSED`, which fit within `VolSpaceUsedBuf`.
        let rc = unsafe {
            libc::getattrlist(
                path.as_ptr(),
                (&mut attr_list as *mut libc::attrlist).cast(),
                (&mut buf as *mut VolSpaceUsedBuf).cast(),
                size_of::<VolSpaceUsedBuf>(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        if (buf.returned.commonattr & libc::ATTR_CMN_DEVID) == 0
            || (buf.returned.volattr & libc::ATTR_VOL_SPACEUSED) == 0
            || (buf.length as usize) < size_of::<VolSpaceUsedBuf>()
            || buf.dev != expected_dev
        {
            return None;
        }
        Some(PhysicalSizeReading {
            physical_bytes: u64::from_ne_bytes(buf.space_used),
            uncommitted_bytes: None,
        })
    }
}

#[cfg(test)]
mod tests {
    #[cfg(not(miri))]
    #[test]
    fn test_probe_plain_tempdir_returns_none() {
        use crate::paths::abs_path::AbsPath;
        use crate::physical_size::PhysicalSizeProbe;

        let tmp = tempfile::tempdir().expect("tempdir");
        let child = tmp.path().join("plain_dir");
        std::fs::create_dir(&child).expect("create plain_dir");
        assert!(PhysicalSizeProbe::probe(AbsPath::new(&child).expect("abs path")).is_none());
    }

    #[cfg(target_os = "linux")]
    mod linux_tests {
        use std::fs;

        use crate::physical_size::PhysicalSizeReading;
        use crate::physical_size::linux::format_uuid_lower;
        use crate::physical_size::linux::read_btrfs_squota_from_sysfs;

        #[test]
        fn test_format_uuid_lower() {
            let bytes = [
                0xa2, 0x6d, 0xa0, 0x14, 0xe7, 0xce, 0x11, 0xf1, 0x91, 0xb1, 0x3d, 0xc4, 0x24, 0x8a,
                0xa4, 0xe5,
            ];
            assert_eq!(
                format_uuid_lower(&bytes),
                "a26da014-e7ce-11f1-91b1-3dc4248aa4e5"
            );
        }

        #[cfg(not(miri))]
        #[test]
        fn test_read_btrfs_squota_from_sysfs_accepts_squota_only() {
            let tmp = tempfile::tempdir().expect("tempdir");
            let qdir = tmp.path().join("0_475");
            fs::create_dir_all(&qdir).expect("create qgroup dir");
            fs::write(tmp.path().join("mode"), "squota\n").expect("write mode");
            fs::write(qdir.join("exclusive"), "3336769536\n").expect("write exclusive");
            fs::write(qdir.join("rsv_data"), "16384\n").expect("write rsv_data");

            assert_eq!(
                read_btrfs_squota_from_sysfs(tmp.path(), 475),
                Some(PhysicalSizeReading {
                    physical_bytes: 3_336_769_536,
                    uncommitted_bytes: Some(16_384),
                })
            );

            // Missing `rsv_data` keeps `physical_bytes` and reports `uncommitted_bytes: None`.
            fs::remove_file(qdir.join("rsv_data")).expect("remove rsv_data");
            assert_eq!(
                read_btrfs_squota_from_sysfs(tmp.path(), 475),
                Some(PhysicalSizeReading {
                    physical_bytes: 3_336_769_536,
                    uncommitted_bytes: None,
                })
            );

            // Traditional qgroups and disabled mode must never be reported.
            for mode in ["qgroup\n", "none\n", ""] {
                fs::write(tmp.path().join("mode"), mode).expect("write mode");
                assert_eq!(read_btrfs_squota_from_sysfs(tmp.path(), 475), None);
            }

            // Malformed or missing `exclusive` returns None rather than 0.
            fs::write(tmp.path().join("mode"), "squota\n").expect("write mode");
            fs::write(qdir.join("exclusive"), "not-a-number\n").expect("write invalid exclusive");
            assert_eq!(read_btrfs_squota_from_sysfs(tmp.path(), 475), None);
            assert_eq!(read_btrfs_squota_from_sysfs(tmp.path(), 999), None);
        }

        #[cfg(not(miri))]
        #[test]
        fn test_probe_btrfs_subvolume_live_when_available() {
            use std::fs::OpenOptions;
            use std::io::Write;
            use std::mem::MaybeUninit;
            use std::mem::size_of;
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::OpenOptionsExt;

            use crate::fs_util;
            use crate::paths::abs_path::AbsPath;
            use crate::physical_size::PhysicalSizeProbe;

            #[repr(C)]
            struct BtrfsIoctlVolArgs {
                fd: i64,
                name: [u8; 4088],
            }

            const BTRFS_IOC_SUBVOL_CREATE: nix::sys::ioctl::ioctl_num_type =
                nix::request_code_write!(0x94, 14, size_of::<BtrfsIoctlVolArgs>());

            let tmp = tempfile::tempdir().expect("tempdir");
            let parent_abs = AbsPath::new(tmp.path()).expect("abs path");

            // Plain directory is never treated as an isolated subvolume root.
            assert!(PhysicalSizeProbe::probe(parent_abs).is_none());

            let parent_file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
                .open(tmp.path())
                .expect("open tempdir");

            let mut args: BtrfsIoctlVolArgs = unsafe { MaybeUninit::zeroed().assume_init() };
            let name = b"subvol";
            args.name[..name.len()].copy_from_slice(name);
            let rc =
                unsafe { libc::ioctl(parent_file.as_raw_fd(), BTRFS_IOC_SUBVOL_CREATE, &args) };
            if rc != 0 {
                // Skip on non-btrfs test environments.
                return;
            }

            let subvol = tmp.path().join("subvol");
            let subvol_abs = AbsPath::new(&subvol).expect("abs subvol path");
            let probe = PhysicalSizeProbe::probe(subvol_abs)
                .expect("btrfs subvolume should probe successfully");

            // Non-subvolume child inside the subvolume must still return None.
            let child_dir = subvol.join("v2");
            fs::create_dir(&child_dir).expect("create child dir");
            assert!(PhysicalSizeProbe::probe(AbsPath::new(&child_dir).expect("abs")).is_none());

            if probe.read().is_some() {
                // On a squota-enabled btrfs host, verify compressed write + reflink accounting.
                let comp_path = subvol.join("comp.bin");
                let mut f = fs::File::create(&comp_path).expect("create comp.bin");
                let chunk = b"buck2_physical_size_probe_test_0123456789abcdef\n".repeat(1024);
                for _ in 0..64 {
                    f.write_all(&chunk).expect("write comp chunk");
                }
                drop(f);
                fs_util::sync_filesystem(subvol_abs).expect("sync btrfs");

                let reading = probe.read().expect("squota reading after sync");
                let logical_len = fs::metadata(&comp_path).expect("metadata").len();
                assert!(reading.physical_bytes > 0);

                // Reflink the file inside the subvolume; physical size should not double.
                let clone_path = subvol.join("comp_clone.bin");
                fs_util::reflink_or_copy(
                    AbsPath::new(&comp_path).expect("abs"),
                    AbsPath::new(&clone_path).expect("abs"),
                )
                .expect("reflink");
                fs_util::sync_filesystem(subvol_abs).expect("sync after reflink");
                let after_clone = probe.read().expect("squota reading after clone");
                assert!(
                    after_clone.physical_bytes < reading.physical_bytes + logical_len / 2,
                    "reflink should not duplicate physical bytes: before={}, after={}, logical={}",
                    reading.physical_bytes,
                    after_clone.physical_bytes,
                    logical_len
                );
            }

            // Clean up subvolume contents then remove the empty subvolume unprivileged.
            for entry in fs::read_dir(&subvol).expect("read subvol") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    fs::remove_dir_all(path).expect("rm child dir");
                } else {
                    fs::remove_file(path).expect("rm file");
                }
            }
            fs::remove_dir(&subvol).expect("rmdir empty subvolume");
        }
    }

    #[cfg(all(target_os = "macos", not(miri)))]
    mod macos_tests {
        use std::ffi::CString;
        use std::fs;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::fs::symlink;
        use std::path::Path;

        use crate::paths::abs_path::AbsPath;
        use crate::physical_size::PhysicalSizeProbe;
        use crate::physical_size::macos::read_apfs_space_used;

        #[test]
        fn test_probe_apfs_rejects_root_and_non_apfs_mount() {
            assert!(PhysicalSizeProbe::probe(AbsPath::new("/").expect("abs root")).is_none());
            // `/dev` is a `devfs` mount point with a distinct `dev_t` from `/`.
            assert!(PhysicalSizeProbe::probe(AbsPath::new("/dev").expect("abs /dev")).is_none());
        }

        #[test]
        fn test_probe_apfs_volume_and_read_space_used() {
            let vol = ["/System/Volumes/Preboot", "/System/Volumes/VM"]
                .into_iter()
                .map(Path::new)
                .find(|p| p.is_dir())
                .expect("expected a mounted APFS system volume on macOS");

            let vol_abs = AbsPath::new(vol).expect("abs vol path");
            let probe = PhysicalSizeProbe::probe(vol_abs)
                .expect("mounted APFS volume should probe successfully");

            let reading = probe
                .read()
                .expect("APFS ATTR_VOL_SPACEUSED should succeed");
            assert!(
                reading.physical_bytes > 0,
                "mounted APFS volume {} should report non-zero physical_bytes",
                vol.display()
            );
            assert_eq!(reading.uncommitted_bytes, None);

            // Symlinks pointing at a dedicated APFS mount point (e.g. EdenFS redirections) resolve and probe.
            let tmp = tempfile::tempdir().expect("tempdir");
            let link = tmp.path().join("apfs_link");
            symlink(vol, &link).expect("symlink to APFS volume");
            let link_probe = PhysicalSizeProbe::probe(AbsPath::new(&link).expect("abs link"))
                .expect("symlink to APFS volume should probe successfully");
            assert!(
                link_probe
                    .read()
                    .expect("APFS read via symlink should succeed")
                    .physical_bytes
                    > 0
            );

            // A subdirectory on the same APFS volume must still return None.
            let vol_dev = fs::metadata(vol).expect("vol metadata").dev();
            if let Ok(entries) = fs::read_dir(vol)
                && let Some(child_dir) = entries
                    .filter_map(Result::ok)
                    .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
                    .map(|e| e.path())
                    .find(|p| fs::metadata(p).is_ok_and(|m| m.dev() == vol_dev))
            {
                assert!(
                    PhysicalSizeProbe::probe(AbsPath::new(&child_dir).expect("abs child"))
                        .is_none(),
                    "child dir {} inside APFS volume should not probe as a volume root",
                    child_dir.display()
                );
            }

            // Mismatched `expected_dev` and missing paths must return None rather than stale or 0 bytes.
            let dev = libc::dev_t::try_from(vol_dev).expect("dev_t");
            let vol_c = CString::new(vol.as_os_str().as_bytes()).expect("vol cstr");
            assert_eq!(read_apfs_space_used(&vol_c, dev.wrapping_add(1)), None);

            let missing_c = CString::new("/nonexistent_buck2_apfs_probe_path").expect("cstr");
            assert_eq!(read_apfs_space_used(&missing_c, dev), None);
        }
    }
}
