//! Helpers shared by the gateway e2e tests. The tests expect a gateway
//! already listening, see each test file for how to start one.

#![allow(dead_code)]

use std::collections::HashMap;
use std::time::Duration;

use adc_controller::args::{BackendArgs, BackendKind};
use adc_controller::backend::{build_backend, managed_labels};
use adc_controller::crd::ADCConfigSpec;
use adc_controller::merge;
use adc_controller::quarantine::Quarantine;
use adc_controller::sync::{Outcome, run_pass};
use adc_sdk::Backend;
use adc_sdk::resources::Configuration;

pub const TOKEN: &str = "edd1c9f034335f136f87ad84b625c8f1";
pub const SELECTOR: (&str, &str) = ("e2e", "adc-controller");

pub fn backend(kind: BackendKind, server: &str) -> Box<dyn Backend> {
    build_backend(&BackendArgs {
        backend: kind,
        server: server.into(),
        token: Some(TOKEN.into()),
        gateway_group: "default".into(),
        label_selector: vec![format!("{}={}", SELECTOR.0, SELECTOR.1)],
        timeout: Duration::from_secs(10),
        request_concurrent: 10,
        ca_cert_pem: None,
        tls_client_cert_pem: None,
        tls_client_key_pem: None,
        tls_skip_verify: false,
    })
    .unwrap()
}

pub fn selector() -> HashMap<String, String> {
    HashMap::from([(SELECTOR.0.to_string(), SELECTOR.1.to_string())])
}

pub fn desired(yaml: &str) -> Configuration {
    let labels = managed_labels(&selector());
    merge::parse(&ADCConfigSpec { config: Some(yaml.into()), config_object: None }, &labels).unwrap()
}

/// A service with one node, optionally carrying a plugin the gateway rejects
/// (`limit-count` without its required fields) and routes.
pub fn service(name: &str, bad_plugin: bool, routes: &[&str]) -> String {
    let mut out = format!(
        "  - name: {name}\n    upstream:\n      nodes:\n        - host: 127.0.0.1\n          port: 80\n          weight: 1\n"
    );
    if bad_plugin {
        out.push_str("    plugins:\n      limit-count: {}\n");
    }
    if !routes.is_empty() {
        out.push_str("    routes:\n");
        for route in routes {
            out.push_str(&format!("      - name: {route}\n        uris: [/{route}]\n"));
        }
    }
    out
}

pub fn services(parts: &[String]) -> String {
    format!("services:\n{}", parts.concat())
}

/// Removes everything the controller manages.
pub async fn reset(backend: &dyn Backend, kind: BackendKind) {
    run_pass(backend, kind, &Configuration::default(), &selector(), Quarantine::default()).await.unwrap();
}

pub async fn pass(backend: &dyn Backend, kind: BackendKind, yaml: &str, q: Quarantine) -> Outcome {
    run_pass(backend, kind, &desired(yaml), &selector(), q).await.unwrap()
}

pub async fn service_names(backend: &dyn Backend) -> Vec<String> {
    let mut names: Vec<String> = backend.dump().await.unwrap().services.unwrap_or_default().into_iter().map(|s| s.name).collect();
    names.sort();
    names
}

pub async fn route_names(backend: &dyn Backend) -> Vec<String> {
    let mut names = Vec::new();
    for service in backend.dump().await.unwrap().services.unwrap_or_default() {
        if let Some(adc_sdk::resources::ServiceRoutes::Http { routes }) = service.routes {
            names.extend(routes.into_iter().map(|r| r.name));
        }
    }
    names.sort();
    names
}

/// The quarantine left behind by a pass that did not fail outright.
pub fn quarantine_of(outcome: Outcome) -> Quarantine {
    match outcome {
        Outcome::Synced { quarantine } | Outcome::Skipped { quarantine } => quarantine,
        Outcome::Rejected { message, .. } => panic!("the pass was rejected: {message}"),
    }
}

/// Writes a resource without any selector label, like another tool would.
pub async fn push_foreign(backend: &dyn Backend, kind: BackendKind, yaml: &str) {
    let spec = ADCConfigSpec { config: Some(yaml.into()), config_object: None };
    let config = merge::parse(&spec, &HashMap::new()).unwrap();
    run_pass(backend, kind, &config, &HashMap::new(), Quarantine::default()).await.unwrap();
}

/// Removes everything on the gateway, labeled or not.
pub async fn wipe(backend: &dyn Backend, kind: BackendKind) {
    run_pass(backend, kind, &Configuration::default(), &HashMap::new(), Quarantine::default()).await.unwrap();
}

/// An apisix backend with no label filter, to see what the controller left
/// on the gateway regardless of labels.
pub fn unfiltered_apisix(server: &str) -> Box<dyn Backend> {
    let client = adc_backend_core::HttpClient::new(adc_backend_core::HttpClientConfig {
        server: server.into(),
        token: TOKEN.into(),
        timeout: Some(Duration::from_secs(10)),
        tls: Default::default(),
    })
    .unwrap();
    let filter = adc_backend_core::ResourceFilter {
        include: Default::default(),
        exclude: Default::default(),
        label_selector: Default::default(),
    };
    Box::new(adc_backend_apisix::Backend::new(client, filter, 10))
}
