//! Owner calls use the startup allowlist and the shared plugin transport.
use crate::{AppState, authz::RequireOwner, error::AppError};
use aq_playbook_host::plugins::{Call, Invocation, Plugins, validate_output};
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::post,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    project_id: Uuid,
    idempotency_key: String,
    input: Value,
}

pub(super) fn routes(plugins: Arc<Plugins>) -> Router<AppState> {
    Router::new()
        .route("/api/plugins/{name}/commands/{command}", post(invoke))
        .layer(Extension(plugins))
}

async fn invoke(
    State(state): State<AppState>,
    Extension(plugins): Extension<Arc<Plugins>>,
    RequireOwner(actor): RequireOwner,
    Path((name, command)): Path<(String, String)>,
    Json(request): Json<Request>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    crate::agent_access::human::authorize_project(&state, &actor, request.project_id).await?;
    let (plugin, contract) = plugins
        .dashboards()
        .find(|p| p.name == name && p.commands.contains(&command))
        .and_then(|_| plugins.get(&name))
        .and_then(|plugin| Some((plugin, plugin.registry().commands.get(&command)?)))
        .ok_or_else(|| AppError::NotFound("no such route".into()))?;
    let key = aq_playbook_host::model::digest(&(
        "dashboard",
        request.project_id,
        &command,
        &request.idempotency_key,
    ))
    .map_err(|_| AppError::Internal)?;
    let refused = |reason| json!({"outcome": "refused", "output": {"reason": reason}});
    let response = match plugin
        .invoke(Call {
            command: contract,
            input: &request.input,
            idempotency_key: &key,
            project_id: request.project_id,
            remaining_ms: contract.deadline_ms,
        })
        .await
    {
        Invocation::Unavailable => refused("plugin_unavailable"),
        Invocation::Invalid => refused("invalid_plugin_response"),
        Invocation::Unknown => {
            let body = Json(json!({"error": "plugin_outcome_unknown"}));
            return Ok((StatusCode::SERVICE_UNAVAILABLE, body));
        }
        Invocation::Response(response) => {
            if !response.events.is_empty() {
                tracing::warn!(plugin = %name, %command, count = response.events.len(), "dashboard plugin events dropped");
            }
            if validate_output(contract, &response.outcome, &response.output).is_err() {
                refused("invalid_plugin_response")
            } else {
                json!({"outcome": response.outcome, "output": response.output})
            }
        }
    };
    Ok((StatusCode::OK, Json(response)))
}
