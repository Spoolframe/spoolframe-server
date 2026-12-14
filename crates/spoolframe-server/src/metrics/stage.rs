//! The stages of a library request, timed (proposal 1/3, server catalog
//! performance): each a child span of the request's own `client request`
//! span, so a trace shows where its time went, and a value of
//! [`super::histogram::CATALOG_STAGE_DURATION`], so `/metrics` shows the
//! same over many requests.
//!
//! The stages are a fixed set, so the histogram's labels stay bounded;
//! a span carries counts, never an id, a title or a filter's values.

use std::future::Future;
use std::time::Instant;

use tracing::Instrument as _;

use super::Metrics;
use super::histogram::CATALOG_STAGE_DURATION;

/// The target of the library request's timing spans: at INFO, so the
/// export has them under the default filter (a DEBUG span is filtered
/// out before the spans' layer sees it), and apart, so an operator can
/// turn them off alone (`SPOOLFRAME_LOG=info,spoolframe_perf=off`).
pub const PERF: &str = "spoolframe_perf";

/// A stage of answering `Items` or `ItemFilterValues`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// The meta library named, and the sources its scope takes in.
    Scope,
    /// The library named, outside a meta library's scoping.
    Library,
    /// The page read from the catalog: no sort or filter.
    Page,
    /// The page read sorted or filtered, the watch state included.
    Browse,
    /// The page's items given their watch state and the rest.
    Fill,
    /// A library's filter values read.
    FilterValues,
}

impl Stage {
    pub const ALL: [Self; 6] = [
        Self::Scope,
        Self::Library,
        Self::Page,
        Self::Browse,
        Self::Fill,
        Self::FilterValues,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scope => "scope",
            Self::Library => "library",
            Self::Page => "page",
            Self::Browse => "browse",
            Self::Fill => "fill",
            Self::FilterValues => "filter_values",
        }
    }
}

impl Metrics {
    /// `work` run as `stage`: in a span of its own, its time observed
    /// with how it went (`ok` or `err`). A stage dropped before it
    /// ends is in neither.
    pub async fn stage<T, E>(
        &self,
        stage: Stage,
        work: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let span = tracing::info_span!(target: PERF, "stage", stage = stage.as_str());
        let began = Instant::now();
        let result = work.instrument(span).await;
        let outcome = if result.is_ok() { "ok" } else { "err" };
        self.histograms().observe(
            &CATALOG_STAGE_DURATION,
            began.elapsed().as_secs_f64(),
            &[("stage", stage.as_str()), ("outcome", outcome)],
        );
        result
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: the families are read where the test runs"
)]
mod tests {
    use super::*;

    fn series(metrics: &Metrics) -> String {
        let families: Vec<_> = metrics
            .families()
            .into_iter()
            .filter(|f| f.name == CATALOG_STAGE_DURATION.name)
            .collect();
        super::super::render(&families)
    }

    /// A stage that ends is observed by its name and how it went.
    #[tokio::test]
    async fn a_stage_is_observed_by_name_and_outcome() {
        let metrics = Metrics::default();
        let ok: Result<u8, ()> = metrics.stage(Stage::Scope, async { Ok(1) }).await;
        assert_eq!(ok, Ok(1));
        let err: Result<(), &str> = metrics.stage(Stage::Fill, async { Err("no") }).await;
        assert_eq!(err, Err("no"));
        let text = series(&metrics);
        assert!(
            text.contains(
                "spoolframe_catalog_stage_duration_seconds_count{stage=\"scope\",outcome=\"ok\"} 1"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "spoolframe_catalog_stage_duration_seconds_count{stage=\"fill\",outcome=\"err\"} 1"
            ),
            "{text}"
        );
    }

    /// A stage dropped before it ends, as when the app gives up on the
    /// request, is not observed as if it had ended.
    #[tokio::test]
    async fn a_stage_dropped_before_it_ends_is_not_observed() {
        let metrics = Metrics::default();
        let pending = metrics.stage(Stage::Browse, std::future::pending::<Result<(), ()>>());
        let timed_out = tokio::time::timeout(std::time::Duration::from_millis(1), pending).await;
        assert!(timed_out.is_err());
        assert!(!series(&metrics).contains("stage=\"browse\""));
    }
}
