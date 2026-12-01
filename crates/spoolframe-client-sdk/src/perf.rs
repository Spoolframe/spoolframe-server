//! The SDK's timing spans (proposal 2/3, SDK catalog performance): at
//! TRACE on target `spoolframe_perf`, the target an app's exporter
//! takes in whatever its log's level, so they cost nothing in an app
//! that does not ask for them and never crowd its log. Counts, sizes,
//! kinds and outcomes only: never an id, a title or what was asked.

use tracing::Span;

/// What an outcome a call never reached is: the app gave up on it.
const DROPPED: &str = "dropped";

/// The `outcome` of the current span, `dropped` unless set before it
/// goes: a call the app gave up on is told from one that failed.
pub(crate) struct Outcome {
    span: Span,
    set: bool,
}

impl Outcome {
    pub(crate) fn of_current() -> Self {
        Self {
            span: Span::current(),
            set: false,
        }
    }

    pub(crate) fn set(&mut self, outcome: &'static str) {
        self.span.record("outcome", outcome);
        self.set = true;
    }
}

impl Drop for Outcome {
    fn drop(&mut self) {
        if !self.set {
            self.span.record("outcome", DROPPED);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, SubscriberExt as _};
    use tracing_subscriber::registry::LookupSpan;

    /// Every `outcome` recorded, in order.
    #[derive(Clone, Default)]
    struct Outcomes(Arc<Mutex<Vec<String>>>);

    impl Visit for Outcomes {
        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "outcome" {
                self.0.lock().unwrap().push(value.to_owned());
            }
        }
        fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
    }

    impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> tracing_subscriber::Layer<S> for Outcomes {
        fn on_record(
            &self,
            _: &tracing::span::Id,
            values: &tracing::span::Record<'_>,
            _: Context<'_, S>,
        ) {
            values.record(&mut self.clone());
        }
    }

    fn outcomes_of(work: impl FnOnce()) -> Vec<String> {
        let outcomes = Outcomes::default();
        let subscriber = tracing_subscriber::registry().with(outcomes.clone());
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::trace_span!(
                target: "spoolframe_perf",
                "sdk.test",
                outcome = tracing::field::Empty
            );
            span.in_scope(work);
        });
        outcomes.0.lock().unwrap().clone()
    }

    #[test]
    fn an_outcome_set_is_the_one_recorded() {
        let recorded = outcomes_of(|| Outcome::of_current().set("ok"));
        assert_eq!(recorded, ["ok"]);
    }

    /// A call the app gave up on, its future dropped before it set an
    /// outcome, says so.
    #[test]
    fn an_outcome_never_set_is_dropped() {
        let recorded = outcomes_of(|| drop(Outcome::of_current()));
        assert_eq!(recorded, ["dropped"]);
    }
}
