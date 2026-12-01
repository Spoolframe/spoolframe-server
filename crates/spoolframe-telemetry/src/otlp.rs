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
    retry: RetryPolicy,
}

#[cfg(feature = "grpc")]
pub(crate) struct Grpc {
    endpoint: String,
    metadata: tonic::metadata::MetadataMap,
    timeout: Duration,
    retry: RetryPolicy,
}

// `last` is for the HTTP client; a gRPC-only build has none.
#[cfg_attr(not(feature = "http"), allow(unused_variables))]
impl Transport {
    /// Each export takes `timeout` at most, `retry` included.
    pub(crate) fn new(
        wire: Wire,
        timeout: Duration,
        retry: RetryPolicy,
    ) -> Result<Self, ConfigError> {
        Ok(match wire {
            #[cfg(feature = "http")]
            Wire::Http { endpoint, headers } => Self::Http(Http {
                endpoint,
                headers,
                client: crate::http_client::client(timeout)?,
                timeout,
                retry,
            }),
            #[cfg(feature = "grpc")]
            Wire::Grpc { endpoint, metadata } => Self::Grpc(Grpc {
                endpoint,
                metadata,
                timeout,
                retry,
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
        built.map_err(build_error)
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
        built.map_err(build_error)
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
        built.map_err(build_error)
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
            .with_retry_policy(self.retry.clone())
            .with_http_client(crate::http_client::Classifying::new(
                self.client.clone(),
                last.clone(),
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
            .with_retry_policy(self.retry.clone());
        if self.endpoint.starts_with("https:") {
            builder.with_tls_config(tonic::transport::ClientTlsConfig::new().with_webpki_roots())
        } else {
            builder
        }
    }
}

fn build_error(error: opentelemetry_otlp::ExporterBuildError) -> ConfigError {
    ConfigError::new(error.to_string())
}
