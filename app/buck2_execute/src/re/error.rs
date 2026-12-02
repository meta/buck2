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
use buck2_error::ErrorTag;
use buck2_error::TypedContext;
#[cfg(not(fbcode_build))]
use buck2_error::buck2_error;
#[cfg(not(fbcode_build))]
use remote_execution::MissingBlobs;
use remote_execution::REClientError;
use remote_execution::TCode;
use remote_execution::TCodeReasonGroup;
use remote_execution::TDigest;
#[cfg(not(fbcode_build))]
use remote_execution::UnsupportedDigestFunction;

pub fn get_re_error_tag(tcode: &TCode) -> ErrorTag {
    match *tcode {
        TCode::CANCELLED => ErrorTag::ReCancelled,
        TCode::UNKNOWN => ErrorTag::ReUnknown,
        TCode::INVALID_ARGUMENT => ErrorTag::ReInvalidArgument,
        TCode::DEADLINE_EXCEEDED => ErrorTag::ReDeadlineExceeded,
        TCode::NOT_FOUND => ErrorTag::ReNotFound,
        TCode::ALREADY_EXISTS => ErrorTag::ReAlreadyExists,
        TCode::PERMISSION_DENIED => ErrorTag::RePermissionDenied,
        TCode::RESOURCE_EXHAUSTED => ErrorTag::ReResourceExhausted,
        TCode::FAILED_PRECONDITION => ErrorTag::ReFailedPrecondition,
        TCode::ABORTED => ErrorTag::ReAborted,
        TCode::OUT_OF_RANGE => ErrorTag::ReOutOfRange,
        TCode::UNIMPLEMENTED => ErrorTag::ReUnimplemented,
        TCode::INTERNAL => ErrorTag::ReInternal,
        TCode::UNAVAILABLE => ErrorTag::ReUnavailable,
        TCode::DATA_LOSS => ErrorTag::ReDataLoss,
        TCode::UNAUTHENTICATED => ErrorTag::ReUnauthenticated,
        _ => ErrorTag::ReUnknownTcode,
    }
}

pub fn get_re_group_tag(group: &TCodeReasonGroup) -> Option<ErrorTag> {
    match *group {
        TCodeReasonGroup::RE_CONNECTION => Some(ErrorTag::ReConnection),
        TCodeReasonGroup::USER_QUOTA => Some(ErrorTag::ReUserQuota),
        TCodeReasonGroup::USER_BAD_CERTS => Some(ErrorTag::ReUserBadCerts),
        TCodeReasonGroup::USER_ACTION_LOST_WORKERS => Some(ErrorTag::ReActionLostWorkers),
        _ => None,
    }
}

#[derive(Allocative, Debug, Clone, buck2_error::Error)]
#[error("Remote Execution Error on {} for ReSession {}\nError: ({})", .re_action, .re_session_id, .message)]
#[buck2(tag = get_re_error_tag(code))]
pub struct RemoteExecutionError {
    re_action: String,
    re_session_id: String,
    pub message: String,
    #[allocative(skip)]
    pub code: TCode,
    #[allocative(skip)]
    pub group: TCodeReasonGroup,
}

impl TypedContext for RemoteExecutionError {
    fn eq(&self, other: &dyn TypedContext) -> bool {
        match (other as &dyn std::any::Any).downcast_ref::<Self>() {
            Some(right) => self.eq(right),
            None => false,
        }
    }

    fn display(&self) -> Option<String> {
        None
    }
}

/// The blobs that a server said it does not have when it failed to execute an action, in the
/// context of the error of that execution. Uploading them again and executing the action again
/// can succeed.
#[derive(Allocative, Debug, Clone, PartialEq, Eq)]
pub struct MissingInputBlobs {
    #[allocative(skip)]
    pub digests: Vec<TDigest>,
}

impl TypedContext for MissingInputBlobs {
    fn eq(&self, other: &dyn TypedContext) -> bool {
        match (other as &dyn std::any::Any).downcast_ref::<Self>() {
            Some(right) => self.eq(right),
            None => false,
        }
    }

    fn display(&self) -> Option<String> {
        None
    }
}

/// The blobs that the server named as missing when it failed the execution that `error` is of.
pub fn missing_input_blobs(error: &buck2_error::Error) -> Option<Vec<TDigest>> {
    error
        .find_typed_context::<MissingInputBlobs>()
        .map(|missing| missing.digests.clone())
}

