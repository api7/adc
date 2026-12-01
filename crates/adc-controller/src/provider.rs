//! Turns an `ADCBackend` into a ready target, rebuilding the gateway client
//! only when the object or one of its Secrets changed.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use adc_sdk::Backend;
use async_trait::async_trait;
use k8s_openapi::api::core::v1::Secret;
use kube::{Api, Client, ResourceExt};
use semver::Version;

use crate::backends::{self, BackendProblem, Resolved, SecretData, SecretSource};
use crate::crd::{ADCBackend, ADCBackendSpec, BackendType};

/// Lowest apisix-standalone version with a validate endpoint, which the
/// controller relies on to attribute bad resources.
const STANDALONE_MIN_VERSION: Version = Version::new(3, 17, 0);

/// Everything a pass needs to talk to one gateway.
#[derive(Clone)]
pub struct Target {
    pub backend: Arc<dyn Backend>,
    pub kind: BackendType,
    /// Only resources with these labels are visible on the gateway.
    pub selector: HashMap<String, String>,
    /// Written onto every merged resource: the selector plus `managed-by`.
    pub labels: HashMap<String, String>,
}

#[async_trait]
pub trait TargetProvider: Send + Sync {
    async fn target(&self, backend: &ADCBackend) -> Result<Target, BackendProblem>;
}

pub type Builder =
    Arc<dyn Fn(&ADCBackendSpec, &str, &str, &Resolved) -> Result<Box<dyn Backend>, BackendProblem> + Send + Sync>;

struct Cached {
    uid: Option<String>,
    generation: Option<i64>,
    versions: BTreeMap<String, String>,
    target: Target,
}

pub struct KubeTargets {
    secrets: Arc<dyn SecretSource>,
    builder: Builder,
    cache: Mutex<HashMap<String, Cached>>,
}

impl KubeTargets {
    pub fn new(secrets: Arc<dyn SecretSource>) -> Self {
        Self::with_builder(secrets, Arc::new(backends::build))
    }

    pub fn with_builder(secrets: Arc<dyn SecretSource>, builder: Builder) -> Self {
        Self { secrets, builder, cache: Mutex::new(HashMap::new()) }
    }
}

#[async_trait]
impl TargetProvider for KubeTargets {
    async fn target(&self, backend: &ADCBackend) -> Result<Target, BackendProblem> {
        let namespace = backend.namespace().unwrap_or_default();
        let name = backend.name_any();
        let selector = backends::derived_selector(&namespace, &name)?;
        let labels = backends::managed_labels(&selector);
        let resolved = backends::resolve(&backend.spec, &namespace, self.secrets.as_ref()).await?;
        let key = format!("{namespace}/{name}");
        let generation = backend.metadata.generation;
        let uid = backend.metadata.uid.clone();

        if let Some(cached) = self.cache.lock().unwrap().get(&key)
            && cached.uid == uid
            && cached.generation == generation
            && cached.versions == resolved.versions
        {
            return Ok(cached.target.clone());
        }

        let gateway: Arc<dyn Backend> = Arc::from((self.builder)(&backend.spec, &namespace, &name, &resolved)?);
        let kind = backend.spec.backend_type;
        let target = Target { backend: gateway, kind, selector, labels };
        match check_version(target.backend.as_ref(), kind).await {
            Ok(()) => {}
            Err(VersionCheck::Unsupported(message)) => return Err(BackendProblem { reason: "UnsupportedVersion", message }),
            // The gateway may just be unreachable right now. The next pass
            // rebuilds and checks again, a failing pass reports the outage.
            Err(VersionCheck::Unknown(message)) => {
                tracing::warn!("could not check the version of ADCBackend {key}: {message}");
                return Ok(target);
            }
        }
        self.cache
            .lock()
            .unwrap()
            .insert(key, Cached { uid, generation, versions: resolved.versions, target: target.clone() });
        Ok(target)
    }
}

enum VersionCheck {
    Unsupported(String),
    Unknown(String),
}

/// Fails on a backend the controller cannot run against safely.
async fn check_version(backend: &dyn Backend, kind: BackendType) -> Result<(), VersionCheck> {
    if kind != BackendType::ApisixStandalone {
        return Ok(());
    }
    let version = backend.version().await.map_err(|error| VersionCheck::Unknown(error.to_string()))?;
    if version < STANDALONE_MIN_VERSION {
        return Err(VersionCheck::Unsupported(format!(
            "apisix-standalone {version} is not supported, 3.17.0 or newer is required"
        )));
    }
    Ok(())
}

/// Reads Secrets through the Kubernetes API.
pub struct KubeSecrets {
    client: Client,
}

