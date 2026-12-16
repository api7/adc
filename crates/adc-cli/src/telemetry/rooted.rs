//! Exports only the spans that run inside a task root span.
//!
//! A span without a root ancestor would become a one span trace of its own,
//! so the wrapped layer never hears about it.

use std::any::TypeId;

use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

/// Extension marking a span that is a root or has a root ancestor.
struct Rooted;

pub(crate) struct RootedExport<L> {
    inner: L,
}

impl<L> RootedExport<L> {
    pub(crate) fn new(inner: L) -> Self {
        Self { inner }
    }
}

fn is_rooted<S>(id: &Id, ctx: &Context<'_, S>) -> bool
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    ctx.span(id)
        .is_some_and(|span| span.extensions().get::<Rooted>().is_some())
}

impl<S, L> Layer<S> for RootedExport<L>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    L: Layer<S>,
{
    fn on_layer(&mut self, subscriber: &mut S) {
        self.inner.on_layer(subscriber);
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let rooted = attrs.metadata().name() == adc_sdk::ADC_TASK_SPAN_NAME
            || span
                .parent()
                .is_some_and(|parent| parent.extensions().get::<Rooted>().is_some());
        if !rooted {
            return;
        }
        span.extensions_mut().insert(Rooted);
        drop(span);
        self.inner.on_new_span(attrs, id, ctx);
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if is_rooted(id, &ctx) {
            self.inner.on_record(id, values, ctx);
        }
    }

    fn on_follows_from(&self, id: &Id, follows: &Id, ctx: Context<'_, S>) {
        if is_rooted(id, &ctx) && is_rooted(follows, &ctx) {
            self.inner.on_follows_from(id, follows, ctx);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let rooted = ctx
            .event_span(event)
            .is_some_and(|span| span.extensions().get::<Rooted>().is_some());
        if rooted {
            self.inner.on_event(event, ctx);
        }
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        if is_rooted(id, &ctx) {
            self.inner.on_enter(id, ctx);
        }
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        if is_rooted(id, &ctx) {
            self.inner.on_exit(id, ctx);
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        if is_rooted(&id, &ctx) {
            self.inner.on_close(id, ctx);
        }
    }

    fn on_id_change(&self, old: &Id, new: &Id, ctx: Context<'_, S>) {
        if is_rooted(old, &ctx) {
            self.inner.on_id_change(old, new, ctx);
        }
    }

    // The wrapped layer finds its span context helper through this.
    unsafe fn downcast_raw(&self, id: TypeId) -> Option<*const ()> {
        if id == TypeId::of::<Self>() {
            Some(self as *const Self as *const ())
        } else {
            unsafe { self.inner.downcast_raw(id) }
        }
    }
}

#[cfg(test)]
mod tests {
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
    use tracing::Instrument;
    use tracing_subscriber::layer::SubscriberExt;

    use super::RootedExport;

    fn exported(run: impl FnOnce()) -> Vec<SpanData> {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let layer =
            RootedExport::new(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, run);
        provider.force_flush().unwrap();
        exporter.get_finished_spans().unwrap()
    }

    fn named<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
        spans
            .iter()
            .find(|span| span.name == name)
            .unwrap_or_else(|| panic!("no span {name}"))
    }

    fn root() -> tracing::Span {
        tracing::info_span!(adc_sdk::ADC_TASK_SPAN_NAME)
    }

    #[test]
    fn descendants_of_a_root_are_exported_with_their_parents() {
        let spans = exported(|| {
            root().in_scope(|| {
                tracing::info_span!(adc_sdk::SYNC_EVENT_SPAN_NAME).in_scope(|| {
                    tracing::info_span!("http_request").in_scope(|| {});
                });
            });
        });
        assert_eq!(spans.len(), 3);
        let root = named(&spans, adc_sdk::ADC_TASK_SPAN_NAME);
        let sync = named(&spans, adc_sdk::SYNC_EVENT_SPAN_NAME);
        let http = named(&spans, "http_request");
        assert_eq!(sync.parent_span_id, root.span_context.span_id());
        assert_eq!(http.parent_span_id, sync.span_context.span_id());
        assert_eq!(http.span_context.trace_id(), root.span_context.trace_id());
    }

    #[test]
    fn a_span_outside_any_root_is_dropped() {
        let spans = exported(|| {
            tracing::info_span!("http_request").in_scope(|| {});
            tracing::info_span!(adc_sdk::SYNC_EVENT_SPAN_NAME).in_scope(|| {});
        });
        assert!(spans.is_empty(), "{spans:?}");
    }

    #[test]
    fn two_roots_make_two_traces() {
        let spans = exported(|| {
            root().in_scope(|| {});
            root().in_scope(|| {});
        });
        assert_eq!(spans.len(), 2);
        assert_ne!(
            spans[0].span_context.trace_id(),
            spans[1].span_context.trace_id()
        );
    }

    #[test]
    fn events_inside_a_root_are_kept_and_outside_it_are_dropped() {
        let spans = exported(|| {
            tracing::info_span!("orphan").in_scope(|| tracing::warn!("lost"));
            root().in_scope(|| tracing::warn!("kept"));
        });
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].events.len(), 1);
    }

    #[tokio::test]
    async fn spans_made_by_concurrent_map_stay_under_the_root() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let layer =
            RootedExport::new(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));

        async {
            adc_backend_core::concurrent_map(vec![1, 2, 3], None, |item| async move {
                tracing::info_span!("http_request", item).in_scope(|| {});
                item
            })
            .await;
        }
        .instrument(root())
        .await;

        provider.force_flush().unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        let root_id = named(&spans, adc_sdk::ADC_TASK_SPAN_NAME)
            .span_context
            .span_id();
        let children: Vec<_> = spans
            .iter()
            .filter(|span| span.name == "http_request")
            .collect();
        assert_eq!(children.len(), 3);
        assert!(children.iter().all(|span| span.parent_span_id == root_id));
    }
}
