use tracing::{Metadata, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{Layer, Registry};

use crate::Tracer;

/// The layer the subscriber's reload slot holds while exporting logs: the
/// log bridge, never seeing the export's own libraries nor [`LOCAL_ONLY`].
pub type OtelLayer = Box<dyn Layer<Registry> + Send + Sync>;
/// Puts a layer in the subscriber's slot, or empties it.
pub type Swap = Box<dyn Fn(Option<OtelLayer>) + Send + Sync>;
/// Whether a span is one of the program's own, the only ones exported.
pub type Ours = fn(&Metadata<'_>) -> bool;

/// The libraries the export itself runs on: what they log and trace is
/// never exported, or every export would make another.
const QUIET: [&str; 9] = [
    "opentelemetry",
    "opentelemetry_sdk",
    "opentelemetry_otlp",
    "tracing_opentelemetry",
    "tonic",
    "h2",
    "hyper",
    "hyper_util",
    "reqwest",
];

/// The target of log lines for this host's own log only, never exported:
/// the server's setup code (PX-09 finding 20), which takes over a server
/// with no users, so whoever reads the collector's logs must not see it.
pub const LOCAL_ONLY: &str = "spoolframe::local_only";

fn loud(meta: &Metadata<'_>) -> bool {
    let target = meta.target();
    target != LOCAL_ONLY
        && !QUIET.iter().any(|quiet| {
            target
                .strip_prefix(quiet)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
        })
}

/// Spoolframe's own spans: a target of `spoolframe`, `spoolframe_*` or
/// `spoolframe::*`. A library's span can stay open as long as a connection
/// or the endpoint does: iroh's socket span never closed, so its
/// `poll_send` children made traces whose root Tempo never got, a span
/// every few seconds. A span of Spoolframe's opened under one of those is
/// a root of its own.
///
/// No library the export runs on is named `spoolframe…`, so of what
/// [`Quiet`] keeps out only [`LOCAL_ONLY`] needs a check here.
pub fn spoolframe_targets(meta: &Metadata<'_>) -> bool {
    let target = meta.target();
    target
        .strip_prefix("spoolframe")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('_') || rest.starts_with("::"))
        && target != LOCAL_ONLY
}

/// The layer that makes the program's spans OpenTelemetry spans, for
/// `tracer`: in the subscriber for good, outside the reload slot. Only the
/// spans `ours` takes, and only while the export sends traces; otherwise
/// it opens none, and costs a check per span. No filter of its own: it
/// decides as a span is made, so it may sit in a plain
/// `Layer<Registry>` stack or under a per-layer filter.
///
/// Making it starts no thread and does no I/O, and needs no runtime.
pub fn spans_layer<S>(tracer: &Tracer, ours: Ours) -> impl Layer<S> + Send + Sync + use<S>
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    Spans {
        inner: tracing_opentelemetry::layer().with_tracer(tracer.clone()),
        tracer: tracer.clone(),
        ours,
    }
}

/// A layer that never sees the export's own libraries, nor
/// [`LOCAL_ONLY`] lines.
pub(crate) struct Quiet<L>(pub(crate) L);

impl<S, L> Layer<S> for Quiet<L>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    L: Layer<S>,
{
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: Context<'_, S>,
    ) {
        if loud(attrs.metadata()) {
            self.0.on_new_span(attrs, id, ctx);
        }
    }

    fn on_record(
        &self,
        span: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        ctx: Context<'_, S>,
    ) {
        self.0.on_record(span, values, ctx);
    }

    fn on_follows_from(
        &self,
        span: &tracing::span::Id,
        follows: &tracing::span::Id,
        ctx: Context<'_, S>,
    ) {
        self.0.on_follows_from(span, follows, ctx);
    }

    fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) {
        if loud(event.metadata()) {
            self.0.on_event(event, ctx);
        }
    }

    fn on_enter(&self, id: &tracing::span::Id, ctx: Context<'_, S>) {
        self.0.on_enter(id, ctx);
    }

    fn on_exit(&self, id: &tracing::span::Id, ctx: Context<'_, S>) {
        self.0.on_exit(id, ctx);
    }

    fn on_close(&self, id: tracing::span::Id, ctx: Context<'_, S>) {
        self.0.on_close(id, ctx);
    }

    fn on_id_change(&self, old: &tracing::span::Id, new: &tracing::span::Id, ctx: Context<'_, S>) {
        self.0.on_id_change(old, new, ctx);
    }
}

