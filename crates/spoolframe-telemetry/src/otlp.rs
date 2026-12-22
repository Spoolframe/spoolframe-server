//! The OTLP exporters of a checked config: built the same way for a
//! running export and for [`crate::test`].

use std::time::Duration;

use opentelemetry_otlp::{RetryPolicy, WithExportConfig};

use crate::ConfigError;
use crate::config::Wire;
use crate::failure::LastFailure;
#[cfg(feature = "http")]
use crate::{Signal, config::signal_url_of};

/// Where and how a build's exporters send.
pub(crate) enum Transport {
    #[cfg(feature = "http")]
    Http(Http),
    #[cfg(feature = "grpc")]
    Grpc(Grpc),
}

#[cfg(feature = "http")]
pub(crate) struct Http {
    endpoint: url::Url,
    headers: std::collections::HashMap<String, String>,
    /// The build's one client, cloned into each signal's exporter.
    client: reqwest::Client,
    timeout: Duration,
    sending: Sending,
}

#[cfg(feature = "grpc")]
pub(crate) struct Grpc {
    endpoint: String,
    metadata: tonic::metadata::MetadataMap,
    timeout: Duration,
    sending: Sending,
}

/// How a build's exporters send a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sending {
    /// Retried as opentelemetry-otlp's default policy says, within the
    /// timeout: a running export.
    Retried,
    /// Once: [`crate::test`], whose answer a person waits for. A retry of
    /// a refused connection would only turn it into a timeout.
    Once,
}

impl Sending {
    fn policy(self) -> RetryPolicy {
        match self {
            Self::Retried => RetryPolicy::default(),
            Self::Once => RetryPolicy::disabled(),
        }
    }

    /// A web page's 2xx fails only a request sent once. The exporter
    /// takes any client error for a network error and retries it, and a
    /// server that answered 2xx took the batch: a retried export only
    /// records it, or the batch goes out again (review 2026-12 P2-1).
    #[cfg(feature = "http")]
    fn on_page(self) -> crate::http_client::OnPage {
        match self {
            Self::Retried => crate::http_client::OnPage::Record,
            Self::Once => crate::http_client::OnPage::Fail,
        }
    }
}

// `last` is for the HTTP client; a gRPC-only build has none.
#[cfg_attr(not(feature = "http"), allow(unused_variables))]
impl Transport {
    /// Each export takes `timeout` at most, retries included.
    pub(crate) fn new(
        wire: Wire,
        timeout: Duration,
        sending: Sending,
    ) -> Result<Self, ConfigError> {
        Ok(match wire {
            #[cfg(feature = "http")]
            Wire::Http { endpoint, headers } => Self::Http(Http {
                endpoint,
                headers,
                client: crate::http_client::client(timeout)?,
                timeout,
                sending,
            }),
            #[cfg(feature = "grpc")]
            Wire::Grpc { endpoint, metadata } => Self::Grpc(Grpc {
                endpoint,
                metadata,
                timeout,
                sending,
            }),
        })
    }

    /// The span exporter; its HTTP client says what it meets in `last`.
    pub(crate) fn spans(
        &self,
        last: &LastFailure,
    ) -> Result<opentelemetry_otlp::SpanExporter, ConfigError> {
        let builder = opentelemetry_otlp::SpanExporter::builder();
        let built = match self {
            #[cfg(feature = "http")]
            Self::Http(t) => t.set(builder.with_http(), Signal::Traces, last).build(),
            #[cfg(feature = "grpc")]
            Self::Grpc(t) => t.set(builder.with_tonic()).build(),
        };
        built.map_err(|e| self.build_error(&e))
    }

    /// The log exporter; its HTTP client says what it meets in `last`.
    pub(crate) fn logs(
        &self,
        last: &LastFailure,
    ) -> Result<opentelemetry_otlp::LogExporter, ConfigError> {
        let builder = opentelemetry_otlp::LogExporter::builder();
        let built = match self {
            #[cfg(feature = "http")]
            Self::Http(t) => t.set(builder.with_http(), Signal::Logs, last).build(),
            #[cfg(feature = "grpc")]
            Self::Grpc(t) => t.set(builder.with_tonic()).build(),
        };
        built.map_err(|e| self.build_error(&e))
    }

