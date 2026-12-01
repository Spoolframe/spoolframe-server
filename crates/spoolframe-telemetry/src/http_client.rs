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
}

impl Classifying {
    pub(crate) fn new(client: reqwest::Client, last: LastFailure) -> Self {
        Self { client, last }
    }
}

/// A build's client, which its signals share.
pub(crate) fn client(timeout: Duration) -> Result<reqwest::Client, ConfigError> {
    reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| ConfigError::new(format!("cannot make an HTTP client: {e}")))
}

/// A 2xx that is not a collector's answer: a web server's page. Failed
/// here, as the exporter would take it for an export that went through.
#[derive(Debug)]
struct NotOtlp;

impl std::fmt::Display for NotOtlp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the answer was not OTLP")
    }
}

impl std::error::Error for NotOtlp {}

#[async_trait::async_trait]
impl HttpClient for Classifying {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        match HttpClient::send_bytes(&self.client, request).await {
            Ok(response) => {
                let failed = failure::of_response(
                    response.status(),
                    response.headers().get(http::header::CONTENT_TYPE),
                );
                let page = response.status().is_success() && failed.is_some();
                *self.last.lock() = failed;
                if page {
                    return Err(Box::new(NotOtlp));
                }
                Ok(response)
            }
            Err(e) => {
                *self.last.lock() = Some(failure::of_transport(e.as_ref()));
                Err(e)
            }
        }
    }
}
