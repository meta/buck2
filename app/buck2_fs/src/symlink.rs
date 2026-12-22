/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Symlink creation, with the Windows type chosen by the caller where it can be.
//!
//! A caller that knows whether the target is a directory or a file from
//! artifact metadata uses [`symlink_dir`] or [`symlink_file`], so what happens
//! to be on disk at the time does not decide the type Windows fixes for the
//! link. [`symlink_inferring_kind`] covers the callers that do not know, and
//! [`symlink_to_external_target`] additionally reports a missing external
//! target instead of silently guessing.

#[cfg(any(windows, test))]
use std::io;
use std::path::Path;

#[cfg(windows)]
use buck2_env::soft_error::soft_error;
#[cfg(any(windows, test))]
use buck2_error::ErrorTag;
#[cfg(any(windows, test))]
use buck2_error::conversion::stds::io_error_kind_tag;

use crate::error::IoError;
use crate::io_counters::IoCounterKey;
use crate::paths::abs_path::AbsPath;

/// Creates a symlink to a directory that may not exist yet.
pub fn symlink_dir<P, Q>(original: P, link: Q) -> Result<(), IoError>
where
    P: AsRef<Path>,
    Q: AsRef<AbsPath>,
{
    symlink_with_kind(original, link, SymlinkKind::Directory)
}

/// Creates a symlink to a file that may not exist yet, even where its path still holds something
/// else.
pub fn symlink_file<P, Q>(original: P, link: Q) -> Result<(), IoError>
where
    P: AsRef<Path>,
    Q: AsRef<AbsPath>,
{
    symlink_with_kind(original, link, SymlinkKind::File)
}

/// Creates a symlink to an external path. When the target is missing on Windows,
/// Buck reports a soft error and falls back to a file symlink.
pub fn symlink_to_external_target<P, Q>(original: P, link: Q) -> Result<(), IoError>
where
    P: AsRef<Path>,
    Q: AsRef<AbsPath>,
{
    symlink_with_kind(original, link, SymlinkKind::InferExternal)
}

/// Creates a symlink to a target whose kind the caller does not know, probing
/// the target on Windows and falling back to a file symlink when it is
/// missing. The fallback does not serve a target that turns out to be a
/// directory, so callers that know the kind use [`symlink_dir`] or
/// [`symlink_file`] instead.
pub fn symlink_inferring_kind<P, Q>(original: P, link: Q) -> Result<(), IoError>
where
    P: AsRef<Path>,
    Q: AsRef<AbsPath>,
{
    symlink_with_kind(original, link, SymlinkKind::Infer)
}

#[derive(Clone, Copy)]
enum SymlinkKind {
    Directory,
    File,
    Infer,
    InferExternal,
}

fn symlink_with_kind<P, Q>(original: P, link: Q, kind: SymlinkKind) -> Result<(), IoError>
where
    P: AsRef<Path>,
    Q: AsRef<AbsPath>,
{
    let _guard = IoCounterKey::Symlink.guard();
    let original_ref = original.as_ref();
    let link_ref = link.as_ref();
    symlink_impl(original_ref, link_ref, kind).map_err(|e| {
        e.context(format!(
            "symlink(original={}, link={})",
            original_ref.display(),
            link_ref.display(),
        ))
        .check_eden(link_ref)
    })
}

#[cfg(unix)]
fn symlink_impl(original: &Path, link: &AbsPath, _kind: SymlinkKind) -> Result<(), IoError> {
    std::os::unix::fs::symlink(original, link.as_maybe_relativized()).map_err(IoError::new)
}

#[cfg(any(windows, test))]
fn permission_check(result: io::Result<()>) -> Result<(), IoError> {
    result.map_err(|e| {
        if io_error_kind_tag(&e) == ErrorTag::IoWindowsPrivilegeNotHeld {
            IoError::new(e)
                .context(
                    "Perhaps you need to turn on 'Developer Mode' in Windows to enable symlinks.",
                )
                .tag(ErrorTag::Environment)
        } else {
            IoError::new(e)
        }
    })
}

