# Spoolframe telemetry

Spoolframe's OpenTelemetry export: a program's spans, log records and
metrics, over OTLP to a collector (an OpenTelemetry Collector, Grafana
Alloy). The Spoolframe server and its Linux client both export through it.

License: MIT OR Apache-2.0. The copyright holder relicensed this code from
the AGPL server so that the clients can share it.

## What it does

- `spans_layer` makes the program's own spans OpenTelemetry spans. It stays
  in the subscriber for good, so tracing-opentelemetry's span extension
  (`set_parent`, links, events) always finds it, also under a per-layer
  filter. It opens nothing while the export is off, and making it starts
  no thread and needs no runtime.
- `Exporter` is the export, on or off, a live setting: `apply` checks and
  builds a new export before it touches the running one, so a bad URL or
  header leaves the old one running. Spans and log records go into a
  bounded queue each; when a queue is full a record is dropped and
  counted, so a collector that is down never slows the program.
- `test` sends one span to an endpoint, and says why it failed: refused,
  TLS, credentials, no answer, or not a collector.
- Headers (an API key, a tenant) are never logged and never in an error.

## Install

```toml
[dependencies]
spoolframe-telemetry = "0.19"
# With OTLP over gRPC too:
# spoolframe-telemetry = { version = "0.19", features = ["grpc"] }
```

Features: `http` (the default; OTLP/HTTP with protobuf bodies on reqwest),
`grpc` (OTLP/gRPC on tonic), and `testing` (stand-in collectors on
loopback, for tests). TLS is rustls with aws-lc-rs, never ring or OpenSSL.

The export runs on Tokio.
