use std::sync::Arc;
use std::time::Duration;

use opentelemetry_sdk::error::OTelSdkError;
use parking_lot::Mutex;

#[cfg(feature = "http")]
use crate::config::redacted_endpoint;

/// Why an export, or a [`crate::test`], did not go through: what a person
/// can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// Nothing listens there: the connection was refused.
    Refused,
    /// The TLS handshake failed: a certificate no root signed, a name it
    /// is not for, or TLS against a plain port.
    Tls,
    /// The collector refused the credentials: HTTP 401 or 403, or gRPC's
    /// unauthenticated or permission denied.
    Auth,
    /// No answer in time.
    Timeout,
    /// Something answered, but not as an OTLP collector does: a 404, a web
    /// page, or a gRPC server without the trace service.
    NotOtlp,
    Other,
}

/// One failed export: its kind, and what the transport said. `detail` is
/// made only of a status, a gRPC code or a transport error's chain: never
/// a response body, never a header, so it never carries a header's value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failed {
    pub(crate) kind: Failure,
    pub(crate) detail: String,
}

impl Failed {
    fn new(kind: Failure, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.kind {
            Failure::Refused => "connection refused",
            Failure::Tls => "TLS failed",
            Failure::Auth => "credentials refused",
            Failure::Timeout => "timed out",
            Failure::NotOtlp => "not an OTLP collector",
            Failure::Other => "failed",
        };
        write!(f, "{what}: {}", self.detail)
    }
}

/// What a signal's HTTP client met on its last request, which the HTTP
/// exporter hands on only as "network error" or a status line. Each
/// signal has its own; gRPC leaves it empty.
pub(crate) type LastFailure = Arc<Mutex<Option<Failed>>>;

/// A failed export, from what its client met or, failing that, from the
/// exporter's error.
pub(crate) fn of_export(error: &OTelSdkError, last: &LastFailure) -> Failed {
    last.lock().take().unwrap_or_else(|| of_sdk_text(error))
}

/// An export with no answer within `timeout`: what its client met on a
/// retry, if it met anything, says more.
pub(crate) fn of_timeout(last: &LastFailure, timeout: Duration) -> Failed {
    last.lock()
        .take()
        .unwrap_or_else(|| Failed::new(Failure::Timeout, format!("no answer within {timeout:?}")))
}

/// An HTTP answer: `None` for a collector's, which is a 2xx in protobuf.
/// No content type at all is taken as a collector's, not a web page's.
#[cfg(feature = "http")]
pub(crate) fn of_response(
    status: http::StatusCode,
    content_type: Option<&http::HeaderValue>,
) -> Option<Failed> {
    let detail = format!("HTTP {status}");
    let kind = match status.as_u16() {
        200..=299 => {
            let protobuf = content_type.is_none_or(|v| {
                v.to_str().is_ok_and(|v| {
                    v.starts_with("application/x-protobuf") || v.starts_with("application/protobuf")
                })
            });
            if protobuf {
                return None;
            }
            return Some(Failed::new(
                Failure::NotOtlp,
                format!("{detail}, not protobuf"),
            ));
        }
        300..=399 => {
            return Some(Failed::new(
                Failure::NotOtlp,
                format!("{detail}, a redirect, not followed"),
            ));
        }
        401 | 403 => Failure::Auth,
        404 | 405 | 415 => Failure::NotOtlp,
        408 | 504 => Failure::Timeout,
        _ => Failure::Other,
    };
    Some(Failed::new(kind, detail))
}

