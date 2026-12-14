//! The watchers that feed the translation.

use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::hash::Hash;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use futures::StreamExt;
use k8s_openapi::api::core::v1::{Secret, Service};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use k8s_openapi::api::networking::v1::{Ingress, IngressClass};
use kube::api::{ListParams, WatchParams};
use kube::runtime::reflector::Store;
use kube::runtime::{WatchStreamExt, reflector, watcher};
use kube::{Api, Client, Resource};
use serde::de::DeserializeOwned;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::snapshot::Snapshot;
use crate::error::ControllerError;

/// Decides whether a watch event wakes the sync loop. It also sees the events that change nothing in
/// the store, so it can keep state of its own.
pub type Wake<K> = Arc<dyn Fn(&watcher::Event<K>) -> bool + Send + Sync>;

/// Whether an event may change what a pass would do. A restart of the watch ends with `InitDone`,
/// which wakes the loop even when objects vanished during the restart.
pub fn wakes<K>(event: &watcher::Event<K>, relevant: &dyn Fn(&K) -> bool) -> bool {
    match event {
        watcher::Event::Apply(object) | watcher::Event::Delete(object) => relevant(object),
        watcher::Event::InitDone => true,
        watcher::Event::Init | watcher::Event::InitApply(_) => false,
    }
}

/// Every change of the kind matters.
pub fn always<K: 'static>() -> Wake<K> {
    Arc::new(|event| wakes(event, &|_| true))
}

/// Only the changes of objects `relevant` accepts matter.
pub fn only_when<K: 'static>(relevant: impl Fn(&K) -> bool + Send + Sync + 'static) -> Wake<K> {
    Arc::new(move |event| wakes(event, &relevant))
}

type Name = (String, String);

/// The Services and Secrets the Ingresses refer to. A change of any other Service, EndpointSlice or
/// Secret cannot alter a pass, so it does not start one.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Interest {
    services: HashSet<Name>,
    secrets: HashSet<Name>,
}

pub fn interest_of(ingresses: &[Arc<Ingress>]) -> Interest {
    let mut interest = Interest::default();
    for ingress in ingresses {
        let namespace = ingress.metadata.namespace.clone().unwrap_or_default();
        let Some(spec) = &ingress.spec else { continue };
        let backends = spec.default_backend.iter().chain(
            spec.rules.iter().flatten().filter_map(|rule| rule.http.as_ref()).flat_map(|http| http.paths.iter().map(|path| &path.backend)),
        );
        for service in backends.filter_map(|backend| backend.service.as_ref()) {
            interest.services.insert((namespace.clone(), service.name.clone()));
        }
        for secret in spec.tls.iter().flatten().filter_map(|tls| tls.secret_name.as_ref()) {
            interest.secrets.insert((namespace.clone(), secret.clone()));
        }
    }
    interest
}

impl Interest {
    pub fn service(&self, service: &Service) -> bool {
        self.services.contains(&name_of(&service.metadata))
    }

    pub fn secret(&self, secret: &Secret) -> bool {
        self.secrets.contains(&name_of(&secret.metadata))
    }
}

/// Wakes for a slice of a referenced Service, and for a slice that was one and has been relabelled or
/// deleted. An event carries only the new object, so the Service each slice belonged to is remembered.
pub fn slice_wake(interest: Arc<RwLock<Interest>>) -> Wake<EndpointSlice> {
    let owners: Mutex<HashMap<Name, String>> = Mutex::new(HashMap::new());
    let owner_of = |slice: &EndpointSlice| slice.metadata.labels.as_ref().and_then(|labels| labels.get("kubernetes.io/service-name")).cloned();
    Arc::new(move |event| {
        let referenced = |slice: &EndpointSlice, owner: &Option<String>| {
            let namespace = slice.metadata.namespace.clone().unwrap_or_default();
            owner.as_ref().is_some_and(|owner| interest.read().is_ok_and(|held| held.services.contains(&(namespace, owner.clone()))))
        };
        let Ok(mut owners) = owners.lock() else { return true };
        match event {
            watcher::Event::Apply(slice) => {
                let (key, now) = (name_of(&slice.metadata), owner_of(slice));
                let before = match &now {
                    Some(owner) => owners.insert(key, owner.clone()),
                    None => owners.remove(&key),
                };
                let was = before.is_some_and(|owner| referenced(slice, &Some(owner)));
                was || referenced(slice, &now)
            }
            watcher::Event::Delete(slice) => {
                let was = owners.remove(&name_of(&slice.metadata));
                referenced(slice, &was) || referenced(slice, &owner_of(slice))
            }
            watcher::Event::InitApply(slice) => {
                if let Some(owner) = owner_of(slice) {
                    owners.insert(name_of(&slice.metadata), owner);
                }
                false
            }
            watcher::Event::Init => {
                owners.clear();
                false
            }
            watcher::Event::InitDone => true,
        }
    })
}

