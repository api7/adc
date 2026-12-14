//! A consistent view of everything translation reads.

use std::collections::HashMap;
use std::sync::Arc;

use k8s_openapi::api::core::v1::{Secret, Service};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use k8s_openapi::api::networking::v1::{Ingress, IngressClass};

const SERVICE_NAME_LABEL: &str = "kubernetes.io/service-name";

type Key = (String, String);

fn key_of(namespace: Option<&String>, name: Option<&String>) -> Key {
    (namespace.cloned().unwrap_or_default(), name.cloned().unwrap_or_default())
}

#[derive(Default)]
pub struct Snapshot {
    ingresses: Vec<Arc<Ingress>>,
    classes: Vec<Arc<IngressClass>>,
    services: HashMap<Key, Arc<Service>>,
    slices: HashMap<Key, Vec<Arc<EndpointSlice>>>,
    secrets: HashMap<Key, Arc<Secret>>,
}

impl Snapshot {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Indexes services, EndpointSlices (by the Service they belong to) and secrets by name.
    pub fn new(
        ingresses: Vec<Arc<Ingress>>,
        classes: Vec<Arc<IngressClass>>,
        services: Vec<Arc<Service>>,
        slices: Vec<Arc<EndpointSlice>>,
        secrets: Vec<Arc<Secret>>,
    ) -> Self {
        let services = services.into_iter().map(|s| (key_of(s.metadata.namespace.as_ref(), s.metadata.name.as_ref()), s)).collect();
        let secrets = secrets.into_iter().map(|s| (key_of(s.metadata.namespace.as_ref(), s.metadata.name.as_ref()), s)).collect();
        let mut by_service: HashMap<Key, Vec<Arc<EndpointSlice>>> = HashMap::new();
        for slice in slices {
            let owner = slice.metadata.labels.as_ref().and_then(|labels| labels.get(SERVICE_NAME_LABEL));
            if let Some(owner) = owner {
                by_service.entry(key_of(slice.metadata.namespace.as_ref(), Some(owner))).or_default().push(slice);
            }
        }
        Self { ingresses, classes, services, slices: by_service, secrets }
    }

    pub fn ingresses(&self) -> &[Arc<Ingress>] {
        &self.ingresses
    }

    pub fn classes(&self) -> &[Arc<IngressClass>] {
        &self.classes
    }

    pub fn service(&self, namespace: &str, name: &str) -> Option<&Arc<Service>> {
        self.services.get(&(namespace.to_string(), name.to_string()))
    }

    /// Every EndpointSlice of the Service, in no particular order.
    pub fn slices(&self, namespace: &str, service: &str) -> &[Arc<EndpointSlice>] {
        self.slices.get(&(namespace.to_string(), service.to_string())).map_or(&[], Vec::as_slice)
    }

    pub fn secret(&self, namespace: &str, name: &str) -> Option<&Arc<Secret>> {
        self.secrets.get(&(namespace.to_string(), name.to_string()))
    }
}
