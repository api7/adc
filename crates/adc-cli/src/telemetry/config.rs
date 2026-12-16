//! Which exporters the environment turns on.

/// Standard OpenTelemetry variables decide whether and where traces go.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ExportConfig {
    /// Export to an OTLP endpoint over HTTP.
    pub otlp: bool,
}

impl ExportConfig {
    /// `get` reads one environment variable. `OTEL_SDK_DISABLED=true` turns
    /// every exporter off.
    pub(crate) fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        let present = |key: &str| get(key).is_some_and(|value| !value.trim().is_empty());
        if get("OTEL_SDK_DISABLED").is_some_and(|value| value.trim().eq_ignore_ascii_case("true")) {
            return Self::default();
        }
        Self {
            otlp: present("OTEL_EXPORTER_OTLP_ENDPOINT")
                || present("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"),
        }
    }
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
    fn the_sdk_disabled_switch_wins() {
        let vars = [
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://localhost:4318"),
            ("OTEL_SDK_DISABLED", "TRUE"),
        ];
        assert!(!config(&vars).otlp);
    }
}
