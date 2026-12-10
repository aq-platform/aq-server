//! The human v1 error envelope and normalization (moved from the lib's unit tests).
use aq_server::dashboard_api::errors::{ApiError, normalize_errors};
use axum::{http::StatusCode, response::IntoResponse};

#[derive(Clone)]
struct LogWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn redacted_refusals_log_the_returned_request_id_and_safe_source_class() {
    use axum::{Router, body::Body, http::Request, middleware::from_fn, routing::get};
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let log = LogWriter(Default::default());
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let app = Router::new()
        .route(
            "/api/v1/invalid",
            get(|| async {
                aq_server::error::AppError::BadRequest("PRIVATE_BODY_SENTINEL".into())
            }),
        )
        .route(
            "/api/v1/internal",
            get(|| async { aq_server::error::AppError::Internal }),
        )
        .layer(from_fn(normalize_errors));
    for (path, expected, source) in [
        ("invalid", 422, "bad_request"),
        ("internal", 503, "internal"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/api/v1/{path}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), expected);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        let logs = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let line = logs
            .lines()
            .find(|line| line.contains(body["request_id"].as_str().unwrap()))
            .expect("response ID has a matching refusal log");
        assert!(line.contains(source), "{line}");
        assert!(!logs.contains("PRIVATE_BODY_SENTINEL"));
        assert!(!body.to_string().contains("PRIVATE_BODY_SENTINEL"));
    }
}
#[tokio::test]
async fn common_error_envelope_bounds_strings_and_covers_required_statuses() {
    use http_body_util::BodyExt;
    for status in [401, 403, 404, 409, 410, 413, 422, 426, 429, 503] {
        let response = ApiError::for_status(StatusCode::from_u16(status).unwrap()).into_response();
        assert_eq!(response.status().as_u16(), status);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert!(body["request_id"].is_string());
        assert!(body["message"].as_str().unwrap().len() <= 256);
        assert!(body["code"].as_str().unwrap().len() <= 64);
        assert!(body["retryable"].is_boolean());
    }
}

#[tokio::test]
async fn common_error_normalization_preserves_protocol_clock_and_retry_headers() {
    use axum::{Router, body::Body, http::Request, middleware::from_fn, routing::get};
    use tower::ServiceExt;
    let app = Router::new()
        .route(
            "/api/v1/example",
            get(|| async {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [("retry-after", "1"), ("aq-terminal-server-time-ms", "123")],
                    "private diagnostic",
                )
            }),
        )
        .layer(from_fn(normalize_errors));
    let response = app
        .oneshot(Request::get("/api/v1/example").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers().get("retry-after").unwrap(), "1");
    assert_eq!(
        response
            .headers()
            .get("aq-terminal-server-time-ms")
            .unwrap(),
        "123"
    );
}

/// A panicking handler answers 500 with a request id on a live connection
/// (2026-12-10: the overview panicked on a NULL column and the server closed
/// the socket). The guard wraps the v1 normalization, which would otherwise
/// turn the 500 into a 503.
#[tokio::test]
async fn a_panicking_handler_answers_500_with_a_request_id() {
    use axum::{Router, middleware::from_fn, routing::get};
    async fn boom() -> &'static str {
        panic!("handler failure under test")
    }
    let app = aq_server::panic_guard::catch_panics(
        Router::new()
            .route("/api/v1/overview", get(boom))
            .route("/api/v1/fine", get(|| async { "fine" }))
            .layer(from_fn(normalize_errors)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::new();
    for _ in 0..2 {
        // The same server keeps answering after a panic.
        let response = client
            .get(format!("http://{address}/api/v1/overview"))
            .send()
            .await
            .expect("a response, not a closed connection");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body: serde_json::Value =
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        assert_eq!(body["code"], "internal_error", "{body}");
        assert_eq!(body["retryable"], false, "{body}");
        let id = body["request_id"].as_str().unwrap();
        uuid::Uuid::parse_str(id).unwrap();
        assert!(!body.to_string().contains("handler failure"), "{body}");
    }
    let fine = client
        .get(format!("http://{address}/api/v1/fine"))
        .send()
        .await
        .unwrap();
    assert_eq!(fine.status(), StatusCode::OK);
    server.abort();
}
