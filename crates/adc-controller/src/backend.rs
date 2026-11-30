//! Backend construction and startup checks for the controller.

use std::collections::HashMap;

use adc_backend_core::{HttpClient, HttpClientConfig, ResourceFilter, TlsConfig};
use adc_sdk::Backend;
use semver::Version;

use crate::args::{BackendArgs, BackendKind};
use crate::error::ControllerError;

/// The key that marks resources as managed by ADC. It is always stamped and
/// never part of the user selector.
pub const MANAGED_BY_KEY: &str = "managed-by";

/// Lowest apisix-standalone version with a validate endpoint, which the
/// controller relies on to attribute bad resources.
const STANDALONE_MIN_VERSION: Version = Version::new(3, 17, 0);

/// Parses `--label-selector`. An empty selector would make the controller
/// treat every gateway resource as its own, so it is rejected.
pub fn label_selector(args: &BackendArgs) -> Result<HashMap<String, String>, ControllerError> {
    if args.label_selector.is_empty() {
        return Err(ControllerError::msg("--label-selector is required"));
    }
    let mut selector = HashMap::new();
    for entry in &args.label_selector {
        let (key, value) = entry.split_once('=').ok_or_else(|| {
            ControllerError::msg(format!("invalid --label-selector \"{entry}\": expected key=value"))
        })?;
        if key == MANAGED_BY_KEY {
            return Err(ControllerError::msg(format!(
                "--label-selector cannot use the \"{MANAGED_BY_KEY}\" key"
            )));
        }
        selector.insert(key.to_string(), value.to_string());
    }
    Ok(selector)
}

fn tls_config(args: &BackendArgs) -> TlsConfig {
    TlsConfig {
        ca_cert_pem: args.ca_cert_pem.as_ref().map(|f| f.0.clone()),
        client_cert_pem: args.tls_client_cert_pem.as_ref().map(|f| f.0.clone()),
        client_key_pem: args.tls_client_key_pem.as_ref().map(|f| f.0.clone()),
        skip_verify: args.tls_skip_verify,
    }
}

/// Every dump must reach the gateway: apisix-standalone keeps its state in
/// memory, so a restarted gateway would otherwise look unchanged for as long
/// as the process-wide cache lives.
pub fn standalone_options(args: &BackendArgs) -> adc_backend_apisix_standalone::BackendOptions {
    adc_backend_apisix_standalone::BackendOptions {
        servers: args.server.split(',').map(str::to_string).collect(),
        tokens: args.token.as_deref().unwrap_or_default().split(',').map(str::to_string).collect(),
        cache_key: "adc-controller".to_string(),
        bypass_cache: true,
        timeout: Some(args.timeout),
        tls: tls_config(args),
        shared_client: None,
    }
}

/// The labels written onto every merged resource: the user selector plus the
/// marker the other ADC commands put on what they manage.
pub fn managed_labels(selector: &HashMap<String, String>) -> HashMap<String, String> {
    let mut labels = selector.clone();
    labels.insert(MANAGED_BY_KEY.to_string(), "adc".to_string());
    labels
}

pub fn build_backend(args: &BackendArgs) -> Result<Box<dyn Backend>, ControllerError> {
    label_selector(args)?;
    let token = args
        .token
        .as_deref()
        .ok_or_else(|| ControllerError::msg("a backend token is required: pass --token or set ADC_TOKEN"))?;
    let servers: Vec<String> = args.server.split(',').map(str::to_string).collect();
    let tokens: Vec<String> = token.split(',').map(str::to_string).collect();
    let tls = tls_config(args);
    // The gateway dump stays unfiltered so `run_pass` can tell which ids belong
    // to resources outside the selector. It applies the selector itself.
    let filter = ResourceFilter::default();
    let http = || {
        HttpClient::new(HttpClientConfig {
            server: servers[0].clone(),
            token: tokens[0].clone(),
            timeout: Some(args.timeout),
            tls: tls.clone(),
        })
        .map_err(|e| ControllerError::msg(e.to_string()))
    };

    Ok(match args.backend {
        BackendKind::Apisix => Box::new(adc_backend_apisix::Backend::new(http()?, filter, args.request_concurrent)),
        BackendKind::Api7Ee => Box::new(adc_backend_api7::Backend::new(
            http()?,
            args.gateway_group.clone(),
            &tokens[0],
            filter,
            args.request_concurrent,
        )),
        BackendKind::ApisixStandalone => Box::new(
            adc_backend_apisix_standalone::Backend::new(standalone_options(args))
                .map_err(|e| ControllerError::msg(e.to_string()))?,
        ),
    })
}

