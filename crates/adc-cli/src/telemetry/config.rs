//! Which exporters the environment turns on.

/// Standard OpenTelemetry variables decide whether and where traces go.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ExportConfig {
    /// Export to an OTLP endpoint over HTTP.
    pub otlp: bool,
    /// Append OTLP JSON Lines to this file, from a `file://` endpoint.
    pub file: Option<std::path::PathBuf>,
}

impl ExportConfig {
    /// `get` reads one environment variable. `OTEL_SDK_DISABLED=true` turns
    /// every exporter off. The effective endpoint is the traces one, else the
    /// general one. A `file:///absolute/path` endpoint is taken before the
    /// SDK sees it and writes JSON Lines to that path, anything else goes to
    /// the SDK's OTLP HTTP exporter.
    pub(crate) fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        let disabled =
            get("OTEL_SDK_DISABLED").is_some_and(|value| value.trim().eq_ignore_ascii_case("true"));
        let endpoint = [
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "OTEL_EXPORTER_OTLP_ENDPOINT",
        ]
        .into_iter()
        .filter_map(&get)
        .find(|value| !value.trim().is_empty());
        let (Some(endpoint), false) = (endpoint, disabled) else {
            return Self::default();
        };
        let endpoint = endpoint.trim();
        if endpoint.len() >= 5 && endpoint[..5].eq_ignore_ascii_case("file:") {
            return Self {
                otlp: false,
                file: file_path(endpoint),
            };
        }
        Self {
            otlp: true,
            file: None,
        }
    }
}

/// The path of a `file:///absolute/path` URL. Relative paths, a host part
/// and the bare root are not accepted.
fn file_path(url: &str) -> Option<std::path::PathBuf> {
    let path = url
        .get(7..)
        .filter(|_| url[..7].eq_ignore_ascii_case("file://"))?;
    (path.starts_with('/') && path.len() > 1).then(|| path.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(vars: &[(&str, &str)]) -> ExportConfig {
        ExportConfig::from_env(|key| {
            vars.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn an_endpoint_variable_turns_the_otlp_export_on() {
        assert!(!config(&[]).otlp);
        assert!(config(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://localhost:4318")]).otlp);
        assert!(
            config(&[(
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "http://localhost:4318/v1/traces"
            )])
            .otlp
        );
    }

    #[test]
    fn an_empty_endpoint_leaves_the_export_off() {
        assert!(!config(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "  ")]).otlp);
    }

    #[test]
    fn a_file_url_endpoint_selects_the_file_export_instead_of_otlp() {
        let exported = config(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "file:///work/trace.jsonl")]);
        assert!(!exported.otlp);
        assert_eq!(
            exported.file,
            Some(std::path::PathBuf::from("/work/trace.jsonl"))
        );
        let signal = config(&[("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "file:///work/t.jsonl")]);
        assert_eq!(signal.file, Some(std::path::PathBuf::from("/work/t.jsonl")));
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
        let chosen = config(&vars);
        assert!(chosen.otlp);
        assert_eq!(chosen.file, None);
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
                config(&[("OTEL_EXPORTER_OTLP_ENDPOINT", value)]),
                ExportConfig::default(),
                "{value}"
            );
        }
    }

    #[test]
    fn the_sdk_disabled_switch_wins() {
        let vars = [
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://localhost:4318"),
            ("OTEL_SDK_DISABLED", "TRUE"),
        ];
        assert!(!config(&vars).otlp);
    }
}
