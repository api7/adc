use std::fmt::Display;
use std::future::Future;

use tracing::{Instrument, Span};

use crate::record_failure;

/// The span name of one group of gateway reads inside a dump, such as
/// `Fetch services` or `Fetch credentials of consumer "alice"`. It is named by
/// its title on export, and console rendering hides it, because it exists
/// only for trace export.
pub const FETCH_SPAN_NAME: &str = "adc_fetch";

/// A fetch group span that can be marked failed with [`record_failure`].
pub fn fetch_span(title: &str) -> Span {
    tracing::info_span!(
        FETCH_SPAN_NAME,
        otel.name = %title,
        otel.status_code = tracing::field::Empty,
        otel.status_description = tracing::field::Empty,
    )
}

/// Runs `future` inside a fetch group span titled `title` and marks the span
/// failed when it returns an error. Requests made by `future` become children
/// of the group, and so do groups it opens itself.
pub async fn in_fetch<T, E: Display>(
    title: impl AsRef<str>,
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let span = fetch_span(title.as_ref());
    let result = future.instrument(span.clone()).await;
    if let Err(error) = &result {
        record_failure(&span, &error.to_string());
    }
    result
}

/// Like [`in_fetch`] for work that makes no request and never awaits, such as
/// assembling fetched data in memory.
pub fn in_fetch_sync<T, E: Display>(
    title: impl AsRef<str>,
    work: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let span = fetch_span(title.as_ref());
    let result = span.in_scope(work);
    if let Err(error) = &result {
        record_failure(&span, &error.to_string());
    }
    result
}

#[cfg(test)]
mod tests {
    use opentelemetry::trace::{Status, TracerProvider as _};
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    fn exported(run: impl std::future::Future<Output = ()>) -> Vec<SpanData> {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder().with_simple_exporter(exporter.clone()).build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        tracing::subscriber::with_default(subscriber, || runtime.block_on(run));
        exporter.get_finished_spans().unwrap()
    }

    fn named<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
        spans.iter().find(|span| span.name == name).unwrap_or_else(|| panic!("no span {name}"))
    }

    #[test]
    fn a_fetch_group_is_named_by_its_title() {
        let spans = exported(async {
            in_fetch("Fetch services", async { Ok::<_, String>(()) }).await.unwrap();
        });
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "Fetch services");
        assert_eq!(spans[0].status, Status::Unset);
    }

    #[test]
    fn a_synchronous_group_is_named_by_its_title_and_returns_the_value() {
        let spans = exported(async {
            let value = in_fetch_sync("Resolve references", || Ok::<_, String>(7)).unwrap();
            assert_eq!(value, 7);
        });
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "Resolve references");
        assert_eq!(spans[0].status, Status::Unset);
    }

    #[test]
    fn a_failed_synchronous_group_is_exported_with_an_error_status() {
        let spans = exported(async {
            assert!(in_fetch_sync("Resolve references", || Err::<(), _>("bad route")).is_err());
        });
        assert_eq!(spans[0].status, Status::Error { description: "bad route".into() });
    }

    #[test]
    fn a_group_opened_inside_another_is_its_child() {
        let spans = exported(async {
            in_fetch("Fetch consumers", async {
                in_fetch("Fetch credentials of consumer \"alice\"", async { Ok::<_, String>(()) }).await
            })
            .await
            .unwrap();
        });
        let outer = named(&spans, "Fetch consumers");
        let inner = named(&spans, "Fetch credentials of consumer \"alice\"");
        assert_eq!(inner.parent_span_id, outer.span_context.span_id());
    }

    #[test]
    fn a_failed_fetch_group_is_exported_with_an_error_status() {
        let spans = exported(async {
            assert!(in_fetch("Fetch routes", async { Err::<(), _>("gateway down") }).await.is_err());
        });
        assert_eq!(spans[0].status, Status::Error { description: "gateway down".into() });
    }
}
