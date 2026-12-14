//! One Ingress to one ADC configuration document.

use std::collections::BTreeMap;

use adc_sdk::resources::UpstreamNode;
use k8s_openapi::api::core::v1::{Service, ServicePort};
use k8s_openapi::api::networking::v1::{Ingress, IngressBackend, IngressTLS};
use serde_json::{Value, json};

use super::Issue;
use super::certificate::{self, Refusal};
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HostKind {
    None,
    Wildcard,
    Exact,
}

/// Exact beats a longer prefix, which beats a shorter prefix, which beats the default backend.
/// On the same path an exact host beats a wildcard host, which beats no host.
pub(crate) fn route_priority(kind: PathKind, path_len: usize, host: HostKind) -> i64 {
    let base = match kind {
        PathKind::Default => 0,
        PathKind::Prefix => 1 + path_len as i64,
        PathKind::Exact => 100_000 + path_len as i64,
    };
    base + match host {
        HostKind::None => 0,
        HostKind::Wildcard => 1_000_000,
        HostKind::Exact => 2_000_000,
    }
}

/// An upstream and the routes that lead to it.
struct ServiceDoc {
    name: String,
    nodes: Vec<UpstreamNode>,
    scheme: &'static str,
    routes: BTreeMap<String, Value>,
}

#[cfg(test)]
thread_local! {
    static NODE_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The Service and port of a backend. Its nodes are built only for the first path that uses it.
struct Resolved<'a> {
    service: String,
    port: String,
    target: Option<(&'a Service, &'a ServicePort)>,
    scheme: &'static str,
}

/// Looks up the Service and port a backend names. `None` means the path is skipped.
fn resolve<'a>(namespace: &str, at: &str, backend: &IngressBackend, snapshot: &'a Snapshot, issues: &mut Vec<Issue>) -> Option<Resolved<'a>> {
    let Some(target) = &backend.service else {
        let why = if backend.resource.is_some() { "UnsupportedBackend" } else { "InvalidBackend" };
        issues.push(Issue::new(why, format!("{at}: only a Service can be the backend of a path")));
        return None;
    };
    let wanted = target.port.as_ref();
    let number = wanted.and_then(|port| port.number);
    let name = wanted.and_then(|port| port.name.clone());
    let label = number.map(|n| n.to_string()).or_else(|| name.clone()).unwrap_or_default();
    let Some(service) = snapshot.service(namespace, &target.name) else {
        issues.push(Issue::new("ServiceNotFound", format!("Service {namespace}/{} does not exist", target.name)));
        return Some(Resolved { service: target.name.clone(), port: label, target: None, scheme: "http" });
    };
    let ports = service.spec.as_ref().and_then(|spec| spec.ports.as_deref()).unwrap_or_default();
    // An HTTP backend is always a TCP port, an omitted protocol means TCP.
    let found: Option<&ServicePort> = ports.iter().filter(|port| port.protocol.as_deref().is_none_or(|p| p == "TCP")).find(|port| match (number, &name) {
        (Some(n), _) => port.port == n,
        (None, Some(name)) => port.name.as_deref() == Some(name.as_str()),
        (None, None) => false,
    });
    let Some(port) = found else {
        issues.push(Issue::new("PortNotFound", format!("{at}: Service {namespace}/{} has no port {label}", target.name)));
        return None;
    };
    Some(Resolved { service: target.name.clone(), port: label, target: Some((service.as_ref(), port)), scheme: scheme_of(port) })
}

fn nodes_of(namespace: &str, service: &Service, port: &ServicePort, snapshot: &Snapshot, issues: &mut Vec<Issue>) -> Vec<UpstreamNode> {
    #[cfg(test)]
    NODE_BUILDS.with(|builds| builds.set(builds.get() + 1));
    if service.spec.as_ref().and_then(|spec| spec.type_.as_deref()) == Some("ExternalName") {
        return external_name_nodes(service, port).unwrap_or_else(|issue| {
            issues.push(issue);
            Vec::new()
        });
    }
    nodes(service, port, snapshot.slices(namespace, service.metadata.name.as_deref().unwrap_or_default()))
}

