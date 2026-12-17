/// The exported name of a `SYNC_EVENT_SPAN_NAME` span, such as
/// `Create route "orders-list"`. It matches how the console names the event.
pub fn sync_event_name(
    event_type: impl std::fmt::Debug,
    resource_type: impl std::fmt::Display,
    resource_name: &str,
) -> String {
    format!("{event_type:?} {resource_type} \"{resource_name}\"")
}

/// Records the outcome of one `SYNC_EVENT_SPAN_NAME` span using the OTel
/// status fields. The span must declare `otel.status_code` and
/// `otel.status_description` as empty fields.
pub fn record_sync_event_outcome(span: &tracing::Span, error: Option<&str>) {
    match error {
        Some(error) => {
            span.record("otel.status_code", "ERROR");
            span.record("otel.status_description", error);
        }
        None => {
            span.record("otel.status_code", "OK");
        }
    }
}

/// The target of events that exist only for trace export. Console layers
/// hide this target. It sits under `adc_backend_core`, so any filter that
/// admits that crate at debug admits these events too.
pub const EXPORT_ONLY_TARGET: &str = "adc_backend_core::export_only";

const EVENT_VALUE_KEY: &str = "adc.event.value";

/// Attaches the whole `Event` to the current `sync_event` span as a span
/// event named `adc.event` with the JSON in `adc.event.value`. Debug level
/// only, because the value is a full resource body.
pub fn record_event_value(event: &impl serde::Serialize) {
    if !tracing::enabled!(target: EXPORT_ONLY_TARGET, tracing::Level::DEBUG) {
        return;
    }
    // An event that cannot be serialized is left out. Tracing must not fail a sync.
    if let Ok(json) = serde_json::to_string(event) {
        tracing::event!(target: EXPORT_ONLY_TARGET, tracing::Level::DEBUG, { EVENT_VALUE_KEY } = %json, "adc.event");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing_subscriber::Layer;
    use tracing_subscriber::layer::{Context, SubscriberExt};

    use super::{record_sync_event_outcome, sync_event_name};

    #[test]
    fn the_event_name_carries_the_resource_name() {
        #[derive(Debug)]
        enum Kind {
            Create,
        }
        assert_eq!(
            sync_event_name(Kind::Create, "route", "orders-list"),
            "Create route \"orders-list\""
        );
    }

    #[derive(Clone, Default)]
    struct Recorded(Arc<Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> Layer<S> for Recorded {
        fn on_record(
            &self,
            _id: &tracing::span::Id,
            values: &tracing::span::Record<'_>,
            _ctx: Context<'_, S>,
        ) {
            struct Fields<'a>(&'a mut Vec<String>);
            impl Visit for Fields<'_> {
                fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                    self.0.push(format!("{}={value:?}", field.name()));
                }
            }
            values.record(&mut Fields(&mut self.0.lock().unwrap()));
        }
    }

    fn recorded(error: Option<&str>) -> Vec<String> {
        let capture = Recorded::default();
        let subscriber = tracing_subscriber::registry().with(capture.clone());
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                "sync_event",
                otel.status_code = tracing::field::Empty,
                otel.status_description = tracing::field::Empty,
            );
            record_sync_event_outcome(&span, error);
        });
        capture.0.lock().unwrap().clone()
    }

    #[test]
    fn a_successful_event_records_an_ok_status_only() {
        assert_eq!(recorded(None), ["otel.status_code=\"OK\""]);
    }

    #[test]
    fn a_failed_event_records_an_error_status_and_its_description() {
        assert_eq!(
            recorded(Some("boom")),
            [
                "otel.status_code=\"ERROR\"",
                "otel.status_description=\"boom\""
            ]
        );
    }
}
