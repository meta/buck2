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
use buck2_artifact::artifact::artifact_type::Artifact;
use buck2_common::file_ops::metadata::FileDigest;
use buck2_error::buck2_error;
use buck2_execute::artifact_value::ArtifactValue;
use buck2_execute::directory::ActionDirectoryEntry;
use buck2_execute::directory::ActionDirectoryMember;
use starlark::any::ProvidesStaticType;
use starlark::starlark_simple_value;
use starlark::values::NoSerialize;
use starlark::values::StarlarkPagable;
use starlark::values::StarlarkValue;
use starlark::values::none::NoneOr;
use starlark::values::starlark_value;

#[derive(Debug, Allocative, StarlarkPagable)]
enum ArtifactMetadataKind {
    File { is_executable: bool },
    Directory,
}

#[derive(
    Debug,
    derive_more::Display,
    ProvidesStaticType,
    Allocative,
    NoSerialize,
    StarlarkPagable
)]
#[display("ArtifactMetadata({digest})")]
pub(crate) struct StarlarkArtifactMetadata {
    #[starlark_pagable(pagable)]
    digest: FileDigest,
    kind: ArtifactMetadataKind,
}

starlark_simple_value!(StarlarkArtifactMetadata);

impl StarlarkArtifactMetadata {
    pub(crate) fn new(artifact: &Artifact, value: &ArtifactValue) -> buck2_error::Result<Self> {
        match value.entry() {
            ActionDirectoryEntry::Dir(dir) => Ok(Self {
                digest: *dir.fingerprint().data(),
                kind: ArtifactMetadataKind::Directory,
            }),
            ActionDirectoryEntry::Leaf(ActionDirectoryMember::File(file)) => Ok(Self {
                digest: *file.digest.data(),
                kind: ArtifactMetadataKind::File {
                    is_executable: file.is_executable,
                },
            }),
            ActionDirectoryEntry::Leaf(
                ActionDirectoryMember::Symlink(_) | ActionDirectoryMember::ExternalSymlink(_),
            ) => Err(buck2_error!(
                buck2_error::ErrorTag::Input,
                "Expected a file or directory for `dynattrs.artifact_metadata()`, got symlink `{artifact}`"
            )),
        }
    }
}

/// Content metadata for a file or directory passed through `dynattrs.artifact_metadata()`.
/// A digest identifies content but does not guarantee its availability in a CAS.
#[starlark_value(type = "ArtifactMetadata")]
impl<'v> StarlarkValue<'v> for StarlarkArtifactMetadata {
    /// `"file"` or `"directory"`.
    #[starlark(attribute)]
    fn kind(this: &Self) -> starlark::Result<&'static str> {
        Ok(match this.kind {
            ArtifactMetadataKind::File { .. } => "file",
            ArtifactMetadataKind::Directory => "directory",
        })
    }

    /// The content digest as `hash:size`. A directory digest describes its root Directory message.
    #[starlark(attribute)]
    fn digest(this: &Self) -> starlark::Result<String> {
        Ok(this.digest.to_string())
    }

    /// The hexadecimal hash without the size.
    #[starlark(attribute)]
    fn hash(this: &Self) -> starlark::Result<String> {
        Ok(this.digest.raw_digest().to_string())
    }

    /// File length in bytes, or the serialized directory size excluding child blobs.
    #[starlark(attribute)]
    fn size(this: &Self) -> starlark::Result<u64> {
        Ok(this.digest.size())
    }

    /// Whether the file is executable, or `None` for directories.
    #[starlark(attribute)]
    fn is_executable(this: &Self) -> starlark::Result<NoneOr<bool>> {
        Ok(match this.kind {
            ArtifactMetadataKind::File { is_executable } => NoneOr::Other(is_executable),
            ArtifactMetadataKind::Directory => NoneOr::None,
        })
    }
}
