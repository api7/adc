//! Turns the EndpointSlices of a Service into upstream nodes.

use std::collections::BTreeSet;
use std::sync::Arc;

use adc_sdk::resources::UpstreamNode;
use k8s_openapi::api::core::v1::{Service, ServicePort};
use k8s_openapi::api::discovery::v1::EndpointSlice;

use super::Issue;

/// One node per ready address of every slice that carries the port, sorted
/// and deduplicated. The gateway balances over pod addresses, never over the
/// Service's cluster IP. `slices` holds every slice of the Service.
pub fn nodes(service: &Service, port: &ServicePort, slices: &[Arc<EndpointSlice>]) -> Vec<UpstreamNode> {
    let declared = service.spec.as_ref().and_then(|spec| spec.ip_families.clone()).unwrap_or_default();
    let order: Vec<&str> = if declared.is_empty() { vec!["IPv4", "IPv6"] } else { declared.iter().map(String::as_str).collect() };
    let family = order.into_iter().find(|family| slices.iter().any(|slice| slice.address_type == *family));
    // A slice names its ports after the ServicePort and already carries the resolved target port.
    let wanted = port.name.as_deref().unwrap_or_default();
    let mut found = BTreeSet::new();
    for slice in slices {
        if slice.address_type != "FQDN" && Some(slice.address_type.as_str()) != family {
            continue;
        }
        let Some(number) = slice
            .ports
            .iter()
            .flatten()
            .find(|candidate| candidate.name.as_deref().unwrap_or_default() == wanted)
            .and_then(|candidate| candidate.port)
            .and_then(|number| u16::try_from(number).ok())
        else {
            continue;
        };
        for endpoint in slice.endpoints.iter().flatten() {
            let conditions = endpoint.conditions.as_ref();
            let ready = conditions.and_then(|c| c.ready) != Some(false);
            let terminating = conditions.and_then(|c| c.terminating) == Some(true);
            if ready && !terminating {
                found.extend(endpoint.addresses.iter().map(|address| (address.clone(), number)));
            }
        }
    }
    found.into_iter().map(|(host, port)| node(host, port)).collect()
}

fn node(host: String, port: u16) -> UpstreamNode {
    UpstreamNode { host, port, weight: 1, priority: 0, metadata: None }
}

/// An ExternalName Service has no slices: the gateway resolves the name itself.
pub fn external_name_nodes(service: &Service, port: &ServicePort) -> Result<Vec<UpstreamNode>, Issue> {
    let name = service.spec.as_ref().and_then(|spec| spec.external_name.as_deref()).filter(|name| !name.is_empty());
    let Some(name) = name else {
        let service_name = service.metadata.name.as_deref().unwrap_or_default();
        return Err(Issue::new("ExternalNameMissing", format!("Service {service_name} is of type ExternalName without an externalName")));
    };
    let number = u16::try_from(port.port)
        .map_err(|_| Issue::new("ExternalNameMissing", format!("port {} of the ExternalName Service is out of range", port.port)))?;
    Ok(vec![node(name.to_string(), number)])
}

