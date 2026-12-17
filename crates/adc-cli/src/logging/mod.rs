//! Wires the library crates' `log::` calls into a `tracing-subscriber`
//! output. Also installs `IndicatifLayer` (`progress`'s spinners),
//! `sync_slots`/`sync_report`/`sync_debug` (interactive slots,
//! non-interactive `--verbose 1`/`2` sync rendering) and `http_debug`
//! (per-request detail), all sharing `IndicatifLayer::get_stderr_writer()`
//! so a log line never fights an active spinner for the same terminal line.
//!
//! `--verbose`: `0` silences everything, `1` shows warnings + spinners, `2`
//! adds `http_debug`'s per-request detail and forces non-interactive
//! rendering even on a real tty (see `progress::interactive`).

use std::io::{IsTerminal, Write};

use tracing_indicatif::IndicatifLayer;
use tracing_indicatif::writer::{IndicatifWriter, Stderr};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{FilterExt, filter_fn};
use tracing_subscriber::fmt::MakeWriter;

use crate::progress;
use crate::telemetry::{BoxedLayer, console_visible};

mod http_debug;
mod sync_debug;
pub mod sync_report;
pub mod sync_slots;
mod sync_span_fields;

/// Any `log::`-bridged line (a plain `log::warn!` in a library crate, say —
/// not one of our own spans) needs to suspend whichever `MultiProgress` is
/// actually on screen before printing, or it tears the output. `IndicatifLayer`
/// only knows how to suspend its own — `sync_slots` hand-rolls a separate
/// one while it's armed, so this checks that first and falls back to
/// `IndicatifLayer`'s otherwise.
struct RoutingWriter {
    fallback: IndicatifWriter<Stderr>,
}

impl<'a> MakeWriter<'a> for RoutingWriter {
    type Writer = Box<dyn Write + Send>;

    fn make_writer(&'a self) -> Self::Writer {
        match sync_slots::active_multi_progress() {
            Some(mp) => Box::new(IndicatifWriter::<Stderr>::new(mp)),
            None => Box::new(self.fallback.clone()),
        }
    }
}

/// The console filter when `RUST_LOG` does not say otherwise. At `--verbose 2`
/// every crate of this workspace logs at debug. It is deliberately a literal
/// of its own: the exporter has separate defaults, and changing those must not
/// change what the console prints.
fn console_spec(verbose: u8) -> &'static str {
    match verbose {
        0 => "off",
        1 => "warn",
        _ => {
            "warn,adc=debug,adc_sdk=debug,adc_differ=debug,adc_backend_core=debug,\
             adc_backend_apisix=debug,adc_backend_api7=debug,adc_converter_openapi=debug,\
             adc_controller=debug"
        }
    }
}

pub(crate) fn console_layers(verbose: u8) -> Vec<BoxedLayer> {
    let log_filter = console_spec(verbose);

    let indicatif_layer = IndicatifLayer::new();
    let show_progress = verbose > 0;

    // Mirrors `progress::interactive()` — can't call it directly, this runs
    // before `progress::set_verbose` does.
    let interactive = std::io::stderr().is_terminal() && verbose < 2;

    let routing_writer = RoutingWriter {
        fallback: indicatif_layer.get_stderr_writer(),
    };

    // `--verbose 0` is an absolute "silence everything" promise (see this
    // module's own doc comment), not a default `RUST_LOG` can override — an
    // unrelated `RUST_LOG` left in the environment (or loaded from a stray
    // `.env`) must not un-silence it.
    let env_filter = if verbose == 0 {
        EnvFilter::new(log_filter)
    } else {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(log_filter))
    };

    let mut layers = layers_with_writer(verbose, interactive, routing_writer, env_filter);
    layers.push(
        indicatif_layer
            .with_filter(filter_fn(move |metadata| {
                show_progress && draws_spinner(metadata.name())
            }))
            .boxed(),
    );
    layers
}

