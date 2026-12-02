/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use allocative::Allocative;
use buck2_core::package::package_relative_path::PackageRelativePath;
use buck2_core::package::package_relative_path::PackageRelativePathBuf;
use buck2_fs::paths::file_name::FileName;
use buck2_fs::paths::file_name::FileNameBuf;
use buck2_util::arc_str::PackedStr;
use dupe::Dupe;
use embed::DynSlice;
use embed::ThinArc;
use embed::embed;
use pagable::Pagable;

use crate::package_listing::file_listing::PackageFileListing;
use crate::package_listing::file_listing::PackageFileListingBuilder;

#[derive(Clone, Dupe, Eq, PartialEq, Debug, Allocative, Pagable)]
pub struct PackageListing {
    listing: ThinArc<PackageListingData>,
}

/// Everything known about a package's directory tree, in one allocation. The [`PackedStr`]s a
/// [`PackageListing`] hands out for its entries are handles into this allocation, not copies.
#[embed(derive(Debug, PartialEq, Eq, Allocative, Pagable))]
struct PackageListingData {
    #[embed]
    files: PackageFileListing,
    /// Sorted by path content. All directories at or under this package, except
    /// for subpackages and their contents.
    directories: DynSlice<PackageRelativePath>,
    /// Sorted by path content. Subpackages of this package.
    subpackages: DynSlice<PackageRelativePath>,
    #[embed]
    buildfile: FileName,
}

impl PackageListing {
    /// The paths may come in any order.
    pub(crate) fn new(
        mut files: Vec<PackageRelativePathBuf>,
        mut directories: Vec<PackageRelativePathBuf>,
        mut subpackages: Vec<PackageRelativePathBuf>,
        buildfile: FileNameBuf,
    ) -> Self {
        files.sort_unstable();
        directories.sort_unstable();
        subpackages.sort_unstable();
        Self {
            listing: PackageListingDataBuilder {
                files: PackageFileListingBuilder { files },
                directories,
                subpackages,
                buildfile,
            }
            .into_thin_arc(),
        }
    }

    pub fn empty(buildfile: FileNameBuf) -> Self {
        Self::new(Vec::new(), Vec::new(), Vec::new(), buildfile)
    }

    pub fn files(&self) -> &PackageFileListing {
        self.listing.files()
    }

    /// A handle to `path`, which must be one of this listing's own strings.
    fn handle(&self, path: &PackageRelativePath) -> PackedStr<PackageRelativePath> {
        PackedStr::from_within(&self.listing, path)
    }

    pub fn get_file(&self, file: &PackageRelativePath) -> Option<PackedStr<PackageRelativePath>> {
        let files = self.listing.files();
        if let Some(found) = files.get(file) {
            return Some(self.handle(found));
        }
        // We don't have the file directly, but we might have a symlink file that covers this file
        // so check for that. Would be much nicer if we didn't have random symlinks.
        // These random symlinks are NOT checked for changes etc, so are pretty dangerous.
        // The config `project.read_only_paths` is the allow-list of where such symlinks can exist in v1.
        let mut current = file;
        while let Some(parent) = current.parent() {
            current = parent;
            if files.contains(current) {
                return Some(PackedStr::new(file));
            }
        }
        None
    }

    pub fn get_dir(&self, dir: &PackageRelativePath) -> Option<PackedStr<PackageRelativePath>> {
        // Empty paths must refer to a directory, since the whole thing is rooted
        // at a directory. But empty paths are not explicitly added to the `directories` variable,
        // so handle them specially.
        if dir.is_empty() {
            Some(PackedStr::new(PackageRelativePath::empty()))
        } else {
            let directories = self.listing.directories();
            match directories.binary_search(dir) {
                Ok(i) => Some(self.handle(&directories[i])),
                Err(_) => None,
            }
        }
    }

    pub fn files_within<'a>(
        &'a self,
        dir: &PackageRelativePath,
    ) -> impl Iterator<Item = PackedStr<PackageRelativePath>> + 'a {
        self.listing
            .files()
            .files_within(dir)
            .map(move |file| self.handle(file))
    }

    pub fn subpackages_within<'a>(
        &'a self,
        dir: &'a PackageRelativePath,
    ) -> impl Iterator<Item = &'a PackageRelativePath> + 'a {
        self.listing
            .subpackages()
            .iter()
            .filter(move |x: &&PackageRelativePath| x.starts_with(dir))
    }

    pub fn buildfile(&self) -> &FileName {
        self.listing.buildfile()
    }
}

