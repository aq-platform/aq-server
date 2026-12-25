//! `result.integration.submit`: a retained integration attempt records its own
//! exact-head CI receipt. The attempt credential supplies the attempt, task,
//! project and assignment generation; the body cannot name another.
use super::grant_check;
use crate::{
    AppState,
    error::AppError,
    profiled_execution::integration_receipts::{self, Caller, Submission},
};
use aq_agent_grants::{Decision, Refusal};
use axum::{
    Json, Router,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::post,
};
use uuid::Uuid;

pub(crate) const COMMAND: &str = "result.integration.submit";

pub(crate) fn routes() -> Router<AppState> {
    // A literal, so the static route audit (it_server `commands::`) sees the
    // mounted path. It must stay the registry's agent route of COMMAND.
    debug_assert_eq!(
        crate::commands::registry()
            .get(COMMAND)
            .and_then(|spec| spec.agent)
            .map(|route| route.path),
        Some("/v1/agent/results/integration/check"),
    );
    Router::new().route("/v1/agent/results/integration/check", post(submit))
}

async fn submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Submission>,
) -> Response {
    let request = Uuid::new_v4();
    let agent = match grant_check::agent_caller(&state, &headers).await {
        Ok(agent) => agent,
        Err(code) => {
            return crate::commands::refuse(
                Refusal::error(code, COMMAND, "Authenticate as a task agent"),
                request,
            );
        }
    };
    let spec = crate::commands::registry()
        .get(COMMAND)
        .expect("registered command");
    let (decision, target) = agent.authorize(&state, spec, &mut Default::default()).await;
    let checked = aq_agent_grants::GrantRequest::new(spec.name, spec.grant.expect("grant"), target);
    let audit = aq_agent_grants::AuditEntry::agent(agent.ids, checked, &decision, request);
    if grant_check::DISPATCHED.try_with(|_| ()).is_err() {
        grant_check::audit(&state, &audit).await;
    }
    if let Decision::Deny(refusal) = decision {
        return crate::commands::refuse(refusal, request);
    }
    let Some(generation) = agent.binding["generation"].as_u64() else {
        return AppError::Internal.into_response();
    };
    let caller = Caller {
        attempt_id: agent.ids.attempt_id,
        task_id: agent.ids.task_id,
        project_id: agent.ids.project_id,
        assignment_generation: generation,
    };
    integration_receipts::submit(&state, caller, body)
        .await
        .map(Json)
        .into_response()
}
