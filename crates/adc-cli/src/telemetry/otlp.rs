//! The OTLP over HTTP exporter and the layer that feeds it.

use opentelemetry::KeyValue;
use opentelemetry_otlp::SpanExporter;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider};
use tracing_subscriber::filter::{FilterExt, filter_fn};
use tracing_subscriber::{EnvFilter, Layer};

use super::BoxedLayer;
use super::config::ExportConfig;
use super::file::FileSpanExporter;
use super::rooted::RootedExport;

/// One provider feeding every exporter the environment asks for. The OTLP
/// endpoint and headers come from the standard `OTEL_EXPORTER_OTLP_*`
/// variables. `service.name` is `adc` unless `OTEL_SERVICE_NAME` says
/// otherwise. `mode_name` becomes the `adc.mode` attribute. An exporter that
/// cannot be built is skipped silently, and `None` means none could be.
pub(crate) fn provider(
    mode_name: &'static str,
    config: &ExportConfig,
) -> Option<SdkTracerProvider> {
    let mut resource = Resource::builder().with_attributes([
        KeyValue::new("adc.mode", mode_name),
        KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
    ]);
    if std::env::var_os("OTEL_SERVICE_NAME").is_none() {
        resource = resource.with_service_name("adc");
    }
    let mut builder = SdkTracerProvider::builder().with_resource(resource.build());
    let mut any = false;
    if config.otlp
        && let Ok(exporter) = SpanExporter::builder().with_http().build()
    {
        builder = builder.with_batch_exporter(exporter);
        any = true;
    }
    if let Some(path) = &config.file
        && let Ok(exporter) = FileSpanExporter::create(path)
    {
        builder = builder.with_batch_exporter(exporter);
        any = true;
    }
    any.then(|| builder.build())
}

/// Exports the spans under a task root that `filter` admits. The exporter's
/// own diagnostics and the progress display's spans are never exported.
pub(crate) fn export_layer(tracer: SdkTracer, filter: EnvFilter) -> BoxedLayer {
    RootedExport::new(tracing_opentelemetry::layer().with_tracer(tracer))
        .with_filter(filter.and(filter_fn(|metadata| {
            !metadata.target().starts_with("opentelemetry")
                && !matches!(
                    metadata.name(),
                    crate::progress::STAGE_SPAN_NAME | crate::progress::INFO_SPAN_NAME
                )
        })))
        .boxed()
}

#[cfg(test)]
mod tests {
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;
    use crate::telemetry::filter::cli_export_filter;

    fn exported_count(filter: tracing_subscriber::EnvFilter) -> usize {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let layer = export_layer(provider.tracer("test"), filter);
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info_span!(adc_sdk::ADC_TASK_SPAN_NAME).in_scope(|| {});
        });
        provider.force_flush().unwrap();
        exporter.get_finished_spans().unwrap().len()
    }

    #[test]
    fn verbose_zero_exports_nothing_even_when_rust_log_is_trace() {
        assert_eq!(exported_count(cli_export_filter(0, Some("trace"))), 0);
    }

    #[test]
    fn verbose_one_exports_the_task_root() {
        assert_eq!(exported_count(cli_export_filter(1, None)), 1);
        assert_eq!(
            exported_count(cli_export_filter(1, Some("warn"))),
            0,
            "RUST_LOG can raise the bar"
        );
    }

    #[test]
    fn a_span_from_the_exporters_own_crates_is_never_exported() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let layer = export_layer(
            provider.tracer("test"),
            tracing_subscriber::EnvFilter::new("trace"),
        );
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info_span!(adc_sdk::ADC_TASK_SPAN_NAME).in_scope(|| {
                tracing::info_span!(target: "opentelemetry_sdk", "internal").in_scope(|| {});
            });
        });
        provider.force_flush().unwrap();
        let names: Vec<_> = exporter
            .get_finished_spans()
            .unwrap()
            .into_iter()
            .map(|span| span.name.to_string())
            .collect();
        assert_eq!(names, [adc_sdk::ADC_TASK_SPAN_NAME]);
    }

    #[test]
    fn progress_spans_are_not_exported_and_their_children_attach_to_the_root() {
        let export = crate::telemetry::testing::Export::start();
        tracing::info_span!(adc_sdk::ADC_TASK_SPAN_NAME).in_scope(|| {
            tracing::info_span!(crate::progress::STAGE_SPAN_NAME).in_scope(|| {
                tracing::info_span!("http_request").in_scope(|| {});
            });
        });
        let spans = export.spans();
        let names: Vec<_> = spans.iter().map(|span| span.name.to_string()).collect();
        assert_eq!(names.len(), 2, "{names:?}");
        let root = spans
            .iter()
            .find(|span| span.name == adc_sdk::ADC_TASK_SPAN_NAME)
            .unwrap();
        let http = spans
            .iter()
            .find(|span| span.name == "http_request")
            .unwrap();
        assert_eq!(http.parent_span_id, root.span_context.span_id());
    }
}
