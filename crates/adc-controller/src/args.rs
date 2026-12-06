//! Command line surface of `adc controller`.

use std::time::Duration;

use clap::{Args, Subcommand};
use kube::CustomResourceExt;

use crate::crd::{ADCBackend, ADCConfig};
use crate::error::ControllerError;

/// `adc controller` runs the controller, `adc controller crd` prints the CRD.
#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct ControllerCommand {
    #[command(subcommand)]
    pub command: Option<ControllerSubcommand>,

    #[command(flatten)]
    pub run: RunArgs,
}

#[derive(Subcommand, Debug)]
pub enum ControllerSubcommand {
    /// print the ADCConfig and ADCBackend CRDs as YAML, for development and debugging
    Crd,
}

impl RunArgs {
    /// The Lease namespace. It is not a required flag in clap, because
    /// `adc controller crd` must work without it.
    pub fn lease_namespace(&self) -> Result<&str, ControllerError> {
        self.lease_namespace
            .as_deref()
            .ok_or_else(|| ControllerError::msg("--lease-namespace is required, set it or POD_NAMESPACE"))
    }
}

impl ControllerCommand {
    /// The arguments of a controller run, `None` when a subcommand was given.
    pub fn run_args(&self) -> Option<&RunArgs> {
        self.command.is_none().then_some(&self.run)
    }
}

/// How `adc controller` writes its log lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum LogFormat {
    /// Human readable lines.
    Text,
    /// One JSON object per line.
    Json,
}

#[derive(Args, Debug)]
pub struct RunArgs {
    /// format of the log lines, the level is set with RUST_LOG (default info)
    #[arg(long, env = "ADC_LOG_FORMAT", value_enum, default_value_t = LogFormat::Text)]
    pub log_format: LogFormat,

    /// name of the Lease used for leader election
    #[arg(long, default_value = "adc-controller")]
    pub lease_name: String,

    /// namespace of the Lease (required to run)
    #[arg(long, env = "POD_NAMESPACE")]
    pub lease_namespace: Option<String>,

    /// how long a Lease stays valid without renewal
    #[arg(long, default_value = "15s", value_parser = parse_timeout)]
    pub lease_duration: Duration,

    /// point inside the lease at which the leader renews, must be shorter than the lease duration
    #[arg(long, default_value = "10s", value_parser = parse_timeout)]
    pub renew_deadline: Duration,

    /// quiet period collecting changes before a sync starts
    #[arg(long, default_value = "2s", value_parser = parse_timeout)]
    pub debounce: Duration,

    /// interval of the periodic full sync
    #[arg(long, default_value = "10m", value_parser = parse_positive)]
    pub resync_interval: Duration,
}

/// Parses durations such as `30s`, `10m`, `1h10m` or `500ms`. Days count as 24 hours and weeks
/// as 7 days, months and years are rejected because their length is not fixed.
pub(crate) fn parse_timeout(raw: &str) -> Result<Duration, String> {
    let span: jiff::Span = raw.parse().map_err(|e| format!("invalid duration {raw:?}: {e}"))?;
    let duration = span
        .to_duration(jiff::SpanRelativeTo::days_are_24_hours())
        .map_err(|e| format!("invalid duration {raw:?}: {e}"))?;
    Duration::try_from(duration).map_err(|e| format!("invalid duration {raw:?}: {e}"))
}

fn parse_positive(raw: &str) -> Result<Duration, String> {
    let duration = parse_timeout(raw)?;
    if duration.is_zero() {
        return Err("must be greater than zero".to_string());
    }
    Ok(duration)
}

/// Both CRDs as one multi document YAML stream.
pub fn print_crd() -> Result<String, ControllerError> {
    let config = adc_sdk::yaml::to_string(&ADCConfig::crd())?;
    let backend = adc_sdk::yaml::to_string(&ADCBackend::crd())?;
    Ok(format!("{config}---\n{backend}"))
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        run: RunArgs,
    }

    #[test]
    fn run_args_have_no_gateway_flags() {
        for flag in ["--server", "--token", "--label-selector", "--backend", "--ca-cert-file", "--timeout"] {
            let result = Wrapper::try_parse_from(["x", "--lease-namespace", "ns", flag, "v"]);
            assert!(result.is_err(), "{flag} must not be a controller flag");
        }
        assert!(Wrapper::try_parse_from(["x", "--lease-namespace", "ns"]).is_ok());
    }

    #[test]
    fn lease_namespace_is_still_required() {
        let mut parsed = Wrapper::try_parse_from(["x"]).unwrap();
        parsed.run.lease_namespace = None;
        assert!(parsed.run.lease_namespace().is_err());
        let parsed = Wrapper::try_parse_from(["x", "--lease-namespace", "ns"]).unwrap();
        assert_eq!(parsed.run.lease_namespace().unwrap(), "ns");
    }

    #[test]
    fn resync_interval_must_be_positive() {
        let result = Wrapper::try_parse_from(["x", "--lease-namespace", "ns", "--resync-interval", "0s"]);
        assert!(result.is_err());
    }

    #[test]
    fn print_crd_emits_both_crds() {
        let text = print_crd().unwrap();
        let kinds: Vec<String> = text
            .split("\n---\n")
            .map(|doc| adc_sdk::yaml::from_str::<serde_json::Value>(doc).unwrap()["spec"]["names"]["kind"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, ["ADCConfig", "ADCBackend"]);
    }

    #[test]
    fn parse_timeout_accepts_the_documented_duration_forms() {
        use std::time::Duration;
        let cases = [
            ("30s", Duration::from_secs(30)),
            ("10m", Duration::from_secs(600)),
            ("1h10m", Duration::from_secs(4200)),
            ("1h 10m", Duration::from_secs(4200)),
            ("500ms", Duration::from_millis(500)),
            ("1.5s", Duration::from_millis(1500)),
            ("1d", Duration::from_secs(86_400)),
            ("2w", Duration::from_secs(1_209_600)),
        ];
        for (raw, expected) in cases {
            assert_eq!(parse_timeout(raw), Ok(expected), "input: {raw}");
        }
    }

    #[test]
    fn parse_timeout_rejects_malformed_negative_and_calendar_durations() {
        for raw in ["", "10", "abc", "10x", "-5s", "1month", "1y"] {
            assert!(parse_timeout(raw).is_err(), "input: {raw}");
        }
    }
}
