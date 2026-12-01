//! From an `ADCBackend` to a gateway client: the derived selector, the
//! credentials read from the spec or from Secrets, and the backend itself.

use std::collections::{BTreeMap, HashMap};

use adc_backend_core::{HttpClient, HttpClientConfig, ResourceFilter, TlsConfig};
use adc_sdk::Backend;
use async_trait::async_trait;

use crate::args::parse_timeout;
use crate::crd::{ADCBackendSpec, BackendType, SecretValue};

/// The key that marks resources as managed by ADC. It is always stamped and
/// never part of the selector.
pub const MANAGED_BY_KEY: &str = "managed-by";

/// The label that bounds what the controller may delete for one backend.
pub const BACKEND_LABEL_KEY: &str = "adc-backend";

/// The longest label value the gateways accept.
const MAX_LABEL_VALUE: usize = 256;

/// The labels written onto every merged resource: the selector plus the
/// marker the other ADC commands put on what they manage.
pub fn managed_labels(selector: &HashMap<String, String>) -> HashMap<String, String> {
    let mut labels = selector.clone();
    labels.insert(MANAGED_BY_KEY.to_string(), "adc".to_string());
    labels
}

/// Why an `ADCBackend` cannot be used. `reason` is a `Ready` condition reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendProblem {
    pub reason: &'static str,
    pub message: String,
}

impl BackendProblem {
    fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self { reason, message: message.into() }
    }
}

/// The selector of one backend: only resources carrying it are visible to
/// the controller, and everything it pushes carries it.
pub fn derived_selector(namespace: &str, name: &str) -> Result<HashMap<String, String>, BackendProblem> {
    let value = format!("{namespace}.{name}");
    if value.len() > MAX_LABEL_VALUE {
        return Err(BackendProblem::new(
            "InvalidSpec",
            format!("the label value \"{value}\" is longer than {MAX_LABEL_VALUE} characters"),
        ));
    }
    Ok(HashMap::from([(BACKEND_LABEL_KEY.to_string(), value)]))
}

#[derive(Debug, Clone, Default)]
pub struct SecretData {
    pub resource_version: String,
    pub data: BTreeMap<String, Vec<u8>>,
}

/// Reads Secrets. A trait so tests need no cluster.
#[async_trait]
pub trait SecretSource: Send + Sync {
    /// `Ok(None)` when the Secret does not exist.
    async fn get(&self, namespace: &str, name: &str) -> Result<Option<SecretData>, String>;
}

/// The credentials of one backend, with the version of every Secret they
/// came from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resolved {
    pub token: String,
    pub ca: Option<Vec<u8>>,
    pub client_cert: Option<Vec<u8>>,
    pub client_key: Option<Vec<u8>>,
    /// Secret name to resource version.
    pub versions: BTreeMap<String, String>,
}

async fn value_of(
    value: &SecretValue,
    what: &str,
    namespace: &str,
    secrets: &dyn SecretSource,
    fetched: &mut BTreeMap<String, SecretData>,
) -> Result<Vec<u8>, BackendProblem> {
    match (&value.value, &value.secret_key_ref) {
        (Some(inline), None) => Ok(inline.as_bytes().to_vec()),
        (None, Some(reference)) => {
            // Each Secret is read once per resolve, so every key comes from one version.
            if !fetched.contains_key(&reference.name) {
                let secret = secrets
                    .get(namespace, &reference.name)
                    .await
                    .map_err(|error| {
                        BackendProblem::new("SecretInvalid", format!("failed to read the Secret {}: {error}", reference.name))
                    })?
                    .ok_or_else(|| {
                        BackendProblem::new(
                            "SecretNotFound",
                            format!("the Secret {namespace}/{} for {what} does not exist", reference.name),
                        )
                    })?;
                fetched.insert(reference.name.clone(), secret);
            }
            let bytes = fetched[&reference.name].data.get(&reference.key).ok_or_else(|| {
                BackendProblem::new(
                    "SecretInvalid",
                    format!("the Secret {namespace}/{} has no key \"{}\" for {what}", reference.name, reference.key),
                )
            })?;
            Ok(bytes.clone())
        }
        _ => Err(BackendProblem::new("InvalidSpec", format!("{what} must set exactly one of value and secretKeyRef"))),
    }
}

