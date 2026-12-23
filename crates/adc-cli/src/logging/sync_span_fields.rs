//! `SYNC_EVENT_SPAN_NAME`'s fields, shared by `sync_slots`/`sync_report`/`sync_debug`
//! — each attaches one of these to the span's extensions and decodes it the
//! same way, only the rendering differs.

use tracing::field::{Field, Visit};

#[derive(Default)]
pub struct SpanFields {
    pub resource_type: String,
    pub resource_name: String,
    pub event_type: String,
    /// What the event's main request actually did, when the backend could
    /// tell. Overrides `event_type` everywhere the event is counted or named.
    pub applied_as: Option<String>,
    /// The deleted parent that removed this resource. Set only for an event
    /// that sends no request of its own.
    pub cascaded_by: Option<String>,
    pub error: Option<String>,
}

impl SpanFields {
    /// The type the event counts as: its outcome when known, its planned
    /// type otherwise.
    pub fn outcome_type(&self) -> &str {
        self.applied_as.as_deref().unwrap_or(&self.event_type)
    }

    pub fn display(&self) -> String {
        format!(
            "{} {} \"{}\"",
            self.outcome_type(), self.resource_type, self.resource_name
        )
    }
}

impl Visit for SpanFields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "adc.resource.type" => self.resource_type = value.to_string(),
            "adc.resource.name" => self.resource_name = value.to_string(),
            "adc.event.type" => self.event_type = value.to_string(),
            "adc.event.applied_as" => self.applied_as = Some(value.to_string()),
            "adc.cascaded_by" => self.cascaded_by = Some(value.to_string()),
            "otel.status_description" => self.error = Some(value.to_string()),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "adc.resource.type" => self.resource_type = format!("{value:?}"),
            "adc.resource.name" => self.resource_name = format!("{value:?}"),
            "adc.event.type" => self.event_type = format!("{value:?}"),
            "adc.event.applied_as" => self.applied_as = Some(format!("{value:?}")),
            "adc.cascaded_by" => self.cascaded_by = Some(format!("{value:?}")),
            "otel.status_description" => self.error = Some(format!("{value:?}")),
            _ => {}
        }
    }

    fn record_bool(&mut self, _field: &Field, _value: bool) {}
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::Layer;
    use tracing_subscriber::layer::{Context, SubscriberExt};

    use super::SpanFields;

    #[derive(Clone, Default)]
    struct Probe(Arc<Mutex<SpanFields>>);

    impl<S: tracing::Subscriber> Layer<S> for Probe {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::span::Id,
            _ctx: Context<'_, S>,
        ) {
            attrs.record(&mut *self.0.lock().unwrap());
        }

        fn on_record(
            &self,
            _id: &tracing::span::Id,
            values: &tracing::span::Record<'_>,
            _ctx: Context<'_, S>,
        ) {
            values.record(&mut *self.0.lock().unwrap());
        }
    }

    fn decoded(record: impl FnOnce(&tracing::Span)) -> SpanFields {
        let probe = Probe::default();
        let subscriber = tracing_subscriber::registry().with(probe.clone());
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                "sync_event",
                adc.resource.type = "route",
                adc.resource.name = "r1",
                adc.event.type = "Create",
                adc.event.applied_as = tracing::field::Empty,
                otel.status_code = tracing::field::Empty,
                otel.status_description = tracing::field::Empty,
            );
            record(&span);
        });
        std::mem::take(&mut *probe.0.lock().unwrap())
    }

    #[test]
    fn the_status_description_is_the_error_text() {
        let fields = decoded(|span| {
            span.record("otel.status_code", "ERROR");
            span.record("otel.status_description", "boom");
        });
        assert_eq!(fields.error.as_deref(), Some("boom"));
        assert_eq!(fields.display(), "Create route \"r1\"");
    }

    #[test]
    fn a_reported_outcome_names_the_event() {
        let fields = decoded(|span| {
            span.record("adc.event.applied_as", tracing::field::debug(adc_sdk::EventType::Update));
        });
        assert_eq!(fields.outcome_type(), "Update");
        assert_eq!(fields.display(), "Update route \"r1\"");
    }

    #[test]
    fn without_an_outcome_the_planned_type_names_the_event() {
        let fields = decoded(|_| {});
        assert_eq!(fields.applied_as, None);
        assert_eq!(fields.display(), "Create route \"r1\"");
    }

    #[test]
    fn an_ok_status_leaves_the_error_unset() {
        let fields = decoded(|span| {
            span.record("otel.status_code", "OK");
        });
        assert_eq!(fields.error, None);
    }
}
