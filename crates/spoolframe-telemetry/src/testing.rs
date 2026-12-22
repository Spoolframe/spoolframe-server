//! Stand-in OTLP collectors on loopback, for tests: one over HTTP/protobuf,
//! one over gRPC (traces only, with the `grpc` feature), and one that takes
//! connections and never answers. Nothing here reaches a real collector.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value;
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::Span;
use parking_lot::Mutex;
use prost::Message as _;

/// What a stand-in collector was sent, and how it answers.
#[derive(Debug, Default, Clone)]
struct Received {
    traces: Arc<Mutex<Vec<ExportTraceServiceRequest>>>,
    metrics: Arc<Mutex<Vec<ExportMetricsServiceRequest>>>,
    logs: Arc<Mutex<Vec<ExportLogsServiceRequest>>>,
    requests: Arc<AtomicUsize>,
    /// The HTTP status it answers with; 0 for a collector's own.
    status: Arc<AtomicU16>,
}

impl Received {
    /// Counts a request; `Some` answer when one was asked for.
    fn answer(&self) -> Option<u16> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        match self.status.load(Ordering::Relaxed) {
            0 => None,
            code => Some(code),
        }
    }
}

fn protobuf_ok() -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "application/x-protobuf")],
        Vec::<u8>::new(),
    )
        .into_response()
}

fn status(code: u16) -> Response {
    let code = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let page = "<html><body>not a collector</body></html>";
    (
        code,
        [(axum::http::header::CONTENT_TYPE, "text/html")],
        page,
    )
        .into_response()
}

/// A stand-in collector on loopback.
#[derive(Debug, Clone)]
pub struct Collector {
    addr: SocketAddr,
    received: Received,
}

