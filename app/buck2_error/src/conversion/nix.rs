/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#[cfg(unix)]
impl From<nix::errno::Errno> for crate::Error {
    #[cold]
    #[track_caller]
    fn from(value: nix::errno::Errno) -> Self {
        let error = crate::conversion::from_any_with_tag(value, crate::ErrorTag::Nix);

        let tag = match value {
            nix::errno::Errno::EPERM => Some(crate::ErrorTag::EPerm),
            nix::errno::Errno::EAGAIN => Some(crate::ErrorTag::EAgain),
            _ => None,
        };
        if let Some(tag) = tag {
            error.tag([tag])
        } else {
            error.string_tag(&format!("{:?}", value))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use nix::errno::Errno;

    use crate::Error;
    use crate::ErrorTag;

    #[test]
    fn test_errno_is_in_the_category_key() {
        assert_eq!(Error::from(Errno::ENOENT).category_key(), "NIX:ENOENT");
    }

    #[test]
    fn test_errno_with_its_own_tag() {
        let error = Error::from(Errno::EPERM);
        assert!(error.has_tag(ErrorTag::Nix));
        assert!(error.has_tag(ErrorTag::EPerm));
    }
}
