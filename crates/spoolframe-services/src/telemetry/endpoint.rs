//! iroh's own metrics on the export's meter (FD-121): the endpoint's
//! counters of connections, paths, hole punching, relays and datagrams,
//! next to the server's, for telling a direct connection from a relayed
//! one in Grafana.
//!
//! Each metric of each of the endpoint's groups is an observable
//! instrument called `iroh_<group>_<metric>`, with iroh's help text as its
//! description, read from the endpoint at each collection. They go over
//! OTLP only: `GET /metrics` renders the server's registry, not this
//! meter.
//!
//! A counter counts from when its instrument is made, not from the
//! endpoint's bind: each start of the export (every change to its
//! settings) makes a new meter provider, and a provider exporting delta
//! temporality would otherwise send the endpoint's whole lifetime again
//! as its first delta. Under cumulative temporality the series starts
//! again at 0 with the provider's start time, which Prometheus reads as
//! a reset.
//!
//! Left out:
//! - histograms: iroh 1.7 has none, and OpenTelemetry has no observable
//!   histogram to read one into;
//! - labelled families (`address_lookup`'s `service_results` and
//!   `service_errors`): iroh-metrics gives a family's values only as
//!   encoded text, not as numbers to read. They can be added once
//!   iroh-metrics offers typed iteration over a family's entries.

use std::sync::Arc;

use iroh::metrics::EndpointMetrics;
use iroh_metrics::{MetricItem, MetricType, MetricValue, MetricsGroupSet as _};
use opentelemetry::metrics::{Meter, MeterProvider as _};
use spoolframe_telemetry::SdkMeterProvider;

use super::SERVICE_NAME;
use crate::metrics::Metrics;

/// The value of `metric` in `group` of the endpoint `metrics` observes;
/// none before the endpoint is bound.
fn read(metrics: &Metrics, group: &str, metric: &str) -> Option<MetricValue> {
    metrics
        .endpoint_metrics()?
        .groups()
        .find(|g| g.name() == group)?
        .iter()
        .find(|item| item.name() == metric)
        .map(|item| item.value())
}

/// An instrument of `provider`'s for each of iroh's endpoint metrics,
/// read from what `metrics` observes at each collection. Made from the
/// groups' shape alone, so the endpoint may be bound after the export
/// starts: until it is, they observe nothing.
pub(super) fn observe(provider: &SdkMeterProvider, metrics: &Arc<Metrics>) {
    let meter = provider.meter(SERVICE_NAME);
    let shape = EndpointMetrics::default();
    for group in shape.groups() {
        for item in group.iter() {
            instrument(&meter, metrics, group.name(), &item);
        }
    }
}

