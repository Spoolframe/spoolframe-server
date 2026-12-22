use std::borrow::Cow;
use std::time::Duration;

/// How OTLP reaches the collector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// OTLP over HTTP with protobuf bodies, usually on port 4318:
    /// `<endpoint>/v1/traces`, `/v1/metrics` and `/v1/logs`
    /// ([`signal_url`]).
    Http,
    /// OTLP over gRPC, usually on port 4317.
    #[cfg(feature = "grpc")]
    Grpc,
}

/// Which traces are recorded.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Sampling {
    /// A span with a parent is sampled as its parent is; a root always.
    #[default]
    ParentBasedAlwaysOn,
    /// A span with a parent is sampled as its parent is; this share of
    /// roots, by trace id, `0.0..=1.0`.
    ParentBasedRatio(f64),
}

/// What to export to.
#[derive(Clone, PartialEq)]
pub struct Config {
    pub endpoint: String,
    pub protocol: Protocol,
    /// Sent with every export: an API key, a tenant. Never logged.
    pub headers: Vec<(String, String)>,
    pub traces: bool,
    pub metrics: bool,
    pub logs: bool,
    pub sampling: Sampling,
}

impl Config {
    /// The endpoint as it may be printed: [`redacted_endpoint`].
    pub fn endpoint_redacted(&self) -> Cow<'_, str> {
        redacted_endpoint(&self.endpoint)
    }
}

/// `endpoint` as it may be printed: any credentials in it
/// (`https://user:token@host/`) as `***`, the rest as given. A log line,
/// an error and the export's status show this, never the endpoint itself.
///
/// Everything between the scheme's `://` (or the start, without one) and
/// the last `@` is taken for credentials, whatever a URL parser would
/// make of it: a password with an unescaped `/`, `?` or `#`
/// (`https://user:pa/ss@host`) parses, if at all, with the `@` in the
/// path, and a token without a colon (`https://tok/en@host`) as the host
/// `tok`. A path with an `@` of its own is cut short too, which shows
/// less than it could but never a credential.
pub fn redacted_endpoint(endpoint: &str) -> Cow<'_, str> {
    let start = endpoint.find("://").map_or(0, |i| i + 3);
    match endpoint[start..].rfind('@') {
        Some(at) => Cow::Owned(format!(
            "{}***{}",
            &endpoint[..start],
            &endpoint[start + at..]
        )),
        None => Cow::Borrowed(endpoint),
    }
}

/// With each header's name and not its value, which may be a key, and the
/// endpoint without its credentials.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            endpoint,
            protocol,
            headers,
            traces,
            metrics,
            logs,
            sampling,
        } = self;
        f.debug_struct("Config")
            .field("endpoint", &redacted_endpoint(endpoint))
            .field("protocol", protocol)
            .field(
                "headers",
                &headers.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            )
            .field("traces", traces)
            .field("metrics", metrics)
            .field("logs", logs)
            .field("sampling", sampling)
            .finish()
    }
}

/// One kind of telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Traces = 0,
    Metrics = 1,
    Logs = 2,
}

impl Signal {
    pub const ALL: [Signal; 3] = [Signal::Traces, Signal::Metrics, Signal::Logs];

    pub fn as_str(self) -> &'static str {
        match self {
            Signal::Traces => "traces",
            Signal::Metrics => "metrics",
            Signal::Logs => "logs",
        }
    }
}

/// Why a [`Config`] cannot be exported to. Never quotes a header's value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(String);

impl ConfigError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

/// The endpoint as a URL: http or https, with a host.
fn endpoint_url(endpoint: &str) -> Result<url::Url, ConfigError> {
    let shown = redacted_endpoint(endpoint);
    let url = url::Url::parse(endpoint.trim())
        .map_err(|e| ConfigError::new(format!("{shown:?} is not a URL: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        return Err(ConfigError::new(format!("{shown:?} is not an http(s) URL")));
    }
    Ok(url)
}

/// Where OTLP over HTTP sends `signal`. A base (no path, `/`, or a prefix
/// of the collector's own) gets `/v1/<signal>` appended; a path that
/// already ends in `/v1/traces`, `/v1/metrics` or `/v1/logs` gets that
/// last segment replaced by this signal's, never doubled.
pub fn signal_url(endpoint: &str, signal: Signal) -> Result<String, ConfigError> {
    Ok(signal_url_of(endpoint_url(endpoint)?, signal))
}

/// [`signal_url`] of an endpoint already checked.
pub(crate) fn signal_url_of(mut url: url::Url, signal: Signal) -> String {
    let path = url.path().trim_end_matches('/');
    let base = match path.rsplit_once('/') {
        Some((head, last))
            if head.ends_with("/v1") && Signal::ALL.iter().any(|s| s.as_str() == last) =>
        {
            head.strip_suffix("/v1").unwrap_or(head)
        }
        _ => path,
    };
    let path = format!("{base}/v1/{}", signal.as_str());
    url.set_path(&path);
    url.into()
}

/// A config's endpoint and headers, checked, as its protocol sends them.
pub(crate) enum Wire {
    #[cfg(feature = "http")]
    Http {
        endpoint: url::Url,
        headers: std::collections::HashMap<String, String>,
    },
    #[cfg(feature = "grpc")]
    Grpc {
        /// As given, without a trailing `/`.
        endpoint: String,
        metadata: tonic::metadata::MetadataMap,
    },
}

/// Without the headers: their values are never printed.
impl std::fmt::Debug for Wire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wire").finish_non_exhaustive()
    }
}

