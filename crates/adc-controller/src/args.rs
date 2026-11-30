//! Command line surface of `adc controller`.

use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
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
    /// print the ADCConfig CRD as YAML, for development and debugging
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

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    #[value(name = "apisix")]
    Apisix,
    #[value(name = "api7ee")]
    Api7Ee,
    #[value(name = "apisix-standalone")]
    ApisixStandalone,
}

/// The one gateway the controller pushes to.
#[derive(Args, Debug)]
pub struct BackendArgs {
    /// type of backend to connect to
    #[arg(long, env = "ADC_BACKEND", default_value = "apisix")]
    pub backend: BackendKind,

    /// HTTP address of the backend (comma separated for apisix-standalone)
    #[arg(long, env = "ADC_SERVER", default_value = "http://localhost:9180")]
    pub server: String,

    /// token for the backend (comma separated for apisix-standalone)
    #[arg(long, env = "ADC_TOKEN", hide_env_values = true)]
    pub token: Option<String>,

    /// gateway group to operate on (api7ee only)
    #[arg(long, env = "ADC_GATEWAY_GROUP", default_value = "default")]
    pub gateway_group: String,

    /// only resources carrying these labels are managed (key=value, comma
    /// separated or repeatable, at least one required)
    #[arg(long, env = "ADC_LABEL_SELECTOR", value_delimiter = ',', required = true)]
    pub label_selector: Vec<String>,

    /// timeout for connecting to the backend (examples: 10s, 1h10m)
    #[arg(long, default_value = "10s", value_parser = parse_timeout)]
    pub timeout: Duration,

    /// number of concurrent requests to the backend
    #[arg(long, default_value_t = 10)]
    pub request_concurrent: usize,

    /// path to the CA certificate used to verify the backend
    #[arg(long = "ca-cert-file", env = "ADC_CA_CERT_FILE", value_parser = read_file_bytes)]
    pub ca_cert_pem: Option<FileBytes>,

    /// path to the mutual TLS client certificate
    #[arg(long = "tls-client-cert-file", env = "ADC_TLS_CLIENT_CERT_FILE", value_parser = read_file_bytes, requires = "tls_client_key_pem")]
    pub tls_client_cert_pem: Option<FileBytes>,

    /// path to the mutual TLS client key
    #[arg(long = "tls-client-key-file", env = "ADC_TLS_CLIENT_KEY_FILE", value_parser = read_file_bytes, requires = "tls_client_cert_pem")]
    pub tls_client_key_pem: Option<FileBytes>,

    /// disable verification of the backend TLS certificate
    #[arg(long, env = "ADC_TLS_SKIP_VERIFY")]
    pub tls_skip_verify: bool,
}

/// How `adc controller run` writes its log lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum LogFormat {
    /// Human readable lines.
    Text,
    /// One JSON object per line.
    Json,
}

#[derive(Args, Debug)]
pub struct RunArgs {
    #[command(flatten)]
    pub backend: BackendArgs,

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

pub(crate) fn parse_timeout(raw: &str) -> Result<Duration, String> {
    humantime::parse_duration(raw).map_err(|e| e.to_string())
}

/// The content of one file. A newtype, because clap treats a `Vec` field as
/// a list of values rather than one parsed value.
#[derive(Debug, Clone)]
pub struct FileBytes(pub Vec<u8>);

fn read_file_bytes(raw: &str) -> Result<FileBytes, String> {
    std::fs::read(raw).map(FileBytes).map_err(|e| format!("{raw}: {e}"))
}

fn parse_positive(raw: &str) -> Result<Duration, String> {
    let duration = parse_timeout(raw)?;
    if duration.is_zero() {
        return Err("must be greater than zero".to_string());
    }
    Ok(duration)
}

/// The `ADCConfig` CRD rendered as YAML.
/// Both CRDs as one multi document YAML stream.
pub fn print_crd() -> Result<String, ControllerError> {
    let config = serde_yaml_ng::to_string(&ADCConfig::crd())?;
    let backend = serde_yaml_ng::to_string(&ADCBackend::crd())?;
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
    fn run_requires_a_label_selector() {
        let result = Wrapper::try_parse_from(["x", "--lease-namespace", "ns", "--token", "t"]);
        assert!(result.is_err());
    }

    #[test]
    fn tls_files_parse_as_one_buffer_each() {
        let dir = std::env::temp_dir().join(format!("adc-controller-tls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ca = dir.join("ca.pem");
        std::fs::write(&ca, b"pem bytes").unwrap();
        let parsed = Wrapper::try_parse_from([
            "x",
            "--lease-namespace",
            "ns",
            "--label-selector",
            "a=b",
            "--ca-cert-file",
            ca.to_str().unwrap(),
        ])
        .unwrap();
        assert_eq!(parsed.run.backend.ca_cert_pem.map(|f| f.0), Some(b"pem bytes".to_vec()));
    }

    #[test]
    fn resync_interval_must_be_positive() {
        let result = Wrapper::try_parse_from([
            "x", "--lease-namespace", "ns", "--label-selector", "a=b", "--resync-interval", "0s",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn print_crd_emits_both_crds() {
        let text = print_crd().unwrap();
        let kinds: Vec<String> = text
            .split("\n---\n")
            .map(|doc| serde_yaml_ng::from_str::<serde_json::Value>(doc).unwrap()["spec"]["names"]["kind"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, ["ADCConfig", "ADCBackend"]);
    }

    #[test]
    fn a_run_without_a_lease_namespace_is_rejected_when_it_starts() {
        let parsed = Wrapper::try_parse_from(["x", "--label-selector", "a=b"]).unwrap();
        assert!(parsed.run.lease_namespace().is_err());
        let parsed = Wrapper::try_parse_from(["x", "--label-selector", "a=b", "--lease-namespace", "ns"]).unwrap();
        assert_eq!(parsed.run.lease_namespace().unwrap(), "ns");
    }

    #[test]
    fn run_accepts_comma_separated_selector() {
        let parsed = Wrapper::try_parse_from([
            "x", "--lease-namespace", "ns", "--label-selector", "a=b,c=d",
        ])
        .unwrap();
        assert_eq!(parsed.run.backend.label_selector, vec!["a=b", "c=d"]);
    }
}
