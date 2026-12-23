//! The OTLP over HTTP exporter and the layer that feeds it.

use opentelemetry::KeyValue;
use opentelemetry_otlp::SpanExporter;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider};
use tracing_subscriber::filter::{FilterExt, filter_fn};
use tracing_subscriber::{EnvFilter, Layer};

use super::BoxedLayer;
use super::config::ExportTarget;
use super::file::FileSpanExporter;
use super::rooted::RootedExport;

/// One provider feeding the exporter `target` names. The OTLP endpoint and
/// headers come from the standard `OTEL_EXPORTER_OTLP_*` variables.
/// `service.name` is `adc` unless `OTEL_SERVICE_NAME` or
/// `OTEL_RESOURCE_ATTRIBUTES` says otherwise. `mode_name` becomes the
/// `adc.mode` attribute. `None` means the exporter could not be built.
pub(crate) fn provider(mode_name: &'static str, target: &ExportTarget) -> Option<SdkTracerProvider> {
    let mut resource = Resource::builder().with_attributes([
        KeyValue::new("adc.mode", mode_name),
        KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
    ]);
    if !names_a_service(|key| std::env::var(key).ok()) {
        resource = resource.with_service_name("adc");
    }
    let builder = SdkTracerProvider::builder().with_resource(resource.build());
    Some(match target {
        ExportTarget::Otlp => builder.with_batch_exporter(SpanExporter::builder().with_http().build().ok()?),
        ExportTarget::File(path) => builder.with_batch_exporter(FileSpanExporter::create(path).ok()?),
    }
    .build())
}

/// Whether the environment already sets `service.name`. An empty name and an
/// entry without a value count as unset, the SDK ignores both.
fn names_a_service(get: impl Fn(&str) -> Option<String>) -> bool {
    get("OTEL_SERVICE_NAME").is_some_and(|name| !name.is_empty())
        || get("OTEL_RESOURCE_ATTRIBUTES").is_some_and(|attributes| {
            attributes
                .split(',')
                .any(|pair| pair.split_once('=').is_some_and(|(key, _)| key.trim() == "service.name"))
        })
}

