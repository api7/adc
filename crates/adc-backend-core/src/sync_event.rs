use adc_sdk::{Event, EventType};

/// The event's main `PUT` answered with this status, read as what it did.
/// The APISIX Admin API, and API7 EE control planes new enough to make the
/// same distinction, answer 201 when the `PUT` created the resource and 200
/// when it replaced an existing one. `None` for anything else.
pub fn put_outcome(status: u16) -> Option<EventType> {
    match status {
        201 => Some(EventType::Create),
        200 => Some(EventType::Update),
        _ => None,
    }
}

/// Records on the current `SYNC_EVENT_SPAN_NAME` span what the event's main
/// request actually did, in `adc.event.applied_as` and the exported name,
/// so every renderer counts and names the event by its outcome. The span
/// must declare `adc.event.applied_as` as an empty field.
///
/// A planned create that replaced an existing resource also warns: the
/// diff did not see that resource because it was outside the compared set,
/// typically excluded by a label selector or a resource-type filter, and
/// the sync has now overwritten it.
pub fn record_applied_as(event: &Event, applied: EventType) {
    let span = tracing::Span::current();
    span.record("adc.event.applied_as", tracing::field::debug(applied));
    span.record(
        "otel.name",
        sync_event_name(applied, event.resource_type, &event.resource_name),
    );
    if event.event_type() == EventType::Create && applied == EventType::Update {
        tracing::warn!(
            "{} \"{}\" (id {:?}): replaced an existing resource with the same ID that was outside the compared set, for example excluded by the label selector or resource-type filters; counted as an update",
            event.resource_type,
            event.resource_name,
            event.resource_id,
        );
    }
}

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

    /// Every span field recorded and every event message emitted while
    /// `record_applied_as(event, applied)` runs inside a sync_event span.
    fn applied(planned: adc_sdk::EventKind, applied: adc_sdk::EventType) -> (Vec<String>, Vec<String>) {
        #[derive(Clone, Default)]
        struct Messages(Arc<Mutex<Vec<String>>>);
        impl<S: tracing::Subscriber> Layer<S> for Messages {
            fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
                struct Message<'a>(&'a mut Vec<String>);
                impl Visit for Message<'_> {
                    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                        if field.name() == "message" {
                            self.0.push(format!("{value:?}"));
                        }
                    }
                }
                event.record(&mut Message(&mut self.0.lock().unwrap()));
            }
        }

        let fields = Recorded::default();
        let messages = Messages::default();
        let subscriber = tracing_subscriber::registry().with(fields.clone()).with(messages.clone());
        let event = adc_sdk::Event::new(adc_sdk::ResourceType::Route, planned, "r1-id", "r1");
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                "sync_event",
                otel.name = "Create route \"r1\"",
                adc.event.applied_as = tracing::field::Empty,
            );
            let _entered = span.enter();
            super::record_applied_as(&event, applied);
        });
        let fields = fields.0.lock().unwrap().clone();
        let messages = messages.0.lock().unwrap().clone();
        (fields, messages)
    }

    #[test]
    fn a_create_that_replaced_a_resource_is_renamed_and_warns() {
        let (fields, messages) = applied(
            adc_sdk::EventKind::Create { new_value: serde_json::json!({}) },
            adc_sdk::EventType::Update,
        );
        assert_eq!(fields, ["adc.event.applied_as=Update", "otel.name=\"Update route \\\"r1\\\"\""]);
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(messages[0].contains("route \"r1\" (id \"r1-id\")"), "{messages:?}");
        assert!(messages[0].contains("replaced an existing resource with the same ID"), "{messages:?}");
        assert!(messages[0].contains("label selector or resource-type filters"), "{messages:?}");
    }

    #[test]
    fn a_create_that_created_the_resource_does_not_warn() {
        let (fields, messages) = applied(
            adc_sdk::EventKind::Create { new_value: serde_json::json!({}) },
            adc_sdk::EventType::Create,
        );
        assert_eq!(fields[0], "adc.event.applied_as=Create");
        assert!(messages.is_empty(), "{messages:?}");
    }

    #[test]
    fn the_put_status_tells_create_from_replace() {
        assert_eq!(super::put_outcome(201), Some(adc_sdk::EventType::Create));
        assert_eq!(super::put_outcome(200), Some(adc_sdk::EventType::Update));
        assert_eq!(super::put_outcome(204), None);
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