impl Config {
    /// Everything checked that can be before an exporter is built: the
    /// sampling ratio, the endpoint, each header, and that this build
    /// has the protocol. What it returns is all an exporter needs.
    pub(crate) fn check(&self) -> Result<Wire, ConfigError> {
        if let Sampling::ParentBasedRatio(ratio) = self.sampling
            && !(0.0..=1.0).contains(&ratio)
        {
            return Err(ConfigError::new(format!(
                "a sampling ratio of {ratio} is not within 0 and 1"
            )));
        }
        let endpoint = endpoint_url(&self.endpoint)?;
        let headers = self.header_map()?;
        match self.protocol {
            #[cfg(feature = "http")]
            Protocol::Http => Ok(Wire::Http {
                endpoint,
                // Each value was a `String`, so its bytes are UTF-8.
                headers: headers
                    .iter()
                    .map(|(k, v)| {
                        let value = String::from_utf8_lossy(v.as_bytes()).into_owned();
                        (k.as_str().to_owned(), value)
                    })
                    .collect(),
            }),
            #[cfg(not(feature = "http"))]
            Protocol::Http => Err(ConfigError::new(
                "this build has no OTLP over HTTP: spoolframe-telemetry's `http` feature is off",
            )),
            #[cfg(feature = "grpc")]
            Protocol::Grpc => {
                // tonic takes a `-bin` name's value as base64 binary.
                if let Some(name) = headers.keys().find(|k| k.as_str().ends_with("-bin")) {
                    return Err(ConfigError::new(format!(
                        "{:?} is not a header gRPC sends as text",
                        name.as_str()
                    )));
                }
                Ok(Wire::Grpc {
                    endpoint: endpoint.as_str().trim_end_matches('/').to_owned(),
                    metadata: tonic::metadata::MetadataMap::from_headers(headers),
                })
            }
        }
    }

    /// The headers, each checked. A name given twice keeps its last value,
    /// over HTTP and gRPC alike.
    fn header_map(&self) -> Result<http::HeaderMap, ConfigError> {
        let mut map = http::HeaderMap::with_capacity(self.headers.len());
        for (name, value) in &self.headers {
            let key = http::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| ConfigError::new(format!("{name:?} is not a header name")))?;
            let value = http::HeaderValue::from_str(value).map_err(|_| {
                ConfigError::new(format!(
                    "the value of header {name:?} is not one a header can carry"
                ))
            })?;
            map.insert(key, value);
        }
        Ok(map)
    }

    pub(crate) fn sampler(&self) -> opentelemetry_sdk::trace::Sampler {
        use opentelemetry_sdk::trace::Sampler;
        let root = match self.sampling {
            Sampling::ParentBasedAlwaysOn => Sampler::AlwaysOn,
            Sampling::ParentBasedRatio(ratio) => Sampler::TraceIdRatioBased(ratio),
        };
        Sampler::ParentBased(Box::new(root))
    }
}

/// How long and how much: the defaults for a program, shortened in tests.
#[derive(Debug, Clone, Copy)]
pub struct Timings {
    /// Records each queue holds before new ones are dropped.
    pub queue: usize,
    /// The most records one export carries.
    pub batch: usize,
    /// How long records wait for a batch to fill.
    pub flush_every: Duration,
    /// How often metrics are read and exported.
    pub metrics_every: Duration,
    /// How long one export may take.
    pub export_timeout: Duration,
    /// The least time between two warnings of failed exports.
    pub warn_every: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            queue: 2048,
            batch: 512,
            flush_every: Duration::from_secs(5),
            metrics_every: Duration::from_secs(30),
            export_timeout: Duration::from_secs(10),
            warn_every: Duration::from_secs(60),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(endpoint: &str, signal: Signal) -> String {
        signal_url(endpoint, signal).unwrap()
    }

