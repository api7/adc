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

/// Reads one environment variable.
type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Installs the global subscriber for `mode`. A second install is ignored.
pub(crate) fn init(mode: Mode) -> Guard {
    let (layers, guard) = build(mode, &|key| std::env::var(key).ok());
    // Fails only when a global subscriber exists already, and that one stays.
    let _ = tracing_subscriber::registry().with(layers).try_init();
    guard
}

fn build(mode: Mode, env: Env<'_>) -> (Vec<BoxedLayer>, Guard) {
    let mut layers = match mode {
        Mode::Cli { verbose } => logging::console_layers(verbose),
        Mode::IngressServer => {
            let level = env("ADC_INGRESS_LOG_LEVEL").unwrap_or_else(|| "info".to_string());
            vec![server::logging::console_layer(&level, std::io::stdout)]
        }
        Mode::Controller { format } => {
            let filter = controller_logging::filter(env("RUST_LOG").as_deref());
            vec![controller_logging::console_layer(
                format,
                std::io::stderr,
                filter,
            )]
        }
    };
    let mut guard = Guard { provider: None };
    if let Some((layer, provider)) = exporter(mode, env) {
        layers.push(layer);
        guard.provider = Some(provider);
    }
    (layers, guard)
}

/// The exporter layer and its provider, when the environment asks for one.
/// A provider that cannot be built disables export without any output.
/// `--verbose 0` exports nothing, so it builds nothing either.
fn exporter(mode: Mode, env: Env<'_>) -> Option<(BoxedLayer, SdkTracerProvider)> {
    if matches!(mode, Mode::Cli { verbose: 0 }) {
        return None;
    }
    let target = config::export_target(env)?;
    let (name, filter) = match mode {
        Mode::Cli { verbose } => (
            "cli",
            filter::cli_export_filter(verbose, env("RUST_LOG").as_deref()),
        ),
        Mode::IngressServer => {
            let level = env("ADC_INGRESS_LOG_LEVEL").unwrap_or_else(|| "info".to_string());
            ("ingress-server", filter::shared_export_filter(&level))
        }
        Mode::Controller { .. } => {
            let spec = env("RUST_LOG").unwrap_or_else(|| "info".to_string());
            ("controller", filter::shared_export_filter(&spec))
        }
    };
    let provider = otlp::provider(name, &target)?;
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
        otel.status_code = tracing::field::Empty,
        otel.status_description = tracing::field::Empty,
    )
}

/// Runs one server request under its task root span, which follows the
/// OpenTelemetry HTTP server conventions: kind `SERVER`, named
/// `{method} {route}`. Only a 5xx response marks the span failed, a 4xx
/// leaves it unset.
pub(crate) async fn run_request(
    task: &'static str,
    method: &'static str,
    route: &'static str,
    handle: impl std::future::Future<Output = axum::response::Response>,
) -> axum::response::Response {
    use opentelemetry_semantic_conventions::attribute as semconv;
    use tracing::Instrument;

    let span = tracing::info_span!(
        adc_sdk::ADC_TASK_SPAN_NAME,
        adc.task = task,
        adc.mode = "ingress-server",
        otel.name = %format!("{method} {route}"),
        otel.kind = "server",
        { semconv::HTTP_REQUEST_METHOD } = method,
        { semconv::HTTP_ROUTE } = route,
        { semconv::HTTP_RESPONSE_STATUS_CODE } = tracing::field::Empty,
        { semconv::ERROR_TYPE } = tracing::field::Empty,
        otel.status_code = tracing::field::Empty,
        otel.status_description = tracing::field::Empty,
    );
    let response = handle.instrument(span.clone()).await;
    let status = response.status().as_u16();
    span.record(semconv::HTTP_RESPONSE_STATUS_CODE, i64::from(status));
    if status >= 500 {
        span.record(semconv::ERROR_TYPE, status.to_string());
        adc_backend_core::record_failure(&span, &format!("HTTP {status}"));
    }
    response
}

