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
use hyper::StatusCode;

mod client;
mod proxy;
mod redirect;
pub mod retries;
mod stats;
mod x2p;

pub use client::HttpClient;
pub use client::HttpClientBuilder;
pub use client::to_bytes;
#[cfg(fbcode_build)]
pub use proxy::ProxyHostAllowlist;

fn http_error_label(status: StatusCode) -> &'static str {
    if status.is_server_error() {
        "Server"
    } else if status.is_client_error() {
        "Client"
    } else {
        "Unknown"
    }
}

fn tag_from_status(status: StatusCode) -> Vec<ErrorTag> {
    if status.is_server_error() {
        // Server errors are treated as infra errors
        vec![ErrorTag::HttpServer]
    } else if status.is_client_error() {
        // By default, client errors are treated as user errors
        let mut tags = vec![ErrorTag::HttpClient];
        // FIXME tag other client errors that shouldn't be user errors
        if status == StatusCode::FORBIDDEN {
            tags.push(ErrorTag::HttpForbidden);
        }
        tags
    } else {
        vec![buck2_error::ErrorTag::Http]
    }
}

fn tags_from_send_error(error: &hyper_util::client::legacy::Error) -> Vec<ErrorTag> {
    let mut tags = Vec::new();
    if error.is_connect() {
        tags.push(ErrorTag::HttpConnection);
    }
    match find_tls_error(error) {
        Some(rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer)) => {
            tags.push(ErrorTag::CertUnknownIssuer);
        }
        // The server's answer to the certificate this client presented.
        Some(rustls::Error::AlertReceived(rustls::AlertDescription::CertificateExpired)) => {
            tags.push(ErrorTag::CertExpired);
        }
        _ => {}
    }
    tags
}

/// The TLS error that `error` was caused by, if any.
fn find_tls_error<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a rustls::Error> {
    if let Some(tls_error) = error.downcast_ref::<rustls::Error>() {
        return Some(tls_error);
    }
    // A TLS stream reports a `rustls` error wrapped in `io::Error`s, and `io::Error::source`
    // skips the error it wraps.
    let cause = match error.downcast_ref::<std::io::Error>() {
        Some(io_error) => io_error
            .get_ref()
            .map(|e| e as &(dyn std::error::Error + 'static)),
        None => error.source(),
    };
    find_tls_error(cause?)
}

#[derive(Debug, buck2_error::Error)]
#[buck2(tag = Http)]
pub enum HttpError {
    #[error("HTTP URI Error: URI {uri} is malformed: {source:?}")]
    InvalidUri {
        uri: String,
        #[source]
        source: http::uri::InvalidUri,
    },
    #[error("HTTP URI Error: URI parts {uri} is malformed: {source:?}")]
    InvalidUriParts {
        uri: String,
        #[source]
        source: http::uri::InvalidUriParts,
    },
    #[error("HTTP: Error building request")]
    BuildRequest(#[source] http::Error),
    #[error("HTTP: Error sending request to {uri}")]
    #[buck2(tier0, tags = tags_from_send_error(&source))]
    SendRequest {
        uri: String,
        #[source]
        source: hyper_util::client::legacy::Error,
    },
    #[error("HTTP {} Error ({status}) when querying URI: {uri}. Response text: {text}", http_error_label(*.status))]
    #[buck2(tags = tag_from_status(status))]
    Status {
        status: StatusCode,
        uri: String,
        text: String,
    },
    #[error("HTTP Error: Exceeded max redirects ({max_redirects}) while fetching URI: {uri}. ")]
    TooManyRedirects { uri: String, max_redirects: usize },
    #[error("HTTP: Error mutating request")]
    MutateRequest(#[source] buck2_error::Error),
    #[error("HTTP: Timed out while making request to URI: {uri} after {duration} seconds.")]
    #[buck2(tier0)]
    Timeout { uri: String, duration: u64 },
    #[error("While making request to {uri} via x2p")]
    X2P {
        uri: String,
        #[source]
        source: x2p::X2PAgentError,
    },
}

impl From<http::Error> for HttpError {
    fn from(err: http::Error) -> Self {
        Self::BuildRequest(err)
    }
}

impl From<buck2_error::Error> for HttpError {
    fn from(err: buck2_error::Error) -> Self {
        Self::MutateRequest(err)
    }
}
