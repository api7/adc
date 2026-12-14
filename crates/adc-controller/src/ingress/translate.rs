//! One Ingress to one ADC configuration document.

use std::collections::BTreeMap;

use adc_sdk::resources::UpstreamNode;
use k8s_openapi::api::core::v1::ServicePort;
use k8s_openapi::api::networking::v1::{Ingress, IngressBackend};
use serde_json::{Value, json};

use super::Issue;
use super::endpoints::{external_name_nodes, nodes, scheme_of};
use super::snapshot::Snapshot;
use crate::quarantine::value_hash;

pub struct Translated {
    /// An ADC configuration holding the Ingress's services.
    pub document: Value,
    /// SSL objects for the TLS entries.
    pub ssls: Vec<Value>,
    pub issues: Vec<Issue>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PathKind {
    Exact,
    Prefix,
    Default,
}

/// Exact beats a longer prefix, which beats a shorter prefix, which beats the
/// default backend. A route with a host beats one without on the same path.
pub(crate) fn route_priority(kind: PathKind, path_len: usize, has_host: bool) -> i64 {
    let base = match kind {
        PathKind::Default => 0,
        PathKind::Prefix => 1 + path_len as i64,
        PathKind::Exact => 100_000 + path_len as i64,
    };
    base + if has_host { 1_000_000 } else { 0 }
}

/// An upstream and the routes that lead to it.
struct ServiceDoc {
    name: String,
    nodes: Vec<UpstreamNode>,
    scheme: &'static str,
    routes: BTreeMap<String, Value>,
}

struct Resolved {
    service: String,
    port: String,
    nodes: Vec<UpstreamNode>,
    scheme: &'static str,
}

/// Looks up the Service and port a backend names. `None` means the path is skipped.
fn resolve(namespace: &str, backend: &IngressBackend, snapshot: &Snapshot, issues: &mut Vec<Issue>) -> Option<Resolved> {
    let Some(target) = &backend.service else {
        let why = if backend.resource.is_some() { "UnsupportedBackend" } else { "InvalidBackend" };
        issues.push(Issue::new(why, "only a Service can be the backend of a path"));
        return None;
    };
    let wanted = target.port.as_ref();
    let number = wanted.and_then(|port| port.number);
    let name = wanted.and_then(|port| port.name.clone());
    let label = number.map(|n| n.to_string()).or_else(|| name.clone()).unwrap_or_default();
    let Some(service) = snapshot.service(namespace, &target.name) else {
        issues.push(Issue::new("ServiceNotFound", format!("Service {namespace}/{} does not exist", target.name)));
        return Some(Resolved { service: target.name.clone(), port: label, nodes: Vec::new(), scheme: "http" });
    };
    let ports = service.spec.as_ref().and_then(|spec| spec.ports.as_deref()).unwrap_or_default();
    let found: Option<&ServicePort> = ports.iter().find(|port| match (number, &name) {
        (Some(n), _) => port.port == n,
        (None, Some(name)) => port.name.as_deref() == Some(name.as_str()),
        (None, None) => false,
    });
    let Some(port) = found else {
        issues.push(Issue::new("PortNotFound", format!("Service {namespace}/{} has no port {label}", target.name)));
        return None;
    };
    let external = service.spec.as_ref().and_then(|spec| spec.type_.as_deref()) == Some("ExternalName");
    let nodes = if external {
        external_name_nodes(service, port).unwrap_or_else(|issue| {
            issues.push(issue);
            Vec::new()
        })
    } else {
        nodes(service, port, snapshot.slices(namespace, &target.name))
    };
    Some(Resolved { service: target.name.clone(), port: port.port.to_string(), nodes, scheme: scheme_of(port) })
}

fn uris(kind: PathKind, path: &str) -> Vec<String> {
    match kind {
        PathKind::Exact => vec![path.to_string()],
        PathKind::Default => vec!["/*".to_string()],
        PathKind::Prefix => {
            let trimmed = path.trim_end_matches('/');
            if trimmed.is_empty() { vec!["/*".to_string()] } else { vec![trimmed.to_string(), format!("{trimmed}/*")] }
        }
    }
}

pub fn translate(ingress: &Ingress, snapshot: &Snapshot) -> Translated {
    let namespace = ingress.metadata.namespace.clone().unwrap_or_default();
    let name = ingress.metadata.name.clone().unwrap_or_default();
    let mut issues = Vec::new();
    let mut services: BTreeMap<(String, String), ServiceDoc> = BTreeMap::new();

    let mut add = |host: Option<&str>, path: &str, path_type: &str, kind: PathKind, backend: &IngressBackend, issues: &mut Vec<Issue>| {
        let Some(resolved) = resolve(&namespace, backend, snapshot, issues) else { return };
        let service_name = format!("{namespace}_{name}_{}_{}", resolved.service, resolved.port);
        let route_name = format!("{service_name}_{}", &value_hash(&json!([host, path, path_type]))[..8]);
        let mut route = json!({
            "name": route_name,
            "uris": uris(kind, path),
            "priority": route_priority(kind, path.trim_end_matches('/').len(), host.is_some()),
        });
        if let Some(host) = host {
            route["hosts"] = json!([host]);
        }
        let entry = services.entry((resolved.service, resolved.port)).or_insert_with(|| ServiceDoc {
            name: service_name,
            nodes: resolved.nodes,
            scheme: resolved.scheme,
            routes: BTreeMap::new(),
        });
        entry.routes.insert(route_name, route);
    };

    let spec = ingress.spec.as_ref();
    for rule in spec.and_then(|spec| spec.rules.as_deref()).unwrap_or_default() {
        let host = rule.host.as_deref().filter(|host| !host.is_empty());
        for path in rule.http.iter().flat_map(|http| http.paths.iter()) {
            let given = path.path.as_deref().filter(|p| !p.is_empty());
            let path_value = given.unwrap_or("/");
            if !path_value.starts_with('/') {
                issues.push(Issue::new("InvalidPath", format!("path {path_value:?} does not start with a slash")));
                continue;
            }
            let kind = if path.path_type == "Exact" { PathKind::Exact } else { PathKind::Prefix };
            add(host, path_value, &path.path_type, kind, &path.backend, &mut issues);
        }
    }
    if let Some(backend) = spec.and_then(|spec| spec.default_backend.as_ref()) {
        add(None, "", "Default", PathKind::Default, backend, &mut issues);
    }

    issues.sort();
    issues.dedup();
    let services: Vec<Value> = services
        .into_values()
        .map(|service| {
            json!({
                "name": service.name,
                "upstream": { "nodes": service.nodes, "scheme": service.scheme },
                "routes": service.routes.into_values().collect::<Vec<_>>(),
            })
        })
        .collect();
    Translated { document: json!({ "services": services }), ssls: Vec::new(), issues }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use adc_sdk::resources::Configuration;
    use serde_json::{Value, json};

    use super::*;

    struct World {
        ingress: Ingress,
        snapshot: Snapshot,
    }

    fn ingress(spec: Value) -> Ingress {
        serde_json::from_value(json!({ "metadata": { "name": "web", "namespace": "ns" }, "spec": spec })).unwrap()
    }

    fn service(name: &str, spec: Value) -> Value {
        json!({ "metadata": { "name": name, "namespace": "ns" }, "spec": spec })
    }

    fn http_service(name: &str) -> Value {
        service(name, json!({ "ports": [{ "name": "http", "port": 80 }, { "name": "other", "port": 81 }] }))
    }

    fn slice_of(name: &str, addresses: &[&str]) -> Value {
        let endpoints: Vec<Value> = addresses.iter().map(|a| json!({ "addresses": [a] })).collect();
        json!({
            "metadata": { "name": format!("{name}-1"), "namespace": "ns", "labels": { "kubernetes.io/service-name": name } },
            "addressType": "IPv4",
            "endpoints": endpoints,
            "ports": [{ "name": "http", "port": 8080 }, { "name": "other", "port": 8081 }],
        })
    }

    fn world(spec: Value, services: Vec<Value>, slices: Vec<Value>) -> World {
        fn build<K: serde::de::DeserializeOwned>(values: Vec<Value>) -> Vec<Arc<K>> {
            values.into_iter().map(|v| Arc::new(serde_json::from_value(v).unwrap())).collect()
        }
        World { ingress: ingress(spec), snapshot: Snapshot::new(vec![], vec![], build(services), build(slices), vec![]) }
    }

    fn backend(name: &str, port: Value) -> Value {
        json!({ "service": { "name": name, "port": port } })
    }

    fn rule(host: Option<&str>, paths: Vec<Value>) -> Value {
        let mut rule = json!({ "http": { "paths": paths } });
        if let Some(host) = host {
            rule["host"] = json!(host);
        }
        rule
    }

    fn path(path: &str, path_type: &str, backend: Value) -> Value {
        json!({ "path": path, "pathType": path_type, "backend": backend })
    }

    fn one_path(path_value: &str, path_type: &str) -> World {
        world(
            json!({ "rules": [rule(Some("a.example.com"), vec![path(path_value, path_type, backend("api", json!({ "name": "http" })))])] }),
            vec![http_service("api")],
            vec![slice_of("api", &["10.0.0.1"])],
        )
    }

    fn services(translated: &Translated) -> Vec<Value> {
        translated.document["services"].as_array().cloned().unwrap_or_default()
    }

    fn routes(service: &Value) -> Vec<Value> {
        service["routes"].as_array().cloned().unwrap_or_default()
    }

    #[test]
    fn exact_path_becomes_one_exact_uri() {
        let w = one_path("/foo", "Exact");
        let t = translate(&w.ingress, &w.snapshot);
        assert_eq!(routes(&services(&t)[0])[0]["uris"], json!(["/foo"]));
        assert!(t.issues.is_empty(), "{:?}", t.issues);
    }

    #[test]
    fn prefix_path_matches_the_path_and_everything_below_it() {
        for (given, uris) in [("/foo", json!(["/foo", "/foo/*"])), ("/foo/", json!(["/foo", "/foo/*"])), ("/", json!(["/*"]))] {
            let w = one_path(given, "Prefix");
            let t = translate(&w.ingress, &w.snapshot);
            assert_eq!(routes(&services(&t)[0])[0]["uris"], uris, "path {given}");
        }
    }

    #[test]
    fn implementation_specific_is_treated_as_prefix() {
        let w = one_path("/foo", "ImplementationSpecific");
        let t = translate(&w.ingress, &w.snapshot);
        assert_eq!(routes(&services(&t)[0])[0]["uris"], json!(["/foo", "/foo/*"]));
    }

    #[test]
    fn host_is_copied_and_a_wildcard_host_passes_through() {
        let w = world(
            json!({ "rules": [rule(Some("*.example.com"), vec![path("/", "Prefix", backend("api", json!({ "name": "http" })))])] }),
            vec![http_service("api")],
            vec![],
        );
        let t = translate(&w.ingress, &w.snapshot);
        assert_eq!(routes(&services(&t)[0])[0]["hosts"], json!(["*.example.com"]));
    }

    #[test]
    fn a_rule_without_host_has_no_hosts_field() {
        let w = world(
            json!({ "rules": [rule(None, vec![path("/", "Prefix", backend("api", json!({ "name": "http" })))])] }),
            vec![http_service("api")],
            vec![],
        );
        let t = translate(&w.ingress, &w.snapshot);
        assert!(routes(&services(&t)[0])[0].get("hosts").is_none());
    }

    #[test]
    fn paths_to_one_backend_share_one_service() {
        let b = backend("api", json!({ "name": "http" }));
        let w = world(
            json!({ "rules": [rule(Some("a.com"), vec![path("/x", "Prefix", b.clone()), path("/y", "Exact", b)])] }),
            vec![http_service("api")],
            vec![],
        );
        let t = translate(&w.ingress, &w.snapshot);
        assert_eq!(services(&t).len(), 1);
        assert_eq!(routes(&services(&t)[0]).len(), 2);
    }

    #[test]
    fn different_backends_get_different_services() {
        let w = world(
            json!({ "rules": [rule(None, vec![
                path("/x", "Prefix", backend("api", json!({ "name": "http" }))),
                path("/y", "Prefix", backend("api", json!({ "name": "other" }))),
                path("/z", "Prefix", backend("web", json!({ "number": 80 }))),
            ])] }),
            vec![http_service("api"), http_service("web")],
            vec![],
        );
        assert_eq!(services(&translate(&w.ingress, &w.snapshot)).len(), 3);
    }

    #[test]
    fn service_and_route_names_are_deterministic_and_ignore_endpoints() {
        let spec = json!({ "rules": [rule(Some("a.com"), vec![path("/x", "Prefix", backend("api", json!({ "name": "http" })))])] });
        let one = world(spec.clone(), vec![http_service("api")], vec![slice_of("api", &["10.0.0.1"])]);
        let two = world(spec, vec![http_service("api")], vec![slice_of("api", &["10.0.0.2", "10.0.0.3"])]);
        let (a, b) = (translate(&one.ingress, &one.snapshot), translate(&two.ingress, &two.snapshot));
        assert_eq!(services(&a)[0]["name"], "ns_web_api_80");
        assert_eq!(services(&a)[0]["name"], services(&b)[0]["name"]);
        assert_eq!(routes(&services(&a)[0])[0]["name"], routes(&services(&b)[0])[0]["name"]);
    }

    #[test]
    fn default_backend_becomes_a_lowest_priority_catch_all() {
        let w = world(
            json!({ "defaultBackend": backend("api", json!({ "name": "http" })), "rules": [rule(None, vec![path("/x", "Prefix", backend("api", json!({ "name": "http" })))])] }),
            vec![http_service("api")],
            vec![],
        );
        let t = translate(&w.ingress, &w.snapshot);
        let all = routes(&services(&t)[0]);
        let default = all.iter().find(|r| r["uris"] == json!(["/*"])).expect("default route");
        assert!(default.get("hosts").is_none());
        assert_eq!(default["priority"], 0);
        assert!(all.iter().filter(|r| r["uris"] != json!(["/*"])).all(|r| r["priority"].as_i64() > default["priority"].as_i64()));
    }

    #[test]
    fn priority_orders_exact_then_longer_prefix_then_shorter_then_default() {
        let exact = route_priority(PathKind::Exact, 4, false);
        let long = route_priority(PathKind::Prefix, 10, false);
        let short = route_priority(PathKind::Prefix, 2, false);
        let default = route_priority(PathKind::Default, 0, false);
        assert!(exact > long && long > short && short > default);
    }

    #[test]
    fn a_host_specific_route_beats_a_host_less_one_on_the_same_path() {
        assert!(route_priority(PathKind::Prefix, 3, true) > route_priority(PathKind::Prefix, 3, false));
        assert!(route_priority(PathKind::Exact, 3, true) > route_priority(PathKind::Exact, 3, false));
    }

    #[test]
    fn named_service_port_resolves_through_the_service_spec() {
        let w = world(
            json!({ "rules": [rule(None, vec![path("/", "Prefix", backend("api", json!({ "name": "other" })))])] }),
            vec![http_service("api")],
            vec![slice_of("api", &["10.0.0.1"])],
        );
        let t = translate(&w.ingress, &w.snapshot);
        assert_eq!(services(&t)[0]["upstream"]["nodes"][0]["port"], 8081);
        assert_eq!(services(&t)[0]["name"], "ns_web_api_81");
    }

    #[test]
    fn numeric_service_port_is_matched_by_number() {
        let w = world(
            json!({ "rules": [rule(None, vec![path("/", "Prefix", backend("api", json!({ "number": 80 })))])] }),
            vec![http_service("api")],
            vec![slice_of("api", &["10.0.0.1"])],
        );
        assert_eq!(services(&translate(&w.ingress, &w.snapshot))[0]["upstream"]["nodes"][0]["port"], 8080);
    }

    #[test]
    fn a_port_the_service_does_not_declare_skips_the_path_with_an_issue() {
        let w = world(
            json!({ "rules": [rule(None, vec![
                path("/bad", "Prefix", backend("api", json!({ "number": 9999 }))),
                path("/ok", "Prefix", backend("api", json!({ "number": 80 }))),
            ])] }),
            vec![http_service("api")],
            vec![],
        );
        let t = translate(&w.ingress, &w.snapshot);
        assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["PortNotFound"]);
        assert_eq!(routes(&services(&t)[0]).len(), 1);
    }

