use std::fmt::Display;
use std::future::Future;

use adc_sdk::BackendSyncResult;
use tracing::{Instrument, Span};

/// The span name of one phase of a task, such as `dump`, `diff` or `sync`.
/// It carries the phase in `adc.phase` and is named `adc <phase>` on export.
/// Console rendering hides it, because it exists only for trace export.
pub const PHASE_SPAN_NAME: &str = "adc_phase";

/// A phase span that can be marked failed with [`record_failure`].
pub fn phase_span(phase: &'static str) -> Span {
    tracing::info_span!(
        PHASE_SPAN_NAME,
        adc.phase = phase,
        otel.name = %format!("adc {phase}"),
        otel.status_code = tracing::field::Empty,
        otel.status_description = tracing::field::Empty,
    )
}

/// Runs `future` inside a phase span and marks the span failed when it
/// returns an error.
pub async fn in_phase<T, E: Display>(
    phase: &'static str,
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let span = phase_span(phase);
    let result = future.instrument(span.clone()).await;
    if let Err(error) = &result {
        record_failure(&span, &error.to_string());
    }
    result
}

/// Runs a gateway push inside the `sync` phase span. The span is failed when
/// the push errors, and also when it returns results with failed entries,
/// which a push that does not stop at the first failure reports as `Ok`.
pub async fn in_sync_phase<E: Display>(
    future: impl Future<Output = Result<Vec<BackendSyncResult>, E>>,
) -> Result<Vec<BackendSyncResult>, E> {
    let span = phase_span("sync");
    let result = future.instrument(span.clone()).await;
    match &result {
        Err(error) => record_failure(&span, &error.to_string()),
        Ok(results) => {
            let failed = results.iter().filter(|result| !result.success).count();
            if failed > 0 {
                record_failure(&span, &format!("{failed} of {} sync results failed", results.len()));
            }
        }
    }
    result
}

/// Marks a span failed with the OTel status fields. The span must declare
/// `otel.status_code` and `otel.status_description` as empty fields.
pub fn record_failure(span: &Span, message: &str) {
    span.record("otel.status_code", "ERROR");
    span.record("otel.status_description", message);
}

#[cfg(test)]
mod tests {
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
    use opentelemetry::trace::TracerProvider as _;
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    fn exported(run: impl FnOnce()) -> Vec<opentelemetry_sdk::trace::SpanData> {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder().with_simple_exporter(exporter.clone()).build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
        tracing::subscriber::with_default(subscriber, run);
        exporter.get_finished_spans().unwrap()
    }

    #[test]
    fn a_failed_phase_is_exported_with_an_error_status() {
        let spans = exported(|| {
            let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
            let result = runtime.block_on(in_phase("dump", async { Err::<(), _>("gateway down") }));
            assert!(result.is_err());
        });
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "adc dump");
        assert_eq!(
            spans[0].status,
            opentelemetry::trace::Status::Error { description: "gateway down".into() }
        );
    }

    #[test]
    fn a_successful_phase_leaves_the_status_unset() {
        let spans = exported(|| {
            let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
            runtime.block_on(in_phase("diff", async { Ok::<_, String>(1) })).unwrap();
        });
        assert_eq!(spans[0].status, opentelemetry::trace::Status::Unset);
    }

    fn result(success: bool) -> adc_sdk::BackendSyncResult {
        adc_sdk::BackendSyncResult { success, event: None, error: None, server: None, confirmed: None, applied_as: None }
    }

    fn sync_phase_status(results: Vec<adc_sdk::BackendSyncResult>) -> opentelemetry::trace::Status {
        let spans = exported(|| {
            let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
            let returned = runtime.block_on(in_sync_phase(async { Ok::<_, String>(results) })).unwrap();
            assert!(!returned.is_empty());
        });
        assert_eq!(spans[0].name, "adc sync");
        spans[0].status.clone()
    }

    #[test]
    fn a_sync_phase_with_failed_results_is_exported_with_an_error_status() {
        assert_eq!(
            sync_phase_status(vec![result(true), result(false), result(false)]),
            opentelemetry::trace::Status::Error { description: "2 of 3 sync results failed".into() }
        );
    }

    #[test]
    fn a_sync_phase_with_only_successful_results_leaves_the_status_unset() {
        assert_eq!(sync_phase_status(vec![result(true), result(true)]), opentelemetry::trace::Status::Unset);
    }

    #[test]
    fn a_sync_phase_that_errors_keeps_the_error_status() {
        let spans = exported(|| {
            let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
            let outcome = runtime.block_on(in_sync_phase(async { Err::<Vec<adc_sdk::BackendSyncResult>, _>("gateway down") }));
            assert!(outcome.is_err());
        });
        assert_eq!(spans[0].status, opentelemetry::trace::Status::Error { description: "gateway down".into() });
    }
}