fn name_of(meta: &k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta) -> Name {
    (meta.namespace.clone().unwrap_or_default(), meta.name.clone().unwrap_or_default())
}

/// Watches every object of a kind. `modify` runs on each object before it reaches the store, and
/// `wake` decides which events wake the sync loop through `notify`.
pub fn spawn<K>(
    api: Api<K>,
    notify: Arc<Notify>,
    label: &'static str,
    modify: fn(&mut K),
    wake: Wake<K>,
) -> (Store<K>, JoinHandle<()>)
where
    K: Resource + Clone + DeserializeOwned + Debug + Send + Sync + 'static,
    K::DynamicType: Default + Eq + Hash + Clone,
{
    let (store, writer) = reflector::store::<K>();
    let task = tokio::spawn(async move {
        let stream = watcher(api, watcher::Config::default()).default_backoff().modify(modify).reflect(writer);
        futures::pin_mut!(stream);
        while let Some(item) = stream.next().await {
            match item {
                Ok(event) => {
                    if wake(&event) {
                        notify.notify_one();
                    }
                }
                Err(error) => {
                    tracing::warn!("watching {label} failed: {error}");
                    notify.notify_one();
                }
            }
        }
    });
    (store, task)
}

/// Leaves an object as it is.
pub fn keep<K>(_: &mut K) {}

/// Keeps the data of a Secret only when it can serve as a TLS certificate.
pub fn trim_secret(secret: &mut Secret) {
    let tls = secret.data.as_ref().is_some_and(|data| data.contains_key("tls.crt") && data.contains_key("tls.key"));
    if !tls {
        secret.data = None;
        secret.string_data = None;
    }
}

/// Fails early and clearly when the controller may not read a kind, instead of retrying forever.
pub async fn preflight<K>(api: &Api<K>, kind: &str) -> Result<(), ControllerError>
where
    K: Resource + Clone + DeserializeOwned + Debug,
{
    let denied = |verb: &str, error: kube::Error| ControllerError::msg(format!("cannot {verb} {kind}, check the RBAC of the controller: {error}"));
    api.list(&ListParams::default().limit(1)).await.map_err(|error| denied("list", error))?;
    // Opening the stream is enough: a denied watch fails there, and dropping the stream closes it.
    let _stream = api.watch(&WatchParams::default().timeout(1), "0").await.map_err(|error| denied("watch", error))?;
    Ok(())
}

/// The stores of every kind translation reads.
pub struct Stores {
    pub ingresses: Store<Ingress>,
    pub classes: Store<IngressClass>,
    pub services: Store<Service>,
    pub slices: Store<EndpointSlice>,
    pub secrets: Store<Secret>,
}

impl Stores {
    pub fn snapshot(&self) -> Snapshot {
        Snapshot::new(self.ingresses.state(), self.classes.state(), self.services.state(), self.slices.state(), self.secrets.state())
    }
}