    #[test]
    fn a_missing_service_keeps_the_route_with_empty_nodes_and_an_issue() {
        let w = world(json!({ "rules": [rule(None, vec![path("/", "Prefix", backend("ghost", json!({ "number": 80 })))])] }), vec![], vec![]);
        let t = translate(&w.ingress, &w.snapshot);
        assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["ServiceNotFound"]);
        assert_eq!(services(&t)[0]["upstream"]["nodes"], json!([]));
        assert_eq!(routes(&services(&t)[0]).len(), 1);
    }

    #[test]
    fn a_service_without_endpoints_keeps_the_route_with_empty_nodes_and_no_issue() {
        let w = world(json!({ "rules": [rule(None, vec![path("/", "Prefix", backend("api", json!({ "number": 80 })))])] }), vec![http_service("api")], vec![]);
        let t = translate(&w.ingress, &w.snapshot);
        assert!(t.issues.is_empty());
        assert_eq!(services(&t)[0]["upstream"]["nodes"], json!([]));
    }

    #[test]
    fn backend_resource_skips_the_path_with_an_issue_and_keeps_the_others() {
        let resource = json!({ "resource": { "apiGroup": "example.com", "kind": "Bucket", "name": "b" } });
        let w = world(
            json!({ "rules": [rule(None, vec![path("/r", "Prefix", resource), path("/ok", "Prefix", backend("api", json!({ "number": 80 })))])] }),
            vec![http_service("api")],
            vec![],
        );
        let t = translate(&w.ingress, &w.snapshot);
        assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["UnsupportedBackend"]);
        assert_eq!(routes(&services(&t)[0]).len(), 1);
    }

    #[test]
    fn paths_must_start_with_a_slash() {
        for path_type in ["Exact", "Prefix", "ImplementationSpecific"] {
            let w = one_path("foo", path_type);
            let t = translate(&w.ingress, &w.snapshot);
            assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["InvalidPath"], "{path_type}");
            assert!(services(&t).is_empty());
        }
    }

    #[test]
    fn external_name_service_uses_its_dns_name() {
        let ext = service("db", json!({ "type": "ExternalName", "externalName": "db.example.com", "ports": [{ "port": 5432 }] }));
        let w = world(json!({ "rules": [rule(None, vec![path("/", "Prefix", backend("db", json!({ "number": 5432 })))])] }), vec![ext], vec![]);
        let t = translate(&w.ingress, &w.snapshot);
        assert_eq!(services(&t)[0]["upstream"]["nodes"][0]["host"], "db.example.com");
    }

    #[test]
    fn app_protocol_sets_the_upstream_scheme() {
        let tls = service("api", json!({ "ports": [{ "name": "http", "port": 80, "appProtocol": "https" }] }));
        let w = world(json!({ "rules": [rule(None, vec![path("/", "Prefix", backend("api", json!({ "name": "http" })))])] }), vec![tls], vec![]);
        assert_eq!(services(&translate(&w.ingress, &w.snapshot))[0]["upstream"]["scheme"], "https");
    }

    #[test]
    fn the_document_passes_adc_lint() {
        let w = one_path("/foo", "Prefix");
        let t = translate(&w.ingress, &w.snapshot);
        let config: Configuration = serde_json::from_value(t.document).expect("parses as a configuration");
        assert!(adc_sdk::lint::lint(&config).is_empty());
    }
}
