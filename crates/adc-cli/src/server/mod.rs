//! The ingress-server daemon: a long-running HTTP(S)/Unix-socket sidecar
//! exposing `PUT /sync`/`PUT /validate` on an adc listener,
//! `GET /healthz/ready` on a separate status listener.

pub mod agent_pool;
mod backend;
pub mod logging;
mod schema;
mod sync;
mod sync_lock;
mod validate;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use rustls::pki_types::pem::{Error as PemError, PemObject};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::Value;
use tokio::sync::watch;

use crate::cli::IngressServerArgs;
use crate::error::CliError;

const MAX_BODY_BYTES: usize = 100 * 1024 * 1024;

/// Bound on how long the HTTPS listener waits for in-flight (e.g.
/// keep-alive) connections to finish once a shutdown starts — without this,
/// an idle keep-alive connection could block process exit indefinitely.
const HTTPS_SHUTDOWN_DEADLINE: Duration = Duration::from_secs(10);

/// Checks the current value first so an already-sent `true` isn't missed.
async fn wait_for_shutdown(mut rx: watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    let _ = rx.changed().await;
}

fn adc_router() -> Router {
    Router::new()
        .route("/sync", put(sync::sync_handler))
        .route("/validate", put(validate::validate_handler))
        .layer(axum::middleware::from_fn(logging::request_logger))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
}

fn status_router(ready: Arc<AtomicBool>) -> Router {
    Router::new()
        .route("/healthz/ready", get(healthz))
        .with_state(ready)
}

pub async fn run(args: IngressServerArgs) -> Result<(), CliError> {
    #[cfg(windows)]
    if args.listen.scheme() == "unix" {
        return Err(CliError::msg("--listen with a unix:// address is not supported on Windows"));
    }

    // `signal()` registers synchronously, unlike `ctrl_c()` (an async fn
    // that only registers on first poll) — called first to close the race
    // where an early SIGINT hits before a spawned ctrl_c task gets polled.
    #[cfg(unix)]
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|e| CliError::msg(format!("failed to install SIGINT handler: {e}")))?;
    #[cfg(windows)]
    let mut sigint = tokio::signal::windows::ctrl_c()
        .map_err(|e| CliError::msg(format!("failed to install Ctrl+C handler: {e}")))?;

    let app = adc_router();

    let ready = Arc::new(AtomicBool::new(false));
    let status_app = status_router(ready.clone());

    let status_addr = SocketAddr::from((IpAddr::V4(Ipv4Addr::UNSPECIFIED), args.listen_status));
    let status_listener = tokio::net::TcpListener::bind(status_addr)
        .await
        .map_err(|e| {
            CliError::msg(format!(
                "failed to bind status listener on {status_addr}: {e}"
            ))
        })?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let status_shutdown = shutdown_rx.clone();
    let status_server = async move {
        axum::serve(status_listener, status_app)
            .with_graceful_shutdown(wait_for_shutdown(status_shutdown))
            .await
            .map_err(|e| CliError::msg(format!("status server error: {e}")))
    };

    tracing::info!(
        "ADC server is running on: {}",
        display_listen_address(&args.listen)
    );
    let adc_server = serve_adc(&args, app, shutdown_rx, ready);

    tokio::spawn(async move {
        sigint.recv().await;
        tracing::info!("Stopping, see you next time!");
        let _ = shutdown_tx.send(true);
    });

    tokio::try_join!(adc_server, status_server)?;
    Ok(())
}

async fn healthz(State(ready): State<Arc<AtomicBool>>) -> Response {
    if ready.load(Ordering::Acquire) {
        (StatusCode::OK, "ok").into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "not ready").into_response()
    }
}

async fn serve_adc(
    args: &IngressServerArgs,
    app: Router,
    shutdown: watch::Receiver<bool>,
    ready: Arc<AtomicBool>,
) -> Result<(), CliError> {
    match args.listen.scheme() {
        #[cfg(unix)]
        "unix" => serve_unix(args, app, shutdown, ready).await,
        #[cfg(windows)]
        "unix" => Err(CliError::msg("--listen with a unix:// address is not supported on Windows")),
        "https" => serve_https(args, app, shutdown, ready).await,
        _ => serve_http(args, app, shutdown, ready).await,
    }
}

