//! The attempt credential supplies the presentation owner; the caller cannot choose one.
use super::*;
use crate::milestones::{Limits, present};
use axum::{body::to_bytes, extract::Request};
pub(crate) fn routes() -> Router<AppState> {
    Router::new().route("/v1/agent/results/present", post(present_result))
}
async fn present_result(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let run = async {
        let (project, attempt) =
            super::results::project(&state, &headers, "/v1/agent/results/present").await?;
        let limits = Limits::load(&state.store.pool)
            .await
            .map_err(IntoResponse::into_response)?;
        let bytes = to_bytes(request.into_body(), limits.request_bytes())
            .await
            .map_err(|_| {
                crate::error::AppError::PayloadTooLarge(
                    "presentation exceeds configured limits".into(),
                )
                .into_response()
            })?;
        let q = serde_json::from_slice::<present::Present>(&bytes)
            .map_err(|e| crate::error::AppError::BadRequest(e.to_string()).into_response())?;
        present::store(&state, project, attempt, q)
            .await
            .map_err(IntoResponse::into_response)
    };
    run.await.map_or_else(|r: Response| r, ok)
}