impl Collector {
    /// OTLP over HTTP with protobuf bodies.
    pub async fn http() -> Self {
        let received = Received::default();
        let app = axum::Router::new()
            .route(
                "/v1/traces",
                post(|State(r): State<Received>, body: Bytes| async move {
                    if let Some(code) = r.answer() {
                        return status(code);
                    }
                    r.traces
                        .lock()
                        .push(ExportTraceServiceRequest::decode(body).expect("a trace export"));
                    protobuf_ok()
                }),
            )
            .route(
                "/v1/metrics",
                post(|State(r): State<Received>, body: Bytes| async move {
                    if let Some(code) = r.answer() {
                        return status(code);
                    }
                    r.metrics
                        .lock()
                        .push(ExportMetricsServiceRequest::decode(body).expect("a metrics export"));
                    protobuf_ok()
                }),
            )
            .route(
                "/v1/logs",
                post(|State(r): State<Received>, body: Bytes| async move {
                    if let Some(code) = r.answer() {
                        return status(code);
                    }
                    r.logs
                        .lock()
                        .push(ExportLogsServiceRequest::decode(body).expect("a logs export"));
                    protobuf_ok()
                }),
            )
            .with_state(received.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port");
        let addr = listener.local_addr().expect("its address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self { addr, received }
    }

    /// OTLP over gRPC, for traces.
    #[cfg(feature = "grpc")]
    pub async fn grpc() -> Self {
        use opentelemetry_proto::tonic::collector::trace::v1::trace_service_server::TraceServiceServer;

        let received = Received::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port");
        let addr = listener.local_addr().expect("its address");
        let service = TraceServiceServer::new(Traces(received.clone()));
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener))
                .await
        });
        Self { addr, received }
    }

    /// A web server that answers every request with a 307 to the same
    /// path on `to`: a redirect to another host (another port, to
    /// reqwest).
    pub async fn redirecting(to: &Collector) -> Self {
        let received = Received::default();
        let target = to.endpoint();
        let app = axum::Router::new()
            .fallback(move |State(r): State<Received>, uri: axum::http::Uri| {
                let to = format!("{target}{}", uri.path());
                async move {
                    r.requests.fetch_add(1, Ordering::Relaxed);
                    axum::response::Redirect::temporary(&to)
                }
            })
            .with_state(received.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port");
        let addr = listener.local_addr().expect("its address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self { addr, received }
    }

    /// A web server whose page breaks off: each request gets a 200
    /// `text/html` head promising more body than it sends, and the
    /// connection closed. Each connection counts as a request.
    pub async fn broken_page() -> Self {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let received = Received::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port");
        let addr = listener.local_addr().expect("its address");
        let requests = received.requests.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                requests.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    // The whole request first, so closing does not reset it.
                    let mut request = Vec::new();
                    let mut buf = [0u8; 8192];
                    while !whole_request(&request) {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&buf[..n]),
                        }
                    }
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: 1000\r\n\r\n<html>";
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self { addr, received }
    }

    /// One that takes connections and never answers. Each connection
    /// counts as a request.
    pub async fn silent() -> Self {
        let received = Received::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port");
        let addr = listener.local_addr().expect("its address");
        let requests = received.requests.clone();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                requests.fetch_add(1, Ordering::Relaxed);
                held.push(socket);
            }
        });
        Self { addr, received }
    }

    /// Its base URL, `http://127.0.0.1:<port>`.
    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Every span it was sent, in the order it got them.
    pub fn spans(&self) -> Vec<Span> {
        self.received
            .traces
            .lock()
            .iter()
            .flat_map(|r| &r.resource_spans)
            .flat_map(|r| &r.scope_spans)
            .flat_map(|s| &s.spans)
            .cloned()
            .collect()
    }

    /// The resource's string attributes, sorted, from the first export
    /// that carried one: traces, then logs, then metrics.
    pub fn resource(&self) -> Vec<(String, String)> {
        let traces = self.received.traces.lock();
        let logs = self.received.logs.lock();
        let metrics = self.received.metrics.lock();
        let first = traces
            .iter()
            .flat_map(|r| &r.resource_spans)
            .find_map(|r| r.resource.as_ref())
            .or_else(|| {
                logs.iter()
                    .flat_map(|r| &r.resource_logs)
                    .find_map(|r| r.resource.as_ref())
            })
            .or_else(|| {
                metrics
                    .iter()
                    .flat_map(|r| &r.resource_metrics)
                    .find_map(|r| r.resource.as_ref())
            });
        first.map(attributes).unwrap_or_default()
    }

    /// The trace exports it took.
    pub fn traces(&self) -> Vec<ExportTraceServiceRequest> {
        self.received.traces.lock().clone()
    }

    /// The log exports it took.
    pub fn logs(&self) -> Vec<ExportLogsServiceRequest> {
        self.received.logs.lock().clone()
    }

    /// The metric exports it took.
    pub fn metrics(&self) -> Vec<ExportMetricsServiceRequest> {
        self.received.metrics.lock().clone()
    }

    /// Requests it was sent, answered or not (a silent one's connections).
    pub fn requests(&self) -> usize {
        self.received.requests.load(Ordering::Relaxed)
    }

    /// Answer every request with HTTP status `code` from now on, and an
    /// HTML page; 200 for a web server's page, not a collector's answer.
    /// gRPC answers 401 as unauthenticated, 403 as permission denied, and
    /// any other as unavailable.
    pub fn status(&self, code: u16) {
        self.received.status.store(code, Ordering::Relaxed);
    }
}

/// Whether `bytes` hold an HTTP request's head and the body its
/// `content-length` says.
fn whole_request(bytes: &[u8]) -> bool {
    let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    bytes.len() >= end + 4 + length
}

/// A resource's string attributes, sorted.
pub fn attributes(resource: &Resource) -> Vec<(String, String)> {
    let mut found: Vec<_> = resource
        .attributes
        .iter()
        .filter_map(|kv| match kv.value.as_ref()?.value.as_ref()? {
            any_value::Value::StringValue(s) => Some((kv.key.clone(), s.clone())),
            _ => None,
        })
        .collect();
    found.sort();
    found
}

#[cfg(feature = "grpc")]
struct Traces(Received);

#[cfg(feature = "grpc")]
#[tonic::async_trait]
impl opentelemetry_proto::tonic::collector::trace::v1::trace_service_server::TraceService
    for Traces
{
    async fn export(
        &self,
        request: tonic::Request<ExportTraceServiceRequest>,
    ) -> Result<
        tonic::Response<
            opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceResponse,
        >,
        tonic::Status,
    > {
        match self.0.answer() {
            None => {}
            Some(401) => return Err(tonic::Status::unauthenticated("stand-in")),
            Some(403) => return Err(tonic::Status::permission_denied("stand-in")),
            Some(_) => return Err(tonic::Status::unavailable("stand-in")),
        }
        self.0.traces.lock().push(request.into_inner());
        Ok(tonic::Response::new(Default::default()))
    }
}
