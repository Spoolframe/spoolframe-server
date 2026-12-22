use std::time::Duration;

use bytes::Bytes;
use opentelemetry_http::{HttpClient, HttpError, Request, Response};

use crate::ConfigError;
use crate::failure::{self, LastFailure};

/// The HTTP exporter's client: reqwest's, keeping what kind of failure
/// its last request met in `last`, where the exporter hands on only a
/// status line or "network error".
#[derive(Debug)]
pub(crate) struct Classifying {
    client: reqwest::Client,
    last: LastFailure,
    on_page: OnPage,
}

impl Classifying {
    pub(crate) fn new(client: reqwest::Client, last: LastFailure, on_page: OnPage) -> Self {
        Self {
            client,
            last,
            on_page,
        }
    }
}

/// What the client does with a 2xx that is not protobuf (a web page),
/// which the exporter takes for an export that went through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnPage {
    /// Fail the request: for [`crate::test`], which sends once. The
    /// exporter turns any client error into "network error", which its
    /// retry policy retries.
    Fail,
    /// Hand the answer on as it is and only record the failure in `last`,
    /// for the export to report: a running export retries, and a server
    /// that answered 2xx took the batch, so a retry would only send it
    /// again.
    Record,
}

/// A build's client, which its signals share. It follows no redirect:
/// OTLP has no use for one, and reqwest keeps custom headers (an API key
/// in `x-honeycomb-team`, `dd-api-key`) on a redirect to another host,
/// stripping only `Authorization` and cookies. A 3xx is a failure.
pub(crate) fn client(timeout: Duration) -> Result<reqwest::Client, ConfigError> {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| ConfigError::new(format!("cannot make an HTTP client: {e}")))
}

/// A 2xx that is not a collector's answer: a web server's page. Failed
/// here under [`OnPage::Fail`], as the exporter would take it for an
/// export that went through.
#[derive(Debug)]
struct NotOtlp;

impl std::fmt::Display for NotOtlp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the answer was not OTLP")
    }
}

impl std::error::Error for NotOtlp {}

/// The most of a collector's answer read, as opentelemetry-http's own
/// reqwest client reads.
const MAX_BODY: usize = 4 * 1024 * 1024;

#[async_trait::async_trait]
impl HttpClient for Classifying {
    /// As opentelemetry-http's reqwest client sends, but with the answer's
    /// head classified before its body is read: a web page's body is never
    /// read, so one that breaks off cannot fail, and retry, an export the
    /// server took (review 2026-12, the P2-1 follow-up).
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let sent = self.send(request).await;
        if let Err(e) = &sent {
            *self.last.lock() = Some(failure::of_transport(e.as_ref()));
        }
        sent?.ok_or_else(|| Box::new(NotOtlp) as HttpError)
    }
}

impl Classifying {
    /// The answer, `None` for a web page under [`OnPage::Fail`]; `Err`
    /// only for what met no answer, or broke off in a collector's.
    async fn send(&self, request: Request<Bytes>) -> Result<Option<Response<Bytes>>, HttpError> {
        let mut response = self.client.execute(request.try_into()?).await?;
        let status = response.status();
        let headers = std::mem::take(response.headers_mut());
        let failed = failure::of_response(status, headers.get(http::header::CONTENT_TYPE));
        let page = status.is_success() && failed.is_some();
        *self.last.lock() = failed;
        let body = if page {
            match self.on_page {
                OnPage::Fail => return Ok(None),
                OnPage::Record => Bytes::new(),
            }
        } else {
            let mut body = bytes::BytesMut::new();
            while let Some(chunk) = response.chunk().await? {
                if body.len() + chunk.len() > MAX_BODY {
                    return Err(Box::new(opentelemetry_http::ResponseBodyTooLarge::new()));
                }
                body.extend_from_slice(&chunk);
            }
            body.freeze()
        };
        let mut answer = Response::builder().status(status).body(body)?;
        *answer.headers_mut() = headers;
        Ok(Some(answer))
    }
}
