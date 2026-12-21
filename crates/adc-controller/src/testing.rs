//! Test doubles for the engine logic. Real gateway behavior is covered by
//! the e2e tests.

use std::collections::HashMap;
use std::sync::Mutex;

use adc_sdk::resources::Configuration;
use adc_sdk::{
    Backend, BackendError, BackendMetadata, BackendSyncOptions, BackendSyncResult, BackendValidateResult,
    BackendValidationError, DefaultValue, Event,
};
use async_trait::async_trait;
use semver::Version;

use crate::backends::{BackendProblem, SecretData, SecretSource, derived_selector, managed_labels};
use crate::crd::{ADCBackend, BackendType};
use crate::provider::{Target, TargetProvider};
use kube::ResourceExt;
use crate::merge;

pub type ValidateFn = Box<dyn FnMut(&[Event]) -> Result<BackendValidateResult, BackendError> + Send>;
pub type SyncFn = Box<dyn FnMut(&[Event]) -> Result<Vec<BackendSyncResult>, BackendError> + Send>;

pub struct Scripted {
    pub version: Version,
    pub remote: Mutex<Configuration>,
    pub dump_error: Mutex<Option<String>>,
    pub validate_fn: Mutex<ValidateFn>,
    pub sync_fn: Mutex<SyncFn>,
    pub validated: Mutex<Vec<Vec<Event>>>,
    pub pushed: Mutex<Vec<Vec<Event>>>,
}

impl Scripted {
    pub fn new() -> Self {
        Self {
            version: Version::new(3, 17, 0),
            remote: Mutex::new(Configuration::default()),
            dump_error: Mutex::new(None),
            validate_fn: Mutex::new(Box::new(|_| Ok(valid()))),
            sync_fn: Mutex::new(Box::new(|events| Ok(all_ok(events)))),
            validated: Mutex::default(),
            pushed: Mutex::default(),
        }
    }

    pub fn on_validate(&self, f: impl FnMut(&[Event]) -> Result<BackendValidateResult, BackendError> + Send + 'static) {
        *self.validate_fn.lock().unwrap() = Box::new(f);
    }

    pub fn on_sync(&self, f: impl FnMut(&[Event]) -> Result<Vec<BackendSyncResult>, BackendError> + Send + 'static) {
        *self.sync_fn.lock().unwrap() = Box::new(f);
    }

    /// Names of the resources in each pushed batch, in push order.
    pub fn pushed_names(&self) -> Vec<Vec<String>> {
        self.pushed.lock().unwrap().iter().map(|b| b.iter().map(|e| e.resource_name.clone()).collect()).collect()
    }
}

pub fn valid() -> BackendValidateResult {
    BackendValidateResult { success: true, error_message: None, errors: vec![] }
}

pub fn all_ok(events: &[Event]) -> Vec<BackendSyncResult> {
    events
        .iter()
        .map(|e| BackendSyncResult { success: true, event: Some(e.clone()), error: None, server: None, confirmed: None, applied_as: None })
        .collect()
}

pub fn failed(event: &Event, error: BackendError) -> BackendSyncResult {
    BackendSyncResult { success: false, event: Some(event.clone()), error: Some(error), server: None, confirmed: None, applied_as: None }
}

pub fn api_error(status: u16) -> BackendError {
    BackendError::Api { status, message: format!("status {status}") }
}

/// A validate result that reports every event whose name is in `bad`.
pub fn invalid_for(events: &[Event], bad: &[&str]) -> BackendValidateResult {
    let errors: Vec<BackendValidationError> = events
        .iter()
        .enumerate()
        .filter(|(_, e)| bad.contains(&e.resource_name.as_str()))
        .map(|(index, e)| BackendValidationError {
            resource_type: e.resource_type.to_string(),
            resource_id: Some(e.resource_id.clone()),
            resource_name: Some(e.resource_name.clone()),
            index,
            error: "invalid".into(),
            event: Some(e.clone()),
        })
        .collect();
    if errors.is_empty() {
        valid()
    } else {
        BackendValidateResult { success: false, error_message: Some("invalid".into()), errors }
    }
}

/// Collects what the controller logs on the current thread. Meant for
/// single threaded test runtimes, where a task never leaves the thread.
#[derive(Clone, Default)]
pub struct LogBuffer(std::sync::Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

thread_local! {
    static CURRENT: std::cell::RefCell<Option<LogBuffer>> = const { std::cell::RefCell::new(None) };
}

/// Writes each line into the buffer of the thread that logged it.
struct ThreadWriter;

impl std::io::Write for ThreadWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        CURRENT.with(|current| {
            if let Some(buffer) = current.borrow().as_ref() {
                buffer.0.lock().unwrap().extend_from_slice(bytes);
            }
        });
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Stops capturing on the current thread when dropped.
pub struct LogGuard;

impl Drop for LogGuard {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = None);
    }
}

/// Installs the one global subscriber of the test binary. A subscriber set
/// per thread makes tracing cache a wrong "never enabled" answer for a
/// callsite that another test thread reaches first, so every test that
/// reaches shared callsites calls this first.
pub fn ensure_global_subscriber() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(|| ThreadWriter)
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .without_time()
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("a global subscriber is already set");
    });
}

