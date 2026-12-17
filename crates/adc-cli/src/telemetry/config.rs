//! Which exporter the environment turns on.

use std::path::PathBuf;

/// Where traces go.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ExportTarget {
    /// An OTLP HTTP endpoint, handled by the SDK exporter.
    Otlp,
    /// OTLP JSON Lines appended to this file.
    File(PathBuf),
}

/// `get` reads one environment variable. `OTEL_SDK_DISABLED=true` turns
/// export off. The effective endpoint is the traces one, else the general
/// one. A `file:///absolute/path` endpoint is taken before the SDK sees it
/// and writes JSON Lines to that path, anything else goes to the SDK's OTLP
/// HTTP exporter.
pub(crate) fn export_target(get: &dyn Fn(&str) -> Option<String>) -> Option<ExportTarget> {
    if get("OTEL_SDK_DISABLED").is_some_and(|value| value.trim().eq_ignore_ascii_case("true")) {
        return None;
    }
    let endpoint = [
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
    ]
    .into_iter()
    .filter_map(get)
    .find(|value| !value.trim().is_empty())?;
    let endpoint = endpoint.trim();
    if endpoint
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
    {
        return file_path(endpoint).map(ExportTarget::File);
    }
    Some(ExportTarget::Otlp)
}

/// The path of a `file:///absolute/path` URL. Relative paths, a host part
/// and the bare root are not accepted.
fn file_path(url: &str) -> Option<PathBuf> {
    let (scheme, path) = (url.get(..7)?, url.get(7..)?);
    (scheme.eq_ignore_ascii_case("file://") && path.starts_with('/') && path.len() > 1)
        .then(|| path.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(vars: &[(&str, &str)]) -> Option<ExportTarget> {
        export_target(&|key| {
            vars.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn an_endpoint_variable_turns_the_otlp_export_on() {
        assert_eq!(target(&[]), None);
        assert_eq!(
            target(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://localhost:4318")]),
            Some(ExportTarget::Otlp)
        );
        assert_eq!(
            target(&[(
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "http://localhost:4318/v1/traces"
            )]),
            Some(ExportTarget::Otlp)
        );
    }

    #[test]
    fn an_empty_endpoint_leaves_the_export_off() {
        assert_eq!(target(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "  ")]), None);
    }

    #[test]
    fn a_file_url_endpoint_selects_the_file_export_instead_of_otlp() {
        assert_eq!(
            target(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "file:///work/trace.jsonl")]),
            Some(ExportTarget::File("/work/trace.jsonl".into()))
        );
        assert_eq!(
            target(&[("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "file:///work/t.jsonl")]),
            Some(ExportTarget::File("/work/t.jsonl".into()))
        );
    }

    #[test]
    fn the_traces_endpoint_wins_over_the_general_one() {
        let vars = [
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "file:///work/trace.jsonl"),
            (
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "http://localhost:4318/v1/traces",
            ),
        ];
        assert_eq!(target(&vars), Some(ExportTarget::Otlp));
    }

    #[test]
    fn a_file_url_that_is_not_an_absolute_path_turns_nothing_on() {
        for value in [
            "file://host/x.jsonl",
            "file:relative.jsonl",
            "file://",
            "file:///",
        ] {
            assert_eq!(
                target(&[("OTEL_EXPORTER_OTLP_ENDPOINT", value)]),
                None,
                "{value}"
            );
        }
    }

    #[test]
    fn a_non_ascii_endpoint_is_not_a_file_url_and_does_not_panic() {
        assert_eq!(
            target(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "観測.example:4318")]),
            Some(ExportTarget::Otlp)
        );
    }

    #[test]
    fn the_sdk_disabled_switch_wins() {
        let vars = [
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://localhost:4318"),
            ("OTEL_SDK_DISABLED", "TRUE"),
        ];
        assert_eq!(target(&vars), None);
    }
}