pub async fn resolve(
    spec: &ADCBackendSpec,
    namespace: &str,
    secrets: &dyn SecretSource,
) -> Result<Resolved, BackendProblem> {
    let mut fetched = BTreeMap::new();
    let token = value_of(&spec.token, "the token", namespace, secrets, &mut fetched).await?;
    let token = String::from_utf8(token)
        .map_err(|_| BackendProblem::new("SecretInvalid", "the token is not valid UTF-8"))?
        .trim()
        .to_string();
    let tls = spec.tls.clone().unwrap_or_default();
    let mut resolved = Resolved { token, ..Default::default() };
    if let Some(ca) = &tls.ca {
        resolved.ca = Some(value_of(ca, "the CA certificate", namespace, secrets, &mut fetched).await?);
    }
    if let Some(cert) = &tls.client_cert {
        resolved.client_cert = Some(value_of(cert, "the client certificate", namespace, secrets, &mut fetched).await?);
    }
    if let Some(key) = &tls.client_key {
        resolved.client_key = Some(value_of(key, "the client key", namespace, secrets, &mut fetched).await?);
    }
    resolved.versions = fetched.into_iter().map(|(name, secret)| (name, secret.resource_version)).collect();
    Ok(resolved)
}

/// Checks what the CRD rules also check, so a bad object that slipped past
/// them cannot build a backend.
fn validate(spec: &ADCBackendSpec, resolved: &Resolved) -> Result<(), BackendProblem> {
    if spec.servers.is_empty() {
        return Err(BackendProblem::new("InvalidSpec", "servers must not be empty"));
    }
    for server in &spec.servers {
        let url = url::Url::parse(server)
            .map_err(|error| BackendProblem::new("InvalidSpec", format!("server \"{server}\" is not a URL: {error}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(BackendProblem::new("InvalidSpec", format!("server \"{server}\" must use http or https")));
        }
    }
    if spec.backend_type != BackendType::ApisixStandalone && spec.servers.len() != 1 {
        return Err(BackendProblem::new("InvalidSpec", "this backend type takes exactly one server"));
    }
    if (spec.backend_type == BackendType::Api7ee) != spec.gateway_group.is_some() {
        return Err(BackendProblem::new("InvalidSpec", "gatewayGroup is required for api7ee and only allowed there"));
    }
    if resolved.client_cert.is_some() != resolved.client_key.is_some() {
        return Err(BackendProblem::new("InvalidSpec", "clientCert and clientKey must be set together"));
    }
    Ok(())
}

fn timeout(spec: &ADCBackendSpec) -> Result<std::time::Duration, BackendProblem> {
    match &spec.timeout {
        None => Ok(std::time::Duration::from_secs(10)),
        Some(raw) => parse_timeout(raw)
            .map_err(|error| BackendProblem::new("InvalidSpec", format!("timeout \"{raw}\" is not a duration: {error}"))),
    }
}

fn tls_config(spec: &ADCBackendSpec, resolved: &Resolved) -> TlsConfig {
    TlsConfig {
        ca_cert_pem: resolved.ca.clone(),
        client_cert_pem: resolved.client_cert.clone(),
        client_key_pem: resolved.client_key.clone(),
        skip_verify: spec.tls.as_ref().and_then(|tls| tls.skip_verify).unwrap_or(false),
    }
}

/// Every dump must reach the gateway: apisix-standalone keeps its state in
/// memory, so a restarted gateway would otherwise look unchanged for as long
/// as the process-wide cache lives.
pub fn standalone_options(
    spec: &ADCBackendSpec,
    namespace: &str,
    name: &str,
    resolved: &Resolved,
) -> Result<adc_backend_apisix_standalone::BackendOptions, BackendProblem> {
    validate(spec, resolved)?;
    Ok(adc_backend_apisix_standalone::BackendOptions {
        servers: spec.servers.clone(),
        tokens: vec![resolved.token.clone(); spec.servers.len()],
        cache_key: format!("adc-controller/{namespace}/{name}"),
        bypass_cache: true,
        timeout: Some(timeout(spec)?),
        tls: tls_config(spec, resolved),
        shared_client: None,
    })
}