/// Starts the five watchers and returns once their stores hold the cluster's current state.
pub async fn start(client: &Client, notify: &Arc<Notify>) -> Result<(Stores, Vec<JoinHandle<()>>), ControllerError> {
    preflight(&Api::<Ingress>::all(client.clone()), "Ingress").await?;
    preflight(&Api::<IngressClass>::all(client.clone()), "IngressClass").await?;
    preflight(&Api::<Service>::all(client.clone()), "Service").await?;
    preflight(&Api::<EndpointSlice>::all(client.clone()), "EndpointSlice").await?;
    preflight(&Api::<Secret>::all(client.clone()), "Secret").await?;
    // The Ingress watcher refreshes what the other three care about, then wakes the loop.
    let interest = Arc::new(RwLock::new(Interest::default()));
    let ingress_store: Arc<OnceLock<Store<Ingress>>> = Arc::new(OnceLock::new());
    let refresh: Wake<Ingress> = {
        let (interest, store) = (interest.clone(), ingress_store.clone());
        Arc::new(move |_| {
            if let (Some(store), Ok(mut held)) = (store.get(), interest.write()) {
                *held = interest_of(&store.state());
            }
            true
        })
    };
    let (ingresses, a) = spawn(Api::all(client.clone()), notify.clone(), "Ingress", keep, refresh);
    let _ = ingress_store.set(ingresses.clone());
    let (classes, b) = spawn(Api::all(client.clone()), notify.clone(), "IngressClass", keep, always());
    let watched = interest.clone();
    let (services, c) = spawn(
        Api::all(client.clone()),
        notify.clone(),
        "Service",
        keep,
        only_when(move |service: &Service| watched.read().is_ok_and(|held| held.service(service))),
    );
    let watched = interest.clone();
    let (slices, d) = spawn(
        Api::all(client.clone()),
        notify.clone(),
        "EndpointSlice",
        keep,
        slice_wake(watched),
    );
    let watched = interest.clone();
    let (secrets, e) = spawn(
        Api::all(client.clone()),
        notify.clone(),
        "Secret",
        trim_secret,
        only_when(move |secret: &Secret| watched.read().is_ok_and(|held| held.secret(secret))),
    );
    let tasks = vec![a, b, c, d, e];
    let stores = Stores { ingresses, classes, services, slices, secrets };
    let ready = |error: reflector::store::WriterDropped| ControllerError::msg(error.to_string());
    stores.ingresses.wait_until_ready().await.map_err(ready)?;
    stores.classes.wait_until_ready().await.map_err(ready)?;
    stores.services.wait_until_ready().await.map_err(ready)?;
    stores.slices.wait_until_ready().await.map_err(ready)?;
    stores.secrets.wait_until_ready().await.map_err(ready)?;
    Ok((stores, tasks))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn secret(data: &[&str]) -> Secret {
        let mut secret: Secret = serde_json::from_value(json!({ "metadata": { "name": "s", "namespace": "ns" }, "stringData": { "x": "y" } })).unwrap();
        secret.data = Some(data.iter().map(|k| (k.to_string(), k8s_openapi::ByteString(b"v".to_vec()))).collect());
        secret
    }

    fn ingress(spec: serde_json::Value) -> Arc<Ingress> {
        Arc::new(serde_json::from_value(json!({ "metadata": { "name": "web", "namespace": "ns" }, "spec": spec })).unwrap())
    }

    fn name(namespace: &str, name: &str) -> Name {
        (namespace.to_string(), name.to_string())
    }

    #[test]
    fn interest_lists_the_services_and_secrets_of_every_ingress() {
        let backend = |service: &str| json!({ "service": { "name": service, "port": { "number": 80 } } });
        let interest = interest_of(&[ingress(json!({
            "defaultBackend": backend("fallback"),
            "tls": [{ "hosts": ["a.example.com"], "secretName": "cert" }, { "hosts": ["b.example.com"] }],
            "rules": [{ "http": { "paths": [{ "path": "/", "pathType": "Prefix", "backend": backend("api") }] } }],
        }))]);
        assert_eq!(interest.services, HashSet::from([name("ns", "fallback"), name("ns", "api")]));
        assert_eq!(interest.secrets, HashSet::from([name("ns", "cert")]));
    }

    #[test]
    fn interest_accepts_only_the_objects_an_ingress_refers_to() {
        let interest = interest_of(&[ingress(json!({
            "tls": [{ "secretName": "cert" }],
            "rules": [{ "http": { "paths": [{ "path": "/", "pathType": "Prefix", "backend": { "service": { "name": "api", "port": { "number": 80 } } } }] } }],
        }))]);
        let service = |ns: &str, n: &str| -> Service { serde_json::from_value(json!({ "metadata": { "name": n, "namespace": ns } })).unwrap() };
        assert!(interest.service(&service("ns", "api")));
        assert!(!interest.service(&service("ns", "other")) && !interest.service(&service("elsewhere", "api")));
        assert!(!interest.secret(&secret(&["tls.crt"])));
        let mut cert = secret(&[]);
        cert.metadata.name = Some("cert".into());
        assert!(interest.secret(&cert));
    }

    fn slice_of(name: &str, owner: &str) -> EndpointSlice {
        serde_json::from_value(json!({
            "metadata": { "name": name, "namespace": "ns", "labels": { "kubernetes.io/service-name": owner } },
            "addressType": "IPv4",
            "endpoints": [],
        }))
        .unwrap()
    }

    fn slice_interest() -> Arc<RwLock<Interest>> {
        Arc::new(RwLock::new(interest_of(&[ingress(json!({
            "defaultBackend": { "service": { "name": "api", "port": { "number": 80 } } },
        }))])))
    }

    #[test]
    fn a_slice_that_leaves_a_referenced_service_wakes_the_loop_once() {
        let wake = slice_wake(slice_interest());
        assert!(wake(&watcher::Event::Apply(slice_of("s", "api"))));
        assert!(wake(&watcher::Event::Apply(slice_of("s", "other"))), "the slice left api");
        assert!(!wake(&watcher::Event::Apply(slice_of("s", "other"))), "it has been elsewhere since");
        assert!(wake(&watcher::Event::Apply(slice_of("s", "api"))), "and now it joins api");
    }

    #[test]
    fn a_slice_listed_at_startup_is_remembered_for_a_later_relabel() {
        let wake = slice_wake(slice_interest());
        assert!(!wake(&watcher::Event::Init));
        assert!(!wake(&watcher::Event::InitApply(slice_of("s", "api"))));
        assert!(wake(&watcher::Event::InitDone));
        assert!(wake(&watcher::Event::Apply(slice_of("s", "other"))));
    }

    #[test]
    fn a_deleted_slice_wakes_only_for_a_referenced_service_and_is_forgotten() {
        let wake = slice_wake(slice_interest());
        assert!(wake(&watcher::Event::Apply(slice_of("s", "api"))));
        assert!(wake(&watcher::Event::Delete(slice_of("s", "api"))));
        assert!(!wake(&watcher::Event::Delete(slice_of("t", "other"))));
        assert!(!wake(&watcher::Event::Apply(slice_of("s", "other"))), "nothing remembers s as api after its deletion");
    }

    #[test]
    fn a_restart_of_the_watch_wakes_the_loop_but_its_objects_do_not() {
        let relevant = |_: &u8| true;
        assert!(wakes(&watcher::Event::InitDone, &relevant));
        assert!(!wakes(&watcher::Event::<u8>::Init, &relevant));
        assert!(!wakes(&watcher::Event::InitApply(1u8), &relevant));
    }

    #[test]
    fn applied_and_deleted_objects_wake_the_loop_only_when_relevant() {
        let even = |n: &u8| *n == 2;
        assert!(wakes(&watcher::Event::Apply(2u8), &even));
        assert!(wakes(&watcher::Event::Delete(2u8), &even));
        assert!(!wakes(&watcher::Event::Apply(3u8), &even));
        assert!(!wakes(&watcher::Event::Delete(3u8), &even));
    }

    fn client_where(allowed: &'static [&'static str]) -> Client {
        use kube::client::Body;
        let service = tower::service_fn(move |request: http::Request<Body>| async move {
            let verb = if request.uri().query().is_some_and(|q| q.contains("watch=true")) { "watch" } else { "list" };
            let (status, body) = if allowed.contains(&verb) {
                (200, if verb == "list" { r#"{"apiVersion":"v1","kind":"ServiceList","metadata":{},"items":[]}"#.to_string() } else { String::new() })
            } else {
                (403, r#"{"apiVersion":"v1","kind":"Status","status":"Failure","message":"forbidden","reason":"Forbidden","code":403}"#.to_string())
            };
            Ok::<_, std::convert::Infallible>(http::Response::builder().status(status).body(Body::from(body.into_bytes())).unwrap())
        });
        Client::new(service, "default")
    }

    #[tokio::test]
    async fn preflight_passes_when_list_and_watch_are_allowed() {
        let client = client_where(&["list", "watch"]);
        preflight(&Api::<Service>::all(client), "Service").await.unwrap();
    }

    #[tokio::test]
    async fn preflight_fails_when_watch_is_denied_and_names_the_verb() {
        let client = client_where(&["list"]);
        let error = preflight(&Api::<Service>::all(client), "Service").await.unwrap_err().to_string();
        assert!(error.contains("watch") && error.contains("Service"), "{error}");
    }

    #[tokio::test]
    async fn preflight_fails_when_list_is_denied_and_names_the_verb() {
        let client = client_where(&["watch"]);
        let error = preflight(&Api::<Service>::all(client), "Service").await.unwrap_err().to_string();
        assert!(error.contains("list") && error.contains("Service"), "{error}");
    }

    #[test]
    fn trim_secret_keeps_data_of_tls_secrets() {
        let mut s = secret(&["tls.crt", "tls.key", "ca.crt"]);
        trim_secret(&mut s);
        assert_eq!(s.data.unwrap().len(), 3);
    }

    #[test]
    fn trim_secret_drops_data_of_other_secrets() {
        for keys in [&["token"][..], &["tls.crt"], &[]] {
            let mut s = secret(keys);
            trim_secret(&mut s);
            assert!(s.data.is_none() && s.string_data.is_none(), "{keys:?}");
        }
    }

    #[test]
    fn trim_secret_keeps_metadata() {
        let mut s = secret(&["token"]);
        trim_secret(&mut s);
        assert_eq!(s.metadata.name.as_deref(), Some("s"));
        assert_eq!(s.metadata.namespace.as_deref(), Some("ns"));
    }
}