/// Captures what the current thread logs until the guard drops.
pub fn capture_logs() -> (LogBuffer, LogGuard) {
    ensure_global_subscriber();
    let buffer = LogBuffer::default();
    CURRENT.with(|current| *current.borrow_mut() = Some(buffer.clone()));
    (buffer, LogGuard)
}

pub fn config(yaml: &str) -> Configuration {
    merge::parse(
        &crate::crd::ADCConfigSpec { config: Some(yaml.into()), config_object: None, backend_ref: None },
        &HashMap::new(),
    )
    .unwrap()
}

pub fn service_yaml(names: &[&str]) -> String {
    let mut out = String::from("services:\n");
    for name in names {
        out.push_str(&format!(
            "  - name: {name}\n    upstream:\n      nodes:\n        - host: h\n          port: 80\n          weight: 1\n"
        ));
    }
    out
}

#[async_trait]
impl Backend for Scripted {
    fn metadata(&self) -> BackendMetadata {
        BackendMetadata::default()
    }
    async fn ping(&self) -> Result<(), BackendError> {
        Ok(())
    }
    async fn version(&self) -> Result<Version, BackendError> {
        Ok(self.version.clone())
    }
    async fn default_value(&self) -> Result<DefaultValue, BackendError> {
        Ok(DefaultValue::default())
    }
    async fn dump(&self) -> Result<Configuration, BackendError> {
        if let Some(message) = self.dump_error.lock().unwrap().clone() {
            return Err(BackendError::Transport(message));
        }
        Ok(self.remote.lock().unwrap().clone())
    }
    async fn sync(&self, events: Vec<Event>, _opts: BackendSyncOptions) -> Result<Vec<BackendSyncResult>, BackendError> {
        self.pushed.lock().unwrap().push(events.clone());
        (self.sync_fn.lock().unwrap())(&events)
    }
    async fn validate(&self, events: &[Event]) -> Result<BackendValidateResult, BackendError> {
        self.validated.lock().unwrap().push(events.to_vec());
        (self.validate_fn.lock().unwrap())(events)
    }
}

/// Secrets held in memory, replaceable between calls to model rotation.
#[derive(Default)]
pub struct MemorySecrets {
    items: Mutex<HashMap<(String, String), SecretData>>,
}

impl MemorySecrets {
    pub fn set(&self, namespace: &str, name: &str, version: &str, entries: &[(&str, &str)]) {
        self.items.lock().unwrap().insert(
            (namespace.into(), name.into()),
            SecretData {
                resource_version: version.into(),
                data: entries.iter().map(|(k, v)| (k.to_string(), v.as_bytes().to_vec())).collect(),
            },
        );
    }
}

#[async_trait]
impl SecretSource for MemorySecrets {
    async fn get(&self, namespace: &str, name: &str) -> Result<Option<SecretData>, String> {
        Ok(self.items.lock().unwrap().get(&(namespace.to_string(), name.to_string())).cloned())
    }
}

type Prepared = Result<(std::sync::Arc<Scripted>, BackendType), BackendProblem>;

/// Hands out a prepared scripted backend (or a problem) per `ADCBackend` name.
#[derive(Default)]
pub struct ScriptedTargets {
    items: Mutex<HashMap<String, Prepared>>,
}

impl ScriptedTargets {
    pub fn add(&self, name: &str, backend: std::sync::Arc<Scripted>, kind: BackendType) {
        self.items.lock().unwrap().insert(name.into(), Ok((backend, kind)));
    }

    pub fn fail(&self, name: &str, problem: BackendProblem) {
        self.items.lock().unwrap().insert(name.into(), Err(problem));
    }
}

#[async_trait]
impl TargetProvider for ScriptedTargets {
    async fn target(&self, backend: &ADCBackend) -> Result<Target, BackendProblem> {
        let selector = derived_selector(&backend.namespace().unwrap_or_default(), &backend.name_any())?;
        let (scripted, kind) = self.items.lock().unwrap().get(&backend.name_any()).cloned().expect("no scripted backend")?;
        Ok(Target { backend: scripted, kind, labels: managed_labels(&selector), selector })
    }
}

/// An `IngressClass`, pointing at the `ADCBackend` `ns/<backend>` when one is given.
pub fn ingress_class(name: &str, controller: &str, backend: Option<&str>) -> std::sync::Arc<k8s_openapi::api::networking::v1::IngressClass> {
    let mut spec = serde_json::json!({ "controller": controller });
    if let Some(backend) = backend {
        spec["parameters"] = serde_json::json!({
            "apiGroup": "adc.api7.ai", "kind": "ADCBackend", "name": backend, "scope": "Namespace", "namespace": "ns",
        });
    }
    std::sync::Arc::new(serde_json::from_value(serde_json::json!({ "metadata": { "name": name }, "spec": spec })).unwrap())
}