/// A request that got no answer, from the types in its error's chain:
/// reqwest's, the OS's, rustls's.
#[cfg(feature = "http")]
pub(crate) fn of_transport(error: &(dyn std::error::Error + 'static)) -> Failed {
    Failed::new(
        transport_kind(error).unwrap_or(Failure::Other),
        chain(error),
    )
}

#[cfg(feature = "http")]
fn transport_kind(error: &(dyn std::error::Error + 'static)) -> Option<Failure> {
    let mut connect = false;
    let mut next = Some(error);
    while let Some(e) = next {
        if e.is::<rustls::Error>() {
            return Some(Failure::Tls);
        }
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            // An io::Error's source skips the error it wraps: rustls's
            // handshake errors come wrapped in one.
            if io
                .get_ref()
                .is_some_and(|inner| inner.is::<rustls::Error>())
            {
                return Some(Failure::Tls);
            }
            match io.kind() {
                std::io::ErrorKind::ConnectionRefused => return Some(Failure::Refused),
                std::io::ErrorKind::TimedOut => return Some(Failure::Timeout),
                _ => {}
            }
        }
        if let Some(r) = e.downcast_ref::<reqwest::Error>() {
            if r.is_timeout() {
                return Some(Failure::Timeout);
            }
            connect |= r.is_connect();
        }
        next = e.source();
    }
    // Could not connect, and no deeper cause said why.
    connect.then_some(Failure::Refused)
}

/// A gRPC status code, and the transport chain under it.
#[cfg(feature = "grpc")]
fn of_grpc(code: tonic::Code, source: &str) -> Failed {
    use tonic::Code;
    let kind = match code {
        Code::Unauthenticated | Code::PermissionDenied => Failure::Auth,
        Code::DeadlineExceeded => Failure::Timeout,
        Code::Unimplemented | Code::NotFound => Failure::NotOtlp,
        Code::Unavailable => transport_words(source),
        _ => Failure::Other,
    };
    let detail = match source {
        "" => format!("gRPC {code:?}"),
        source => format!("gRPC {code:?}: {source}"),
    };
    Failed::new(kind, detail)
}

/// The exporter's error, read as text. Only here: opentelemetry-otlp's
/// gRPC exporter turns its `tonic::Status` into a string before anything
/// of ours sees it, "… export failed with gRPC code: <Code>: <source
/// chain>", without the status's message or metadata. Anything else it
/// says is only "failed".
fn of_sdk_text(error: &OTelSdkError) -> Failed {
    #[cfg(feature = "grpc")]
    if let OTelSdkError::InternalFailure(text) = error
        && let Some((_, rest)) = text.split_once("gRPC code: ")
    {
        let (name, source) = rest.split_once(": ").unwrap_or((rest, ""));
        if let Some(code) = (0..=16)
            .map(tonic::Code::from_i32)
            .find(|code| format!("{code:?}") == name)
        {
            return of_grpc(code, source);
        }
    }
    let _ = error;
    Failed::new(Failure::Other, "the exporter gave no cause")
}

/// What an unavailable gRPC channel's source chain says, which reaches us
/// only as text.
#[cfg(feature = "grpc")]
fn transport_words(source: &str) -> Failure {
    let lower = source.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    if has(&["connection refused"]) {
        Failure::Refused
    } else if has(&[
        "certificate",
        "tls",
        "handshake",
        "invalid peer",
        "corrupt message",
    ]) {
        Failure::Tls
    } else if has(&["timed out", "timeout"]) {
        Failure::Timeout
    } else {
        Failure::Other
    }
}

/// `error` and every error under it, as one line. reqwest's say the URL,
/// which carries any credentials the endpoint was given: those are
/// `***`.
#[cfg(feature = "http")]
fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = String::new();
    let mut next = Some(error);
    while let Some(e) = next {
        if !text.is_empty() {
            text.push_str(": ");
        }
        let said = e.to_string();
        match e
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::url)
        {
            Some(url) => {
                text.push_str(&said.replace(url.as_str(), &redacted_endpoint(url.as_str())))
            }
            None => text.push_str(&said),
        }
        next = e.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "http")]
    #[test]
    fn an_http_status_is_classified() {
        for (code, failure) in [
            (401, Failure::Auth),
            (404, Failure::NotOtlp),
            (503, Failure::Other),
            (307, Failure::NotOtlp),
        ] {
            let status = http::StatusCode::from_u16(code).unwrap();
            assert_eq!(
                of_response(status, None).map(|f| f.kind),
                Some(failure),
                "{code}"
            );
        }
    }

    #[cfg(feature = "http")]
    #[test]
    fn a_web_page_is_not_a_collector_s_answer() {
        let html = http::HeaderValue::from_static("text/html");
        let protobuf = http::HeaderValue::from_static("application/x-protobuf");
        assert_eq!(
            of_response(http::StatusCode::OK, Some(&html)).map(|f| f.kind),
            Some(Failure::NotOtlp)
        );
        assert_eq!(of_response(http::StatusCode::OK, Some(&protobuf)), None);
    }

    #[cfg(feature = "grpc")]
    #[test]
    fn the_grpc_exporter_s_words_are_classified() {
        for (text, failure) in [
            (
                "TonicTracesClient export failed with gRPC code: Unauthenticated",
                Failure::Auth,
            ),
            (
                "TonicTracesClient export failed with gRPC code: Unavailable: transport error: tcp connect error: Connection refused (os error 111)",
                Failure::Refused,
            ),
            (
                "TonicTracesClient export failed with gRPC code: Unavailable: invalid peer certificate: UnknownIssuer",
                Failure::Tls,
            ),
            ("something else", Failure::Other),
        ] {
            let error = OTelSdkError::InternalFailure(text.into());
            assert_eq!(of_sdk_text(&error).kind, failure, "{text}");
        }
    }

    /// An error with `source` under it, as hyper wraps the OS's.
    #[cfg(feature = "http")]
    #[derive(Debug)]
    struct Wrapped(Box<dyn std::error::Error + Send + Sync>);

    #[cfg(feature = "http")]
    impl std::fmt::Display for Wrapped {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("client error (Connect)")
        }
    }

    #[cfg(feature = "http")]
    impl std::error::Error for Wrapped {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(self.0.as_ref())
        }
    }

    #[cfg(feature = "http")]
    #[test]
    fn a_transport_error_is_classified_by_its_types() {
        use std::io::{Error, ErrorKind};
        let unknown_issuer =
            || rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer);
        for (error, failure) in [
            (
                Wrapped(Box::new(Error::from(ErrorKind::ConnectionRefused))),
                Failure::Refused,
            ),
            (
                Wrapped(Box::new(Error::new(
                    ErrorKind::InvalidData,
                    unknown_issuer(),
                ))),
                Failure::Tls,
            ),
            (Wrapped(Box::new(unknown_issuer())), Failure::Tls),
            (
                Wrapped(Box::new(Error::from(ErrorKind::TimedOut))),
                Failure::Timeout,
            ),
            (Wrapped("something else".into()), Failure::Other),
        ] {
            assert_eq!(of_transport(&error).kind, failure, "{error:?}");
        }
    }
}
