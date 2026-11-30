//! Command line surface of `adc controller`.

use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use kube::CustomResourceExt;

use crate::crd::ADCConfig;
use crate::error::ControllerError;

#[derive(Subcommand, Debug)]
pub enum ControllerCommand {
    /// run the controller
    Run(Box<RunArgs>),
    /// print the ADCConfig CRD as YAML, for development and debugging
    Crd,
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
    pub ca_cert_pem: Option<Vec<u8>>,

    /// path to the mutual TLS client certificate
    #[arg(long = "tls-client-cert-file", env = "ADC_TLS_CLIENT_CERT_FILE", value_parser = read_file_bytes, requires = "tls_client_key_pem")]
    pub tls_client_cert_pem: Option<Vec<u8>>,

    /// path to the mutual TLS client key
    #[arg(long = "tls-client-key-file", env = "ADC_TLS_CLIENT_KEY_FILE", value_parser = read_file_bytes, requires = "tls_client_cert_pem")]
    pub tls_client_key_pem: Option<Vec<u8>>,

    /// disable verification of the backend TLS certificate
    #[arg(long, env = "ADC_TLS_SKIP_VERIFY")]
    pub tls_skip_verify: bool,
}

#[derive(Args, Debug)]
pub struct RunArgs {
    #[command(flatten)]
    pub backend: BackendArgs,

    /// name of the Lease used for leader election
    #[arg(long, default_value = "adc-controller")]
    pub lease_name: String,

    /// namespace of the Lease
    #[arg(long, env = "POD_NAMESPACE")]
    pub lease_namespace: String,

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
    #[arg(long, default_value = "10m", value_parser = parse_timeout)]
    pub resync_interval: Duration,
}

fn parse_timeout(raw: &str) -> Result<Duration, String> {
    humantime::parse_duration(raw).map_err(|e| e.to_string())
}

fn read_file_bytes(raw: &str) -> Result<Vec<u8>, String> {
    std::fs::read(raw).map_err(|e| format!("{raw}: {e}"))
}

/// The `ADCConfig` CRD rendered as YAML.
pub fn print_crd() -> Result<String, ControllerError> {
    Ok(serde_yaml_ng::to_string(&ADCConfig::crd())?)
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
    fn run_accepts_comma_separated_selector() {
        let parsed = Wrapper::try_parse_from([
            "x", "--lease-namespace", "ns", "--label-selector", "a=b,c=d",
        ])
        .unwrap();
        assert_eq!(parsed.run.backend.label_selector, vec!["a=b", "c=d"]);
    }
}
