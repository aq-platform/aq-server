use super::super::control_api::Error;
use super::*;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State, rejection::BytesRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, post},
};
/// The worker receipt-inventory route that `receipt_recovery_v1` workers
/// posted to. It was removed with worker receipt recovery (P56): the server
/// reads source custody from aq-git and settles stopped attempts itself
/// (`profiled_execution::stopped_settlement`), and aq-worker #337 stopped
/// calling it. An older worker still calling it gets [`retired`].
pub const RETIRED_RECEIPT_INVENTORY: &str = "/v1/worker/profiled-v2/receipt-inventory";
/// The `error` code of [`retired`].
pub const ROUTE_RETIRED: &str = "route_retired";

pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/v1/worker/profiled/reconcile",
            post(report).layer(DefaultBodyLimit::max(
                aq_admission::transport::MAX_FRAME_BYTES,
            )),
        )
        .route("/v1/worker/profiled-v2/receipt-inventory", any(retired))
        .with_state(state.control_view())
}

/// `410 Gone` with code [`ROUTE_RETIRED`], for any method, without reading the
/// body or the credential. Not an `AppError`, so it adds no "API request
/// refused" warning: an old worker's retries stay out of the error log.
async fn retired() -> Response {
    tracing::debug!(
        route = RETIRED_RECEIPT_INVENTORY,
        "retired worker receipt-inventory route called"
    );
    (
        StatusCode::GONE,
        Json(aq_protocol::ApiError {
            error: ROUTE_RETIRED.into(),
            message: "The worker receipt inventory is retired. AQ settles stopped attempts' effects and source custody from its own records and aq-git; nothing needs to be sent.".into(),
        }),
    )
        .into_response()
}
async fn report(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Error> {
    let nonce = super::super::control_api::nonce(&headers)?;
    let auth = crate::worker_api::authenticate_context(&state, &headers).await?;
    let bytes =
        body.map_err(|_| AppError::PayloadTooLarge("native reconciliation body bound".into()))?;
    let request: Reconcile = serde_json::from_slice(&bytes)
        .map_err(|_| AppError::BadRequest("invalid native reconciliation document".into()))?;
    let page = reconcile(&state, &auth, &request, nonce).await?;
    let mut response = Json(aq_admission::control::ControlReply::Reconciled(page)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    Ok(response)
}