/// The observable instrument `iroh_<group>_<metric>` for `item` of iroh's
/// `group`, with iroh's help text as its description.
fn instrument(meter: &Meter, metrics: &Arc<Metrics>, group: &'static str, item: &MetricItem<'_>) {
    let name = item.name();
    let otel_name = format!("iroh_{group}_{name}");
    let metrics = metrics.clone();
    match item.r#type() {
        MetricType::Counter => {
            // What was counted before this provider was sent by an
            // earlier one, or before the export was on: 0 before the
            // endpoint is bound, as its counters start at 0.
            let baseline = match read(&metrics, group, name) {
                Some(MetricValue::Counter(v)) => v,
                _ => 0,
            };
            meter
                .u64_observable_counter(otel_name)
                .with_description(item.help())
                .with_callback(move |o| {
                    if let Some(MetricValue::Counter(now)) = read(&metrics, group, name) {
                        // One endpoint per process, so `now` never falls
                        // under `baseline` (`Metrics::set_endpoint_metrics`).
                        o.observe(now.saturating_sub(baseline), &[]);
                    }
                })
                .build();
        }
        MetricType::Gauge => {
            meter
                .i64_observable_gauge(otel_name)
                .with_description(item.help())
                .with_callback(move |o| {
                    if let Some(MetricValue::Gauge(v)) = read(&metrics, group, name) {
                        o.observe(v, &[]);
                    }
                })
                .build();
        }
        // None in iroh 1.7, and no observable histogram to read one into.
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
    use opentelemetry_sdk::metrics::{
        InMemoryMetricExporter, InMemoryMetricExporterBuilder, PeriodicReader, Temporality,
    };

    use super::*;

    /// A provider as the export makes one, exporting to memory as
    /// `temporality` says at each flush.
    fn provider(temporality: Temporality) -> (SdkMeterProvider, InMemoryMetricExporter) {
        let exporter = InMemoryMetricExporterBuilder::new()
            .with_temporality(temporality)
            .build();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        (provider, exporter)
    }

    /// What `provider` exports now: the names of its metrics, with the
    /// sum of each counter's points.
    fn export(
        provider: &SdkMeterProvider,
        exporter: &InMemoryMetricExporter,
    ) -> Vec<(String, Option<u64>)> {
        exporter.reset();
        provider.force_flush().unwrap();
        let exported: Vec<ResourceMetrics> = exporter.get_finished_metrics().unwrap();
        exported
            .iter()
            .flat_map(|r| r.scope_metrics())
            .flat_map(|s| s.metrics())
            .map(|m| {
                let sum = match m.data() {
                    AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                        Some(sum.data_points().map(|p| p.value()).sum())
                    }
                    _ => None,
                };
                (m.name().to_owned(), sum)
            })
            .collect()
    }

    fn value(exported: &[(String, Option<u64>)], name: &str) -> Option<u64> {
        exported
            .iter()
            .find(|(n, _)| n == name)
            .and_then(|(_, v)| *v)
    }

    /// Every plain metric of iroh's groups is exported as
    /// `iroh_<group>_<metric>`; the labelled families are not.
    #[test]
    fn the_endpoint_s_metrics_are_exported_by_group_and_name() {
        let metrics = Arc::new(Metrics::default());
        metrics.set_endpoint_metrics(EndpointMetrics::default());
        let (provider, exporter) = provider(Temporality::Cumulative);
        observe(&provider, &metrics);
        let names: Vec<String> = export(&provider, &exporter)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        for name in [
            "iroh_socket_num_conns_opened",
            "iroh_socket_paths_relay",
            "iroh_socket_recv_data_ipv4",
            "iroh_net_report_reports",
            "iroh_address_lookup_lookups",
        ] {
            assert!(names.iter().any(|n| n == name), "{name} not in {names:?}");
        }
        assert!(!names.iter().any(|n| n.contains("service_")), "{names:?}");
        assert!(
            names.iter().all(|n| n.starts_with("iroh_")
                && n.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')),
            "{names:?}"
        );
    }

    /// The export may start before the endpoint is bound: nothing is
    /// observed until it is, then what it counts.
    #[test]
    fn an_export_made_before_the_bind_reads_the_endpoint_once_bound() {
        let metrics = Arc::new(Metrics::default());
        let (provider, exporter) = provider(Temporality::Cumulative);
        observe(&provider, &metrics);
        let before = export(&provider, &exporter);
        assert_eq!(value(&before, "iroh_socket_num_conns_opened"), None);
        let endpoint = EndpointMetrics::default();
        endpoint.socket.num_conns_opened.inc_by(3);
        metrics.set_endpoint_metrics(endpoint);
        let after = export(&provider, &exporter);
        assert_eq!(value(&after, "iroh_socket_num_conns_opened"), Some(3));
    }

    /// The export started again (a new provider, as each change to its
    /// settings makes) in delta temporality sends what was counted since,
    /// never the endpoint's lifetime total again.
    #[test]
    fn a_restarted_delta_export_starts_from_what_it_has_not_sent() {
        let metrics = Arc::new(Metrics::default());
        let endpoint = EndpointMetrics::default();
        endpoint.socket.num_conns_opened.inc_by(100);
        metrics.set_endpoint_metrics(endpoint.clone());

        let (first, first_out) = provider(Temporality::Delta);
        observe(&first, &metrics);
        endpoint.socket.num_conns_opened.inc_by(2);
        let sent = export(&first, &first_out);
        assert_eq!(value(&sent, "iroh_socket_num_conns_opened"), Some(2));
        first.shutdown().unwrap();

        let (second, second_out) = provider(Temporality::Delta);
        observe(&second, &metrics);
        endpoint.socket.num_conns_opened.inc();
        let sent = export(&second, &second_out);
        assert_eq!(value(&sent, "iroh_socket_num_conns_opened"), Some(1));
    }

    /// A second endpoint's counters, which start again at 0, never
    /// replace the first's: a counter would go back from 100 to 1.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "set once")]
    fn a_second_endpoint_s_metrics_are_refused() {
        let metrics = Metrics::default();
        metrics.set_endpoint_metrics(EndpointMetrics::default());
        metrics.set_endpoint_metrics(EndpointMetrics::default());
    }
}
