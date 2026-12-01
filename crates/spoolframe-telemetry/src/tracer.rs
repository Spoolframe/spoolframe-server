use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use opentelemetry::KeyValue;
use opentelemetry_sdk::trace::SdkTracer;
use parking_lot::RwLock;

/// The tracer the spans' layer ([`crate::spans_layer`]) sends to: the
/// export's while it sends traces, none otherwise. Swapped as the setting
/// changes, where the layer stays in the subscriber for good: a layer in a
/// reload slot cannot be downcast to, and tracing-opentelemetry's span
/// extension (a span's context, a link or an event added to it) finds its
/// layer by downcasting. In the slot, every one of those did nothing.
#[derive(Clone, Default)]
pub struct Tracer(Arc<Inner>);

#[derive(Default)]
struct Inner {
    /// Kept in step with `tracer`, so a span's check takes no lock.
    on: AtomicBool,
    tracer: RwLock<Option<SdkTracer>>,
}

impl std::fmt::Debug for Tracer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Tracer").field(&self.on()).finish()
    }
}

impl Tracer {
    pub(crate) fn set(&self, tracer: Option<SdkTracer>) {
        let mut now = self.0.tracer.write();
        self.0.on.store(tracer.is_some(), Ordering::Relaxed);
        *now = tracer;
    }

    /// Whether spans are exported now. One relaxed load: a span that
    /// starts as the export is swapped may go either way.
    pub fn on(&self) -> bool {
        self.0.on.load(Ordering::Relaxed)
    }
}

impl opentelemetry::trace::Tracer for Tracer {
    type Span = TracedSpan;

    fn build_with_context(
        &self,
        builder: opentelemetry::trace::SpanBuilder,
        parent_cx: &opentelemetry::Context,
    ) -> Self::Span {
        match &*self.0.tracer.read() {
            Some(tracer) => TracedSpan::Sdk(tracer.build_with_context(builder, parent_cx)),
            None => TracedSpan::Off(opentelemetry::trace::noop::NoopSpan::DEFAULT),
        }
    }
}

/// A span of the export's tracer, or none while it is off.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "the SDK's span is the one made while spans are; boxed, each would cost an allocation"
)]
pub enum TracedSpan {
    Sdk(opentelemetry_sdk::trace::Span),
    Off(opentelemetry::trace::noop::NoopSpan),
}

impl opentelemetry::trace::Span for TracedSpan {
    fn add_event_with_timestamp<T>(
        &mut self,
        name: T,
        timestamp: std::time::SystemTime,
        attributes: Vec<KeyValue>,
    ) where
        T: Into<std::borrow::Cow<'static, str>>,
    {
        match self {
            Self::Sdk(span) => span.add_event_with_timestamp(name, timestamp, attributes),
            Self::Off(span) => span.add_event_with_timestamp(name, timestamp, attributes),
        }
    }

    fn span_context(&self) -> &opentelemetry::trace::SpanContext {
        match self {
            Self::Sdk(span) => span.span_context(),
            Self::Off(span) => span.span_context(),
        }
    }

    fn is_recording(&self) -> bool {
        match self {
            Self::Sdk(span) => span.is_recording(),
            Self::Off(span) => span.is_recording(),
        }
    }

    fn set_attribute(&mut self, attribute: KeyValue) {
        match self {
            Self::Sdk(span) => span.set_attribute(attribute),
            Self::Off(span) => span.set_attribute(attribute),
        }
    }

    fn set_status(&mut self, status: opentelemetry::trace::Status) {
        match self {
            Self::Sdk(span) => span.set_status(status),
            Self::Off(span) => span.set_status(status),
        }
    }

    fn update_name<T>(&mut self, new_name: T)
    where
        T: Into<std::borrow::Cow<'static, str>>,
    {
        match self {
            Self::Sdk(span) => span.update_name(new_name),
            Self::Off(span) => span.update_name(new_name),
        }
    }

    fn add_link(
        &mut self,
        span_context: opentelemetry::trace::SpanContext,
        attributes: Vec<KeyValue>,
    ) {
        match self {
            Self::Sdk(span) => span.add_link(span_context, attributes),
            Self::Off(span) => span.add_link(span_context, attributes),
        }
    }

    fn end_with_timestamp(&mut self, timestamp: std::time::SystemTime) {
        match self {
            Self::Sdk(span) => span.end_with_timestamp(timestamp),
            Self::Off(span) => span.end_with_timestamp(timestamp),
        }
    }
}
