//! Differ v4 upstream cases.

use adc_differ::DifferV4;
use adc_sdk::{EventType, ResourceType, utils::generate_id};
use serde_json::json;

mod common;
use common::config;

#[test]
fn creates_and_updates_ssl_before_upstream() {
    let service_name = "test";
    let upstream_name = "upstream-with-client-cert";

    let local = config(json!({
        "services": [{
            "id": service_name,
            "name": service_name,
            "routes": [],
            "upstream": { "type": "roundrobin", "nodes": [{ "host": "127.0.0.1", "port": 80, "weight": 1 }] },
            "upstreams": [{
                "name": upstream_name,
                "type": "roundrobin",
                "nodes": [{ "host": "127.0.0.1", "port": 80, "weight": 1 }],
                "tls": { "client_cert_id": "test" },
            }],
        }],
        "ssls": [
            {
                "id": "test",
                "snis": ["test1.com", "test2.com"],
                "certificates": [{ "certificate": "CERT", "key": "KEY" }],
            },
            {
                "id": "test2",
                "snis": ["test3.com", "test4.com"],
                "certificates": [{ "certificate": "CERT", "key": "KEY" }],
            },
        ]
    }));
    let remote = config(json!({
        "services": [{
            "id": "test",
            "name": "test",
            "routes": [],
            "upstream": { "type": "roundrobin", "nodes": [{ "host": "127.0.0.1", "port": 80, "weight": 1 }] },
        }],
        "ssls": [{
            "id": "test2",
            "snis": ["test3.com", "test4.com", "test5.com"],
            "certificates": [{ "certificate": "CERT", "key": "KEY" }],
        }]
    }));

    let events = DifferV4::diff(&local, &remote, None);
    let summary: Vec<(ResourceType, EventType, String)> =
        events.iter().map(|e| (e.resource_type, e.event_type(), e.resource_id.clone())).collect();

    assert_eq!(
        summary,
        vec![
            (ResourceType::Ssl, EventType::Create, "test".to_string()),
            (ResourceType::Ssl, EventType::Update, "test2".to_string()),
            (
                ResourceType::Upstream,
                EventType::Create,
                generate_id(&format!("{service_name}.{upstream_name}"))
            ),
        ]
    );
}

fn mtls_service(cert: &str, key: &str) -> serde_json::Value {
    let tls = json!({ "client_cert": cert, "client_key": key });
    json!({
        "id": "svc",
        "name": "svc",
        "plugins": { "test": {} },
        "upstream": {
            "scheme": "https",
            "nodes": [{ "host": "127.0.0.1", "port": 443, "weight": 1 }],
            "tls": tls,
        },
        "upstreams": [{
            "id": generate_id("svc.ups"),
            "name": "ups",
            "scheme": "https",
            "nodes": [{ "host": "127.0.0.1", "port": 443, "weight": 1 }],
            "tls": tls,
        }],
    })
}

#[test]
fn ignores_client_key_when_client_cert_is_unchanged() {
    // The backend returns the stored key encrypted, so it never matches the local PEM.
    let local = config(json!({ "services": [mtls_service("CERT", "PEM-KEY")] }));
    let remote = config(json!({ "services": [mtls_service("CERT", "ENCRYPTED-KEY")] }));

    assert_eq!(DifferV4::diff(&local, &remote, None), vec![]);
}

#[test]
fn sends_client_key_when_client_cert_changes() {
    let local = config(json!({ "services": [mtls_service("NEW-CERT", "NEW-PEM-KEY")] }));
    let remote = config(json!({ "services": [mtls_service("CERT", "ENCRYPTED-KEY")] }));

    let events = DifferV4::diff(&local, &remote, None);
    let summary: Vec<(ResourceType, EventType)> = events.iter().map(|e| (e.resource_type, e.event_type())).collect();
    assert_eq!(
        summary,
        vec![(ResourceType::Service, EventType::Update), (ResourceType::Upstream, EventType::Update)]
    );

    let service = events[0].kind.new_value().unwrap();
    assert_eq!(service["upstream"]["tls"]["client_cert"], "NEW-CERT");
    assert_eq!(service["upstream"]["tls"]["client_key"], "NEW-PEM-KEY");

    let upstream = events[1].kind.new_value().unwrap();
    assert_eq!(upstream["tls"]["client_cert"], "NEW-CERT");
    assert_eq!(upstream["tls"]["client_key"], "NEW-PEM-KEY");
}
