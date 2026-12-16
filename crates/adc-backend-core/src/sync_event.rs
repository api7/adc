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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing_subscriber::Layer;
    use tracing_subscriber::layer::{Context, SubscriberExt};

    use super::record_sync_event_outcome;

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
