/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The blobs that a server says an action it was asked to execute is missing.
//!
//! REAPI: "In the case of a missing input or command, the server SHOULD additionally send a
//! `PreconditionFailure` error detail where, for each requested blob not present in the CAS,
//! there is a `Violation` with a `type` of `MISSING` and a `subject` of
//! `"blobs/{digest_function/}{hash}/{size}"`". The client can then upload those blobs and
//! execute the action again.

use std::fmt;

use prost::Message;
use re_grpc_proto::google::rpc::Status;

use crate::digest::TDigest;

/// `google.rpc.PreconditionFailure`, from `google/rpc/error_details.proto`.
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct PreconditionFailure {
    #[prost(message, repeated, tag = "1")]
    pub(crate) violations: Vec<Violation>,
}

/// `google.rpc.PreconditionFailure.Violation`.
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct Violation {
    #[prost(string, tag = "1")]
    pub(crate) r#type: String,
    #[prost(string, tag = "2")]
    pub(crate) subject: String,
    #[prost(string, tag = "3")]
    pub(crate) description: String,
}

/// The type of a `PreconditionFailure` in the `type_url` of an `Any`, after its last `/`.
const PRECONDITION_FAILURE: &str = "google.rpc.PreconditionFailure";

/// The `type` of a violation that names a blob the CAS does not have.
const MISSING: &str = "MISSING";

/// A server refused to execute an action because blobs it needs are not in its CAS. Uploading
/// them and executing the action again can succeed.
///
/// It is in the chain of the error of an execution whose server failed it with
/// `FAILED_PRECONDITION` and a `PreconditionFailure` made up only of `MISSING` violations, all of
/// which name a blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingBlobs {
    /// Each blob once, in the order the server named them.
    pub digests: Vec<TDigest>,
}

impl fmt::Display for MissingBlobs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "The server does not have {} blob(s) the action needs:",
            self.digests.len()
        )?;
        for digest in &self.digests {
            write!(f, " {digest}")?;
        }
        Ok(())
    }
}

impl std::error::Error for MissingBlobs {}

/// The blobs that `status` says are missing, if it says that and nothing else.
pub(crate) fn missing_blobs(status: &Status) -> Option<MissingBlobs> {
    if status.code != tonic::Code::FailedPrecondition as i32 {
        return None;
    }
    let mut digests = Vec::new();
    for detail in &status.details {
        if detail.type_url.rsplit('/').next() != Some(PRECONDITION_FAILURE) {
            continue;
        }
        let failure = PreconditionFailure::decode(detail.value.as_slice()).ok()?;
        for violation in failure.violations {
            // Uploading blobs again cannot help with any other violation, nor with a blob that
            // cannot be named.
            if violation.r#type != MISSING {
                return None;
            }
            let digest = parse_subject(&violation.subject)?;
            if !digests.contains(&digest) {
                digests.push(digest);
            }
        }
    }
    if digests.is_empty() {
        return None;
    }
    Some(MissingBlobs { digests })
}

/// The blobs that a call failed with `status` says are missing; see [`missing_blobs`]. The
/// details of a gRPC status are an encoded `google.rpc.Status`.
pub(crate) fn missing_blobs_of_call(status: &tonic::Status) -> Option<MissingBlobs> {
    if status.code() != tonic::Code::FailedPrecondition {
        return None;
    }
    let details = Status::decode(status.details()).ok()?;
    missing_blobs(&Status {
        code: tonic::Code::FailedPrecondition as i32,
        ..details
    })
}