    #[test]
    fn a_base_gets_the_signal_s_path() {
        assert_eq!(
            url("http://alloy:4318", Signal::Traces),
            "http://alloy:4318/v1/traces"
        );
    }

    #[test]
    fn a_base_with_a_slash_gets_the_signal_s_path_once() {
        assert_eq!(
            url("http://alloy:4318/", Signal::Logs),
            "http://alloy:4318/v1/logs"
        );
    }

    #[test]
    fn a_custom_prefix_is_kept() {
        assert_eq!(
            url("https://grafana.example/otlp/", Signal::Metrics),
            "https://grafana.example/otlp/v1/metrics"
        );
    }

    #[test]
    fn a_signal_s_path_becomes_this_signal_s() {
        assert_eq!(
            url("http://alloy:4318/otlp/v1/traces", Signal::Metrics),
            "http://alloy:4318/otlp/v1/metrics"
        );
    }

    #[test]
    fn a_signal_s_own_path_is_never_doubled() {
        assert_eq!(
            url("http://alloy:4318/v1/traces/", Signal::Traces),
            "http://alloy:4318/v1/traces"
        );
    }

    #[test]
    fn a_v1_that_is_not_a_signal_s_is_a_prefix() {
        assert_eq!(
            url("http://alloy:4318/v1/other", Signal::Logs),
            "http://alloy:4318/v1/other/v1/logs"
        );
    }

    #[test]
    fn what_is_not_an_http_url_is_refused() {
        for endpoint in ["alloy:4318", "ftp://alloy", "not a url", ""] {
            assert!(
                signal_url(endpoint, Signal::Traces).is_err(),
                "{endpoint:?}"
            );
        }
    }

    fn config() -> Config {
        Config {
            endpoint: "http://alloy:4318".into(),
            protocol: Protocol::Http,
            headers: vec![("x-scope-orgid".into(), "home".into())],
            traces: true,
            metrics: true,
            logs: true,
            sampling: Sampling::default(),
        }
    }

    #[test]
    fn a_header_value_is_never_in_the_error() {
        let error = Config {
            headers: vec![("authorization".into(), "Bearer s3cret\n".into())],
            ..config()
        }
        .check()
        .unwrap_err();
        assert!(!error.to_string().contains("s3cret"), "{error}");
    }

    #[test]
    fn credentials_in_the_endpoint_are_never_printed() {
        for (endpoint, shown) in [
            (
                "https://grafana:s3cret@otlp.example/otlp",
                "https://***@otlp.example/otlp",
            ),
            ("http://s3cret@alloy:4318/", "http://***@alloy:4318/"),
            ("http://alloy:4318", "http://alloy:4318"),
            // Not URLs, so as given but for what stands before the `@`.
            ("http://user:s3cret@al loy/x", "http://***@al loy/x"),
            ("user:s3cret@alloy", "***@alloy"),
            // An unescaped `/` in the password: no URL, or one with the
            // `@` in its path.
            ("https://user:s3/cret@alloy/x", "https://***@alloy/x"),
            ("https://user:s3?cret@alloy/x", "https://***@alloy/x"),
            // A token without a colon, which a URL takes for the host.
            ("https://s3cr/et@alloy/x", "https://***@alloy/x"),
        ] {
            let config = Config {
                endpoint: endpoint.into(),
                ..config()
            };
            assert_eq!(config.endpoint_redacted(), shown);
            let debug = format!("{config:?}");
            assert!(!debug.contains("s3cret"), "{debug}");
        }
        for endpoint in [
            "ftp://user:s3cret@alloy/",
            "http://user:s3cret@al loy/",
            "http:user:s3cret@[",
            "https://user:s3/cret@[",
        ] {
            let error = Config {
                endpoint: endpoint.into(),
                ..config()
            }
            .check()
            .unwrap_err();
            assert!(!error.to_string().contains("s3cret"), "{error}");
        }
    }

    #[test]
    fn a_ratio_outside_0_and_1_is_refused() {
        for ratio in [1.5, -0.1, f64::NAN] {
            let checked = Config {
                sampling: Sampling::ParentBasedRatio(ratio),
                ..config()
            }
            .check();
            assert!(checked.is_err(), "{ratio}");
        }
        assert!(
            Config {
                sampling: Sampling::ParentBasedRatio(0.25),
                ..config()
            }
            .check()
            .is_ok()
        );
    }
}
