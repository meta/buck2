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
use buck2_directory::directory::entry::DirectoryEntry;
use buck2_execute::directory::ActionDirectoryEntry;
use buck2_execute::directory::ActionDirectoryMember;
use buck2_execute::directory::ActionSharedDirectory;
use dupe::Dupe;

#[derive(Allocative, Clone, Copy, Debug, Dupe, Eq, PartialEq)]
pub enum ArtifactClassification {
    FinalOutput,
    IntermediateOnly,
}

/// Metadata used to identify an artifact entry and stored for every materialized artifact.
pub type ArtifactMetadata = ActionDirectoryEntry<ActionSharedDirectory>;

pub(crate) fn artifact_metadata_matches_entry(
    metadata: &ArtifactMetadata,
    entry: &ArtifactMetadata,
) -> bool {
    match (metadata, entry) {
        (DirectoryEntry::Dir(d1), DirectoryEntry::Dir(d2)) => d1.fingerprint() == d2.fingerprint(),
        (DirectoryEntry::Leaf(l1), DirectoryEntry::Leaf(l2)) => {
            // In Windows, the 'executable bit' absence can cause Buck2 to re-download identical artifacts.
            // To avoid this, we exclude the executable bit from the comparison.
            if cfg!(windows) {
                if let (ActionDirectoryMember::File(meta1), ActionDirectoryMember::File(meta2)) =
                    (l1, l2)
                {
                    return meta1.digest == meta2.digest;
                }
            }
            l1 == l2
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UnmaterializationEligibility {
    Eligible,
    EligibleAfterUpload,
    Ineligible(UnmaterializationIneligibilityReason),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UnmaterializationIneligibilityReason {
    FinalOutput,
    NoRematerializationMethod,
    UploadTooLarge,
    RemoteTtlTooShort,
    StateChanged,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct UnmaterializationIneligibleArtifact {
    pub(crate) reason: UnmaterializationIneligibilityReason,
    pub(crate) size: u64,
}
