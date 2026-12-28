//! Raw versioned native poll, only on the machine listener.
use crate::{AppState, error::AppError};
use aq_admission::{control::MAX_REPLY_BYTES, transport::Poll};
use aq_profiled_state::git_author;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State, rejection::BytesRejection},
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
    routing::post,
};
pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/v1/worker/profiled/poll", post(poll))
        .layer(DefaultBodyLimit::max(16_384))
        .with_state(state.control_view())
}
async fn poll(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, super::super::control_api::Error> {
    let auth = crate::worker_api::authenticate_context(&state, &headers).await?;
    let body = body.map_err(|_| AppError::PayloadTooLarge("native poll body bound".into()))?;
    let request: Poll = serde_json::from_slice(&body)
        .map_err(|_| AppError::BadRequest("invalid native poll document".into()))?;
    let slot = super::super::api::slot_header(&headers, aq_admission::node_slots::SLOT_HEADER)?
        .unwrap_or(1);
    let supports = |name: &str, version: &'static str| {
        headers
            .get_all(name)
            .iter()
            .eq([&axum::http::HeaderValue::from_static(version)])
    };
    let workspace = supports(
        crate::task_workspace_resume::HEADER,
        crate::task_workspace_resume::VERSION,
    );
    let support = super::workflow::PollSupport {
        git_author: supports(git_author::HEADER, git_author::VERSION),
        workspace,
        history: workspace && supports("aq-git-history", "1"),
    };
    let reply = super::workflow::poll_slot(&state, &auth, &request, slot, support).await?;
    let value = git_author::PollReply::Poll(reply);
    if serde_json::to_vec(&value)
        .map_err(|_| AppError::Internal)?
        .len()
        > MAX_REPLY_BYTES
    {
        return Err(AppError::PayloadTooLarge("native poll reply bound".into()).into());
    }
    let mut response = Json(value).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    Ok(response)
}
