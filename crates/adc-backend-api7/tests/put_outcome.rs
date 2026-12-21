//! Not a real-dashboard e2e test: a local HTTP server standing in for the
//! control plane, so the version that reports and the status a `PUT`
//! answers with can be chosen freely. Released control planes cannot answer
//! 201, so a real one cannot show the gate holding. Doesn't need
//! `docker compose up`, so it isn't `#[ignore]`d.

use adc_backend_core::{HttpClient, HttpClientConfig, TlsConfig};
use adc_sdk::{Backend as _, BackendSyncOptions, BackendSyncResult, Event, EventKind, EventType, ResourceType};
use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, put};
use serde_json::json;
use tokio::net::TcpListener;

/// A control plane reporting `version` whose every `PUT` answers `status`.
async fn spawn_control_plane(version: &'static str, status: StatusCode) -> String {
    let router = Router::new()
        .route(
            "/api/gateway_groups",
            get(|| async { axum::Json(json!({ "list": [{ "id": "gg1", "name": "default" }] })) }),
        )
        .route("/api/version", get(move || async move { axum::Json(json!({ "value": version })) }))
        .route(
            "/apisix/admin/{collection}/{id}",
            put(move || async move { (status, axum::Json(json!({ "value": {} }))) }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

async fn sync_one(server: &str, kind: EventKind) -> BackendSyncResult {
    let client = HttpClient::new(HttpClientConfig {
        server: server.to_string(),
        token: "test-token".to_string(),
        timeout: None,
        tls: TlsConfig::default(),
    })
    .unwrap();
    let backend = adc_backend_api7::Backend::new(
        client,
        "default".to_string(),
        "test-token",
        adc_backend_core::ResourceFilter::default(),
        10,
    );
    let event = Event::new(ResourceType::Consumer, kind, "jack", "jack");
    let mut results = backend
        .sync(vec![event], BackendSyncOptions::default())
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    let result = results.remove(0);
    assert!(result.success, "{:?}", result.error);
    result
}

fn create() -> EventKind {
    EventKind::Create { new_value: json!({ "username": "jack" }) }
}

#[tokio::test]
async fn a_create_answered_with_200_is_reported_as_an_update() {
    let server = spawn_control_plane("dev", StatusCode::OK).await;

    let result = sync_one(&server, create()).await;

    assert_eq!(result.applied_as, Some(EventType::Update));
    assert!(result.replaced_existing());
}

#[tokio::test]
async fn a_create_answered_with_201_stays_a_create() {
    let server = spawn_control_plane("dev", StatusCode::CREATED).await;

    let result = sync_one(&server, create()).await;

    assert_eq!(result.applied_as, Some(EventType::Create));
    assert!(!result.replaced_existing());
}

/// Released control planes answer 200 whether or not the `PUT` created the
/// resource, so their status is not read at all.
#[tokio::test]
async fn a_released_control_plane_leaves_the_outcome_unknown() {
    for status in [StatusCode::OK, StatusCode::CREATED] {
        let server = spawn_control_plane("3.9.10", status).await;

        let result = sync_one(&server, create()).await;

        assert_eq!(result.applied_as, None, "{status}");
        assert!(!result.replaced_existing(), "{status}");
    }
}

#[tokio::test]
async fn a_planned_update_is_not_reinterpreted() {
    let server = spawn_control_plane("dev", StatusCode::OK).await;

    let result = sync_one(
        &server,
        EventKind::Update {
            old_value: json!({ "username": "jack" }),
            new_value: json!({ "username": "jack", "description": "x" }),
            diff: None,
        },
    )
    .await;

    assert_eq!(result.applied_as, None);
}
