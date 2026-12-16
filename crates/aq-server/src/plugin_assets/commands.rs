//! Owner calls use the startup allowlist and the shared plugin transport.
use crate::{AppState, authz::RequireOwner, error::AppError};
use aq_playbook_host::plugins::{Call, Invocation, Plugins, validate_output};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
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
    Router::new().route(
        "/api/plugins/{name}/commands/{command}",
        post(
            move |State(state): State<AppState>,
                  RequireOwner(actor): RequireOwner,
                  Path((name, command)): Path<(String, String)>,
                  Json(request): Json<Request>| {
                let plugins = plugins.clone();
                async move {
                    crate::agent_access::human::authorize_project(&state, &actor, request.project_id)
                        .await?;
                    let plugin = plugins
                        .dashboards()
                        .find(|p| p.name == name && p.commands.contains(&command))
                        .and_then(|_| plugins.get(&name))
                        .ok_or_else(|| AppError::NotFound("no such route".into()))?;
                    let contract = plugin
                        .registry()
                        .commands
                        .get(&command)
                        .ok_or_else(|| AppError::NotFound("no such route".into()))?;
                    let key = aq_playbook_host::model::digest(&(
                        "dashboard",
                        request.project_id,
                        &command,
                        &request.idempotency_key,
                    ))
                    .map_err(|_| AppError::Internal)?;
                    let invocation = plugin
                        .invoke(Call {
                            command: contract,
                            input: &request.input,
                            idempotency_key: &key,
                            project_id: request.project_id,
                            remaining_ms: contract.deadline_ms,
                        })
                        .await;
                    let response = match invocation {
                        Invocation::Unavailable => refused("plugin_unavailable"),
                        Invocation::Invalid => refused("invalid_plugin_response"),
                        Invocation::Unknown => (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error": "plugin_outcome_unknown"})),
                        )
                            .into_response(),
                        Invocation::Response(response) => {
                            if !response.events.is_empty() {
                                tracing::warn!(plugin = %name, %command, count = response.events.len(), "dashboard plugin events dropped");
                            }
                            if validate_output(contract, &response.outcome, &response.output).is_err() {
                                refused("invalid_plugin_response")
                            } else {
                                Json(json!({"outcome": response.outcome, "output": response.output}))
                                    .into_response()
                            }
                        }
                    };
                    Ok::<_, AppError>(response)
                }
            },
        ),
    )
}

fn refused(reason: &str) -> Response {
    Json(json!({"outcome": "refused", "output": {"reason": reason}})).into_response()
}
