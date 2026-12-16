//! Trace export and the single place subscriber layers are assembled.

mod filter;
mod rooted;

use tracing::Metadata;
use tracing_subscriber::{Layer, Registry};

/// Every layer is built against `Registry` and boxed, so layers from the
/// different modes and the exporter compose in one `Vec` in any order.
pub(crate) type BoxedLayer = Box<dyn Layer<Registry> + Send + Sync>;

/// Console layers must not show task root spans (they would add a span prefix
/// to every line) or the exporter's own diagnostics.
pub(crate) fn console_visible(metadata: &Metadata<'_>) -> bool {
    metadata.name() != adc_sdk::ADC_TASK_SPAN_NAME
        && !metadata.target().starts_with("opentelemetry")
}

#[cfg(test)]
pub(crate) mod testing {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    pub(crate) struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Buffer {
        pub(crate) fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    /// Emits events at every level outside and inside a `sync_event` span, plus
    /// one event from the exporter's namespace. With `with_root` the whole
    /// script runs inside a task root span.
    pub(crate) fn script(with_root: bool) {
        let body = || {
            tracing::warn!("w outside");
            tracing::info!("i outside");
            tracing::debug!("d outside");
            let sync = tracing::info_span!(
                adc_sdk::SYNC_EVENT_SPAN_NAME,
                resource_type = "route",
                resource_name = "r1"
            );
            sync.in_scope(|| {
                tracing::warn!("w inside");
                tracing::info!("i inside");
                tracing::debug!("d inside");
            });
            tracing::warn!(target: "opentelemetry_sdk", "internal");
        };
        if with_root {
            tracing::info_span!(adc_sdk::ADC_TASK_SPAN_NAME, adc.task = "sync").in_scope(body);
        } else {
            body();
        }
    }
}
