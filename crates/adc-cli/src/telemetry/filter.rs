//! Filter rules for the exporter layer. They are separate from the console
//! rules so enabling export never changes what the console prints.

use tracing_subscriber::EnvFilter;

/// Every crate of this workspace, as it appears in a tracing target. The
/// binary crate is `adc`.
pub(crate) const WORKSPACE_TARGETS: &[&str] = &[
    "adc",
    "adc_sdk",
    "adc_differ",
    "adc_backend_core",
    "adc_backend_apisix",
    "adc_backend_api7",
    "adc_backend_apisix_standalone",
    "adc_converter_openapi",
    "adc_controller",
];

/// The exporter's default rule for `--verbose`: nothing at 0, workspace
/// crates at info for 1, at debug for 2 and above. Everything else stays at
/// warn.
pub(crate) fn default_spec(verbose: u8) -> String {
    let level = match verbose {
        0 => return "off".to_string(),
        1 => "info",
        _ => "debug",
    };
    let targets: Vec<String> = WORKSPACE_TARGETS
        .iter()
        .map(|target| format!("{target}={level}"))
        .collect();
    format!("warn,{}", targets.join(","))
}

/// `rust_log` is the value of `RUST_LOG`. It overrides the default above
/// `--verbose 0`, and an invalid value means the default.
pub(crate) fn cli_export_filter(verbose: u8, rust_log: Option<&str>) -> EnvFilter {
    let default = || EnvFilter::new(default_spec(verbose));
    match rust_log {
        Some(spec) if verbose > 0 => EnvFilter::try_new(spec).unwrap_or_else(|_| default()),
        _ => default(),
    }
}

/// The server and controller export with the same rule their console uses.
/// An invalid `spec` means `info`.
pub(crate) fn shared_export_filter(spec: &str) -> EnvFilter {
    EnvFilter::try_new(spec).unwrap_or_else(|_| EnvFilter::new("info"))
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::EnvFilter;

    use super::*;

    #[test]
    fn default_spec_per_verbose() {
        assert_eq!(default_spec(0), "off");
        assert!(default_spec(1).starts_with("warn,"));
        for target in WORKSPACE_TARGETS {
            assert!(
                default_spec(1).contains(&format!("{target}=info")),
                "{target}"
            );
            assert!(
                default_spec(2).contains(&format!("{target}=debug")),
                "{target}"
            );
            assert!(
                default_spec(5).contains(&format!("{target}=debug")),
                "{target}"
            );
        }
    }

    #[test]
    fn rust_log_overrides_above_zero() {
        assert_eq!(cli_export_filter(1, Some("trace")).to_string(), "trace");
        assert_eq!(cli_export_filter(2, Some("trace")).to_string(), "trace");
    }

    #[test]
    fn rust_log_never_overrides_verbose_zero() {
        assert_eq!(cli_export_filter(0, Some("trace")).to_string(), "off");
    }

    #[test]
    fn invalid_rust_log_falls_back_to_the_default() {
        let expected = EnvFilter::new(default_spec(1)).to_string();
        assert_eq!(
            cli_export_filter(1, Some("not=a=valid=filter")).to_string(),
            expected
        );
        assert_eq!(cli_export_filter(1, None).to_string(), expected);
    }

    #[test]
    fn the_shared_filter_uses_the_spec_and_falls_back_to_info() {
        assert_eq!(shared_export_filter("debug").to_string(), "debug");
        assert_eq!(
            shared_export_filter("not=a=valid=filter").to_string(),
            "info"
        );
    }
}
