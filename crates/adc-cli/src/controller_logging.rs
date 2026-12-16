//! Logging for `adc controller`: a long running process, so it logs
//! like a server (timestamps, targets, `info` by default) rather than like
//! the one-shot commands.

use adc_controller::LogFormat;
use tracing::Subscriber;
use tracing_subscriber::filter::{FilterExt, filter_fn};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::{EnvFilter, Layer};

use crate::telemetry::{BoxedLayer, console_visible};

/// `spec` is the value of `RUST_LOG`. An unset or invalid value means `info`.
fn filter(spec: Option<&str>) -> EnvFilter {
    spec.and_then(|spec| EnvFilter::try_new(spec).ok())
        .unwrap_or_else(|| EnvFilter::new("info"))
}

pub(crate) fn console_layer<W>(format: LogFormat, writer: W, filter: EnvFilter) -> BoxedLayer
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    let filter = filter.and(filter_fn(|metadata| console_visible(metadata)));
    let layer = tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_ansi(false);
    match format {
        LogFormat::Text => layer.with_filter(filter).boxed(),
        LogFormat::Json => layer.json().with_filter(filter).boxed(),
    }
}

fn subscriber<W>(
    format: LogFormat,
    writer: W,
    filter: EnvFilter,
) -> Box<dyn Subscriber + Send + Sync>
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    Box::new(tracing_subscriber::registry().with(console_layer(format, writer, filter)))
}

pub fn init(format: LogFormat) {
    let spec = std::env::var("RUST_LOG").ok();
    let subscriber = subscriber(format, std::io::stderr, filter(spec.as_deref()));
    // A second global subscriber would be a bug in `main`, not a reason to fail the controller.
    let _ = tracing::subscriber::set_global_default(subscriber);
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn capture(format: LogFormat, spec: Option<&str>) -> String {
        let buffer = Buffer::default();
        let writer = buffer.clone();
        let subscriber = subscriber(format, move || writer.clone(), filter(spec));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(namespace = "default", name = "sample", "pass finished");
            tracing::debug!("a debug line");
        });
        let bytes = buffer.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn info_is_shown_and_debug_is_not_by_default() {
        let output = capture(LogFormat::Text, None);
        assert!(output.contains("pass finished"), "{output}");
        assert!(!output.contains("a debug line"), "{output}");
    }

    #[test]
    fn rust_log_raises_the_level() {
        let output = capture(LogFormat::Text, Some("debug"));
        assert!(output.contains("a debug line"), "{output}");
    }

    #[test]
    fn an_invalid_rust_log_falls_back_to_info() {
        let output = capture(LogFormat::Text, Some("not=a=valid=filter"));
        assert!(output.contains("pass finished"), "{output}");
        assert!(!output.contains("a debug line"), "{output}");
    }

    #[test]
    fn text_lines_carry_a_timestamp_the_target_and_the_fields() {
        let output = capture(LogFormat::Text, None);
        assert!(output.contains("INFO"), "{output}");
        assert!(output.contains("adc::controller_logging"), "{output}");
        assert!(output.contains("namespace=\"default\""), "{output}");
        let first = output.lines().next().unwrap();
        assert!(
            first.chars().next().unwrap().is_ascii_digit(),
            "a leading timestamp: {first}"
        );
    }

    #[test]
    fn json_lines_parse_and_carry_the_fields() {
        let output = capture(LogFormat::Json, None);
        let line: serde_json::Value = serde_json::from_str(output.lines().next().unwrap()).unwrap();
        assert_eq!(line["fields"]["message"], "pass finished");
        assert_eq!(line["fields"]["namespace"], "default");
        assert_eq!(line["level"], "INFO");
    }

    fn capture_script(format: LogFormat, with_root: bool) -> String {
        use crate::telemetry::testing::{Buffer, script};

        let buffer = Buffer::default();
        let writer = buffer.clone();
        let subscriber = subscriber(format, move || writer.clone(), filter(Some("trace")));
        tracing::subscriber::with_default(subscriber, || script(with_root));
        let timestamp = regex::Regex::new(r"\d{4}-\d\d-\d\dT[\d:.]+Z").unwrap();
        timestamp.replace_all(&buffer.text(), "TS").into_owned()
    }

    #[test]
    fn a_task_root_span_never_changes_controller_console_output() {
        for format in [LogFormat::Text, LogFormat::Json] {
            let without = capture_script(format, false);
            let with = capture_script(format, true);
            assert!(without.contains("w outside"), "{without}");
            assert_eq!(with, without, "{format:?}");
            assert!(!with.contains("internal"), "{with}");
            assert!(!with.contains("adc_task"), "{with}");
        }
    }
}
