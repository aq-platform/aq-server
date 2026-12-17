//! Human-only API. No worker route can create external recipients or select URLs.
use super::{
    Result,
    persistence::{RetryRequest, RouteRequest, SendRequest, Service},
};
use crate::{
    AppState,
    authz::{CurrentUser, RequireOwner},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;
pub fn service(state: &AppState) -> Service {
    Service {
        pool: state.store.notification_pool.clone(),
        configuration: state.config.notifications.clone(),
        public_origin: state.config.server.public_origin.clone(),
        clock: state.clock.clone(),
    }
}
pub fn routes(mut state: AppState) -> Router<AppState> {
    state.store = state.store.notification_view();
    Router::new()
        .route("/api/notifications", get(inbox).post(send))
        .route("/api/notifications/routes", post(route))
        .route("/api/notifications/retry", post(retry))
        .route("/api/notifications/{message}", get(inspect))
        .route("/api/owner-escalations", post(escalate))
        .route("/api/projects/{id}/owner-questions", post(ask))
        .route(
            "/api/owner-escalations/{decision_id}/revisions/{revision}",
            get(escalation),
        )
        .layer(DefaultBodyLimit::max(16384))
        .with_state(state)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    recipient: Option<Uuid>,
    #[serde(default)]
    after: i64,
    #[serde(default = "limit")]
    limit: u32,
}
fn limit() -> u32 {
    32
}
async fn inbox(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Query(page): Query<Page>,
) -> Result<Json<super::persistence::Inbox>> {
    Ok(Json(
        service(&state)
            .inbox(
                user.id,
                page.recipient.unwrap_or(user.id),
                (page.after, page.limit),
            )
            .await?,
    ))
}
async fn inspect(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(message): Path<Uuid>,
) -> Result<Json<Value>> {
    Ok(Json(service(&state).inspect(user.id, message).await?))
}
async fn send(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Json(request): Json<SendRequest>,
) -> Result<Json<Value>> {
    Ok(Json(service(&state).enqueue(user.id, request).await?))
}
async fn route(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Json(request): Json<RouteRequest>,
) -> Result<Json<Value>> {
    Ok(Json(service(&state).set_route(user.id, request).await?))
}
async fn retry(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Json(request): Json<RetryRequest>,
) -> Result<Json<Value>> {
    Ok(Json(service(&state).retry_unknown(user.id, request).await?))
}

/// `supervisor.owner_escalate`: the owner, or the global supervisor through
/// the owner bridge (the path names no project, so a project supervisor is
/// refused there). An escalation of an actual open owner question or startup
/// exception also gets its interactive Discord prompt; any other decision ID
/// first becomes a supervisor question with the escalation's choices.
async fn escalate(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Json(request): Json<aq_notifications::escalation::OwnerEscalation>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if request.choices.len() < 2 && !request.resolved {
        return crate::owner_gates::too_few_choices();
    }
    let policy = super::policy::Policy::new(service(&state));
    match crate::owner_gates::escalate(&state, &policy, request).await {
        Ok(answer) => Json(answer).into_response(),
        Err(error) => error.into_response(),
    }
}
/// `question.ask` for a supervisor: the global supervisor, or a project
/// supervisor for its own project (the path names it), through the owner
/// bridge. The question is escalated as `supervisor.owner_escalate` does.
async fn ask(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path(project): Path<Uuid>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let policy = super::policy::Policy::new(service(&state));
    match crate::owner_gates::ask(&state, &policy, project, body).await {
        Ok(answer) => Json(answer).into_response(),
        Err(response) => response,
    }
}
/// `supervisor.owner_escalation.show`.
async fn escalation(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path((decision, revision)): Path<(Uuid, u64)>,
) -> Result<Json<Value>> {
    let policy = super::policy::Policy::new(service(&state));
    Ok(Json(policy.owner_escalation(decision, revision).await?))
}
