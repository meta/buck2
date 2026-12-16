/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_error::ErrorTag;
use futures::future::Future;
use tonic::metadata::AsciiMetadataValue;

const ERROR_TAGS_KEY: &str = "buck2-error-tags";

pub async fn to_tonic<F, T>(fut: F) -> Result<tonic::Response<T>, tonic::Status>
where
    F: Future<Output = buck2_error::Result<T>>,
{
    match fut.await {
        Ok(r) => Ok(tonic::Response::new(r)),
        Err(e) => Err(tonic::Status::unknown(format!("{e:#}"))),
    }
}

/// A status for `e` that also records its tags, for `take_error_tags` to read on the receiving
/// side.
pub fn status_from_error(e: &buck2_error::Error) -> tonic::Status {
    let mut status = tonic::Status::unknown(format!("{e:#}"));
    let tags: Vec<String> = e
        .tags()
        .into_iter()
        .map(|tag| (tag as i32).to_string())
        .collect();
    if !tags.is_empty() {
        let tags: AsciiMetadataValue = tags
            .join(",")
            .parse()
            .expect("should be valid: only digits and commas");
        status.metadata_mut().insert(ERROR_TAGS_KEY, tags);
    }
    status
}

/// Removes and returns the tags that `status_from_error` recorded in `status`. Tags this binary
/// does not know are dropped.
pub fn take_error_tags(status: &mut tonic::Status) -> Vec<ErrorTag> {
    let Some(tags) = status.metadata_mut().remove(ERROR_TAGS_KEY) else {
        return Vec::new();
    };
    let Ok(tags) = tags.to_str() else {
        return Vec::new();
    };
    tags.split(',')
        .filter_map(|tag| ErrorTag::try_from(tag.parse::<i32>().ok()?).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tags_survive_a_status() {
        let error = buck2_error::buck2_error!(ErrorTag::IoStorageFull, "disk is full")
            .tag([ErrorTag::Environment]);
        let mut status = status_from_error(&error);
        assert_eq!(status.message(), "disk is full");

        let mut tags = take_error_tags(&mut status);
        tags.sort_unstable_by_key(|tag| tag.as_str_name());
        assert_eq!(tags, error.tags());
        assert!(
            status.metadata().is_empty(),
            "the tags are not part of the message of an error made from the status"
        );
    }

    #[test]
    fn test_status_without_tags() {
        let mut status = tonic::Status::unknown("no tags");
        assert_eq!(take_error_tags(&mut status), Vec::new());
    }

    #[test]
    fn test_unknown_tags_are_dropped() {
        let mut status = tonic::Status::unknown("newer sender");
        status
            .metadata_mut()
            .insert(ERROR_TAGS_KEY, "2147483647,x,".parse().unwrap());
        assert_eq!(take_error_tags(&mut status), Vec::new());
    }
}
