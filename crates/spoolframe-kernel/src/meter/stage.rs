//! The stages of a library request (proposal 1/3, server catalog
//! performance), and the target of their spans. `spoolframe_server::metrics` times
//! each one: a child span of the request's own `client request` span, and
//! a value of [`super::histogram::CATALOG_STAGE_DURATION`].
//!
//! The stages are a fixed set, so the histogram's labels stay bounded;
//! a span carries counts, never an id, a title or a filter's values.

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
