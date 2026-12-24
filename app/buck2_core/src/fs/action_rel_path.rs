/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Paths as an action sees them.
//!
//! An action's view of the filesystem is rooted at its action root: the
//! directory its project-relative paths resolve against, and relative to which
//! its input tree, outputs and working directory are laid out. A path relative
//! to it is an [`ActionRelativePath`]. For the default isolation dir the action
//! root is the project root, so an action-relative path and the
//! project-relative path it came from are the same bytes; the two types exist
//! so the compiler keeps apart what an action is shown from where buck2 reads
//! and writes on disk. The only way from one to the other is through
//! `BuckOutPathResolver`.

use std::borrow::Borrow;
use std::ops::Deref;
use std::path::Path;

use allocative::Allocative;
use buck2_fs::paths::IntoFileNameBufIterator;
use buck2_fs::paths::PathError;
use buck2_fs::paths::file_name::FileName;
use buck2_fs::paths::file_name::FileNameBuf;
use buck2_fs::paths::fmt::quoted_display;
use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
use buck2_fs::paths::forward_rel_path::ForwardRelativePathBuf;
use buck2_fs::paths::forward_rel_path::ForwardRelativePathIter;
use buck2_fs::paths::relative_path::RelativePath;
use derivative::Derivative;
use pagable::Pagable;
use ref_cast::RefCast;
use serde::Deserialize;
use serde::Serialize;
use strong_hash::StrongHash;

/// An un-owned forward pointing, fully normalized path that is relative to an
/// action's root.
#[derive(
    derive_more::Display,
    Derivative,
    Hash,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    RefCast,
    StrongHash
)]
#[derivative(Debug)]
#[repr(transparent)]
pub struct ActionRelativePath(
    #[derivative(Debug(format_with = "quoted_display"))] ForwardRelativePath,
);

/// The owned version of [`ActionRelativePath`].
#[derive(Clone, derive_more::Display, Derivative)]
#[derive(
    Default,
    Hash,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    Pagable,
    Allocative,
    StrongHash
)]
#[derivative(Debug)]
pub struct ActionRelativePathBuf(
    #[derivative(Debug(format_with = "quoted_display"))] ForwardRelativePathBuf,
);

impl ActionRelativePath {
    pub fn unchecked_new<S: ?Sized + AsRef<str>>(s: &S) -> &Self {
        ActionRelativePath::ref_cast(ForwardRelativePath::unchecked_new(s))
    }

    pub fn empty() -> &'static Self {
        ActionRelativePath::unchecked_new("")
    }

    /// Creates an `ActionRelativePath` if the given string represents a forward,
    /// normalized relative path, otherwise error.
    pub fn new<P: ?Sized + AsRef<Path>>(p: &P) -> Result<&ActionRelativePath, PathError> {
        Ok(ActionRelativePath::ref_cast(ForwardRelativePath::new(p)?))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn as_forward_relative_path(&self) -> &ForwardRelativePath {
        &self.0
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn join<P: AsRef<ForwardRelativePath>>(&self, path: P) -> ActionRelativePathBuf {
        ActionRelativePathBuf(self.0.join(path))
    }

    pub fn parent(&self) -> Option<&ActionRelativePath> {
        self.0.parent().map(ActionRelativePath::ref_cast)
    }

    pub fn file_name(&self) -> Option<&FileName> {
        self.0.file_name()
    }

    pub fn strip_prefix<P: AsRef<ForwardRelativePath>>(
        &self,
        base: P,
    ) -> buck2_error::Result<&ForwardRelativePath> {
        self.0.strip_prefix(base)
    }

    pub fn strip_prefix_opt<P: AsRef<ForwardRelativePath>>(
        &self,
        base: P,
    ) -> Option<&ForwardRelativePath> {
        self.0.strip_prefix_opt(base)
    }

    pub fn starts_with<P: AsRef<ActionRelativePath>>(&self, base: P) -> bool {
        self.0.starts_with(&base.as_ref().0)
    }

    pub fn ends_with<P: AsRef<ForwardRelativePath>>(&self, child: P) -> bool {
        self.0.ends_with(child)
    }

    pub fn file_stem(&self) -> Option<&str> {
        self.0.file_stem()
    }

    pub fn extension(&self) -> Option<&str> {
        self.0.extension()
    }

    pub fn iter(&self) -> ForwardRelativePathIter<'_> {
        self.0.iter()
    }

    pub fn to_buf(&self) -> ActionRelativePathBuf {
        self.to_owned()
    }
}

