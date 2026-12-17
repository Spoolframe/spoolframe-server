//! The span each service call is timed by: a `service call`, child of
//! the handler's request span, naming the service and the call and
//! recording its outcome. Its fields are static names only: never a
//! session, a user, a device, an item, a library or an argument (P3-14).
//!
//! The span is never entered: it only times the call, from when it is
//! made to when it ends. What the call's work records on the span it runs
//! in (a catalog read's `cache.hit`) still lands on the request's span,
//! and the spans it opens (an image's `artwork.fetch`) are still children
//! of the request's or resource's span, as the traces' readers query them.

use std::future::Future;

/// What a call's failure is, as its span's `outcome`: the error's kind,
/// a fixed name, never its text.
pub(crate) trait Outcome {
    fn outcome(&self) -> &'static str;
}

/// `f`, the `call` of `service`, timed by its `service call` span, its
/// outcome recorded as `ok` or its error's [`Outcome`].
///
/// Boxed here, as it is made: a handler awaits one of these per arm, and
/// an unoptimized build gives each arm's future its own stack slot in the
/// handler's poll, which inline bodies would overflow.
pub(crate) fn call<'a, T, E, F>(
    service: &'static str,
    call: &'static str,
    f: F,
) -> impl Future<Output = Result<T, E>> + 'a
where
    E: Outcome,
    F: Future<Output = Result<T, E>> + 'a,
{
    // Made here, in the span current where the call is made: its parent.
    let span = tracing::info_span!(
        "service call",
        service,
        call,
        outcome = tracing::field::Empty,
    );
    Box::pin(async move {
        let result = f.await;
        let outcome = match &result {
            Ok(_) => "ok",
            Err(e) => e.outcome(),
        };
        span.record("outcome", outcome);
        result
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

    use tracing::Instrument as _;

    use super::*;

    /// A span's name and the fields it was given, as text.
    type Seen = (&'static str, BTreeMap<String, String>);

    /// Each span made, as [`Seen`].
    #[derive(Clone, Default)]
    struct Spans(Arc<Mutex<Vec<Seen>>>);

    struct Fields<'a>(&'a mut BTreeMap<String, String>);

    impl Visit for Fields<'_> {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_owned(), value.to_owned());
        }
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().to_owned(), format!("{value:?}"));
        }
    }

    impl<S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>> Layer<S>
        for Spans
    {
        fn on_new_span(&self, attrs: &Attributes<'_>, _: &Id, _: Context<'_, S>) {
            let mut fields = BTreeMap::new();
            attrs.record(&mut Fields(&mut fields));
            self.0
                .lock()
                .unwrap()
                .push((attrs.metadata().name(), fields));
        }
        fn on_record(&self, _: &Id, values: &Record<'_>, _: Context<'_, S>) {
            if let Some((_, fields)) = self.0.lock().unwrap().last_mut() {
                values.record(&mut Fields(fields));
            }
        }
    }

    struct Refused;

    impl Outcome for Refused {
        fn outcome(&self) -> &'static str {
            "refused"
        }
    }

    /// A call's span names its service and call and records its outcome,
    /// and has no other field (P3-14).
    #[tokio::test]
    async fn a_call_s_span_records_its_service_call_and_outcome_alone() {
        let spans = Spans::default();
        let _guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(spans.clone()));
        call("catalog", "item", async { Err::<(), _>(Refused) })
            .await
            .err();
        let recorded = spans.0.lock().unwrap().clone();
        let expected: BTreeMap<String, String> = [
            ("call", "item"),
            ("outcome", "refused"),
            ("service", "catalog"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        assert_eq!(recorded, vec![("service call", expected)]);
    }

    /// The call's work runs in the span it was called in, not the call's:
    /// what it records there, and the spans it opens, stay the request's.
    #[tokio::test]
    async fn a_call_s_work_runs_in_the_caller_s_span() {
        let _guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(Spans::default()));
        let request = tracing::info_span!("client request");
        let inside = call("catalog", "item", async {
            Ok::<_, Refused>(tracing::Span::current().metadata().map(|m| m.name()))
        })
        .instrument(request)
        .await;
        assert_eq!(inside.ok().flatten(), Some("client request"));
    }
}
