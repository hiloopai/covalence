//! Classification of S3 failures and decoding of provider error responses.

use std::{error::Error as StdError, io::ErrorKind};

use aws_credential_types::provider::error::CredentialsError;
use covalence_kv_object_store::{
    Error as AdapterError,
    object_store::client::{HttpError, HttpErrorKind},
};
use roxmltree::{Document, Node};

use crate::Error;

/// A refusal or service outage reported by S3 or its credential provider.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum FailureKind {
    /// The request lacks credentials or the service refused access.
    Denied,
    /// The service timed out, throttled the request or could not serve it.
    Unavailable,
}

impl FailureKind {
    /// Classify the first S3 error in a store error's source chain.
    ///
    /// Accepts S3 errors directly and errors returned by KV and CAS operations.
    /// Returns `None` for other failures, including ambiguous 404 responses.
    /// For a failed multipart upload, the upload's failure determines the kind.
    /// Retry decisions are independent of this classification.
    ///
    /// ```
    /// use covalence_kv_s3::{Error, FailureKind};
    /// let error = covalence_kv_trait::Error::from(Error::Status { status: 403, code: None });
    /// assert_eq!(FailureKind::of(&error), Some(FailureKind::Denied));
    /// ```
    pub fn of(mut error: &(dyn StdError + 'static)) -> Option<Self> {
        loop {
            if let Some(error) = error.downcast_ref::<Error>() {
                return Self::from_s3(error);
            }
            if let Some(AdapterError::Abort { cause, .. }) = error.downcast_ref::<AdapterError>() {
                error = cause.as_ref();
                continue;
            }
            if let Some(http) = error.downcast_ref::<HttpError>() {
                if http.kind() == HttpErrorKind::Timeout {
                    return Some(Self::Unavailable);
                }
                if std::iter::successors(http.source(), |&source| source.source())
                    .filter_map(|source| source.downcast_ref::<std::io::Error>())
                    .any(|source| unavailable_io(source.kind()))
                {
                    return Some(Self::Unavailable);
                }
            }
            error = error.source()?;
        }
    }

    fn from_s3(error: &Error) -> Option<Self> {
        match error {
            Error::Status { status, code } => match code.as_deref() {
                Some("InvalidObjectState" | "NoSuchBucket") => None,
                Some(
                    "AccessDenied"
                    | "InvalidAccessKeyId"
                    | "SignatureDoesNotMatch"
                    | "ExpiredToken"
                    | "InvalidToken"
                    | "TokenRefreshRequired",
                ) => Some(Self::Denied),
                Some("SlowDown" | "InternalError" | "ServiceUnavailable" | "RequestTimeout") => {
                    Some(Self::Unavailable)
                }
                _ => match status {
                    401 | 403 => Some(Self::Denied),
                    408 | 429 | 500 | 502 | 503 | 504 => Some(Self::Unavailable),
                    _ => None,
                },
            },
            Error::Credentials {
                source: CredentialsError::CredentialsNotLoaded(_),
            } => Some(Self::Denied),
            Error::Credentials {
                source: CredentialsError::ProviderTimedOut(_),
            } => Some(Self::Unavailable),
            Error::Http { source } => match source {
                ureq::Error::Timeout(_) => Some(Self::Unavailable),
                ureq::Error::Io(error) if unavailable_io(error.kind()) => Some(Self::Unavailable),
                _ => None,
            },
            Error::Transport { kind, io, .. } => {
                if *kind == crate::TransportKind::Timeout || io.is_some_and(unavailable_io) {
                    Some(Self::Unavailable)
                } else {
                    None
                }
            }
            Error::Abort { cause, .. } => Self::from_s3(cause),
            _ => None,
        }
    }
}

fn unavailable_io(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::UnexpectedEof
    )
}

pub(crate) fn xml(body: &[u8]) -> Option<Document<'_>> {
    Document::parse(str::from_utf8(body).ok()?).ok()
}

pub(crate) fn s3_element(node: Node<'_, '_>, name: &str) -> bool {
    node.has_tag_name(name)
        && matches!(
            node.tag_name().namespace(),
            None | Some("http://s3.amazonaws.com/doc/2006-03-01/")
        )
}

pub(crate) fn error_code(root: Node<'_, '_>) -> Option<String> {
    if !s3_element(root, "Error") {
        return None;
    }
    let mut codes = root.children().filter(|node| node.has_tag_name("Code"));
    let code = codes.next()?;
    if codes.next().is_some() || code.tag_name().namespace() != root.tag_name().namespace() {
        return None;
    }
    let mut content = code.children();
    let text = content.next()?;
    if text.is_text() && content.next().is_none() {
        text.text().map(str::to_owned)
    } else {
        None
    }
}

