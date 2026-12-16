/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_core::package::package_relative_path::PackageRelativePath;
use buck2_util::arc_str::sorted_prefix_range;
use embed::DynSlice;
use embed::embed;

/// The files of a package, sorted by path. It lives inside a
/// [`PackageListing`](crate::package_listing::listing::PackageListing)'s allocation, which is
/// also where long-lived handles to its entries come from.
#[embed(derive(Debug, PartialEq, Eq, Allocative, Pagable))]
pub struct PackageFileListing {
    /// Sorted by path content for efficient prefix matching.
    pub files: DynSlice<PackageRelativePath>,
}

impl PackageFileListing {
    /// The listing's own copy of `file`, if it has one.
    pub fn get(&self, file: &PackageRelativePath) -> Option<&PackageRelativePath> {
        let files = self.files();
        files.binary_search(file).ok().map(|i| &files[i])
    }

    pub fn contains(&self, file: &PackageRelativePath) -> bool {
        self.files().binary_search(file).is_ok()
    }

    /// Files at or under `prefix`.
    pub(crate) fn files_within<'a>(
        &'a self,
        prefix: &PackageRelativePath,
    ) -> impl Iterator<Item = &'a PackageRelativePath> + 'a {
        let prefix_len = prefix.as_str().len();
        let files = self.files();
        sorted_prefix_range(files, prefix.as_str()).filter_map(move |i| {
            let s = &files[i];
            // Same logic as PackageRelativePath::starts_with, but skipping the
            // prefix recheck since `sorted_prefix_range` already confirmed it.
            if prefix_len == 0
                || prefix_len == s.as_str().len()
                || s.as_str().as_bytes()[prefix_len] == b'/'
            {
                Some(s)
            } else {
                None
            }
        })
    }

    pub fn files_with_prefix<'a>(
        &'a self,
        prefix: &str,
    ) -> impl Iterator<Item = &'a PackageRelativePath> + 'a {
        let files = self.files();
        sorted_prefix_range(files, prefix).map(move |i| &files[i])
    }
}

pub mod testing {
    use buck2_core::package::package_relative_path::PackageRelativePath;

    use crate::package_listing::file_listing::PackageFileListing;
    use crate::package_listing::file_listing::PackageFileListingBuilder;

    impl PackageFileListing {
        pub fn testing_new(files: &[&str]) -> Box<PackageFileListing> {
            let mut files: Vec<&PackageRelativePath> = files
                .iter()
                .map(|f| PackageRelativePath::new(*f).unwrap())
                .collect();
            files.sort_unstable();
            PackageFileListingBuilder { files }.into_box()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_listing_with_prefix() {
        let listing = PackageFileListing::testing_new(&["a/1", "a/2", "b/1", "b/2", "c/1", "c/2"]);
        assert_eq!(
            listing
                .files_with_prefix("a")
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            vec!["a/1", "a/2"]
        );
        assert_eq!(
            listing
                .files_with_prefix("b")
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            vec!["b/1", "b/2"]
        );
        assert_eq!(
            listing
                .files_with_prefix("c")
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            vec!["c/1", "c/2"]
        );

        let listing = PackageFileListing::testing_new(&["a/1", "a/2", "a/3"]);
        assert_eq!(
            listing
                .files_with_prefix("a")
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            vec!["a/1", "a/2", "a/3"]
        );

        assert_eq!(
            listing
                .files_with_prefix("a/1")
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            vec!["a/1"],
        );

        assert_eq!(0, listing.files_with_prefix("d").count());
    }

    #[test]
    fn test_listing_within() {
        let listing = PackageFileListing::testing_new(&["a/1", "a/1/2", "aa/2", "b/1"]);
        let within = |s: &str| {
            listing
                .files_within(PackageRelativePath::new(s).unwrap())
                .map(|p| p.as_str().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(vec!["aa/2"], within("aa"));
        assert_eq!(vec!["a/1", "a/1/2"], within("a"));
        assert_eq!(vec!["a/1", "a/1/2"], within("a/1"));
        assert_eq!(vec!["b/1"], within("b/1"));
        assert_eq!(vec!["a/1", "a/1/2", "aa/2", "b/1"], within(""));
    }
}
