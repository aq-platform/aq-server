//! A panic in one request handler answers that request with HTTP 500 and a
//! request id instead of dropping the connection (2026-12-10: a NULL column
//! made `GET /api/v1/overview` panic and the dashboard saw a closed socket).
use crate::dashboard_api::errors::ErrorEnvelope;
use axum::{
    Json, Router,
    extract::Request,
    http::{HeaderValue, StatusCode, header},
    middleware::{Next, from_fn},
    response::{IntoResponse, Response},
};
use futures_util::FutureExt;
use std::panic::AssertUnwindSafe;
use uuid::Uuid;

/// Wrap every route of `router`, its middleware included, in the guard.
pub fn catch_panics(router: Router) -> Router {
    router.layer(from_fn(guard))
}

async fn guard(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    match AssertUnwindSafe(next.run(request)).catch_unwind().await {
        Ok(response) => response,
        Err(_) => {
            // The panic hook has already logged the panic itself; this names
            // the request id the caller receives.
            let request_id = Uuid::new_v4();
            tracing::error!(%request_id, %method, %path, "request handler panicked");
            internal_error(request_id)
        }
    }
}

fn internal_error(request_id: Uuid) -> Response {
    let body = ErrorEnvelope {
        request_id,
        code: "internal_error".into(),
        message: "The server failed while answering this request".into(),
        retryable: false,
        operation_id: None,
        field_errors: None,
        current_versions: None,
        retry_after_ms: None,
    };
    let mut response = (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}