/// Console layers must not show task root, phase or fetch group spans, the export only events (they would add a span prefix
/// to every line) or the exporter's own diagnostics.
pub(crate) fn console_visible(metadata: &Metadata<'_>) -> bool {
    metadata.name() != adc_sdk::ADC_TASK_SPAN_NAME
        && metadata.name() != adc_backend_core::PHASE_SPAN_NAME
        && metadata.name() != adc_backend_core::FETCH_SPAN_NAME
        && metadata.target() != adc_backend_core::EXPORT_ONLY_TARGET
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
    /// script runs inside a task root span, and the last event inside a phase
    /// span of it.
    pub(crate) fn script(with_root: bool) {
        let body = || {
            tracing::warn!("w outside");
            tracing::info!("i outside");
            tracing::debug!("d outside");
            let sync = tracing::info_span!(
                adc_sdk::SYNC_EVENT_SPAN_NAME,
                adc.resource.type = "route",
                adc.resource.name = "r1"
            );
            sync.in_scope(|| {
                tracing::warn!("w inside");
                tracing::info!("i inside");
                tracing::debug!("d inside");
            });
            tracing::warn!(target: "opentelemetry_sdk", "internal");
            let phase = || tracing::warn!("w in phase");
            if with_root {
                adc_backend_core::phase_span("dump").in_scope(phase);
            } else {
                phase();
            }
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

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn console_layers_hide_spans_that_exist_for_export() {
        testing::ensure_global_default();
        let task = tracing::info_span!(adc_sdk::ADC_TASK_SPAN_NAME);
        let phase = tracing::info_span!(adc_backend_core::PHASE_SPAN_NAME);
        let fetch = adc_backend_core::fetch_span("Fetch services");
        let request = tracing::info_span!(adc_backend_core::HTTP_REQUEST_SPAN_NAME);

        assert!(!console_visible(task.metadata().unwrap()));
        assert!(!console_visible(phase.metadata().unwrap()));
        assert!(!console_visible(fetch.metadata().unwrap()));
        assert!(console_visible(request.metadata().unwrap()));
    }

    #[test]
    fn every_mode_builds_its_console_layers() {
        let (cli, _guard) = build(Mode::Cli { verbose: 1 }, &no_env);
        assert!(
            cli.len() > 1,
            "the text layer, the sync layers and the spinner layer"
        );
        let (server, _guard) = build(Mode::IngressServer, &no_env);
        assert_eq!(server.len(), 1);
        let (controller, _guard) = build(
            Mode::Controller {
                format: LogFormat::Json,
            },
            &no_env,
        );
        assert_eq!(controller.len(), 1);
    }

    #[test]
    fn shutdown_without_an_exporter_is_a_no_op_and_drop_is_safe() {
        let (_, guard) = build(Mode::IngressServer, &no_env);
        guard.shutdown();
        let (_, guard) = build(Mode::IngressServer, &no_env);
        drop(guard);
    }

    fn endpoint_env(key: &str) -> Option<String> {
        (key == "OTEL_EXPORTER_OTLP_ENDPOINT").then(|| "http://127.0.0.1:9".to_string())
    }

    #[test]
    fn verbose_zero_builds_no_exporter_even_with_an_endpoint() {
        let (layers, guard) = build(Mode::Cli { verbose: 0 }, &endpoint_env);
        let (without, _) = build(Mode::Cli { verbose: 0 }, &no_env);
        assert_eq!(layers.len(), without.len());
        assert!(guard.provider.is_none());
    }

    #[test]
    fn an_endpoint_adds_one_exporter_layer() {
        let (layers, guard) = build(Mode::IngressServer, &endpoint_env);
        assert_eq!(layers.len(), 2);
        assert!(guard.provider.is_some());
    }

    #[test]
    fn installing_the_export_layer_never_changes_the_console_output() {
        use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};

        for verbose in [1, 2] {
            for interactive in [false, true] {
                let run = |export: bool| {
                    let buffer = testing::Buffer::default();
                    let writer = buffer.clone();
                    let mut layers = logging::layers_with_writer(
                        verbose,
                        interactive,
                        move || writer.clone(),
                        tracing_subscriber::EnvFilter::new("trace"),
                    );
                    if export {
                        let provider = SdkTracerProvider::builder()
                            .with_simple_exporter(InMemorySpanExporter::default())
                            .build();
                        layers.push(otlp::export_layer(
                            provider.tracer("test"),
                            tracing_subscriber::EnvFilter::new("trace"),
                        ));
                    }
                    let subscriber = tracing_subscriber::registry().with(layers);
                    tracing::subscriber::with_default(subscriber, || testing::script(true));
                    buffer.text()
                };
                assert_eq!(run(false), run(true), "verbose {verbose} interactive {interactive}");
            }
        }
    }
}