/// The upstream scheme a Service port asks for through `appProtocol`.
pub fn scheme_of(port: &ServicePort) -> &'static str {
    match port.app_protocol.as_deref() {
        Some("https") => "https",
        Some("grpc") => "grpc",
        Some("grpcs") => "grpcs",
        _ => "http",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn service(spec: Value) -> Service {
        serde_json::from_value(json!({ "metadata": { "name": "web", "namespace": "ns" }, "spec": spec })).unwrap()
    }

    fn port(name: Option<&str>, number: i32) -> ServicePort {
        serde_json::from_value(match name {
            Some(name) => json!({ "name": name, "port": number }),
            None => json!({ "port": number }),
        })
        .unwrap()
    }

    fn slice(address_type: &str, endpoints: Value, ports: Value) -> Arc<EndpointSlice> {
        Arc::new(
            serde_json::from_value(json!({
                "metadata": { "name": "s", "namespace": "ns" },
                "addressType": address_type,
                "endpoints": endpoints,
                "ports": ports,
            }))
            .unwrap(),
        )
    }

    fn v4(addresses: &[&str]) -> Arc<EndpointSlice> {
        let endpoints: Vec<Value> = addresses.iter().map(|a| json!({ "addresses": [a], "conditions": { "ready": true } })).collect();
        slice("IPv4", json!(endpoints), json!([{ "name": "http", "port": 8080 }]))
    }

    fn hosts(nodes: &[UpstreamNode]) -> Vec<(String, u16)> {
        nodes.iter().map(|n| (n.host.clone(), n.port)).collect()
    }

    fn plain() -> Service {
        service(json!({ "ports": [{ "name": "http", "port": 80 }] }))
    }

    #[test]
    fn ready_endpoints_become_one_node_per_address() {
        let s = slice(
            "IPv4",
            json!([{ "addresses": ["10.0.0.1", "10.0.0.2"], "conditions": { "ready": true } }]),
            json!([{ "name": "http", "port": 8080 }]),
        );
        let nodes = nodes(&plain(), &port(Some("http"), 80), &[s]);
        assert_eq!(hosts(&nodes), vec![("10.0.0.1".into(), 8080), ("10.0.0.2".into(), 8080)]);
        assert!(nodes.iter().all(|n| n.weight == 1));
    }

    #[test]
    fn not_ready_and_terminating_endpoints_are_excluded() {
        let s = slice(
            "IPv4",
            json!([
                { "addresses": ["10.0.0.1"], "conditions": { "ready": true } },
                { "addresses": ["10.0.0.2"], "conditions": { "ready": false } },
                { "addresses": ["10.0.0.3"], "conditions": { "ready": true, "terminating": true } },
            ]),
            json!([{ "name": "http", "port": 8080 }]),
        );
        assert_eq!(hosts(&nodes(&plain(), &port(Some("http"), 80), &[s])), vec![("10.0.0.1".into(), 8080)]);
    }

    #[test]
    fn ready_unset_counts_as_ready() {
        let s = slice("IPv4", json!([{ "addresses": ["10.0.0.1"] }]), json!([{ "name": "http", "port": 8080 }]));
        assert_eq!(nodes(&plain(), &port(Some("http"), 80), &[s]).len(), 1);
    }

    #[test]
    fn endpoints_split_over_several_slices_are_all_used() {
        let slices: Vec<_> = (0..3)
            .map(|s| v4(&(0..100).map(|i| format!("10.{s}.0.{i}")).collect::<Vec<_>>().iter().map(String::as_str).collect::<Vec<_>>()))
            .collect();
        assert_eq!(nodes(&plain(), &port(Some("http"), 80), &slices).len(), 300);
    }

    #[test]
    fn an_endpoint_present_in_two_slices_is_deduplicated() {
        let slices = [v4(&["10.0.0.1", "10.0.0.2"]), v4(&["10.0.0.2", "10.0.0.3"])];
        assert_eq!(nodes(&plain(), &port(Some("http"), 80), &slices).len(), 3);
    }

    #[test]
    fn a_named_port_is_resolved_per_slice() {
        let a = slice("IPv4", json!([{ "addresses": ["10.0.0.1"] }]), json!([{ "name": "http", "port": 8080 }]));
        let b = slice("IPv4", json!([{ "addresses": ["10.0.0.2"] }]), json!([{ "name": "http", "port": 9090 }]));
        assert_eq!(
            hosts(&nodes(&plain(), &port(Some("http"), 80), &[a, b])),
            vec![("10.0.0.1".into(), 8080), ("10.0.0.2".into(), 9090)]
        );
    }

    #[test]
    fn an_unnamed_port_matches_the_slice_port_with_an_empty_name() {
        let s = slice("IPv4", json!([{ "addresses": ["10.0.0.1"] }]), json!([{ "port": 8080 }]));
        assert_eq!(nodes(&service(json!({})), &port(None, 80), &[s]).len(), 1);
    }

    #[test]
    fn a_slice_without_the_port_is_ignored() {
        let s = slice("IPv4", json!([{ "addresses": ["10.0.0.1"] }]), json!([{ "name": "metrics", "port": 9100 }]));
        assert!(nodes(&plain(), &port(Some("http"), 80), &[s]).is_empty());
    }

    #[test]
    fn target_port_is_not_consulted_because_slices_carry_resolved_ports() {
        let p: ServicePort = serde_json::from_value(json!({ "name": "http", "port": 80, "targetPort": 1234 })).unwrap();
        assert_eq!(hosts(&nodes(&plain(), &p, &[v4(&["10.0.0.1"])])), vec![("10.0.0.1".into(), 8080)]);
    }

    #[test]
    fn dual_stack_uses_only_the_first_ip_family_of_the_service() {
        let six = slice("IPv6", json!([{ "addresses": ["fd00::1"] }]), json!([{ "name": "http", "port": 8080 }]));
        let svc = service(json!({ "ipFamilies": ["IPv6", "IPv4"] }));
        assert_eq!(hosts(&nodes(&svc, &port(Some("http"), 80), &[v4(&["10.0.0.1"]), six])), vec![("fd00::1".into(), 8080)]);
    }

    #[test]
    fn a_first_family_without_slices_falls_through_to_the_next() {
        let svc = service(json!({ "ipFamilies": ["IPv6", "IPv4"] }));
        assert_eq!(hosts(&nodes(&svc, &port(Some("http"), 80), &[v4(&["10.0.0.1"])])), vec![("10.0.0.1".into(), 8080)]);
    }

    #[test]
    fn headless_service_without_ip_families_takes_the_first_family_present() {
        let six = slice("IPv6", json!([{ "addresses": ["fd00::1"] }]), json!([{ "name": "http", "port": 8080 }]));
        assert_eq!(hosts(&nodes(&service(json!({ "clusterIP": "None" })), &port(Some("http"), 80), &[six])), vec![("fd00::1".into(), 8080)]);
    }

    #[test]
    fn fqdn_slices_are_always_included_with_the_name_as_host() {
        let fqdn = slice("FQDN", json!([{ "addresses": ["db.example.com"] }]), json!([{ "name": "http", "port": 8080 }]));
        let got = nodes(&plain(), &port(Some("http"), 80), &[v4(&["10.0.0.1"]), fqdn]);
        assert_eq!(hosts(&got), vec![("10.0.0.1".into(), 8080), ("db.example.com".into(), 8080)]);
    }

    #[test]
    fn output_is_sorted_and_independent_of_slice_order() {
        let a = v4(&["10.0.0.9", "10.0.0.1"]);
        let b = v4(&["10.0.0.5"]);
        let forward = nodes(&plain(), &port(Some("http"), 80), &[a.clone(), b.clone()]);
        let backward = nodes(&plain(), &port(Some("http"), 80), &[b, a]);
        assert_eq!(forward, backward);
        assert_eq!(hosts(&forward).first().unwrap().0, "10.0.0.1");
    }

    #[test]
    fn ten_thousand_endpoints_over_a_hundred_slices_give_ten_thousand_sorted_nodes() {
        let slices: Vec<_> = (0..100)
            .map(|s| {
                let addresses: Vec<String> = (0..100).map(|i| format!("10.{}.{}.{}", s / 250, s % 250, i)).collect();
                v4(&addresses.iter().map(String::as_str).collect::<Vec<_>>())
            })
            .collect();
        let got = nodes(&plain(), &port(Some("http"), 80), &slices);
        assert_eq!(got.len(), 10_000);
        let mut sorted = hosts(&got);
        sorted.sort();
        assert_eq!(sorted, hosts(&got));
    }

    #[test]
    fn no_slices_gives_an_empty_list() {
        assert!(nodes(&plain(), &port(Some("http"), 80), &[]).is_empty());
    }

    #[test]
    fn external_name_uses_the_dns_name_and_the_service_port() {
        let svc = service(json!({ "type": "ExternalName", "externalName": "db.example.com" }));
        let got = external_name_nodes(&svc, &port(Some("http"), 5432)).unwrap();
        assert_eq!(hosts(&got), vec![("db.example.com".into(), 5432)]);
    }

    #[test]
    fn external_name_without_a_name_is_an_issue() {
        let svc = service(json!({ "type": "ExternalName" }));
        assert_eq!(external_name_nodes(&svc, &port(None, 80)).unwrap_err().reason, "ExternalNameMissing");
    }

    #[test]
    fn app_protocol_selects_the_scheme() {
        let with = |protocol: Option<&str>| -> ServicePort {
            serde_json::from_value(json!({ "port": 80, "appProtocol": protocol })).unwrap()
        };
        assert_eq!(scheme_of(&with(Some("https"))), "https");
        assert_eq!(scheme_of(&with(Some("grpc"))), "grpc");
        assert_eq!(scheme_of(&with(Some("grpcs"))), "grpcs");
        assert_eq!(scheme_of(&with(Some("kubernetes.io/h2c"))), "http");
        assert_eq!(scheme_of(&with(None)), "http");
    }
}