/// The blob of a `MISSING` violation's subject, `blobs/{digest_function/}{hash}/{size}`. The
/// digest function is not checked: the digest is only ever looked for among the blobs of the
/// action that the server was asked to execute.
fn parse_subject(subject: &str) -> Option<TDigest> {
    let rest = subject.strip_prefix("blobs/")?;
    let mut parts = rest.rsplit('/');
    let size = parts.next()?;
    let hash = parts.next()?;
    match (parts.next(), parts.next()) {
        (None, _) => {}
        (Some(function), None) if !function.is_empty() => {}
        _ => return None,
    }
    let is_hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
    if hash.is_empty() || !hash.chars().all(is_hex) {
        return None;
    }
    if size.is_empty() || !size.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(TDigest {
        hash: hash.to_owned(),
        size_in_bytes: size.parse().ok()?,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn any(type_url: &str, message: &impl Message) -> prost_types::Any {
        prost_types::Any {
            type_url: type_url.to_owned(),
            value: message.encode_to_vec(),
        }
    }

    fn violation(r#type: &str, subject: &str) -> Violation {
        Violation {
            r#type: r#type.to_owned(),
            subject: subject.to_owned(),
            description: String::new(),
        }
    }

    fn failure(violations: Vec<Violation>) -> prost_types::Any {
        any(
            "type.googleapis.com/google.rpc.PreconditionFailure",
            &PreconditionFailure { violations },
        )
    }

    fn status(code: tonic::Code, details: Vec<prost_types::Any>) -> Status {
        Status {
            code: code as i32,
            message: "Inputs are not in the CAS".to_owned(),
            details,
        }
    }

    fn digest(hash: &str, size_in_bytes: i64) -> TDigest {
        TDigest {
            hash: hash.to_owned(),
            size_in_bytes,
            ..Default::default()
        }
    }

    const SHA1: &str = "a9993e364706816aba3e25717850c26c9cd0d89d";

    fn missing_of(violations: Vec<Violation>) -> Option<Vec<TDigest>> {
        let status = status(tonic::Code::FailedPrecondition, vec![failure(violations)]);
        missing_blobs(&status).map(|missing| missing.digests)
    }

    #[test]
    fn test_subjects_with_and_without_a_digest_function_name_a_blob() {
        assert_eq!(
            missing_of(vec![
                violation("MISSING", &format!("blobs/{SHA1}/3")),
                violation("MISSING", "blobs/blake3/0123abcd/0"),
            ]),
            Some(vec![digest(SHA1, 3), digest("0123abcd", 0)])
        );
    }

    #[test]
    fn test_a_blob_named_twice_is_missing_once() {
        let subject = format!("blobs/{SHA1}/3");
        let detail = failure(vec![violation("MISSING", &subject)]);
        let status = status(
            tonic::Code::FailedPrecondition,
            vec![detail.clone(), detail],
        );
        assert_eq!(
            missing_blobs(&status).map(|missing| missing.digests),
            Some(vec![digest(SHA1, 3)])
        );
    }

    #[test]
    fn test_details_of_other_types_are_passed_over() {
        let other = any("type.googleapis.com/google.rpc.Status", &Status::default());
        let detail = failure(vec![violation("MISSING", &format!("blobs/{SHA1}/3"))]);
        let status = status(tonic::Code::FailedPrecondition, vec![other, detail]);
        assert_eq!(
            missing_blobs(&status).map(|missing| missing.digests),
            Some(vec![digest(SHA1, 3)])
        );
    }

    #[test]
    fn test_nothing_is_missing_without_a_missing_violation() {
        assert_eq!(missing_of(vec![]), None);
        let status = status(tonic::Code::FailedPrecondition, vec![]);
        assert_eq!(missing_blobs(&status), None);
    }

    #[test]
    fn test_nothing_is_missing_for_a_status_other_than_failed_precondition() {
        let detail = failure(vec![violation("MISSING", &format!("blobs/{SHA1}/3"))]);
        for code in [
            tonic::Code::Ok,
            tonic::Code::NotFound,
            tonic::Code::InvalidArgument,
            tonic::Code::Internal,
        ] {
            assert_eq!(missing_blobs(&status(code, vec![detail.clone()])), None);
        }
    }

    #[test]
    fn test_nothing_is_missing_when_another_violation_comes_with_it() {
        assert_eq!(
            missing_of(vec![
                violation("MISSING", &format!("blobs/{SHA1}/3")),
                violation("NO_WORKER", "platform"),
            ]),
            None
        );
    }

    #[test]
    fn test_nothing_is_missing_when_a_subject_does_not_name_a_blob() {
        let subjects = [
            String::new(),
            "blobs".to_owned(),
            "blobs/".to_owned(),
            format!("blobs/{SHA1}"),
            format!("blobs/{SHA1}/"),
            format!("blobs/{SHA1}/-3"),
            format!("blobs/{SHA1}/3x"),
            "blobs//3".to_owned(),
            "blobs/ABCDEF/3".to_owned(),
            "blobs/xyz/3".to_owned(),
            format!("blobs//{SHA1}/3"),
            format!("blobs/blake3/extra/{SHA1}/3"),
            format!("uploads/{SHA1}/3"),
            format!("instance/blobs/{SHA1}/3"),
            format!("blobs/{SHA1}/99999999999999999999"),
        ];
        for subject in subjects {
            assert_eq!(
                missing_of(vec![violation("MISSING", &subject)]),
                None,
                "{subject}"
            );
        }
    }

    #[test]
    fn test_nothing_is_missing_when_a_detail_does_not_decode() {
        let detail = prost_types::Any {
            type_url: "type.googleapis.com/google.rpc.PreconditionFailure".to_owned(),
            value: vec![0xff, 0xff, 0xff],
        };
        let status = status(tonic::Code::FailedPrecondition, vec![detail]);
        assert_eq!(missing_blobs(&status), None);
    }

    #[test]
    fn test_the_details_of_a_call_status_are_read() {
        let detail = failure(vec![violation("MISSING", &format!("blobs/{SHA1}/3"))]);
        let details = status(tonic::Code::FailedPrecondition, vec![detail]).encode_to_vec();
        let call = tonic::Status::with_details(
            tonic::Code::FailedPrecondition,
            "Inputs are not in the CAS",
            details.clone().into(),
        );
        assert_eq!(
            missing_blobs_of_call(&call).map(|missing| missing.digests),
            Some(vec![digest(SHA1, 3)])
        );

        let other = tonic::Status::with_details(
            tonic::Code::Internal,
            "Inputs are not in the CAS",
            details.into(),
        );
        assert_eq!(missing_blobs_of_call(&other), None);

        let garbled = tonic::Status::with_details(
            tonic::Code::FailedPrecondition,
            "Inputs are not in the CAS",
            vec![0xffu8; 3].into(),
        );
        assert_eq!(missing_blobs_of_call(&garbled), None);

        let bare = tonic::Status::failed_precondition("Inputs are not in the CAS");
        assert_eq!(missing_blobs_of_call(&bare), None);
    }

    #[test]
    fn test_the_message_names_every_blob() {
        let missing = MissingBlobs {
            digests: vec![digest(SHA1, 3), digest("0123abcd", 0)],
        };
        assert_eq!(
            missing.to_string(),
            format!("The server does not have 2 blob(s) the action needs: {SHA1}:3 0123abcd:0")
        );
    }
}
