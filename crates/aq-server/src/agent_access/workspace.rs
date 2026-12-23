//! Requests only describe the caller's own task. Approved resources are
//! provisioned by the node once the target policy and fresh attempt agree.
use super::*;
use crate::project_bindings::workspace::{Caller, RequestBody, apply};
pub(crate) mod operation;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/agent/workspace/request", post(request))
        .route("/v1/agent/workspace/withdraw", post(withdraw))
        .route("/v1/agent/workspace/targets", post(targets))
        .layer(DefaultBodyLimit::max(4096))
}
async fn request(
    State(s): State<AppState>,
    headers: HeaderMap,
    body: std::result::Result<Json<RequestBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let caller = match checked_caller(&s, &headers, "task.workspace.request").await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => {
            return (
                rejection.status(),
                Json(json!({"error":"invalid_request","message":rejection.body_text()})),
            )
                .into_response();
        }
    };
    let home = match crate::project_bindings::current(&s, caller.ids.project_id).await {
        Ok(r) => r,
        Err(crate::error::AppError::NotFound(_)) => {
            return crate::error::AppError::NotFound("Workspace home binding not found".into())
                .into_response();
        }
        Err(e) => return e.into_response(),
    };
    let operation = operation::CURRENT.try_with(Clone::clone).ok().flatten();
    match apply(
        &s,
        &home,
        caller.ids.task_id,
        body,
        Caller::Attempt(&caller, &headers),
        operation.as_ref(),
    )
    .await
    {
        Ok(receipt) => receipt.into_response(),
        Err(crate::error::AppError::BadRequest(message)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"invalid_request","message":message})),
        )
            .into_response(),
        Err(e) => e.into_response(),
    }
}

async fn withdraw(
    State(s): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<crate::project_bindings::workspace::Withdrawal>,
) -> Response {
    let caller = match checked_caller(&s, &headers, "task.workspace.withdraw").await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let home = match crate::project_bindings::current(&s, caller.ids.project_id).await {
        Ok(home) => home,
        Err(e) => return e.into_response(),
    };
    match crate::project_bindings::workspace::withdraw_request(
        &s,
        &home,
        caller.ids.task_id,
        body,
        Caller::Attempt(&caller, &headers),
    )
    .await
    {
        Ok(v) => ok(v),
        Err(e) => e.into_response(),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetsBody {}

async fn targets(
    State(s): State<AppState>,
    headers: HeaderMap,
    Json(_body): Json<TargetsBody>,
) -> Response {
    let caller = match checked_caller(&s, &headers, "task.workspace.targets").await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let home = match crate::project_bindings::current(&s, caller.ids.project_id).await {
        Ok(home) => home,
        Err(e) => return e.into_response(),
    };
    match crate::project_bindings::workspace::targets(&s, &home, caller.ids.task_id).await {
        Ok(items) => ok(items),
        Err(e) => e.into_response(),
    }
}

async fn checked_caller(
    s: &AppState,
    headers: &HeaderMap,
    command: &'static str,
) -> std::result::Result<grant_check::AgentCaller, Response> {
    let id = Uuid::new_v4();
    let caller = match grant_check::agent_caller(s, headers).await {
        Ok(a) => a,
        Err(code) => {
            return Err(grant_check::refused(
                headers,
                aq_agent_grants::Refusal::error(code, command, "No active attempt credential"),
                id,
            ));
        }
    };
    let spec = crate::commands::registry()
        .get(command)
        .expect("registered");
    let (decision, target) = caller.authorize(s, spec, &mut serde_json::Map::new()).await;
    let checked = aq_agent_grants::GrantRequest::new(
        spec.name,
        aq_agent_grants::op::WORKSPACE_REQUEST,
        target,
    );
    if grant_check::DISPATCHED.try_with(|_| ()).is_err() {
        grant_check::audit(
            s,
            &aq_agent_grants::AuditEntry::agent(caller.ids, checked, &decision, id),
        )
        .await;
    }
    if let aq_agent_grants::Decision::Deny(r) = decision {
        return Err(grant_check::refused(headers, r, id));
    }
    Ok(caller)
}
