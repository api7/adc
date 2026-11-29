//! Deserializes realistic resource bodies into the typed `resources::*`
//! structs, to confirm field names, optionality and nesting match what real
//! ADC configs look like. Not a test of semantic validation, only that
//! well-formed resource bodies parse.

use adc_sdk::resources::{
    Consumer, FlatConfiguration, Route, SSL, Service, ServiceRoutes, UpstreamHealthCheck,
};
use serde_json::{Value, json};

fn local_configuration() -> Value {
    json!({
        "services": [{
            "id": "test",
            "name": "test",
            "routes": [],
            "upstream": {
                "type": "roundrobin",
                "nodes": [{ "host": "127.0.0.1", "port": 80, "weight": 1 }]
            },
            "upstreams": [{
                "name": "upstream-with-client-cert",
                "type": "roundrobin",
                "nodes": [{ "host": "127.0.0.1", "port": 80, "weight": 1 }],
                "tls": { "client_cert_id": "test" }
            }]
        }],
        "ssls": [
            {
                "id": "test",
                "snis": ["test1.com", "test2.com"],
                "certificates": [{ "certificate": "CERT", "key": "KEY" }]
            },
            {
                "id": "test2",
                "snis": ["test3.com", "test4.com"],
                "certificates": [{ "certificate": "CERT", "key": "KEY" }]
            }
        ]
    })
}

fn remote_configuration() -> Value {
    json!({
        "services": [{
            "id": "test",
            "name": "test",
            "routes": [],
            "upstream": {
                "type": "roundrobin",
                "nodes": [{ "host": "127.0.0.1", "port": 80, "weight": 1 }]
            }
        }],
        "ssls": [{
            "id": "test2",
            "snis": ["test3.com", "test4.com", "test5.com"],
            "certificates": [{ "certificate": "CERT", "key": "KEY" }]
        }]
    })
}

#[test]
fn deserializes_service_with_nested_routes_and_upstream() {
    let services: Vec<Service> = serde_json::from_value(local_configuration()["services"].clone())
        .expect("deserialize services");
    assert_eq!(services.len(), 1);

    let service = &services[0];
    assert_eq!(service.name, "test");
    assert_eq!(
        service
            .routes
            .as_ref()
            .and_then(ServiceRoutes::http)
            .map(<[_]>::len),
        Some(0)
    );
    assert!(service.upstream.is_some());
    let upstreams = service.upstreams.as_ref().expect("upstreams");
    assert_eq!(upstreams.len(), 1);
    assert!(upstreams[0].tls.is_some());
}

#[test]
fn deserializes_ssl_with_certificates() {
    let ssls: Vec<SSL> =
        serde_json::from_value(local_configuration()["ssls"].clone()).expect("deserialize ssls");
    assert_eq!(ssls.len(), 2);
    assert_eq!(ssls[0].snis, vec!["test1.com", "test2.com"]);
    assert_eq!(ssls[0].certificates.len(), 1);
    assert_eq!(ssls[0].certificates[0].key, "KEY");
}

#[test]
fn deserializes_consumer_with_credentials() {
    let consumers: Vec<Consumer> = serde_json::from_value(json!([{
        "username": "jack",
        "credentials": [
            { "name": "create", "type": "key-auth", "config": { "key": "jack" } },
            {
                "name": "update",
                "type": "basic-auth",
                "config": { "username": "jack", "password": "changeme.new" }
            }
        ]
    }]))
    .expect("deserialize consumers");
    assert_eq!(consumers.len(), 1);
    let credentials = consumers[0].credentials.as_ref().expect("credentials");
    assert_eq!(credentials.len(), 2);
    assert_eq!(credentials[0].r#type, "key-auth");
}

#[test]
fn deserializes_route_with_plugins_and_methods() {
    let routes: Vec<Route> = serde_json::from_value(json!([
        { "name": "Anything", "methods": ["GET"], "uris": ["/anything"] },
        { "name": "Generate UUID", "methods": ["GET"], "uris": ["/uuid"] }
    ]))
    .expect("deserialize routes");
    assert_eq!(routes.len(), 2);
    assert_eq!(routes[0].name, "Anything");
    assert_eq!(routes[0].uris, vec!["/anything"]);
}

/// A fully populated health check block (active and passive, healthy and
/// unhealthy on both) for deep coverage of the nesting. It is deserialized as
/// a standalone `UpstreamHealthCheck` rather than inside a whole `Upstream`
/// because default value patches are partial merge patches, so they can't
/// satisfy a full `Upstream`'s required fields.
#[test]
fn deserializes_full_health_check_block() {
    let checks: UpstreamHealthCheck = serde_json::from_value(json!({
        "active": {
            "concurrency": 10,
            "healthy": { "http_statuses": [200, 302], "interval": 1, "successes": 2 },
            "http_path": "/",
            "https_verify_certificate": true,
            "timeout": 1,
            "type": "http",
            "unhealthy": {
                "http_failures": 5,
                "http_statuses": [429, 404, 500, 501, 502, 503, 504, 505],
                "interval": 1,
                "tcp_failures": 2,
                "timeouts": 3
            }
        },
        "passive": {
            "healthy": {
                "http_statuses": [
                    200, 201, 202, 203, 204, 205, 206, 207, 208, 226, 300, 301, 302, 303, 304,
                    305, 306, 307, 308
                ],
                "successes": 5
            },
            "type": "http",
            "unhealthy": {
                "http_failures": 5,
                "http_statuses": [429, 500, 503],
                "tcp_failures": 2,
                "timeouts": 7
            }
        }
    }))
    .expect("deserialize checks");

    assert_eq!(checks.active.concurrency, 10);
    let active_healthy = checks.active.healthy.expect("active.healthy");
    assert_eq!(active_healthy.successes, 2);
    let passive = checks.passive.expect("passive");
    let passive_healthy = passive.healthy.expect("passive.healthy");
    assert_eq!(passive_healthy.successes, 5);
}

#[test]
fn deserializes_whole_flat_configuration() {
    let local: FlatConfiguration =
        serde_json::from_value(local_configuration()).expect("deserialize local");
    assert_eq!(local.services.map(|s| s.len()), Some(1));
    assert_eq!(local.ssls.map(|s| s.len()), Some(2));

    let remote: FlatConfiguration =
        serde_json::from_value(remote_configuration()).expect("deserialize remote");
    assert_eq!(remote.services.map(|s| s.len()), Some(1));
    assert_eq!(remote.ssls.map(|s| s.len()), Some(1));
}