/// Create symlink on Windows.
#[cfg(windows)]
fn symlink_impl(original: &Path, link: &AbsPath, kind: SymlinkKind) -> Result<(), IoError> {
    use std::borrow::Cow;
    use std::io::ErrorKind;

    use common_path::common_path;

    let link = link.as_path();

    // If original is a relative path, fix it up to be absolute
    let target_abspath = if original.is_absolute() {
        Cow::Borrowed(original)
    } else {
        Cow::Owned(
            link.parent()
                .ok_or_else(|| {
                    IoError::new(io::Error::new(
                        io::ErrorKind::NotFound,
                        "Expected path with a parent in symlink target",
                    ))
                    .tag(ErrorTag::SymlinkParentMissing)
                })?
                .join(original),
        )
    };
    let target_abspath = std::path::absolute(&target_abspath).map_err(IoError::new)?;

    // Relative symlinks in Windows are relative from the real/canonical path of the link,
    // so it can get messy when the symlink lives in buck-out. For Windows, we'll canonicalize,
    // or if the target doesn't exist yet simulate canonicalize() by canonicalizing the common
    // ancestor between the target and link and appending the rest. The common ancestor should
    // live somewhere between repo root / buck-out and link's directory, which should both exist.
    // Canonicalize() will also handle adding the verbatim prefix \\?\, which is required for
    // supporting paths longer than 260
    // In general, it should be OK to opt for absolute / canonical paths when possible as
    // buck will not read any of these paths.
    let target_canonical = if matches!(kind, SymlinkKind::Infer | SymlinkKind::InferExternal)
        && let Ok(path) = target_abspath.canonicalize()
    {
        path
    } else {
        // The target is missing, or its kind is known and a concurrent
        // materialization may still replace what is at its path. Either way,
        // canonicalize only the common ancestor, not that target.
        if let Some(common_path) = common_path(&target_abspath, link) {
            let from_common = target_abspath
                .strip_prefix(&common_path)
                .map_err(|e| IoError::new(io::Error::other(e)))?;
            let common_canonicalized = common_path.canonicalize().map_err(IoError::new)?;
            common_canonicalized.join(from_common)
        } else {
            target_abspath
        }
    };

    let directory = match kind {
        SymlinkKind::Directory => true,
        SymlinkKind::File => false,
        SymlinkKind::Infer | SymlinkKind::InferExternal => {
            match target_canonical.metadata() {
                Ok(metadata) => metadata.is_dir(),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    if matches!(kind, SymlinkKind::InferExternal) {
                        report_missing_external_symlink_target(e, &target_canonical)
                            .map_err(IoError::internal)?;
                    }
                    // TODO(T144443238): a missing target that turns out to be a
                    // directory does not serve through a file link.
                    false
                }
                Err(e) => return Err(IoError::new(e)),
            }
        }
    };
    if directory {
        permission_check(std::os::windows::fs::symlink_dir(&target_canonical, link))
    } else {
        permission_check(std::os::windows::fs::symlink_file(&target_canonical, link))
    }
}

#[cfg(windows)]
fn report_missing_external_symlink_target(
    err: io::Error,
    target: &Path,
) -> buck2_error::Result<()> {
    soft_error!(
        "windows_external_symlink_target_missing",
        IoError::new(err)
            .context(format!(
                "Cannot determine the Windows symlink type: target `{}` does not exist",
                target.display()
            ))
            .categorize_input(),
        task: false
    );
    Ok(())
}

// Exercises the real filesystem, which Miri's isolation has none of.
#[cfg(all(test, not(miri)))]
mod tests {
    use std::fs;
    use std::io;
    use std::sync::Arc;

    use buck2_env::soft_error::SoftErrorContext;
    use buck2_env::soft_error::with_soft_error_context;

    use super::permission_check;
    use super::symlink_dir;
    use super::symlink_file;
    use super::symlink_to_external_target;
    use crate::error::IoResultExt;
    use crate::fs_util::uncategorized as fs_util;
    use crate::paths::abs_path::AbsPath;