impl ActionRelativePathBuf {
    pub fn unchecked_new(s: String) -> Self {
        Self(ForwardRelativePathBuf::unchecked_new(s))
    }

    pub fn push<P: AsRef<ForwardRelativePath>>(&mut self, path: P) {
        self.0.push(path)
    }

    pub fn pop(&mut self) -> bool {
        self.0.pop()
    }

    pub fn into_forward_relative_path_buf(self) -> ForwardRelativePathBuf {
        self.0
    }
}

impl<'a> From<&'a ForwardRelativePath> for &'a ActionRelativePath {
    fn from(p: &'a ForwardRelativePath) -> &'a ActionRelativePath {
        ActionRelativePath::ref_cast(p)
    }
}

impl From<ForwardRelativePathBuf> for ActionRelativePathBuf {
    fn from(p: ForwardRelativePathBuf) -> Self {
        Self(p)
    }
}

impl From<ActionRelativePathBuf> for ForwardRelativePathBuf {
    fn from(p: ActionRelativePathBuf) -> Self {
        p.0
    }
}

impl AsRef<ForwardRelativePath> for ActionRelativePath {
    fn as_ref(&self) -> &ForwardRelativePath {
        &self.0
    }
}

impl AsRef<RelativePath> for ActionRelativePath {
    fn as_ref(&self) -> &RelativePath {
        self.0.as_ref()
    }
}

impl AsRef<str> for ActionRelativePath {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<ForwardRelativePath> for ActionRelativePathBuf {
    fn as_ref(&self) -> &ForwardRelativePath {
        &self.0
    }
}

impl AsRef<RelativePath> for ActionRelativePathBuf {
    fn as_ref(&self) -> &RelativePath {
        self.0.as_ref()
    }
}

impl AsRef<str> for ActionRelativePathBuf {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<ActionRelativePath> for ActionRelativePath {
    fn as_ref(&self) -> &ActionRelativePath {
        self
    }
}

impl AsRef<ActionRelativePath> for ActionRelativePathBuf {
    fn as_ref(&self) -> &ActionRelativePath {
        ActionRelativePath::ref_cast(&self.0)
    }
}

impl ToOwned for ActionRelativePath {
    type Owned = ActionRelativePathBuf;

    fn to_owned(&self) -> ActionRelativePathBuf {
        ActionRelativePathBuf(self.0.to_owned())
    }
}

impl Borrow<ActionRelativePath> for ActionRelativePathBuf {
    fn borrow(&self) -> &ActionRelativePath {
        self.as_ref()
    }
}

impl Deref for ActionRelativePathBuf {
    type Target = ActionRelativePath;

    fn deref(&self) -> &ActionRelativePath {
        ActionRelativePath::ref_cast(&self.0)
    }
}

impl<'a> IntoFileNameBufIterator for &'a ActionRelativePath {
    type Iterator = impl Iterator<Item = FileNameBuf> + 'a;

    fn into_iter(self) -> Self::Iterator {
        self.iter().map(FileName::to_owned)
    }
}

impl<'a> IntoFileNameBufIterator for &'a ActionRelativePathBuf {
    type Iterator = impl Iterator<Item = FileNameBuf> + 'a;

    fn into_iter(self) -> Self::Iterator {
        self.iter().map(FileName::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_and_strips_like_a_forward_path() {
        let base = ActionRelativePath::new("buck-out/v2/gen").unwrap();
        let joined = base.join(ForwardRelativePath::new("foo/bar.o").unwrap());
        assert_eq!(joined.as_str(), "buck-out/v2/gen/foo/bar.o");
        assert_eq!(joined.parent().unwrap().as_str(), "buck-out/v2/gen/foo");
        assert!(joined.starts_with(base));
        assert_eq!(
            joined
                .strip_prefix_opt(base.as_forward_relative_path())
                .unwrap()
                .as_str(),
            "foo/bar.o"
        );
        assert_eq!(
            format!("{joined:?}"),
            "ActionRelativePathBuf(\"buck-out/v2/gen/foo/bar.o\")"
        );
    }
}