pub(crate) fn status_error(status: u16, body: &[u8]) -> Error {
    let code = xml(body).and_then(|doc| error_code(doc.root_element()));
    Error::Status { status, code }
}

/// Recognize an explicit missing-key response from its headers and error body.
pub(crate) fn object_failure(
    status: u16,
    headers: &ureq::http::HeaderMap,
    body: &[u8],
) -> Result<(), Error> {
    let mut codes = headers.get_all("x-amz-error-code").iter();
    let header = codes.next().map(|value| value.to_str());
    let code = if codes.next().is_some() {
        None
    } else if body.is_empty() {
        header.and_then(Result::ok).map(str::to_owned)
    } else {
        xml(body)
            .and_then(|doc| error_code(doc.root_element()))
            .filter(|code| header.is_none_or(|h| h.ok() == Some(code.as_str())))
    };
    if status == 404 && code.as_deref() == Some("NoSuchKey") {
        Ok(())
    } else {
        Err(Error::Status { status, code })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io, time::Duration};

    #[test]
    fn status_and_provider_codes() {
        use FailureKind::{Denied, Unavailable};
        for (status, code, kind) in [
            (401, None, Some(Denied)),
            (403, None, Some(Denied)),
            (400, Some("ExpiredToken"), Some(Denied)),
            (400, Some("InvalidToken"), Some(Denied)),
            (400, Some("TokenRefreshRequired"), Some(Denied)),
            (403, Some("InvalidObjectState"), None),
            (404, Some("NoSuchBucket"), None),
            (400, Some("BadDigest"), None),
            (501, Some("NotImplemented"), None),
            (429, None, Some(Unavailable)),
            (500, None, Some(Unavailable)),
            (502, None, Some(Unavailable)),
            (503, None, Some(Unavailable)),
            (504, None, Some(Unavailable)),
            (200, Some("SlowDown"), Some(Unavailable)),
        ] {
            let error = Error::Status {
                status,
                code: code.map(str::to_owned),
            };
            assert_eq!(FailureKind::of(&error), kind, "{error}");
        }
    }

    #[test]
    fn typed_transport_and_credential_failures() {
        for (source, kind) in [
            (ureq::Error::HostNotFound, None),
            (ureq::Error::ConnectionFailed, None),
            (
                ureq::Error::Timeout(ureq::Timeout::Global),
                Some(FailureKind::Unavailable),
            ),
            (ureq::Error::Io(ErrorKind::InvalidData.into()), None),
            (ureq::Error::Io(ErrorKind::TimedOut.into()), None),
            (ureq::Error::Io(ErrorKind::NotConnected.into()), None),
            (ureq::Error::Io(ErrorKind::NetworkUnreachable.into()), None),
            (ureq::Error::Io(ErrorKind::HostUnreachable.into()), None),
            (ureq::Error::BodyExceedsLimit(4), None),
            (ureq::Error::BadUri("bad".into()), None),
            (ureq::Error::InvalidProxyUrl, None),
        ] {
            assert_eq!(FailureKind::of(&Error::Http { source }), kind);
        }
        for kind in [
            ErrorKind::ConnectionRefused,
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::BrokenPipe,
            ErrorKind::UnexpectedEof,
        ] {
            let error = Error::Http {
                source: ureq::Error::Io(kind.into()),
            };
            assert_eq!(FailureKind::of(&error), Some(FailureKind::Unavailable));
        }
        for (source, kind) in [
            (
                CredentialsError::not_loaded_no_source(),
                Some(FailureKind::Denied),
            ),
            (
                CredentialsError::provider_timed_out(Duration::from_secs(1)),
                Some(FailureKind::Unavailable),
            ),
            (CredentialsError::invalid_configuration("bad profile"), None),
            (CredentialsError::provider_error("403"), None),
        ] {
            assert_eq!(FailureKind::of(&Error::Credentials { source }), kind);
        }
        let cleanup = || {
            Box::new(Error::Status {
                status: 403,
                code: None,
            })
        };
        for (cause, kind) in [
            (
                Error::Http {
                    source: ureq::Error::Io(ErrorKind::BrokenPipe.into()),
                },
                Some(FailureKind::Unavailable),
            ),
            (
                Error::Io {
                    source: io::Error::other("local reader failed"),
                },
                None,
            ),
        ] {
            let error = Error::Abort {
                upload_id: "id".into(),
                cause: Box::new(cause),
                source: cleanup(),
            };
            assert_eq!(FailureKind::of(&error), kind);
        }
    }
}