/// Exports the spans under a task root that `filter` admits. The exporter's
/// own diagnostics and the progress display's spans are never exported.
pub(crate) fn export_layer(tracer: SdkTracer, filter: EnvFilter) -> BoxedLayer {
    // The root span is always admitted, otherwise a `RUST_LOG` that names
    // only some crates would leave every span without a root and export
    // nothing.
    let admitted = filter.or(filter_fn(|metadata| {
        metadata.name() == adc_sdk::ADC_TASK_SPAN_NAME
    }));
    RootedExport::new(
        tracing_opentelemetry::layer()
            .with_tracer(tracer)
            // `busy_ns`, `idle_ns` and `target` are not OpenTelemetry attributes.
            .with_tracked_inactivity(false)
            .with_target(false),
    )
        .with_filter(admitted.and(filter_fn(|metadata| {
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
    fn verbose_one_exports_the_task_root() {
        assert_eq!(exported_count(cli_export_filter(1, None)), 1);
        assert_eq!(
            exported_count(cli_export_filter(1, Some("warn"))),
            1,
            "the root is admitted whatever RUST_LOG says"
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

    #[test]
    fn a_service_name_in_the_environment_is_kept() {
        let get = |vars: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                vars.iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| value.to_string())
            }
        };
        assert!(!names_a_service(get(&[])));
        assert!(names_a_service(get(&[("OTEL_SERVICE_NAME", "x")])));
        assert!(names_a_service(get(&[(
            "OTEL_RESOURCE_ATTRIBUTES",
            "team=a, service.name=x"
        )])));
        assert!(!names_a_service(get(&[(
            "OTEL_RESOURCE_ATTRIBUTES",
            "service.namespace=a"
        )])));
        // The SDK ignores an empty name and an entry without a value.
        assert!(!names_a_service(get(&[("OTEL_SERVICE_NAME", "")])));
        assert!(!names_a_service(get(&[("OTEL_RESOURCE_ATTRIBUTES", "service.name")])));
    }

    #[test]
    fn the_root_is_exported_even_when_the_filter_names_only_other_crates() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let layer = export_layer(
            provider.tracer("test"),
            tracing_subscriber::EnvFilter::new("adc_backend_apisix=debug"),
        );
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info_span!(adc_sdk::ADC_TASK_SPAN_NAME).in_scope(|| {
                tracing::info_span!(target: "adc_backend_apisix", "child").in_scope(|| {});
            });
        });
        let names: Vec<_> = exporter
            .get_finished_spans()
            .unwrap()
            .into_iter()
            .map(|span| span.name.to_string())
            .collect();
        assert_eq!(names, ["child", "adc_task"]);
    }

    #[test]
    fn a_failed_sync_event_is_exported_with_an_error_status_and_its_description() {
        use opentelemetry::trace::Status;

        let export = crate::telemetry::testing::Export::start();
        tracing::info_span!(adc_sdk::ADC_TASK_SPAN_NAME).in_scope(|| {
            let span = tracing::info_span!(
                adc_sdk::SYNC_EVENT_SPAN_NAME,
                otel.status_code = tracing::field::Empty,
                otel.status_description = tracing::field::Empty,
            );
            adc_backend_core::record_sync_event_outcome(&span, Some("boom"));
        });
        let spans = export.spans();
        let event = spans
            .iter()
            .find(|span| span.name == adc_sdk::SYNC_EVENT_SPAN_NAME)
            .unwrap();
        assert_eq!(event.status, Status::Error { description: "boom".into() });
    }

    /// The rename goes through the real export layer, with the span entered
    /// by an instrumented future and already holding a child, as in a sync.
    #[tokio::test]
    async fn a_replaced_create_is_exported_as_an_update_with_both_types() {
        use tracing::Instrument as _;

        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder().with_simple_exporter(exporter.clone()).build();
        let layer = export_layer(provider.tracer("test"), tracing_subscriber::EnvFilter::new("info"));
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
        let event = adc_sdk::Event::new(
            adc_sdk::ResourceType::Route,
            adc_sdk::EventKind::Create { new_value: serde_json::json!({}) },
            "r1-id",
            "r1",
        );

        async {
            let span = tracing::info_span!(
                adc_sdk::SYNC_EVENT_SPAN_NAME,
                otel.name = "Create route \"r1\"",
                adc.event.type = "Create",
                adc.event.applied_as = tracing::field::Empty,
            );
            async {
                tracing::info_span!("http_request").in_scope(|| {});
                tokio::task::yield_now().await;
                adc_backend_core::record_applied_as(&event, adc_sdk::EventType::Update);
            }
            .instrument(span)
            .await;
        }
        .instrument(tracing::info_span!(adc_sdk::ADC_TASK_SPAN_NAME))
        .await;

        let spans = exporter.get_finished_spans().unwrap();
        let span = spans.iter().find(|span| span.name.ends_with("route \"r1\"")).unwrap();
        assert_eq!(span.name, "Update route \"r1\"");
        let values = |key: &str| {
            span.attributes
                .iter()
                .filter(|attribute| attribute.key.as_str() == key)
                .map(|attribute| attribute.value.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(values("adc.event.type"), ["Create"]);
        assert_eq!(values("adc.event.applied_as"), ["Update"]);
    }

    #[test]
    fn the_whole_event_is_exported_as_a_span_event_at_debug_level_only() {
        let event = serde_json::json!({"resource_type": "route", "new": {"name": "r"}});
        let attribute = |export: &crate::telemetry::testing::Export| {
            let spans = export.spans();
            let span = spans.iter().find(|span| span.name == adc_sdk::SYNC_EVENT_SPAN_NAME)?;
            let event = span.events.iter().find(|event| event.name == "adc.event")?;
            event
                .attributes
                .iter()
                .find(|attribute| attribute.key.as_str() == "adc.event.value")
                .map(|attribute| attribute.value.to_string())
        };

        let export = crate::telemetry::testing::Export::start();
        tracing::info_span!(adc_sdk::ADC_TASK_SPAN_NAME).in_scope(|| {
            tracing::info_span!(adc_sdk::SYNC_EVENT_SPAN_NAME)
                .in_scope(|| adc_backend_core::record_event_value(&event));
        });
        assert_eq!(attribute(&export), Some(event.to_string()));
        drop(export);

        // At info level the value is neither built nor exported.
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder().with_simple_exporter(exporter.clone()).build();
        let layer = export_layer(provider.tracer("test"), tracing_subscriber::EnvFilter::new("info"));
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            tracing::info_span!(adc_sdk::ADC_TASK_SPAN_NAME).in_scope(|| {
                tracing::info_span!(adc_sdk::SYNC_EVENT_SPAN_NAME)
                    .in_scope(|| adc_backend_core::record_event_value(&event));
            });
        });
        let spans = exporter.get_finished_spans().unwrap();
        assert!(spans.iter().all(|span| span.events.is_empty()), "{spans:?}");
    }

    #[test]
    fn the_export_only_event_is_hidden_from_the_console() {
        use tracing::Level;
        use tracing_subscriber::layer::SubscriberExt;

        let buffer = crate::telemetry::testing::Buffer::default();
        let writer = buffer.clone();
        let layers = crate::logging::layers_with_writer(
            2,
            false,
            move || writer.clone(),
            tracing_subscriber::EnvFilter::new("trace"),
        );
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layers), || {
            tracing::event!(target: adc_backend_core::EXPORT_ONLY_TARGET, Level::DEBUG, "adc.event");
        });
        assert_eq!(buffer.text(), "");
    }
}