/// Every console layer except the spinner layer, which is tied to the real
/// terminal. `env_filter` only governs the text layer; the others pick their
/// spans by name.
pub(crate) fn layers_with_writer<W>(
    verbose: u8,
    interactive: bool,
    writer: W,
    env_filter: EnvFilter,
) -> Vec<BoxedLayer>
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    let sync_debug_layer = sync_debug::SyncDebugLayer.with_filter(filter_fn(move |metadata| {
        metadata.name() == adc_sdk::SYNC_EVENT_SPAN_NAME && !interactive && verbose == 2
    }));

    let sync_slots_layer = sync_slots::SyncSlotsLayer.with_filter(filter_fn(move |metadata| {
        metadata.name() == adc_sdk::SYNC_EVENT_SPAN_NAME && interactive && verbose > 0
    }));

    let sync_report_layer = sync_report::SyncReportLayer.with_filter(filter_fn(move |metadata| {
        metadata.name() == adc_sdk::SYNC_EVENT_SPAN_NAME && !interactive && verbose == 1
    }));

    // Also admits `sync_event`, not just `http_request`: tracing-subscriber's
    // per-layer filtering makes `Context::span(id).scope()` only walk
    // ancestors *this layer's own filter* accepts — `sync_debug::append`
    // needs to see the enclosing sync_event span, or it can never find it.
    let http_debug_layer = http_debug::HttpDebugLayer.with_filter(filter_fn(move |metadata| {
        verbose == 2
            && (metadata.name() == adc_backend_core::HTTP_REQUEST_SPAN_NAME
                || metadata.name() == adc_sdk::SYNC_EVENT_SPAN_NAME)
    }));

    let text_layer = tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_target(false)
        .without_time()
        .with_ansi(interactive)
        .with_filter(env_filter.and(filter_fn(console_visible)));

    vec![
        text_layer.boxed(),
        sync_debug_layer.boxed(),
        sync_slots_layer.boxed(),
        sync_report_layer.boxed(),
        http_debug_layer.boxed(),
    ]
}

/// `IndicatifLayer` draws a row for every span it accepts, including the
/// internal spans of dependencies such as `h2`, so only the spans created by
/// `progress` are allowed. Never add `http_request` here: `IndicatifLayer`
/// panics under concurrent spans of that name.
fn draws_spinner(span_name: &str) -> bool {
    matches!(
        span_name,
        progress::STAGE_SPAN_NAME | progress::INFO_SPAN_NAME
    )
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    #[test]
    fn only_progress_spans_draw_a_spinner() {
        assert!(draws_spinner(progress::STAGE_SPAN_NAME));
        assert!(draws_spinner(progress::INFO_SPAN_NAME));

        for name in [
            "Connection",
            "poll",
            "pop_frame",
            "popped",
            adc_sdk::SYNC_EVENT_SPAN_NAME,
            adc_sdk::ADC_TASK_SPAN_NAME,
            adc_backend_core::PHASE_SPAN_NAME,
            adc_backend_core::FETCH_SPAN_NAME,
            adc_backend_core::HTTP_REQUEST_SPAN_NAME,
        ] {
            assert!(!draws_spinner(name), "{name} should not draw a spinner");
        }
    }

    fn capture(verbose: u8, interactive: bool, with_root: bool) -> String {
        use crate::telemetry::testing::{Buffer, script};

        let buffer = Buffer::default();
        let writer = buffer.clone();
        let layers = layers_with_writer(
            verbose,
            interactive,
            move || writer.clone(),
            EnvFilter::new("trace"),
        );
        let subscriber = tracing_subscriber::registry().with(layers);
        tracing::subscriber::with_default(subscriber, || script(with_root));
        buffer.text()
    }

    #[test]
    fn a_task_root_span_never_changes_console_output() {
        for verbose in [0, 1, 2] {
            for interactive in [false, true] {
                let without = capture(verbose, interactive, false);
                let with = capture(verbose, interactive, true);
                assert!(without.contains("w outside"), "{without}");
                assert_eq!(
                    with, without,
                    "verbose {verbose}, interactive {interactive}"
                );
                assert!(!with.contains("internal"), "{with}");
            }
        }
    }

    #[test]
    fn the_default_console_spec_per_verbose() {
        assert_eq!(console_spec(0), "off");
        assert_eq!(console_spec(1), "warn");
        for verbose in [2, 3] {
            for target in [
                "adc",
                "adc_sdk",
                "adc_differ",
                "adc_backend_core",
                "adc_backend_apisix",
                "adc_backend_api7",
                "adc_converter_openapi",
                "adc_controller",
            ] {
                assert!(
                    console_spec(verbose).contains(&format!("{target}=debug")),
                    "{target}"
                );
            }
            assert!(
                tracing_subscriber::EnvFilter::try_new(console_spec(verbose)).is_ok()
            );
        }
    }
}