pub fn build(
    spec: &ADCBackendSpec,
    namespace: &str,
    name: &str,
    resolved: &Resolved,
) -> Result<Box<dyn Backend>, BackendProblem> {
    validate(spec, resolved)?;
    let concurrency = spec.request_concurrency.unwrap_or(10) as usize;
    // The gateway dump stays unfiltered so `run_pass` can tell which ids belong
    // to resources outside the selector. It applies the selector itself.
    let filter = ResourceFilter::default();
    let http = || {
        HttpClient::new(HttpClientConfig {
            server: spec.servers[0].clone(),
            token: resolved.token.clone(),
            timeout: Some(timeout(spec)?),
            tls: tls_config(spec, resolved),
        })
        .map_err(|error| BackendProblem::new("InvalidSpec", error.to_string()))
    };
    Ok(match spec.backend_type {
        BackendType::Apisix => Box::new(adc_backend_apisix::Backend::new(http()?, filter, concurrency)),
        BackendType::Api7ee => Box::new(adc_backend_api7::Backend::new(
            http()?,
            spec.gateway_group.clone().unwrap_or_default(),
            &resolved.token,
            filter,
            concurrency,
        )),
        BackendType::ApisixStandalone => Box::new(
            adc_backend_apisix_standalone::Backend::new(standalone_options(spec, namespace, name, resolved)?)
                .map_err(|error| BackendProblem::new("InvalidSpec", error.to_string()))?,
        ),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn spec(yaml: &str) -> ADCBackendSpec {
        serde_yaml_ng::from_str(yaml).unwrap()
    }

    const INLINE: &str = "type: apisix\nservers: [http://gw:9180]\ntoken: {value: secret}\n";

    #[derive(Default)]
    struct Secrets {
        items: Mutex<HashMap<(String, String), SecretData>>,
    }

    impl Secrets {
        fn with(namespace: &str, name: &str, version: &str, entries: &[(&str, &str)]) -> Self {
            let source = Self::default();
            source.items.lock().unwrap().insert(
                (namespace.into(), name.into()),
                SecretData {
                    resource_version: version.into(),
                    data: entries.iter().map(|(k, v)| (k.to_string(), v.as_bytes().to_vec())).collect(),
                },
            );
            source
        }
    }

    #[async_trait]
    impl SecretSource for Secrets {
        async fn get(&self, namespace: &str, name: &str) -> Result<Option<SecretData>, String> {
            Ok(self.items.lock().unwrap().get(&(namespace.to_string(), name.to_string())).cloned())
        }
    }

    struct Counting {
        inner: Secrets,
        reads: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl SecretSource for Counting {
        async fn get(&self, namespace: &str, name: &str) -> Result<Option<SecretData>, String> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.get(namespace, name).await
        }
    }

    #[tokio::test]
    async fn one_secret_is_read_once_so_every_key_comes_from_one_version() {
        let secrets = Counting {
            inner: Secrets::with("ns", "s", "7", &[("token", "t"), ("ca", "c")]),
            reads: Default::default(),
        };
        let yaml = "type: apisix\nservers: [http://gw:9180]\ntoken: {secretKeyRef: {name: s, key: token}}\ntls: {ca: {secretKeyRef: {name: s, key: ca}}}\n";
        let resolved = resolve(&spec(yaml), "ns", &secrets).await.unwrap();
        assert_eq!(resolved.token, "t");
        assert_eq!(resolved.ca.as_deref(), Some(b"c".as_slice()));
        assert_eq!(secrets.reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    struct NoSecrets;

    #[async_trait]
    impl SecretSource for NoSecrets {
        async fn get(&self, _: &str, _: &str) -> Result<Option<SecretData>, String> {
            panic!("an inline value must not read a Secret");
        }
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
    fn derived_selector_uses_namespace_dot_name() {
        let selector = derived_selector("team-a", "prod").unwrap();
        assert_eq!(selector, HashMap::from([("adc-backend".to_string(), "team-a.prod".to_string())]));
    }

    #[test]
    fn derived_selector_rejects_a_value_over_256_characters() {
        let problem = derived_selector(&"a".repeat(63), &"b".repeat(200)).unwrap_err();
        assert_eq!(problem.reason, "InvalidSpec");
    }

    #[tokio::test]
    async fn resolve_uses_an_inline_value_without_reading_secrets() {
        let resolved = resolve(&spec(INLINE), "ns", &NoSecrets).await.unwrap();
        assert_eq!(resolved.token, "secret");
        assert!(resolved.versions.is_empty());
    }

    #[tokio::test]
    async fn resolve_reads_a_secret_key() {
        let yaml = "type: apisix\nservers: [http://gw:9180]\ntoken: {secretKeyRef: {name: t, key: token}}\n";
        let secrets = Secrets::with("ns", "t", "7", &[("token", "from-secret")]);
        let resolved = resolve(&spec(yaml), "ns", &secrets).await.unwrap();
        assert_eq!(resolved.token, "from-secret");
    }

    #[tokio::test]
    async fn resolve_reports_a_missing_secret() {
        let yaml = "type: apisix\nservers: [http://gw:9180]\ntoken: {secretKeyRef: {name: absent, key: token}}\n";
        let problem = resolve(&spec(yaml), "ns", &Secrets::default()).await.unwrap_err();
        assert_eq!(problem.reason, "SecretNotFound");
        assert!(problem.message.contains("absent"), "{}", problem.message);
    }

    #[tokio::test]
    async fn resolve_reports_a_missing_key() {
        let yaml = "type: apisix\nservers: [http://gw:9180]\ntoken: {secretKeyRef: {name: t, key: nope}}\n";
        let secrets = Secrets::with("ns", "t", "1", &[("token", "x")]);
        let problem = resolve(&spec(yaml), "ns", &secrets).await.unwrap_err();
        assert_eq!(problem.reason, "SecretInvalid");
        assert!(problem.message.contains("nope"), "{}", problem.message);
    }

    #[tokio::test]
    async fn resolve_records_secret_versions() {
        let yaml = "type: apisix\nservers: [http://gw:9180]\ntoken: {secretKeyRef: {name: t, key: token}}\ntls:\n  ca: {value: pem}\n";
        let secrets = Secrets::with("ns", "t", "42", &[("token", "x")]);
        let resolved = resolve(&spec(yaml), "ns", &secrets).await.unwrap();
        assert_eq!(resolved.versions, BTreeMap::from([("t".to_string(), "42".to_string())]));
        assert_eq!(resolved.ca.as_deref(), Some(&b"pem"[..]));
    }

    #[test]
    fn build_rejects_a_server_that_is_not_a_url() {
        let bad = spec("type: apisix\nservers: [not a url]\ntoken: {value: t}\n");
        let resolved = Resolved { token: "t".into(), ..Default::default() };
        let problem = build(&bad, "ns", "b", &resolved).err().unwrap();
        assert_eq!(problem.reason, "InvalidSpec");
    }

    #[test]
    fn build_rejects_a_client_cert_without_a_key() {
        let yaml = "type: apisix\nservers: [http://gw:9180]\ntoken: {value: t}\ntls:\n  clientCert: {value: c}\n";
        let resolved = Resolved { token: "t".into(), client_cert: Some(b"c".to_vec()), ..Default::default() };
        let problem = build(&spec(yaml), "ns", "b", &resolved).err().unwrap();
        assert_eq!(problem.reason, "InvalidSpec");
    }

    #[test]
    fn build_accepts_each_backend_type() {
        let resolved = Resolved { token: "t".into(), ..Default::default() };
        for yaml in [
            "type: apisix\nservers: [http://gw:9180]\ntoken: {value: t}\n",
            "type: api7ee\nservers: [https://gw:7443]\ngatewayGroup: default\ntoken: {value: t}\n",
            "type: apisix-standalone\nservers: [http://a:9180, http://b:9180]\ntoken: {value: t}\n",
        ] {
            assert!(build(&spec(yaml), "ns", "b", &resolved).is_ok(), "{yaml}");
        }
    }

    #[test]
    fn standalone_options_bypass_the_cache_and_use_a_per_backend_cache_key() {
        let yaml = "type: apisix-standalone\nservers: [http://a:9180, http://b:9180]\ntoken: {value: t}\ntimeout: 3s\n";
        let resolved = Resolved { token: "t".into(), ..Default::default() };
        let options = standalone_options(&spec(yaml), "team-a", "prod", &resolved).unwrap();
        assert!(options.bypass_cache);
        assert_eq!(options.cache_key, "adc-controller/team-a/prod");
        assert_eq!(options.servers.len(), 2);
        assert_eq!(options.tokens, vec!["t".to_string(), "t".to_string()]);
        assert_eq!(options.timeout, Some(std::time::Duration::from_secs(3)));
    }
}