/// An Ingress in `ns` sending `/` to port 80 of the Service `api`.
pub fn web_ingress(name: &str, class: &str, secs: i64) -> std::sync::Arc<k8s_openapi::api::networking::v1::Ingress> {
    let created = k8s_openapi::jiff::Timestamp::from_second(secs).unwrap().to_string();
    std::sync::Arc::new(
        serde_json::from_value(serde_json::json!({
            "metadata": { "name": name, "namespace": "ns", "creationTimestamp": created, "generation": 1 },
            "spec": {
                "ingressClassName": class,
                "rules": [{ "host": "a.example.com", "http": { "paths": [
                    { "path": "/", "pathType": "Prefix", "backend": { "service": { "name": "api", "port": { "number": 80 } } } }
                ] } }],
            },
        }))
        .unwrap(),
    )
}

pub fn api_service() -> std::sync::Arc<k8s_openapi::api::core::v1::Service> {
    std::sync::Arc::new(
        serde_json::from_value(serde_json::json!({
            "metadata": { "name": "api", "namespace": "ns" },
            "spec": { "ports": [{ "name": "http", "port": 80 }] },
        }))
        .unwrap(),
    )
}

/// The one EndpointSlice of the Service `api`.
pub fn api_slice(addresses: &[&str]) -> std::sync::Arc<k8s_openapi::api::discovery::v1::EndpointSlice> {
    let endpoints: Vec<_> = addresses.iter().map(|a| serde_json::json!({ "addresses": [a] })).collect();
    std::sync::Arc::new(
        serde_json::from_value(serde_json::json!({
            "metadata": { "name": "api-1", "namespace": "ns", "labels": { "kubernetes.io/service-name": "api" } },
            "addressType": "IPv4",
            "endpoints": endpoints,
            "ports": [{ "name": "http", "port": 8080 }],
        }))
        .unwrap(),
    )
}

/// A throwaway self-signed certificate for tests, with the names a.example.com and *.b.example.com.
pub const TLS_CERT: &str = "-----BEGIN CERTIFICATE-----\nMIIBsjCCAVigAwIBAgIUN4ecJyrTQTgiCDYQDdA8WSk31powCgYIKoZIzj0EAwIw\nGDEWMBQGA1UEAwwNYS5leGFtcGxlLmNvbTAgFw0yNjEyMTQwNjI5MzNaGA8yMTI2\nMTEyMDA2MjkzM1owGDEWMBQGA1UEAwwNYS5leGFtcGxlLmNvbTBZMBMGByqGSM49\nAgEGCCqGSM49AwEHA0IABK7y6WM7DsDHvBhX2P9r7RloRwnwMEw5lPAM3+ku9Ow5\n44QuMybjUyP+u+TjFDm32XHssiyf/V6HmfCuOlo68xejfjB8MB0GA1UdDgQWBBTA\nBFcfJV/51WJmZAVsAFpIf3YMNDAfBgNVHSMEGDAWgBTABFcfJV/51WJmZAVsAFpI\nf3YMNDAPBgNVHRMBAf8EBTADAQH/MCkGA1UdEQQiMCCCDWEuZXhhbXBsZS5jb22C\nDyouYi5leGFtcGxlLmNvbTAKBggqhkjOPQQDAgNIADBFAiAc8C2Edh5qwLEGle60\nX1r1gIYx+2bPTaSrFi0JVVQe+wIhAIygv3IqCwSiXpIuKQ8K2i7M/cEse4SHbd1E\nAGH9tBCN\n-----END CERTIFICATE-----\n";
/// The PKCS8 private key of TLS_CERT.
pub const TLS_KEY: &str = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgLRgYIQ6ZWi9jL04w\nzrQtn0nuCoNJ3sPRumuDx6mZHrmhRANCAASu8uljOw7Ax7wYV9j/a+0ZaEcJ8DBM\nOZTwDN/pLvTsOeOELjMm41Mj/rvk4xQ5t9lx7LIsn/1eh5nwrjpaOvMX\n-----END PRIVATE KEY-----\n";
/// The same key as TLS_KEY in SEC1 form.
pub const TLS_KEY_SEC1: &str = "-----BEGIN EC PRIVATE KEY-----\nMHcCAQEEIC0YGCEOmVovYy9OMM60LZ9J7gqDSd7D0bprg8epmR65oAoGCCqGSM49\nAwEHoUQDQgAErvLpYzsOwMe8GFfY/2vtGWhHCfAwTDmU8Azf6S707DnjhC4zJuNT\nI/675OMUObfZceyyLJ/9XoeZ8K46WjrzFw==\n-----END EC PRIVATE KEY-----\n";
/// A valid key that does not belong to TLS_CERT.
pub const TLS_OTHER_KEY: &str = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgFWZ3E+UogSo+Q7sp\nsrx3T7g94lm9qyMd5Wpnq9aq8ZehRANCAARusnv4jAYqbBmavWxx6YQuOhTfAYyy\nsZPsVqmGQg2BzhKk0ADAoipBS+Zvyalh853UCWufLKqfxKYy3+yj56ZN\n-----END PRIVATE KEY-----\n";
