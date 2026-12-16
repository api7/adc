//! Trace export and the single place subscriber layers are assembled.

mod filter;
mod rooted;

use std::time::Duration;

use adc_controller::LogFormat;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing::Metadata;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{Layer, Registry};

use crate::{controller_logging, logging, server};

/// How long `Guard::shutdown` waits for the exporter to flush.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
pub(crate) enum Mode {
    Cli { verbose: u8 },
    IngressServer,
    Controller { format: LogFormat },
}

/// Flushes the exporter. Hold it until the end of `main`: `process::exit`
/// skips destructors, so call `shutdown` before any exit.
pub(crate) struct Guard {
    provider: Option<SdkTracerProvider>,
}

impl Guard {
    pub(crate) fn shutdown(mut self) {
        self.flush();
    }

    fn flush(&mut self) {
        if let Some(provider) = self.provider.take() {
            // A failed or slow export must not change the exit code or the output.
            let _ = provider.shutdown_with_timeout(SHUTDOWN_TIMEOUT);
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Installs the global subscriber for `mode`. A second install is ignored.
pub(crate) fn init(mode: Mode) -> Guard {
    let (layers, guard) = build(mode);
    let _ = tracing_subscriber::registry().with(layers).try_init();
    guard
}

fn build(mode: Mode) -> (Vec<BoxedLayer>, Guard) {
    let layers = match mode {
        Mode::Cli { verbose } => logging::console_layers(verbose),
        Mode::IngressServer => {
            let level =
                std::env::var("ADC_INGRESS_LOG_LEVEL").unwrap_or_else(|_| "info".to_string());
            vec![server::logging::console_layer(&level, std::io::stdout)]
        }
        Mode::Controller { format } => {
            let spec = std::env::var("RUST_LOG").ok();
            let filter = controller_logging::filter(spec.as_deref());
            vec![controller_logging::console_layer(
                format,
                std::io::stderr,
                filter,
            )]
        }
    };
    (layers, Guard { provider: None })
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mode_builds_its_console_layers() {
        let (cli, _guard) = build(Mode::Cli { verbose: 1 });
        assert!(
            cli.len() > 1,
            "the text layer, the sync layers and the spinner layer"
        );
        let (server, _guard) = build(Mode::IngressServer);
        assert_eq!(server.len(), 1);
        let (controller, _guard) = build(Mode::Controller {
            format: LogFormat::Json,
        });
        assert_eq!(controller.len(), 1);
    }

    #[test]
    fn shutdown_without_an_exporter_is_a_no_op_and_drop_is_safe() {
        let (_, guard) = build(Mode::IngressServer);
        guard.shutdown();
        let (_, guard) = build(Mode::IngressServer);
        drop(guard);
    }
}
