//! Helpers shared by the gateway e2e tests. The tests expect a gateway
//! already listening, see each test file for how to start one.

#![allow(dead_code)]

use std::collections::HashMap;

use adc_controller::backends::{Resolved, build, derived_selector, managed_labels};
use adc_controller::crd::{ADCBackendSpec, ADCConfigSpec, BackendType};
use adc_controller::merge;
use adc_controller::quarantine::Quarantine;
use adc_controller::sync::{Outcome, run_pass};
use adc_sdk::Backend;
use adc_sdk::resources::Configuration;

pub const TOKEN: &str = "edd1c9f034335f136f87ad84b625c8f1";

pub fn backend(kind: BackendType, server: &str) -> Box<dyn Backend> {
    let backend_type = match kind {
        BackendType::Apisix => "apisix",
        BackendType::Api7ee => "api7ee",
        BackendType::ApisixStandalone => "apisix-standalone",
    };
    let group = if kind == BackendType::Api7ee { "gatewayGroup: default\n" } else { "" };
    let spec: ADCBackendSpec = adc_sdk::yaml::from_str(&format!(
        "type: {backend_type}\nservers: [{server}]\n{group}token: {{value: {TOKEN}}}\n"
    ))
    .unwrap();
    let resolved = Resolved { token: TOKEN.into(), ..Default::default() };
    build(&spec, "e2e", "gateway", &resolved).unwrap_or_else(|problem| panic!("{}", problem.message))
}

/// The selector of the `ADCBackend` named `name` in the `e2e` namespace.
pub fn selector_of(name: &str) -> HashMap<String, String> {
    derived_selector("e2e", name).unwrap()
}

pub fn selector() -> HashMap<String, String> {
    selector_of("gateway")
}

fn desired_for(name: &str, yaml: &str) -> Configuration {
    let labels = managed_labels(&selector_of(name));
    merge::parse(&ADCConfigSpec { config: Some(yaml.into()), config_object: None, backend_ref: None }, &labels).unwrap()
}

pub fn desired(yaml: &str) -> Configuration {
    desired_for("gateway", yaml)
}

/// A pass as the `ADCBackend` named `name` would run it.
pub async fn pass_for(backend: &dyn Backend, kind: BackendType, name: &str, yaml: &str) -> Outcome {
    run_pass(backend, kind, &desired_for(name, yaml), &selector_of(name), Quarantine::default()).await.unwrap()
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
pub async fn reset(backend: &dyn Backend, kind: BackendType) {
    run_pass(backend, kind, &Configuration::default(), &selector(), Quarantine::default()).await.unwrap();
}

pub async fn pass(backend: &dyn Backend, kind: BackendType, yaml: &str, q: Quarantine) -> Outcome {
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
pub async fn push_foreign(backend: &dyn Backend, kind: BackendType, yaml: &str) {
    let spec = ADCConfigSpec { config: Some(yaml.into()), config_object: None, backend_ref: None };
    let config = merge::parse(&spec, &HashMap::new()).unwrap();
    run_pass(backend, kind, &config, &HashMap::new(), Quarantine::default()).await.unwrap();
}

/// Removes everything on the gateway, labeled or not.
pub async fn wipe(backend: &dyn Backend, kind: BackendType) {
    run_pass(backend, kind, &Configuration::default(), &HashMap::new(), Quarantine::default()).await.unwrap();
}

/// A service that claims a fixed id, with or without the selector labels.
pub fn service_with_id(name: &str, id: &str) -> String {
    format!(
        "services:\n  - name: {name}\n    id: {id}\n    upstream:\n      nodes:\n        - host: 127.0.0.1\n          port: 80\n          weight: 1\n"
    )
}