fn re_error(
    re_action: &str,
    re_session_id: &str,
    message: String,
    code: TCode,
    group: TCodeReasonGroup,
) -> buck2_error::Error {
    let re_error = RemoteExecutionError {
        re_action: re_action.to_owned(),
        re_session_id: re_session_id.to_owned(),
        message,
        code,
        group,
    };
    let error = buck2_error::Error::from(re_error.clone()).context(re_error);
    if let Some(tag) = get_re_group_tag(&group) {
        error.tag([tag])
    } else {
        error.string_tag(&group.to_string())
    }
}

pub(crate) fn with_error_handler<T>(
    re_action: &str,
    re_session_id: &str,
    result: anyhow::Result<T>,
) -> buck2_error::Result<T> {
    match result {
        Ok(val) => Ok(val),
        Err(e) => {
            // The client did not ask the server: it is the configuration of the build that has
            // to change.
            #[cfg(not(fbcode_build))]
            if let Some(unsupported) = e.downcast_ref::<UnsupportedDigestFunction>() {
                return Err(buck2_error!(
                    ErrorTag::ReUnsupportedDigestFunction,
                    "{unsupported}"
                ));
            }

            let (code, group) = e
                .downcast_ref::<REClientError>()
                .map_or((TCode::UNKNOWN, TCodeReasonGroup::UNKNOWN), |e| {
                    (e.code, e.group)
                });

            let error = re_error(re_action, re_session_id, format!("{e:#}"), code, group);
            #[cfg(not(fbcode_build))]
            if let Some(missing) = e.downcast_ref::<MissingBlobs>() {
                return Err(error.context(MissingInputBlobs {
                    digests: missing.digests.clone(),
                }));
            }
            Err(error)
        }
    }
}

pub fn test_re_error(message: &str, code: TCode) -> buck2_error::Error {
    test_re_error_with_group(message, code, TCodeReasonGroup::UNKNOWN)
}

pub(crate) fn test_re_error_with_group(
    message: &str,
    code: TCode,
    group: TCodeReasonGroup,
) -> buck2_error::Error {
    re_error("test", "test", message.to_owned(), code, group)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_re_error() {
        let error: buck2_error::Error = re_error(
            "test",
            "test",
            "test".to_owned(),
            TCode::UNKNOWN,
            TCodeReasonGroup::UNKNOWN,
        );

        let err = error.find_typed_context::<RemoteExecutionError>().unwrap();
        assert_eq!(err.code, TCode::UNKNOWN);
    }

    #[cfg(not(fbcode_build))]
    fn digest(hash: &str) -> TDigest {
        TDigest {
            hash: hash.to_owned(),
            size_in_bytes: 3,
            ..Default::default()
        }
    }

    #[cfg(not(fbcode_build))]
    #[test]
    fn test_the_blobs_a_server_is_missing_are_kept_with_the_error() {
        let missing = MissingBlobs {
            digests: vec![digest("aa"), digest("bb")],
        };
        let rpc_error = anyhow::Error::new(REClientError {
            message: "Inputs are not in the CAS".to_owned(),
            code: TCode::FAILED_PRECONDITION,
            group: TCodeReasonGroup::UNKNOWN,
        })
        .context(missing)
        .context("Error was returned on the stream by RE");

        let error = with_error_handler::<()>("execute", "session", Err(rpc_error)).unwrap_err();

        assert_eq!(
            missing_input_blobs(&error),
            Some(vec![digest("aa"), digest("bb")])
        );
        let re_error = error.find_typed_context::<RemoteExecutionError>().unwrap();
        assert_eq!(re_error.code, TCode::FAILED_PRECONDITION);
        assert!(error.has_tag(ErrorTag::ReFailedPrecondition));
    }

    #[test]
    fn test_no_blobs_are_missing_for_other_errors() {
        let rpc_error = anyhow::Error::new(REClientError {
            message: "Inputs are not in the CAS".to_owned(),
            code: TCode::FAILED_PRECONDITION,
            group: TCodeReasonGroup::UNKNOWN,
        });
        let error = with_error_handler::<()>("execute", "session", Err(rpc_error)).unwrap_err();
        assert_eq!(missing_input_blobs(&error), None);

        let error = test_re_error("Injected error", TCode::FAILED_PRECONDITION);
        assert_eq!(missing_input_blobs(&error), None);
    }
}