async fn serve_http(
    args: &IngressServerArgs,
    app: Router,
    shutdown: watch::Receiver<bool>,
    ready: Arc<AtomicBool>,
) -> Result<(), CliError> {
    let addr = tcp_addr(&args.listen)?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| CliError::msg(format!("failed to bind {addr}: {e}")))?;
    ready.store(true, Ordering::Release);
    axum::serve(listener, app)
        .with_graceful_shutdown(wait_for_shutdown(shutdown))
        .await
        .map_err(|e| CliError::msg(format!("server error: {e}")))
}

/// An existing stale socket file is removed before binding, and the fresh
/// one gets `0o660` permissions once bound. The socket file itself is
/// removed again on shutdown so a normal restart doesn't depend on this
/// stale-file cleanup happening next time.
#[cfg(unix)]
async fn serve_unix(
    args: &IngressServerArgs,
    app: Router,
    shutdown: watch::Receiver<bool>,
    ready: Arc<AtomicBool>,
) -> Result<(), CliError> {
    let path = args.listen.path();
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            std::fs::remove_file(path)
                .map_err(|e| CliError::msg(format!("failed to remove stale socket {path}: {e}")))?;
        }
        Ok(_) => {
            return Err(CliError::msg(format!(
                "refusing to bind unix socket: {path} already exists and is not a socket"
            )));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(CliError::msg(format!("failed to inspect {path}: {e}"))),
    }
    let listener = tokio::net::UnixListener::bind(path)
        .map_err(|e| CliError::msg(format!("failed to bind unix socket {path}: {e}")))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))
        .map_err(|e| CliError::msg(format!("failed to chmod unix socket {path}: {e}")))?;
    ready.store(true, Ordering::Release);
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(wait_for_shutdown(shutdown))
        .await
        .map_err(|e| CliError::msg(format!("server error: {e}")));
    std::fs::remove_file(path).ok();
    result
}

async fn serve_https(
    args: &IngressServerArgs,
    app: Router,
    shutdown: watch::Receiver<bool>,
    ready: Arc<AtomicBool>,
) -> Result<(), CliError> {
    let cert_path = args
        .tls_cert_file
        .as_deref()
        .ok_or_else(|| CliError::msg("--tls-cert-file is required when --listen uses https"))?;
    let key_path = args
        .tls_key_file
        .as_deref()
        .ok_or_else(|| CliError::msg("--tls-key-file is required when --listen uses https"))?;
    let server_config = build_rustls_config(cert_path, key_path, args.ca_cert_file.as_deref())?;
    let addr = tcp_addr(&args.listen)?;

    let handle = axum_server::Handle::new();
    let handle_for_shutdown = handle.clone();
    tokio::spawn(async move {
        wait_for_shutdown(shutdown).await;
        handle_for_shutdown.graceful_shutdown(Some(HTTPS_SHUTDOWN_DEADLINE));
    });

    let handle_for_ready = handle.clone();
    tokio::spawn(async move {
        if handle_for_ready.listening().await.is_some() {
            ready.store(true, Ordering::Release);
        }
    });

    let tls_config = axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(server_config));
    axum_server::tls_rustls::bind_rustls(addr, tls_config)
        .handle(handle)
        .serve(app.into_make_service())
        .await
        .map_err(|e| CliError::msg(format!("server error: {e}")))
}

/// `requestCert: true, rejectUnauthorized: true` when a CA is given (mTLS);
/// plain server-only TLS otherwise.
fn build_rustls_config(
    cert_path: &Path,
    key_path: &Path,
    ca_path: Option<&Path>,
) -> Result<rustls::ServerConfig, CliError> {
    crate::install_crypto_provider();

    let certs = load_certs(cert_path)?;
    let key = load_key(key_path)?;

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| CliError::msg(format!("unsupported TLS protocol versions: {e}")))?;
    let builder = match ca_path {
        Some(ca_path) => {
            let mut roots = rustls::RootCertStore::empty();
            for cert in load_certs(ca_path)? {
                roots
                    .add(cert)
                    .map_err(|e| CliError::msg(format!("invalid CA certificate: {e}")))?;
            }
            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .map_err(|e| CliError::msg(format!("invalid CA certificate: {e}")))?;
            builder.with_client_cert_verifier(verifier)
        }
        None => builder.with_no_client_auth(),
    };
    builder
        .with_single_cert(certs, key)
        .map_err(|e| CliError::msg(format!("invalid TLS certificate/key: {e}")))
}

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, CliError> {
    CertificateDer::pem_file_iter(path)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|e| CliError::msg(format!("{}: {e}", path.display())))
}