pub mod testing {
    use buck2_core::package::package_relative_path::PackageRelativePath;
    use buck2_fs::paths::file_name::FileNameBuf;

    use crate::package_listing::listing::PackageListing;

    pub trait PackageListingExt {
        fn testing_empty() -> Self;
        fn testing_files(files: &[&str]) -> Self;
        fn testing_new(files: &[&str], buildfile: &str) -> Self;
    }

    impl PackageListingExt for PackageListing {
        fn testing_empty() -> Self {
            Self::testing_files(&[])
        }

        fn testing_files(files: &[&str]) -> Self {
            Self::testing_new(files, "BUCK")
        }

        fn testing_new(files: &[&str], buildfile: &str) -> Self {
            PackageListing::new(
                files
                    .iter()
                    .map(|f| PackageRelativePath::new(*f).unwrap().to_owned())
                    .collect(),
                Vec::new(),
                Vec::new(),
                FileNameBuf::unchecked_new(buildfile),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use buck2_core::package::package_relative_path::PackageRelativePath;
    use buck2_core::package::package_relative_path::PackageRelativePathBuf;
    use buck2_fs::paths::file_name::FileNameBuf;
    use pagable::PagableDeserialize;
    use pagable::PagableSerialize;
    use pagable::testing::TestingDeserializer;
    use pagable::testing::TestingSerializer;

    use crate::package_listing::listing::PackageListing;

    fn path(s: &str) -> &PackageRelativePath {
        PackageRelativePath::new(s).unwrap()
    }

    fn listing() -> PackageListing {
        let owned = |s: &str| -> PackageRelativePathBuf { path(s).to_owned() };
        // Unsorted on purpose.
        PackageListing::new(
            vec![owned("b/2"), owned("a/1"), owned("a/1/x")],
            vec![owned("b"), owned("a"), owned("a/1")],
            vec![owned("sub"), owned("a/sub")],
            FileNameBuf::unchecked_new("TARGETS"),
        )
    }

    #[test]
    fn test_lookups() {
        let listing = listing();
        assert_eq!(listing.buildfile().as_str(), "TARGETS");

        let a1 = listing.get_file(path("a/1")).unwrap();
        assert_eq!(a1.as_str(), "a/1");
        assert!(listing.get_file(path("a")).is_none());
        // A path under a file is taken to be behind a symlink and handed back as is.
        assert_eq!(
            listing.get_file(path("a/1/x/y")).unwrap().as_str(),
            "a/1/x/y"
        );

        assert_eq!(listing.get_dir(path("a/1")).unwrap().as_str(), "a/1");
        assert_eq!(
            listing
                .get_dir(PackageRelativePath::empty())
                .unwrap()
                .as_str(),
            ""
        );
        assert!(listing.get_dir(path("c")).is_none());

        assert_eq!(
            listing
                .files_within(path("a"))
                .map(|f| f.as_str().to_owned())
                .collect::<Vec<_>>(),
            vec!["a/1", "a/1/x"]
        );
        assert_eq!(
            listing
                .subpackages_within(path("a"))
                .map(|f| f.as_str())
                .collect::<Vec<_>>(),
            vec!["a/sub"]
        );

        // Handles share the listing's one allocation.
        let again = listing.get_file(path("a/1")).unwrap();
        assert!(std::ptr::eq(a1.as_str(), again.as_str()));
    }

    #[test]
    fn test_pagable_roundtrip() {
        let listing = listing();
        let mut serializer = TestingSerializer::new();
        listing.pagable_serialize(&mut serializer).unwrap();
        let bytes = serializer.finish();
        let mut deserializer = TestingDeserializer::new(&bytes);
        let back = PackageListing::pagable_deserialize(&mut deserializer).unwrap();
        assert_eq!(listing, back);
        assert_eq!(back.get_file(path("b/2")).unwrap().as_str(), "b/2");
    }
}