/// Fails fast on a backend the controller cannot run against safely.
pub async fn check_version(backend: &dyn Backend, kind: BackendKind) -> Result<(), ControllerError> {
    if kind != BackendKind::ApisixStandalone {
        return Ok(());
    }
    let version = backend.version().await.map_err(|e| ControllerError::msg(e.to_string()))?;
    if version < STANDALONE_MIN_VERSION {
        return Err(ControllerError::msg(format!(
            "apisix-standalone {version} is not supported, 3.17.0 or newer is required"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use semver::Version;

    use adc_sdk::resources::Configuration;
    use adc_sdk::{
        Backend, BackendError, BackendMetadata, BackendSyncOptions, BackendSyncResult,
        DefaultValue, Event,
    };

    use super::*;
    use crate::args::{BackendArgs, BackendKind};

    struct VersionOnly(Version);

    #[async_trait]
    impl Backend for VersionOnly {
        fn metadata(&self) -> BackendMetadata {
            BackendMetadata::default()
        }
        async fn ping(&self) -> Result<(), BackendError> {
            Ok(())
        }
        async fn version(&self) -> Result<Version, BackendError> {
            Ok(self.0.clone())
        }
        async fn default_value(&self) -> Result<DefaultValue, BackendError> {
            Ok(DefaultValue::default())
        }
        async fn dump(&self) -> Result<Configuration, BackendError> {
            Ok(Configuration::default())
        }
        async fn sync(
            &self,
            _events: Vec<Event>,
            _opts: BackendSyncOptions,
        ) -> Result<Vec<BackendSyncResult>, BackendError> {
            Ok(vec![])
        }
    }

    fn args(selector: &[&str]) -> BackendArgs {
        BackendArgs {
            backend: BackendKind::Apisix,
            server: "http://127.0.0.1:9180".into(),
            token: Some("token".into()),
            gateway_group: "default".into(),
            label_selector: selector.iter().map(|s| s.to_string()).collect(),
            timeout: std::time::Duration::from_secs(10),
            request_concurrent: 10,
            ca_cert_pem: None,
            tls_client_cert_pem: None,
            tls_client_key_pem: None,
            tls_skip_verify: false,
        }
    }

    #[test]
    fn label_selector_parses_pairs() {
        let map = label_selector(&args(&["a=b", "c=d"])).unwrap();
        assert_eq!(map.get("a").map(String::as_str), Some("b"));
        assert_eq!(map.get("c").map(String::as_str), Some("d"));
    }

    #[test]
    fn label_selector_rejects_empty() {
        assert!(label_selector(&args(&[])).is_err());
    }

    #[test]
    fn label_selector_rejects_missing_equals() {
        assert!(label_selector(&args(&["nope"])).is_err());
    }

    #[test]
    fn label_selector_rejects_managed_by_key() {
        assert!(label_selector(&args(&["managed-by=adc"])).is_err());
    }

    #[test]
    fn managed_labels_adds_the_marker_without_touching_the_selector() {
        let selector = HashMap::from([("a".to_string(), "b".to_string())]);
        let labels = managed_labels(&selector);
        assert_eq!(labels.get("a").map(String::as_str), Some("b"));
        assert_eq!(labels.get("managed-by").map(String::as_str), Some("adc"));
        assert!(!selector.contains_key("managed-by"));
    }

    #[test]
    fn standalone_options_bypass_the_process_wide_cache() {
        let mut a = args(&["a=b"]);
        a.backend = BackendKind::ApisixStandalone;
        let options = standalone_options(&a);
        assert!(options.bypass_cache, "a restarted gateway would otherwise look unchanged for an hour");
    }

    #[test]
    fn build_backend_rejects_missing_token() {
        let mut a = args(&["a=b"]);
        a.token = None;
        assert!(build_backend(&a).is_err());
    }

    #[tokio::test]
    async fn check_version_rejects_standalone_below_3_17_0() {
        let backend = VersionOnly(Version::new(3, 16, 9));
        let error = check_version(&backend, BackendKind::ApisixStandalone).await.unwrap_err();
        assert!(error.to_string().contains("3.17.0"));
    }

    #[tokio::test]
    async fn check_version_accepts_standalone_at_3_17_0() {
        let backend = VersionOnly(Version::new(3, 17, 0));
        check_version(&backend, BackendKind::ApisixStandalone).await.unwrap();
    }

    #[tokio::test]
    async fn check_version_ignores_other_backends() {
        let backend = VersionOnly(Version::new(3, 8, 0));
        check_version(&backend, BackendKind::Apisix).await.unwrap();
    }
}