fn load_key(path: &Path) -> Result<PrivateKeyDer<'static>, CliError> {
    PrivateKeyDer::from_pem_file(path).map_err(|e| match e {
        PemError::NoItemsFound => {
            CliError::msg(format!("{}: no private key found", path.display()))
        }
        e => CliError::msg(format!("{}: {e}", path.display())),
    })
}

fn tcp_addr(listen: &url::Url) -> Result<SocketAddr, CliError> {
    let host = listen
        .host_str()
        .ok_or_else(|| CliError::msg("--listen must include a host"))?;
    let port = listen
        .port_or_known_default()
        .ok_or_else(|| CliError::msg("--listen must include a port"))?;
    (host, port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
        .ok_or_else(|| CliError::msg(format!("could not resolve listen address {host}:{port}")))
}

fn display_listen_address(listen: &url::Url) -> String {
    if listen.scheme() == "unix" {
        listen.path().to_string()
    } else {
        listen.as_str().trim_end_matches('/').to_string()
    }
}

fn bad_request(body: Value) -> Response {
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

fn internal_error(body: Value) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;

    fn tls_asset(name: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/assets/tls"))
            .join(name)
    }

    async fn send(router: Router, method: &str, path: &str, body: &str) -> (StatusCode, Value) {
        crate::telemetry::testing::ensure_global_default();
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    fn unreachable_sync_body(cache_key: &str) -> String {
        serde_json::json!({
            "task": {"opts": {"backend": "apisix", "server": "http://127.0.0.1:1", "token": "t", "cacheKey": cache_key}, "config": {}}
        })
        .to_string()
    }

    #[tokio::test]
    async fn sync_and_validate_requests_each_make_a_root_span() {
        let export = crate::telemetry::testing::Export::start();
        send(adc_router(), "PUT", "/sync", "{}").await;
        send(adc_router(), "PUT", "/validate", "{}").await;

        let spans = export.spans();
        let mut names: Vec<_> = spans.iter().map(|span| span.name.to_string()).collect();
        names.sort();
        assert_eq!(names, ["PUT /sync", "PUT /validate"]);
        for span in &spans {
            let mode = span.attributes.iter().find(|attribute| attribute.key.as_str() == "adc.mode");
            assert_eq!(mode.map(|attribute| attribute.value.to_string()).as_deref(), Some("ingress-server"));
        }
    }

    #[tokio::test]
    async fn a_client_error_leaves_the_server_span_unset_and_a_server_error_fails_it() {
        use opentelemetry::trace::{SpanKind, Status};

        let export = crate::telemetry::testing::Export::start();
        let (status, _) = send(adc_router(), "PUT", "/sync", "not json").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        crate::telemetry::run_request("sync", "PUT", "/sync", async {
            (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response()
        })
        .await;

        let spans = export.spans();
        let roots: Vec<_> = spans.iter().filter(|span| span.name == "PUT /sync").collect();
        assert_eq!(roots.len(), 2);
        assert!(roots.iter().all(|span| span.span_kind == SpanKind::Server));
        let statuses: Vec<_> = roots.iter().map(|span| span.status.clone()).collect();
        assert!(statuses.contains(&Status::Unset), "{statuses:?}");
        assert!(statuses.contains(&Status::Error { description: "HTTP 500".into() }), "{statuses:?}");
    }

    #[tokio::test]
    async fn the_health_check_makes_no_root_span() {
        let export = crate::telemetry::testing::Export::start();
        send(status_router(Arc::new(AtomicBool::new(true))), "GET", "/healthz/ready", "").await;
        assert!(export.spans().is_empty());
    }

    #[tokio::test]
    async fn two_concurrent_sync_requests_make_two_unrelated_traces() {
        let export = crate::telemetry::testing::Export::start();
        let first = unreachable_sync_body("first");
        let second = unreachable_sync_body("second");
        let answers = tokio::join!(send(adc_router(), "PUT", "/sync", &first), send(adc_router(), "PUT", "/sync", &second));
        let _ = answers;

        let spans = export.spans();
        let roots: Vec<_> = spans.iter().filter(|span| span.name == "PUT /sync").collect();
        assert_eq!(roots.len(), 2, "{spans:?}");
        assert_ne!(roots[0].span_context.trace_id(), roots[1].span_context.trace_id());
        for root in &roots {
            let trace = root.span_context.trace_id();
            let requests: Vec<_> = spans
                .iter()
                .filter(|span| span.name == "GET" && span.span_context.trace_id() == trace)
                .collect();
            assert!(!requests.is_empty(), "every trace reaches the backend client: {spans:?}");
            for request in requests {
                assert_eq!(request.span_kind, opentelemetry::trace::SpanKind::Client);
                assert!(matches!(request.status, opentelemetry::trace::Status::Error { .. }), "{:?}", request.status);
                let keys: Vec<_> = request.attributes.iter().map(|attribute| attribute.key.as_str()).collect();
                for expected in ["http.request.method", "url.full", "server.address", "server.port", "error.type"] {
                    assert!(keys.contains(&expected), "{expected} is missing from {keys:?}");
                }
            }
        }
        for span in spans.iter().filter(|span| span.name != "PUT /sync") {
            let parent = spans.iter().find(|other| other.span_context.span_id() == span.parent_span_id);
            let parent = parent.unwrap_or_else(|| panic!("{} has no parent in the export", span.name));
            assert_eq!(parent.span_context.trace_id(), span.span_context.trace_id());
        }
    }

    #[tokio::test]
    async fn healthz_ready_returns_ok_once_marked_ready() {
        let router = status_router(Arc::new(AtomicBool::new(true)));
        let (status, _) = send(router, "GET", "/healthz/ready", "").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn healthz_ready_returns_service_unavailable_before_ready() {
        let router = status_router(Arc::new(AtomicBool::new(false)));
        let (status, _) = send(router, "GET", "/healthz/ready", "").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    /// The two tests above exercise `status_router` in isolation; this binds
    /// it to a real ephemeral port and speaks HTTP to it, the same way
    /// `run()` does — the custom status listen port `--listen-status`
    /// selects is a real, independent socket, not just a router.
    #[tokio::test]
    async fn status_listener_serves_real_requests_on_its_own_port() {
        let ready = Arc::new(AtomicBool::new(false));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = tokio::spawn(async move {
            axum::serve(listener, status_router(ready))
                .with_graceful_shutdown(wait_for_shutdown(shutdown_rx))
                .await
                .unwrap();
        });

        let response = reqwest::Client::new()
            .get(format!("http://{addr}/healthz/ready"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);

        let _ = shutdown_tx.send(true);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn sync_rejects_malformed_input_with_400() {
        let (status, body) = send(adc_router(), "PUT", "/sync", r#"{"not":"valid"}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["message"].is_string(), "{body}");
    }

    #[tokio::test]
    async fn sync_rejects_unpaired_tls_client_material_and_names_the_field() {
        let body = serde_json::json!({
            "task": {
                "opts": {
                    "backend": "apisix", "server": "http://1.1.1.1:9180", "token": "t", "cacheKey": "default",
                    "tlsClientCert": "-----BEGIN CERTIFICATE-----\nx",
                },
                "config": {},
            }
        })
        .to_string();
        let (status, json) = send(adc_router(), "PUT", "/sync", &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let errors = json["errors"].as_array().unwrap();
        assert!(
            errors
                .iter()
                .any(|e| e["path"] == serde_json::json!(["tlsClientKey"])),
            "{json}"
        );
    }

    #[tokio::test]
    async fn sync_against_an_unreachable_backend_returns_500() {
        let body = serde_json::json!({
            "task": {"opts": {"backend": "apisix", "server": "http://127.0.0.1:1", "token": "t", "cacheKey": "default"}, "config": {}}
        })
        .to_string();
        let (status, _) = send(adc_router(), "PUT", "/sync", &body).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn sync_rejects_a_configuration_that_fails_lint() {
        let body = serde_json::json!({
            "task": {
                "opts": {"backend": "apisix", "server": "http://1.1.1.1:9180", "token": "t", "cacheKey": "default"},
                "config": {"services": [{"name": ""}]},
            }
        })
        .to_string();
        let (status, json) = send(adc_router(), "PUT", "/sync", &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(json["message"].as_str().unwrap().contains("Lint"), "{json}");
    }

    #[tokio::test]
    async fn validate_reports_source_input_on_a_malformed_body() {
        let (status, json) = send(adc_router(), "PUT", "/validate", "{}").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json["source"], "input");
        assert_eq!(json["success"], false);
    }

    #[tokio::test]
    async fn validate_reports_source_lint_on_a_lint_failure() {
        let body = serde_json::json!({
            "task": {
                "opts": {"backend": "apisix", "server": "http://1.1.1.1:9180", "token": "t", "cacheKey": "default"},
                "config": {"services": [{"name": ""}]},
            }
        })
        .to_string();
        let (status, json) = send(adc_router(), "PUT", "/validate", &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json["source"], "lint");
    }

    /// A minimal stand-in for the two admin API endpoints a `PUT /validate`
    /// request touches on `adc_backend_apisix::Backend`: the version probe
    /// (`resolved_version` GETs this to read APISIX's version off the
    /// `Server` response header — a plain 200 with no such header falls
    /// back to its own "assume newest" sentinel) and `/configs/validate`
    /// itself, whose response body `Validator::validate` never inspects on
    /// success. This exercises the handler's own success-path response
    /// shape, not the gateway's own validation logic — that's
    /// `adc-backend-apisix`'s own e2e suite's job, against a real instance.
    async fn spawn_validate_always_succeeds_backend() -> SocketAddr {
        let router = Router::new()
            .route("/apisix/admin/routes", axum::routing::get(|| async { StatusCode::OK }))
            .route("/apisix/admin/configs/validate", axum::routing::post(|| async { StatusCode::OK }));
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        addr
    }

    #[tokio::test]
    async fn validate_succeeds_with_an_empty_configuration() {
        let addr = spawn_validate_always_succeeds_backend().await;
        let body = serde_json::json!({
            "task": {
                "opts": {"backend": "apisix", "server": format!("http://{addr}"), "token": "t", "cacheKey": "default"},
                "config": {},
            }
        })
        .to_string();
        let (status, json) = send(adc_router(), "PUT", "/validate", &body).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["success"], true);
        assert_eq!(json["source"], "validate");
        assert_eq!(json["errors"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn validate_succeeds_with_a_populated_configuration() {
        let addr = spawn_validate_always_succeeds_backend().await;
        let body = serde_json::json!({
            "task": {
                "opts": {"backend": "apisix", "server": format!("http://{addr}"), "token": "t", "cacheKey": "default"},
                "config": {
                    "consumers": [{
                        "username": "test-consumer",
                        "plugins": {"limit-count": {"count": 10, "time_window": 60}},
                    }],
                },
            }
        })
        .to_string();
        let (status, json) = send(adc_router(), "PUT", "/validate", &body).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["success"], true);
        assert_eq!(json["source"], "validate");
        assert_eq!(json["errors"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn http_listener_serves_real_requests_end_to_end() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = tokio::spawn(async move {
            axum::serve(listener, adc_router())
                .with_graceful_shutdown(wait_for_shutdown(shutdown_rx))
                .await
                .unwrap();
        });

        let response = reqwest::Client::new()
            .put(format!("http://{addr}/sync"))
            .json(&serde_json::json!({"not": "valid"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

        let _ = shutdown_tx.send(true);
        server.await.unwrap();
    }

    /// A real `https://` listener requiring a client certificate.
    async fn spawn_https_mtls_listener(app: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let config = build_rustls_config(
            &tls_asset("server.cer"),
            &tls_asset("server.key"),
            Some(&tls_asset("ca.cer")),
        )
        .unwrap();
        let tls_config = axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(config));
        let handle = axum_server::Handle::new();
        let server_handle = handle.clone();
        let task = tokio::spawn(async move {
            axum_server::tls_rustls::bind_rustls("127.0.0.1:0".parse().unwrap(), tls_config)
                .handle(server_handle)
                .serve(app.into_make_service())
                .await
                .unwrap();
        });
        let addr = handle.listening().await.expect("server should have bound");
        (addr, task)
    }

    #[tokio::test]
    async fn https_listener_rejects_a_connection_without_a_client_certificate() {
        let (addr, task) = spawn_https_mtls_listener(adc_router()).await;
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap();
        let result = client
            .put(format!("https://{addr}/sync"))
            .body("{}")
            .send()
            .await;
        assert!(
            result.is_err(),
            "expected the TLS handshake to fail without a client certificate"
        );
        task.abort();
    }

    #[tokio::test]
    async fn https_listener_accepts_a_connection_with_a_valid_client_certificate() {
        let (addr, task) = spawn_https_mtls_listener(adc_router()).await;

        let mut identity_pem = std::fs::read_to_string(tls_asset("client.cer")).unwrap();
        identity_pem.push('\n');
        identity_pem.push_str(&std::fs::read_to_string(tls_asset("client.key")).unwrap());
        let identity = reqwest::Identity::from_pem(identity_pem.as_bytes()).unwrap();
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .identity(identity)
            .build()
            .unwrap();

        // A real HTTP response (not a TLS error) proves the handshake succeeded.
        let response = client
            .put(format!("https://{addr}/sync"))
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        task.abort();
    }

    /// Plain HTTPS (no `--ca-cert-file`, so no client certificate is
    /// required) — distinct from the mTLS listener above, which rejects
    /// exactly this same no-client-cert connection.
    async fn spawn_https_listener(app: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let config = build_rustls_config(&tls_asset("server.cer"), &tls_asset("server.key"), None).unwrap();
        let tls_config = axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(config));
        let handle = axum_server::Handle::new();
        let server_handle = handle.clone();
        let task = tokio::spawn(async move {
            axum_server::tls_rustls::bind_rustls("127.0.0.1:0".parse().unwrap(), tls_config)
                .handle(server_handle)
                .serve(app.into_make_service())
                .await
                .unwrap();
        });
        let addr = handle.listening().await.expect("server should have bound");
        (addr, task)
    }

    #[tokio::test]
    async fn https_listener_without_a_ca_cert_serves_real_requests_with_no_client_certificate() {
        let (addr, task) = spawn_https_listener(adc_router()).await;
        let client = reqwest::Client::builder().danger_accept_invalid_certs(true).build().unwrap();

        let response = client
            .put(format!("https://{addr}/sync"))
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        task.abort();
    }

    /// A dumb stand-in for a real backend gateway, self-signed with the same
    /// CA as `spawn_https_listener`/`spawn_https_mtls_listener` — every
    /// request gets the same trivial 200, since these tests only care
    /// whether the *TLS handshake* to it trusts (or fails to trust) the
    /// signing CA, not whether it behaves like a real admin API.
    async fn spawn_fake_backend_gateway() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let config = build_rustls_config(&tls_asset("server.cer"), &tls_asset("server.key"), None).unwrap();
        let tls_config = axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(config));
        let handle = axum_server::Handle::new();
        let server_handle = handle.clone();
        let app = Router::new().fallback(|| async { (StatusCode::OK, "{}") });
        let task = tokio::spawn(async move {
            axum_server::tls_rustls::bind_rustls("127.0.0.1:0".parse().unwrap(), tls_config)
                .handle(server_handle)
                .serve(app.into_make_service())
                .await
                .unwrap();
        });
        let addr = handle.listening().await.expect("server should have bound");
        (addr, task)
    }

    #[tokio::test]
    async fn sync_fails_with_a_certificate_error_when_no_ca_cert_is_given_for_an_https_backend() {
        let (addr, task) = spawn_fake_backend_gateway().await;
        let body = serde_json::json!({
            "task": {
                "opts": {"backend": "apisix", "server": format!("https://{addr}"), "token": "t", "cacheKey": "default"},
                "config": {},
            }
        })
        .to_string();
        let (status, json) = send(adc_router(), "PUT", "/sync", &body).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{json}");
        let message = json["message"].as_str().unwrap_or_default().to_lowercase();
        assert!(
            message.contains("certificate") || message.contains("unknownissuer") || message.contains("unable to verify"),
            "expected a TLS certificate error, got: {json}"
        );
        task.abort();
    }

    #[tokio::test]
    async fn sync_no_longer_fails_on_certificate_verification_once_the_signing_ca_cert_is_provided() {
        let (addr, task) = spawn_fake_backend_gateway().await;
        let ca_cert = std::fs::read_to_string(tls_asset("ca.cer")).unwrap();
        let body = serde_json::json!({
            "task": {
                "opts": {
                    "backend": "apisix", "server": format!("https://{addr}"), "token": "t", "cacheKey": "default",
                    "caCert": ca_cert,
                },
                "config": {},
            }
        })
        .to_string();
        // The fake backend doesn't implement the real admin API, so this may
        // still fail for unrelated reasons — the only thing under test is
        // that it no longer fails on certificate verification.
        let (_status, json) = send(adc_router(), "PUT", "/sync", &body).await;
        let message = json["message"].as_str().unwrap_or_default().to_lowercase();
        assert!(
            !message.contains("certificate") && !message.contains("unknownissuer") && !message.contains("unable to verify"),
            "expected no TLS certificate error, got: {json}"
        );
        task.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_listener_removes_a_stale_socket_and_sets_0o660_permissions() {
        let dir = std::env::temp_dir().join(format!("adc-server-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("adc.sock");
        // A real leftover socket from a crashed previous run, not just any file.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());

        let args = IngressServerArgs {
            listen: url::Url::parse(&format!("unix://{}", path.display())).unwrap(),
            listen_status: 0,
            ca_cert_file: None,
            tls_cert_file: None,
            tls_key_file: None,
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let ready = Arc::new(AtomicBool::new(false));
        let server = tokio::spawn({
            let ready = ready.clone();
            async move { serve_unix(&args, adc_router(), shutdown_rx, ready).await }
        });

        // `serve_unix` only flips `ready` after `set_permissions` succeeds —
        // polling the socket's mere existence races the chmod that follows it.
        let mut became_ready = false;
        for _ in 0..100 {
            if ready.load(Ordering::Acquire) {
                became_ready = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(became_ready, "server never became ready");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);

        let _ = shutdown_tx.send(true);
        server.await.unwrap().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The setup test above only proves the socket gets bound with the
    /// right permissions — this proves a real client can actually round-trip
    /// a request through it, the same way `http_listener_serves_real_requests_end_to_end`
    /// does for the TCP listener. `UnixStream` + a hand-written HTTP/1.1
    /// request line is used instead of pulling in a Unix-socket-aware HTTP
    /// client crate just for this one test.
    #[cfg(unix)]
    #[tokio::test]
    async fn unix_listener_serves_real_requests_end_to_end() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = std::env::temp_dir().join(format!("adc-server-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("adc.sock");

        let args = IngressServerArgs {
            listen: url::Url::parse(&format!("unix://{}", path.display())).unwrap(),
            listen_status: 0,
            ca_cert_file: None,
            tls_cert_file: None,
            tls_key_file: None,
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let ready = Arc::new(AtomicBool::new(false));
        let server = tokio::spawn({
            let ready = ready.clone();
            async move { serve_unix(&args, adc_router(), shutdown_rx, ready).await }
        });

        let mut became_ready = false;
        for _ in 0..100 {
            if ready.load(Ordering::Acquire) {
                became_ready = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(became_ready, "server never became ready");

        let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
        // An empty JSON object is a malformed `/sync` body (missing `task`),
        // matching `sync_rejects_malformed_input_with_400` — proving a real
        // request reaches the handler and gets a real response, not just
        // that a connection can be opened.
        let request = "PUT /sync HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");

        let _ = shutdown_tx.send(true);
        server.await.unwrap().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn build_rustls_config_accepts_a_matching_cert_and_key_with_a_ca() {
        let config = build_rustls_config(
            &tls_asset("server.cer"),
            &tls_asset("server.key"),
            Some(&tls_asset("ca.cer")),
        );
        assert!(config.is_ok(), "{config:?}");
    }

    #[test]
    fn build_rustls_config_accepts_a_matching_cert_and_key_without_a_ca() {
        let config = build_rustls_config(&tls_asset("server.cer"), &tls_asset("server.key"), None);
        assert!(config.is_ok(), "{config:?}");
    }

    #[test]
    fn build_rustls_config_rejects_a_key_that_does_not_match_the_certificate() {
        let config = build_rustls_config(&tls_asset("server.cer"), &tls_asset("client.key"), None);
        assert!(config.is_err());
    }

    #[test]
    fn load_certs_reads_every_certificate_in_a_pem_file() {
        assert!(!load_certs(&tls_asset("server.cer")).unwrap().is_empty());
    }

    #[test]
    fn load_certs_error_names_the_missing_file() {
        let path = tls_asset("missing.cer");
        let err = load_certs(&path).unwrap_err().to_string();
        assert!(err.contains("missing.cer"), "unexpected error: {err}");
    }

    #[test]
    fn load_key_reports_a_file_without_a_private_key() {
        let err = load_key(&tls_asset("server.cer")).unwrap_err().to_string();
        assert!(err.contains("no private key found"), "unexpected error: {err}");
    }
}