    #[test]
    fn symlink_hint_does_not_match_message_text() {
        let err = io::Error::other("A required privilege is not held by the client.");
        let err = permission_check(Err(err))
            .categorize_internal()
            .unwrap_err();
        assert!(!format!("{err:#}").contains("Developer Mode"));
    }

    #[cfg(windows)]
    #[test]
    fn symlink_hint_for_missing_privilege() {
        let err = io::Error::from_raw_os_error(1314);
        let err = permission_check(Err(err))
            .categorize_internal()
            .unwrap_err();
        assert!(err.has_tag(buck2_error::ErrorTag::IoWindowsPrivilegeNotHeld));
        assert!(format!("{err:#}").contains("Developer Mode"));
    }

    #[test]
    fn symlink_to_directory_which_doesnt_exist() -> buck2_error::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = AbsPath::new(tempdir.path())?;
        let target = root.join("target");
        let link = root.join("link");

        assert!(!target.exists());
        symlink_dir("target", &link).categorize_internal()?;
        fs_util::create_dir_all(&target)?;
        fs_util::write(target.join("child"), b"content")?;

        assert_eq!(fs_util::read_to_string(link.join("child"))?, "content");
        Ok(())
    }

    #[test]
    fn symlink_file_serves_a_file_that_replaces_a_directory() -> buck2_error::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = AbsPath::new(tempdir.path())?;
        let target = root.join("target");
        let link = root.join("link");

        // The link is made while an older directory still holds the target's path.
        fs_util::create_dir_all(&target)?;
        symlink_file("target", &link).categorize_internal()?;
        fs_util::remove_dir_all(&target)?;
        fs_util::write(&target, b"content")?;

        assert_eq!(fs_util::read_to_string(&link)?, "content");
        Ok(())
    }

    #[test]
    fn symlink_to_external_target_infers_existing_file_and_directory() -> buck2_error::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = AbsPath::new(tempdir.path())?;
        let dir = root.join("dir");
        let file = dir.join("child");
        fs_util::create_dir_all(&dir)?;
        fs_util::write(&file, b"content")?;

        let file_link = root.join("file_link");
        let dir_link = root.join("dir_link");
        symlink_to_external_target(&file, &file_link).categorize_internal()?;
        symlink_to_external_target(&dir, &dir_link).categorize_internal()?;
        assert_eq!(fs_util::read_to_string(&file_link)?, "content");
        assert_eq!(fs_util::read_to_string(dir_link.join("child"))?, "content");
        Ok(())
    }

    #[test]
    fn symlink_to_external_target_can_point_to_a_later_file() -> buck2_error::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = AbsPath::new(tempdir.path())?;
        let target = root.join("missing");
        let link = root.join("link");
        let context = Arc::new(SoftErrorContext::new("false", "")?);
        with_soft_error_context(Some(context), || {
            symlink_to_external_target(&target, &link).categorize_internal()
        })?;

        assert!(fs_util::symlink_metadata(&link)?.is_symlink());
        fs_util::write(&target, b"content")?;
        assert_eq!(fs_util::read_to_string(&link)?, "content");
        Ok(())
    }

    #[test]
    fn symlink_to_missing_external_target_with_hard_errors() -> buck2_error::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = AbsPath::new(tempdir.path())?;
        let target = root.join("missing");
        let link = root.join("link");
        let context = Arc::new(SoftErrorContext::new("true", "")?);
        let result = with_soft_error_context(Some(context), || {
            symlink_to_external_target(&target, &link).categorize_internal()
        });
        if cfg!(windows) {
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains("Cannot determine the Windows symlink type"));
            assert!(error.contains("Upgraded warning to failure via $BUCK2_HARD_ERROR"));
            assert!(fs_util::symlink_metadata_if_exists(&link)?.is_none());
        } else {
            result?;
            assert_eq!(fs::read_link(&link)?, target.as_path());
        }
        Ok(())
    }
}