impl KubeSecrets {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl SecretSource for KubeSecrets {
    async fn get(&self, namespace: &str, name: &str) -> Result<Option<SecretData>, String> {
        let api: Api<Secret> = Api::namespaced(self.client.clone(), namespace);
        let secret = api.get_opt(name).await.map_err(|error| error.to_string())?;
        Ok(secret.map(|secret| SecretData {
            resource_version: secret.resource_version().unwrap_or_default(),
            data: secret.data.unwrap_or_default().into_iter().map(|(key, value)| (key, value.0)).collect(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use semver::Version;

    use super::*;
    use crate::testing::{MemorySecrets, Scripted};

    const INLINE: &str = "type: apisix\nservers: [http://gw:9180]\ntoken: {value: t}\n";
    const FROM_SECRET: &str = "type: apisix\nservers: [http://gw:9180]\ntoken: {secretKeyRef: {name: tok, key: token}}\n";
    const STANDALONE: &str = "type: apisix-standalone\nservers: [http://gw:9180]\ntoken: {value: t}\n";

    fn backend(name: &str, generation: i64, yaml: &str) -> ADCBackend {
        let mut backend = ADCBackend::new(name, serde_yaml_ng::from_str(yaml).unwrap());
        backend.metadata.namespace = Some("ns".into());
        backend.metadata.generation = Some(generation);
        backend
    }

    /// A provider whose builder hands out scripted backends and counts builds.
    fn provider(secrets: Arc<MemorySecrets>, version: Version) -> (KubeTargets, Arc<AtomicUsize>) {
        let builds = Arc::new(AtomicUsize::new(0));
        let counter = builds.clone();
        let builder: Builder = Arc::new(move |_, _, _, _| {
            counter.fetch_add(1, Ordering::SeqCst);
            let mut scripted = Scripted::new();
            scripted.version = version.clone();
            Ok(Box::new(scripted))
        });
        (KubeTargets::with_builder(secrets, builder), builds)
    }

    #[tokio::test]
    async fn a_second_call_reuses_the_backend() {
        let (targets, builds) = provider(Arc::new(MemorySecrets::default()), Version::new(3, 17, 0));
        let first = targets.target(&backend("b", 1, INLINE)).await.unwrap();
        let second = targets.target(&backend("b", 1, INLINE)).await.unwrap();
        assert!(Arc::ptr_eq(&first.backend, &second.backend));
        assert_eq!(builds.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_changed_secret_version_rebuilds_the_backend() {
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("ns", "tok", "1", &[("token", "a")]);
        let (targets, builds) = provider(secrets.clone(), Version::new(3, 17, 0));
        targets.target(&backend("b", 1, FROM_SECRET)).await.unwrap();
        secrets.set("ns", "tok", "2", &[("token", "b")]);
        targets.target(&backend("b", 1, FROM_SECRET)).await.unwrap();
        assert_eq!(builds.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_recreated_backend_rebuilds_even_with_the_same_generation() {
        let (targets, builds) = provider(Arc::new(MemorySecrets::default()), Version::new(3, 17, 0));
        let mut old = backend("b", 1, INLINE);
        old.metadata.uid = Some("uid-1".into());
        let mut new = backend("b", 1, INLINE);
        new.metadata.uid = Some("uid-2".into());
        targets.target(&old).await.unwrap();
        targets.target(&new).await.unwrap();
        assert_eq!(builds.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_changed_generation_rebuilds_the_backend() {
        let (targets, builds) = provider(Arc::new(MemorySecrets::default()), Version::new(3, 17, 0));
        targets.target(&backend("b", 1, INLINE)).await.unwrap();
        targets.target(&backend("b", 2, INLINE)).await.unwrap();
        assert_eq!(builds.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_missing_secret_is_a_problem_and_other_backends_are_unaffected() {
        let (targets, _) = provider(Arc::new(MemorySecrets::default()), Version::new(3, 17, 0));
        let problem = targets.target(&backend("broken", 1, FROM_SECRET)).await.err().unwrap();
        assert_eq!(problem.reason, "SecretNotFound");
        assert!(targets.target(&backend("fine", 1, INLINE)).await.is_ok());
    }

    #[tokio::test]
    async fn the_label_selector_is_derived_from_the_backend_identity() {
        let (targets, _) = provider(Arc::new(MemorySecrets::default()), Version::new(3, 17, 0));
        let target = targets.target(&backend("prod", 1, INLINE)).await.unwrap();
        assert_eq!(target.selector, HashMap::from([("adc-backend".to_string(), "ns.prod".to_string())]));
        assert_eq!(target.kind, BackendType::Apisix);
    }

    #[tokio::test]
    async fn the_labels_add_managed_by() {
        let (targets, _) = provider(Arc::new(MemorySecrets::default()), Version::new(3, 17, 0));
        let target = targets.target(&backend("prod", 1, INLINE)).await.unwrap();
        assert_eq!(target.labels.get("managed-by").map(String::as_str), Some("adc"));
        assert_eq!(target.labels.get("adc-backend").map(String::as_str), Some("ns.prod"));
    }

    #[tokio::test]
    async fn a_standalone_gateway_below_3_17_0_is_unsupported() {
        let (targets, _) = provider(Arc::new(MemorySecrets::default()), Version::new(3, 16, 9));
        let problem = targets.target(&backend("old", 1, STANDALONE)).await.err().unwrap();
        assert_eq!(problem.reason, "UnsupportedVersion");
        assert!(problem.message.contains("3.17.0"), "{}", problem.message);
    }
}
