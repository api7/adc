//! The exported shape of one `http_request` span, checked against the
//! OpenTelemetry HTTP client conventions.

use adc_backend_core::{HttpClient, HttpClientConfig, Method, TlsConfig};
use axum::Router;
use axum::http::StatusCode;
use axum::routing::post;
use opentelemetry::trace::{SpanKind, Status, TracerProvider as _};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
use tokio::net::TcpListener;
use tracing_subscriber::layer::SubscriberExt;

#[tokio::test]
async fn a_failed_request_is_a_client_span_with_the_status_code_as_error_type() {
    let router = Router::new().route(
        "/apisix/admin/routes/r1",
        post(|| async { (StatusCode::NOT_FOUND, r#"{"message":"nope"}"#) }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = HttpClient::new(HttpClientConfig {
        server,
        token: "t".into(),
        timeout: None,
        tls: TlsConfig::default(),
    })
    .unwrap();

    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let subscriber = tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
    let _guard = tracing::subscriber::set_default(subscriber);

    let request = client
        .request(Method::POST, "/apisix/admin/routes/r1")
        .unwrap()
        .body(r#"{"a":1}"#);
    assert!(client.send(request).await.is_err());

    provider.force_flush().unwrap();
    let spans = exporter.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 1, "{spans:?}");
    let span = &spans[0];
    assert_eq!(span.name, "POST");
    assert_eq!(span.span_kind, SpanKind::Client);
    assert_eq!(span.status, Status::Error { description: "HTTP 404".into() });

    let attribute = |key: &str| {
        span.attributes
            .iter()
            .find(|attribute| attribute.key.as_str() == key)
            .map(|attribute| attribute.value.to_string())
    };
    assert_eq!(attribute("http.request.method").as_deref(), Some("POST"));
    assert_eq!(attribute("http.response.status_code").as_deref(), Some("404"));
    assert_eq!(attribute("error.type").as_deref(), Some("404"));
    assert_eq!(attribute("adc.error.message"), None);
    assert_eq!(attribute("adc.resource.collection").as_deref(), Some("routes"));
}
