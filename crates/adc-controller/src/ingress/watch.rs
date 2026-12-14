//! The watchers that feed the translation.

use std::fmt::Debug;
use std::hash::Hash;
use std::sync::Arc;

use futures::StreamExt;
use k8s_openapi::api::core::v1::{Secret, Service};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use k8s_openapi::api::networking::v1::{Ingress, IngressClass};
use kube::api::ListParams;
use kube::runtime::reflector::Store;
use kube::runtime::{WatchStreamExt, reflector, watcher};
use kube::{Api, Client, Resource};
use serde::de::DeserializeOwned;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::snapshot::Snapshot;
use crate::error::ControllerError;

/// Watches every object of a kind. `modify` runs on each object before it reaches the store,
/// and every change wakes the sync loop through `notify`.
pub fn spawn<K>(api: Api<K>, notify: Arc<Notify>, label: &'static str, modify: fn(&mut K)) -> (Store<K>, JoinHandle<()>)
where
    K: Resource + Clone + DeserializeOwned + Debug + Send + Sync + 'static,
    K::DynamicType: Default + Eq + Hash + Clone,
{
    let (store, writer) = reflector::store::<K>();
    let task = tokio::spawn(async move {
        let stream = watcher(api, watcher::Config::default()).default_backoff().modify(modify).reflect(writer).touched_objects();
        futures::pin_mut!(stream);
        while let Some(item) = stream.next().await {
            if let Err(error) = item {
                tracing::warn!("watching {label} failed: {error}");
            }
            notify.notify_one();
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
    api.list(&ListParams::default().limit(1))
        .await
        .map(|_| ())
        .map_err(|error| ControllerError::msg(format!("cannot list {kind}, check the RBAC of the controller: {error}")))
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
    let (ingresses, a) = spawn(Api::all(client.clone()), notify.clone(), "Ingress", keep);
    let (classes, b) = spawn(Api::all(client.clone()), notify.clone(), "IngressClass", keep);
    let (services, c) = spawn(Api::all(client.clone()), notify.clone(), "Service", keep);
    let (slices, d) = spawn(Api::all(client.clone()), notify.clone(), "EndpointSlice", keep);
    let (secrets, e) = spawn(Api::all(client.clone()), notify.clone(), "Secret", trim_secret);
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