/// Gateway names stay under their length limit. A long name keeps its start and gets a hash of the whole.
fn bounded(name: String) -> String {
    if name.len() <= 200 {
        return name;
    }
    let head: String = name.chars().take(150).collect();
    format!("{head}_{}", &value_hash(&json!(name))[..16])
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

/// One SSL for one `spec.tls` entry, with only the hosts that entry names. The SSL has to pass the lint
/// that every merged document goes through, so a bad Secret costs the entry and never the whole Ingress.
fn tls_entry(namespace: &str, entry: &IngressTLS, snapshot: &Snapshot, issues: &mut Vec<Issue>) -> Option<Value> {
    let Some(secret_name) = entry.secret_name.as_deref().filter(|name| !name.is_empty()) else {
        issues.push(Issue::new("SecretNotFound", "a tls entry without secretName has no certificate to serve"));
        return None;
    };
    let Some(secret) = snapshot.secret(namespace, secret_name) else {
        issues.push(Issue::new("SecretNotFound", format!("Secret {namespace}/{secret_name} does not exist")));
        return None;
    };
    let read = |key: &str| {
        let bytes = secret.data.as_ref()?.get(key)?;
        String::from_utf8(bytes.0.clone()).ok()
    };
    let (Some(certificate), Some(key)) = (read("tls.crt"), read("tls.key")) else {
        issues.push(Issue::new("SecretInvalid", format!("Secret {namespace}/{secret_name} needs readable tls.crt and tls.key")));
        return None;
    };
    let names = match certificate::check(&certificate, &key) {
        Ok(names) => names,
        Err(Refusal::Certificate(why)) => {
            issues.push(Issue::new("CertificateUnreadable", format!("tls.crt of Secret {namespace}/{secret_name} {why}")));
            return None;
        }
        Err(Refusal::Key(why)) => {
            issues.push(Issue::new("SecretInvalid", format!("tls.key of Secret {namespace}/{secret_name} {why}")));
            return None;
        }
    };
    let mut hosts: Vec<String> = entry.hosts.clone().unwrap_or_default().into_iter().filter(|host| !host.is_empty()).collect();
    if hosts.is_empty() {
        if names.is_empty() {
            let why = format!("the certificate in Secret {namespace}/{secret_name} has no DNS names to serve and the tls entry lists no hosts");
            issues.push(Issue::new("CertificateUnreadable", why));
            return None;
        }
        hosts = names;
    }
    hosts.sort();
    hosts.dedup();
    let id = format!("ing-{}", value_hash(&json!([namespace, secret_name, hosts])));
    let ssl = json!({ "id": id, "snis": hosts, "certificates": [{ "certificate": certificate, "key": key }] });
    let alone = serde_json::from_value::<adc_sdk::resources::Configuration>(json!({ "ssls": [ssl.clone()] }));
    let problems: Vec<String> = match &alone {
        Ok(config) => adc_sdk::lint::lint(config).iter().map(ToString::to_string).collect(),
        Err(error) => vec![error.to_string()],
    };
    if !problems.is_empty() {
        issues.push(Issue::new("SecretInvalid", format!("Secret {namespace}/{secret_name} cannot serve as an ssl: {}", problems.join("; "))));
        return None;
    }
    Some(ssl)
}

pub fn translate(ingress: &Ingress, snapshot: &Snapshot) -> Translated {
    let namespace = ingress.metadata.namespace.clone().unwrap_or_default();
    let name = ingress.metadata.name.clone().unwrap_or_default();
    let mut issues = Vec::new();
    let mut services: BTreeMap<(String, String), ServiceDoc> = BTreeMap::new();

    let mut add = |host: Option<&str>, path: &str, path_type: &str, kind: PathKind, backend: &IngressBackend, issues: &mut Vec<Issue>| {
        let at = if kind == PathKind::Default { "the default backend".to_string() } else { format!("host {} path {path}", host.unwrap_or("*")) };
        let Some(resolved) = resolve(&namespace, &at, backend, snapshot, issues) else { return };
        let service_name = bounded(format!("{namespace}_{name}_{}_{}", resolved.service, resolved.port));
        let route_name = format!("{service_name}_{}", &value_hash(&json!([host, path, path_type]))[..8]);
        let host_kind = match host {
            None => HostKind::None,
            Some(host) if host.starts_with('*') => HostKind::Wildcard,
            Some(_) => HostKind::Exact,
        };
        let mut route = json!({
            "name": route_name,
            "uris": uris(kind, path),
            "priority": route_priority(kind, path.trim_end_matches('/').len(), host_kind),
        });
        if let Some(host) = host {
            route["hosts"] = json!([host]);
        }
        let entry = services.entry((resolved.service, resolved.port)).or_insert_with(|| ServiceDoc {
            name: service_name,
            nodes: resolved.target.map_or_else(Vec::new, |(service, port)| nodes_of(&namespace, service, port, snapshot, issues)),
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
            if path_value.contains('*') || path_value.split('/').any(|segment| segment.starts_with(':')) {
                issues.push(Issue::new("InvalidPath", format!("path {path_value:?} holds a character the gateway reads as a pattern")));
                continue;
            }
            let kind = if path.path_type == "Exact" { PathKind::Exact } else { PathKind::Prefix };
            add(host, path_value, &path.path_type, kind, &path.backend, &mut issues);
        }
    }
    if let Some(backend) = spec.and_then(|spec| spec.default_backend.as_ref()) {
        add(None, "", "Default", PathKind::Default, backend, &mut issues);
    }

    let mut ssls: Vec<Value> =
        spec.and_then(|spec| spec.tls.as_deref()).unwrap_or_default().iter().filter_map(|entry| tls_entry(&namespace, entry, snapshot, &mut issues)).collect();
    ssls.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    ssls.dedup_by(|a, b| a["id"] == b["id"]);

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
    Translated { document: json!({ "services": services }), ssls, issues }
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
        assert_eq!(services(&a)[0]["name"], "ns_web_api_http");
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
        let exact = route_priority(PathKind::Exact, 4, HostKind::None);
        let long = route_priority(PathKind::Prefix, 10, HostKind::None);
        let short = route_priority(PathKind::Prefix, 2, HostKind::None);
        let default = route_priority(PathKind::Default, 0, HostKind::None);
        assert!(exact > long && long > short && short > default);
    }

    #[test]
    fn a_host_specific_route_beats_a_host_less_one_on_the_same_path() {
        assert!(route_priority(PathKind::Prefix, 3, HostKind::Exact) > route_priority(PathKind::Prefix, 3, HostKind::None));
        assert!(route_priority(PathKind::Exact, 3, HostKind::Wildcard) > route_priority(PathKind::Exact, 3, HostKind::None));
    }

    #[test]
    fn an_exact_host_beats_a_wildcard_host_on_the_same_path() {
        assert!(route_priority(PathKind::Prefix, 3, HostKind::Exact) > route_priority(PathKind::Prefix, 3, HostKind::Wildcard));
    }

    #[test]
    fn a_wildcard_host_gets_the_wildcard_priority() {
        let w = world(
            json!({ "rules": [
                rule(Some("*.example.com"), vec![path("/", "Prefix", backend("api", json!({ "name": "http" })))]),
                rule(Some("a.example.com"), vec![path("/", "Prefix", backend("api", json!({ "name": "http" })))]),
            ] }),
            vec![http_service("api")],
            vec![],
        );
        let t = translate(&w.ingress, &w.snapshot);
        let all = routes(&services(&t)[0]);
        let priority = |host: &str| all.iter().find(|r| r["hosts"] == json!([host])).unwrap()["priority"].as_i64().unwrap();
        assert!(priority("a.example.com") > priority("*.example.com"));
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
        assert_eq!(services(&t)[0]["name"], "ns_web_api_other");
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
    fn paths_the_gateway_would_read_as_patterns_are_skipped() {
        for bad in ["/a*", "/*", "/users/:id", "/:id"] {
            for path_type in ["Exact", "Prefix"] {
                let w = one_path(bad, path_type);
                let t = translate(&w.ingress, &w.snapshot);
                assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["InvalidPath"], "{path_type} {bad}");
                assert!(services(&t).is_empty(), "{path_type} {bad}");
            }
        }
        let w = one_path("/a:b", "Exact");
        assert!(translate(&w.ingress, &w.snapshot).issues.is_empty());
    }

    #[test]
    fn a_numeric_port_selects_the_tcp_entry_even_when_a_udp_entry_comes_first() {
        let udp_first = service("api", json!({ "ports": [
            { "name": "dns", "port": 80, "protocol": "UDP" },
            { "name": "http", "port": 80, "protocol": "TCP" },
        ] }));
        let slice = json!({
            "metadata": { "name": "api-1", "namespace": "ns", "labels": { "kubernetes.io/service-name": "api" } },
            "addressType": "IPv4",
            "endpoints": [{ "addresses": ["10.0.0.1"] }],
            "ports": [{ "name": "dns", "port": 5353, "protocol": "UDP" }, { "name": "http", "port": 8080, "protocol": "TCP" }],
        });
        let w = world(
            json!({ "rules": [rule(None, vec![path("/", "Prefix", backend("api", json!({ "number": 80 })))])] }),
            vec![udp_first],
            vec![slice],
        );
        let t = translate(&w.ingress, &w.snapshot);
        assert!(t.issues.is_empty(), "{:?}", t.issues);
        assert_eq!(services(&t)[0]["upstream"]["nodes"][0]["port"], 8080);
    }

    #[test]
    fn a_port_that_only_exists_as_udp_is_not_found() {
        let udp = service("api", json!({ "ports": [{ "name": "dns", "port": 53, "protocol": "UDP" }] }));
        for port in [json!({ "number": 53 }), json!({ "name": "dns" })] {
            let w = world(json!({ "rules": [rule(None, vec![path("/", "Prefix", backend("api", port))])] }), vec![udp.clone()], vec![]);
            let t = translate(&w.ingress, &w.snapshot);
            assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["PortNotFound"]);
            assert!(services(&t).is_empty());
        }
    }

    #[test]
    fn the_nodes_of_a_backend_are_built_once_however_many_paths_use_it() {
        let paths: Vec<Value> = (0..10).map(|n| path(&format!("/p{n}"), "Prefix", backend("api", json!({ "name": "http" })))).collect();
        let w = world(json!({ "rules": [rule(None, paths)] }), vec![http_service("api")], vec![slice_of("api", &["10.0.0.1"])]);
        NODE_BUILDS.with(|builds| builds.set(0));
        let t = translate(&w.ingress, &w.snapshot);
        assert_eq!(routes(&services(&t)[0]).len(), 10);
        assert_eq!(NODE_BUILDS.with(|builds| builds.get()), 1);
    }

    #[test]
    fn the_service_name_does_not_change_when_the_service_appears() {
        let spec = json!({ "rules": [rule(None, vec![path("/", "Prefix", backend("api", json!({ "name": "http" })))])] });
        let missing = world(spec.clone(), vec![], vec![]);
        let present = world(spec, vec![http_service("api")], vec![]);
        assert_eq!(
            services(&translate(&missing.ingress, &missing.snapshot))[0]["name"],
            services(&translate(&present.ingress, &present.snapshot))[0]["name"]
        );
    }

    #[test]
    fn unsupported_backend_issues_name_the_path() {
        let resource = json!({ "resource": { "apiGroup": "example.com", "kind": "Bucket", "name": "b" } });
        let w = world(
            json!({ "rules": [rule(Some("a.com"), vec![path("/one", "Prefix", resource.clone()), path("/two", "Prefix", resource)])] }),
            vec![],
            vec![],
        );
        let t = translate(&w.ingress, &w.snapshot);
        assert_eq!(t.issues.len(), 2);
        assert!(t.issues.iter().any(|i| i.message.contains("/one")) && t.issues.iter().any(|i| i.message.contains("/two")));
    }

    #[test]
    fn long_names_stay_within_the_gateway_limit_and_stay_distinct() {
        let long = |tail: &str| {
            let mut w = world(
                json!({ "rules": [rule(None, vec![path("/", "Prefix", backend("api", json!({ "name": "http" })))])] }),
                vec![http_service("api")],
                vec![],
            );
            w.ingress.metadata.name = Some(format!("{}{tail}", "a".repeat(240)));
            translate(&w.ingress, &w.snapshot)
        };
        let (one, two) = (long("1"), long("2"));
        let (a, b) = (services(&one)[0]["name"].as_str().unwrap().to_string(), services(&two)[0]["name"].as_str().unwrap().to_string());
        assert!(a.len() <= 256 && b.len() <= 256, "{} {}", a.len(), b.len());
        assert_ne!(a, b);
        assert!(routes(&services(&one)[0])[0]["name"].as_str().unwrap().len() <= 256);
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

    use crate::testing::{TLS_CERT as CERT, TLS_KEY as KEY};

    fn tls_secret(name: &str, type_: &str, entries: &[(&str, &str)]) -> Arc<k8s_openapi::api::core::v1::Secret> {
        let mut secret: k8s_openapi::api::core::v1::Secret =
            serde_json::from_value(json!({ "metadata": { "name": name, "namespace": "ns" }, "type": type_ })).unwrap();
        secret.data = Some(entries.iter().map(|(k, v)| (k.to_string(), k8s_openapi::ByteString(v.as_bytes().to_vec()))).collect());
        Arc::new(secret)
    }

    fn with_tls(tls: Value, secrets: Vec<Arc<k8s_openapi::api::core::v1::Secret>>) -> (Ingress, Snapshot) {
        let spec = json!({
            "tls": tls,
            "rules": [rule(Some("a.example.com"), vec![path("/", "Prefix", backend("api", json!({ "name": "http" })))])],
        });
        let service: Arc<k8s_openapi::api::core::v1::Service> = Arc::new(serde_json::from_value(http_service("api")).unwrap());
        (ingress(spec), Snapshot::new(vec![], vec![], vec![service], vec![], secrets))
    }

    fn pair(name: &str) -> Arc<k8s_openapi::api::core::v1::Secret> {
        tls_secret(name, "kubernetes.io/tls", &[("tls.crt", CERT), ("tls.key", KEY)])
    }

    #[test]
    fn a_key_with_pem_markers_and_a_broken_body_skips_the_ssl_with_an_issue() {
        let broken = [
            "-----BEGIN PRIVATE KEY-----\n!!! not base64 !!!\n-----END PRIVATE KEY-----\n",
            "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
            "-----BEGIN PRIVATE KEY-----\n-----END PRIVATE KEY-----\n",
        ];
        for key in broken {
            let (ingress, snapshot) = with_tls(
                json!([{ "hosts": ["a.example.com"], "secretName": "cert" }]),
                vec![tls_secret("cert", "kubernetes.io/tls", &[("tls.crt", CERT), ("tls.key", key)])],
            );
            let t = translate(&ingress, &snapshot);
            assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["SecretInvalid"], "{key}");
            assert!(t.ssls.is_empty() && !services(&t).is_empty(), "{key}");
        }
    }

    #[test]
    fn a_truncated_or_encrypted_private_key_skips_the_ssl_with_an_issue() {
        let body: String = KEY.lines().filter(|line| !line.starts_with("-----")).collect();
        let truncated = format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", &body[..body.len() / 2 / 4 * 4]);
        let trailing = KEY.replace("\n-----END", "AAAA\n-----END");
        let encrypted = KEY.replace("BEGIN PRIVATE", "BEGIN ENCRYPTED PRIVATE").replace("END PRIVATE", "END ENCRYPTED PRIVATE");
        for key in [truncated, trailing, encrypted] {
            let (ingress, snapshot) = with_tls(
                json!([{ "hosts": ["a.example.com"], "secretName": "cert" }]),
                vec![tls_secret("cert", "kubernetes.io/tls", &[("tls.crt", CERT), ("tls.key", key.as_str())])],
            );
            let t = translate(&ingress, &snapshot);
            assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["SecretInvalid"], "{key}");
        }
    }

    fn translated_with_key(key: &str) -> Translated {
        let (ingress, snapshot) = with_tls(
            json!([{ "hosts": ["a.example.com"], "secretName": "cert" }]),
            vec![tls_secret("cert", "kubernetes.io/tls", &[("tls.crt", CERT), ("tls.key", key)])],
        );
        translate(&ingress, &snapshot)
    }

    #[test]
    fn a_sec1_key_of_the_certificate_is_served() {
        let t = translated_with_key(crate::testing::TLS_KEY_SEC1);
        assert!(t.issues.is_empty(), "{:?}", t.issues);
        assert_eq!(t.ssls.len(), 1);
    }

    #[test]
    fn a_valid_key_of_another_certificate_is_refused() {
        let t = translated_with_key(crate::testing::TLS_OTHER_KEY);
        assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["SecretInvalid"]);
        assert!(t.issues[0].message.contains("does not belong"), "{}", t.issues[0].message);
        assert!(t.ssls.is_empty() && !services(&t).is_empty());
    }

    #[test]
    fn a_der_sequence_that_holds_no_key_is_refused() {
        for label in ["PRIVATE KEY", "RSA PRIVATE KEY", "EC PRIVATE KEY"] {
            let t = translated_with_key(&format!("-----BEGIN {label}-----\nMAA=\n-----END {label}-----\n"));
            assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["SecretInvalid"], "{label}");
        }
    }

    #[test]
    fn a_broken_certificate_later_in_the_chain_is_unreadable() {
        let chain = format!("{CERT}-----BEGIN CERTIFICATE-----\nMAA=\n-----END CERTIFICATE-----\n");
        let (ingress, snapshot) = with_tls(
            json!([{ "hosts": ["a.example.com"], "secretName": "cert" }]),
            vec![tls_secret("cert", "kubernetes.io/tls", &[("tls.crt", chain.as_str()), ("tls.key", KEY)])],
        );
        let t = translate(&ingress, &snapshot);
        assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["CertificateUnreadable"]);
    }

    #[test]
    fn a_certificate_block_with_a_broken_body_is_unreadable() {
        let broken = "-----BEGIN CERTIFICATE-----\nMAA=\n-----END CERTIFICATE-----\n";
        let (ingress, snapshot) = with_tls(
            json!([{ "hosts": ["a.example.com"], "secretName": "cert" }]),
            vec![tls_secret("cert", "kubernetes.io/tls", &[("tls.crt", broken), ("tls.key", KEY)])],
        );
        let t = translate(&ingress, &snapshot);
        assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["CertificateUnreadable"]);
    }

    #[test]
    fn a_key_that_is_not_pem_skips_the_ssl_with_an_issue() {
        for key in ["KEY", "$secret://vault/key", "$env://HOME", ""] {
            let bad = tls_secret("one", "Opaque", &[("tls.crt", CERT), ("tls.key", key)]);
            let (ingress, snapshot) = with_tls(json!([{ "hosts": ["a.example.com"], "secretName": "one" }]), vec![bad]);
            let t = translate(&ingress, &snapshot);
            assert!(t.ssls.is_empty(), "key {key:?}");
            assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["SecretInvalid"], "key {key:?}");
            assert_eq!(services(&t).len(), 1, "the routes stay");
        }
    }

    #[test]
    fn a_certificate_that_is_not_pem_is_unreadable_even_with_hosts() {
        for crt in ["not a certificate", "$env://CERT"] {
            let bad = tls_secret("one", "Opaque", &[("tls.crt", crt), ("tls.key", KEY)]);
            let (ingress, snapshot) = with_tls(json!([{ "hosts": ["a.example.com"], "secretName": "one" }]), vec![bad]);
            let t = translate(&ingress, &snapshot);
            assert!(t.ssls.is_empty());
            assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["CertificateUnreadable"], "crt {crt:?}");
        }
    }

    #[test]
    fn a_translated_tls_ingress_passes_the_merge_lint() {
        let (ingress, snapshot) = with_tls(json!([{ "hosts": ["a.example.com"], "secretName": "one" }]), vec![pair("one")]);
        let t = translate(&ingress, &snapshot);
        let mut document = t.document;
        document["ssls"] = Value::Array(t.ssls);
        assert!(crate::merge::parse_value(document, &Default::default()).is_ok());
    }

    #[test]
    fn a_document_with_empty_nodes_passes_the_merge_lint() {
        let w = world(json!({ "rules": [rule(None, vec![path("/", "Prefix", backend("api", json!({ "number": 80 })))])] }), vec![http_service("api")], vec![]);
        let t = translate(&w.ingress, &w.snapshot);
        assert_eq!(services(&t)[0]["upstream"]["nodes"], json!([]));
        assert!(crate::merge::parse_value(t.document, &Default::default()).is_ok());
    }

    #[test]
    fn each_tls_entry_becomes_its_own_ssl_with_only_its_hosts() {
        let tls = json!([{ "hosts": ["a.example.com"], "secretName": "one" }, { "hosts": ["b.example.com", "c.example.com"], "secretName": "two" }]);
        let (ingress, snapshot) = with_tls(tls, vec![pair("one"), pair("two")]);
        let t = translate(&ingress, &snapshot);
        assert!(t.issues.is_empty(), "{:?}", t.issues);
        let mut snis: Vec<Value> = t.ssls.iter().map(|ssl| ssl["snis"].clone()).collect();
        snis.sort_by_key(|v| v.to_string());
        assert_eq!(snis, vec![json!(["a.example.com"]), json!(["b.example.com", "c.example.com"])]);
        let config: Configuration = serde_json::from_value(json!({ "ssls": t.ssls })).expect("parses as SSL objects");
        assert_eq!(config.ssls.unwrap().len(), 2);
    }

    #[test]
    fn two_ingresses_with_an_identical_tls_entry_get_the_same_ssl_id() {
        let tls = json!([{ "hosts": ["a.example.com", "b.example.com"], "secretName": "one" }]);
        let (first, snapshot) = with_tls(tls.clone(), vec![pair("one")]);
        let reordered = json!([{ "hosts": ["b.example.com", "a.example.com"], "secretName": "one" }]);
        let (mut second, _) = with_tls(reordered, vec![]);
        second.metadata.name = Some("other".into());
        assert_eq!(translate(&first, &snapshot).ssls[0]["id"], translate(&second, &snapshot).ssls[0]["id"]);
    }

    #[test]
    fn an_opaque_secret_with_tls_keys_is_accepted() {
        let opaque = tls_secret("one", "Opaque", &[("tls.crt", CERT), ("tls.key", KEY)]);
        let (ingress, snapshot) = with_tls(json!([{ "hosts": ["a.example.com"], "secretName": "one" }]), vec![opaque]);
        assert_eq!(translate(&ingress, &snapshot).ssls.len(), 1);
    }

    #[test]
    fn a_missing_secret_skips_the_ssl_and_keeps_the_routes_with_an_issue() {
        let (ingress, snapshot) = with_tls(json!([{ "hosts": ["a.example.com"], "secretName": "ghost" }]), vec![]);
        let t = translate(&ingress, &snapshot);
        assert!(t.ssls.is_empty());
        assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["SecretNotFound"]);
        assert_eq!(services(&t).len(), 1);
    }

    #[test]
    fn a_secret_without_tls_keys_skips_the_ssl_with_an_issue() {
        let bare = tls_secret("one", "Opaque", &[("tls.crt", CERT)]);
        let (ingress, snapshot) = with_tls(json!([{ "hosts": ["a.example.com"], "secretName": "one" }]), vec![bare]);
        let t = translate(&ingress, &snapshot);
        assert!(t.ssls.is_empty());
        assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["SecretInvalid"]);
    }

    #[test]
    fn empty_hosts_take_the_snis_from_the_certificate_san() {
        let (ingress, snapshot) = with_tls(json!([{ "secretName": "one" }]), vec![pair("one")]);
        let t = translate(&ingress, &snapshot);
        assert_eq!(t.ssls[0]["snis"], json!(["*.b.example.com", "a.example.com"]));
    }

    #[test]
    fn unparseable_certificate_with_empty_hosts_skips_the_ssl_with_an_issue() {
        let broken = tls_secret("one", "kubernetes.io/tls", &[("tls.crt", "not a certificate"), ("tls.key", KEY)]);
        let (ingress, snapshot) = with_tls(json!([{ "secretName": "one" }]), vec![broken]);
        let t = translate(&ingress, &snapshot);
        assert!(t.ssls.is_empty());
        assert_eq!(t.issues.iter().map(|i| i.reason).collect::<Vec<_>>(), vec!["CertificateUnreadable"]);
    }
}
