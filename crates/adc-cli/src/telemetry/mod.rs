//! Trace export and the single place subscriber layers are assembled.

mod config;
mod file;
mod filter;
mod otlp;
mod rooted;

use std::time::Duration;

use adc_controller::LogFormat;
use opentelemetry::trace::TracerProvider as _;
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
    let mut layers = layers;
    let mut guard = Guard { provider: None };
    if let Some((layer, provider)) = exporter(mode) {
        layers.push(layer);
        guard.provider = Some(provider);
    }
    (layers, guard)
}

/// The exporter layer and its provider, when the environment asks for one.
/// A provider that cannot be built disables export without any output.
fn exporter(mode: Mode) -> Option<(BoxedLayer, SdkTracerProvider)> {
    let config = config::ExportConfig::from_env(|key| std::env::var(key).ok());
    if !config.otlp && config.file.is_none() {
        return None;
    }
    let (name, filter) = match mode {
        Mode::Cli { verbose } => (
            "cli",
            filter::cli_export_filter(verbose, std::env::var("RUST_LOG").ok().as_deref()),
        ),
        Mode::IngressServer => {
            let level =
                std::env::var("ADC_INGRESS_LOG_LEVEL").unwrap_or_else(|_| "info".to_string());
            ("ingress-server", filter::shared_export_filter(&level))
        }
        Mode::Controller { .. } => {
            let spec = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string());
            ("controller", filter::shared_export_filter(&spec))
        }
    };
    let provider = otlp::provider(name, &config)?;
    let layer = otlp::export_layer(provider.tracer("adc"), filter);
    Some((layer, provider))
}

/// Every layer is built against `Registry` and boxed, so layers from the
/// different modes and the exporter compose in one `Vec` in any order.
pub(crate) type BoxedLayer = Box<dyn Layer<Registry> + Send + Sync>;

/// The root span of one task. `task` is the command or request name and
/// `mode` is the process mode.
pub(crate) fn task_span(task: &'static str, mode: &'static str) -> tracing::Span {
    tracing::info_span!(
        adc_sdk::ADC_TASK_SPAN_NAME,
        adc.task = task,
        adc.mode = mode,
        otel.name = %format!("adc {task}"),
    )
}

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

    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
    use tracing::subscriber::DefaultGuard;
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::layer::SubscriberExt;

    /// Installs a global default subscriber that enables everything and
    /// records nothing. A callsite first hit by a test thread without any
    /// subscriber would otherwise be cached as disabled for the whole process,
    /// and spans created later under a thread local subscriber would vanish.
    pub(crate) fn ensure_global_default() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
        });
    }

    /// Installs a thread local subscriber exporting everything (`trace`) into
    /// memory until the value is dropped.
    pub(crate) struct Export {
        provider: SdkTracerProvider,
        exporter: InMemorySpanExporter,
        _guard: DefaultGuard,
    }

    impl Export {
        pub(crate) fn start() -> Self {
            ensure_global_default();
            let exporter = InMemorySpanExporter::default();
            let provider = SdkTracerProvider::builder()
                .with_simple_exporter(exporter.clone())
                .build();
            let layer = super::otlp::export_layer(provider.tracer("test"), EnvFilter::new("trace"));
            let guard =
                tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
            Self {
                provider,
                exporter,
                _guard: guard,
            }
        }

        pub(crate) fn spans(&self) -> Vec<SpanData> {
            self.provider.force_flush().unwrap();
            self.exporter.get_finished_spans().unwrap()
        }
    }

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