/// The spans' layer: only the program's own spans (`ours`), while the
/// export sends traces, and no log line as a span event. A log line
/// names a user, a device's endpoint or a path with its address, which a
/// span must not: it goes out as a log record, with the trace and span it
/// was logged in, and a span's events are only those the program adds to
/// it.
struct Spans<L> {
    inner: L,
    tracer: Tracer,
    ours: Ours,
}

impl<L> Spans<L> {
    /// Whether span `id` is one `ours` takes. A library's span never got
    /// an OpenTelemetry span, so what happens to it is not passed on: its
    /// fields would go through tracing-opentelemetry's visitor for nothing.
    fn is_ours<S>(&self, id: &tracing::span::Id, ctx: &Context<'_, S>) -> bool
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        ctx.metadata(id).is_some_and(|meta| (self.ours)(meta))
    }
}

impl<S, L> Layer<S> for Spans<L>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    L: Layer<S>,
{
    /// The tracer first: one relaxed load, where `ours` reads a target.
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: Context<'_, S>,
    ) {
        if self.tracer.on() && (self.ours)(attrs.metadata()) {
            self.inner.on_new_span(attrs, id, ctx);
        }
    }

    fn on_record(
        &self,
        span: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        ctx: Context<'_, S>,
    ) {
        if self.is_ours(span, &ctx) {
            self.inner.on_record(span, values, ctx);
        }
    }

    fn on_follows_from(
        &self,
        span: &tracing::span::Id,
        follows: &tracing::span::Id,
        ctx: Context<'_, S>,
    ) {
        if self.is_ours(span, &ctx) {
            self.inner.on_follows_from(span, follows, ctx);
        }
    }

    fn on_enter(&self, id: &tracing::span::Id, ctx: Context<'_, S>) {
        if self.is_ours(id, &ctx) {
            self.inner.on_enter(id, ctx);
        }
    }

    fn on_exit(&self, id: &tracing::span::Id, ctx: Context<'_, S>) {
        if self.is_ours(id, &ctx) {
            self.inner.on_exit(id, ctx);
        }
    }

    fn on_close(&self, id: tracing::span::Id, ctx: Context<'_, S>) {
        if self.is_ours(&id, &ctx) {
            self.inner.on_close(id, ctx);
        }
    }

    fn on_id_change(&self, old: &tracing::span::Id, new: &tracing::span::Id, ctx: Context<'_, S>) {
        if self.is_ours(old, &ctx) {
            self.inner.on_id_change(old, new, ctx);
        }
    }

    /// Through to tracing-opentelemetry's layer, which its span extension
    /// downcasts to.
    unsafe fn downcast_raw(&self, id: std::any::TypeId) -> Option<*const ()> {
        if id == std::any::TypeId::of::<Self>() {
            return Some(self as *const Self as *const ());
        }
        // SAFETY: the inner layer is a field of this one, which is never
        // swapped out, so the pointer lives as long as the subscriber.
        unsafe { self.inner.downcast_raw(id) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(target: &'static str) -> bool {
        // A callsite of its own per target, as tracing's macros make.
        struct Callsite;
        impl tracing::callsite::Callsite for Callsite {
            fn set_interest(&self, _: tracing::subscriber::Interest) {}
            fn metadata(&self) -> &Metadata<'_> {
                unreachable!()
            }
        }
        static CALLSITE: Callsite = Callsite;
        let meta = Metadata::new(
            "span",
            target,
            tracing::Level::INFO,
            None,
            None,
            None,
            tracing::field::FieldSet::new(&[], tracing::callsite::Identifier(&CALLSITE)),
            tracing::metadata::Kind::SPAN,
        );
        spoolframe_targets(&meta)
    }

    #[test]
    fn only_spoolframe_s_own_targets_are_ours() {
        let ours: Vec<_> = [
            "spoolframe",
            "spoolframe_server::client",
            "spoolframe::linux",
            "spoolframeish",
            "iroh::socket",
            "reqwest",
            LOCAL_ONLY,
        ]
        .into_iter()
        .filter(|t| target(t))
        .collect();
        assert_eq!(
            ours,
            [
                "spoolframe",
                "spoolframe_server::client",
                "spoolframe::linux"
            ]
        );
    }
}