    /// The metric exporter; its HTTP client says what it meets in `last`.
    pub(crate) fn metrics(
        &self,
        last: &LastFailure,
    ) -> Result<opentelemetry_otlp::MetricExporter, ConfigError> {
        let builder = opentelemetry_otlp::MetricExporter::builder();
        let built = match self {
            #[cfg(feature = "http")]
            Self::Http(t) => t.set(builder.with_http(), Signal::Metrics, last).build(),
            #[cfg(feature = "grpc")]
            Self::Grpc(t) => t.set(builder.with_tonic()).build(),
        };
        built.map_err(|e| self.build_error(&e))
    }
}

#[cfg(feature = "http")]
impl Http {
    /// `builder`, set up for `signal`'s path.
    fn set<B>(&self, builder: B, signal: Signal, last: &LastFailure) -> B
    where
        B: WithExportConfig + opentelemetry_otlp::WithHttpConfig,
    {
        builder
            .with_endpoint(signal_url_of(self.endpoint.clone(), signal))
            .with_timeout(self.timeout)
            .with_headers(self.headers.clone())
            .with_retry_policy(self.sending.policy())
            .with_http_client(crate::http_client::Classifying::new(
                self.client.clone(),
                last.clone(),
                self.sending.on_page(),
            ))
    }
}

#[cfg(feature = "grpc")]
impl Grpc {
    /// `builder`, set up. Over https with webpki's roots: tonic's default
    /// has none, so it would refuse every certificate.
    fn set<B>(&self, builder: B) -> B
    where
        B: WithExportConfig + opentelemetry_otlp::WithTonicConfig,
    {
        let builder = builder
            .with_endpoint(self.endpoint.clone())
            .with_timeout(self.timeout)
            .with_metadata(self.metadata.clone())
            .with_retry_policy(self.sending.policy());
        if self.endpoint.starts_with("https:") {
            builder.with_tls_config(tonic::transport::ClientTlsConfig::new().with_webpki_roots())
        } else {
            builder
        }
    }
}

impl Transport {
    /// The endpoint as given to the exporter.
    fn endpoint(&self) -> &str {
        match self {
            #[cfg(feature = "http")]
            Self::Http(t) => t.endpoint.as_str(),
            #[cfg(feature = "grpc")]
            Self::Grpc(t) => &t.endpoint,
        }
    }

    /// The exporter's error, which may quote the URL it was given whole,
    /// credentials and all: those as `***`.
    fn build_error(&self, error: &opentelemetry_otlp::ExporterBuildError) -> ConfigError {
        ConfigError::new(without_credentials(&error.to_string(), self.endpoint()))
    }
}

/// `text` with the credentials of `endpoint`, a URL as url serializes it
/// (as everything handed to the exporter is), as `***`.
fn without_credentials(text: &str, endpoint: &str) -> String {
    let Ok(url) = url::Url::parse(endpoint) else {
        return text.to_owned();
    };
    let userinfo = match (url.username(), url.password()) {
        ("", None) => return text.to_owned(),
        (user, Some(password)) => format!("{user}:{password}@"),
        (user, None) => format!("{user}@"),
    };
    text.replace(&userinfo, "***@")
}

#[cfg(all(test, feature = "http"))]
mod tests {
    use super::*;
    use crate::{Config, Protocol, Sampling};

    /// A path too long for an `http::Uri` passes the URL check and fails
    /// the exporter's build, whose error quotes the URL.
    #[test]
    fn a_build_error_never_says_the_endpoint_s_credentials() {
        let config = Config {
            endpoint: format!("http://grafana:s3cret@alloy:4318/{}", "a".repeat(70_000)),
            protocol: Protocol::Http,
            headers: Vec::new(),
            traces: true,
            metrics: false,
            logs: false,
            sampling: Sampling::default(),
        };
        let transport = Transport::new(
            config.check().unwrap(),
            Duration::from_secs(1),
            Sending::Once,
        )
        .unwrap();
        let error = transport
            .spans(&LastFailure::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("***@alloy"), "{}", &error[..200]);
        assert!(!error.contains("s3cret"), "{}", &error[..200]);
    }
}
