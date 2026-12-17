//! `server.release_checks`: whether one exact commit of the configured AQ
//! Server release has a successful `push` run on its release branch of every
//! required workflow (`ci.yml` and `server-image.yml` on `main` by default),
//! read through the server's own `[delivery.github]` App. The global supervisor
//! reaches it through the owner bridge, as it does `server.deploy`; it gets
//! the verdict and run identities, never a GitHub credential, and nothing is
//! written. The answer also cross-checks the current rollout (the deployed
//! commit and any open or last `server.deploy`), so a deploy is recommended
//! only when nothing else is in flight. Deploying stays `server.deploy`, with
//! its own guards unchanged.
use super::*;
use aq_delivery::github::{
    GitHubApiError, GitHubApp,
    release_checks::{ReleaseState, ReleaseTarget},
};
use axum::extract::Path;

fn refusal(status: StatusCode, error: &str, message: String) -> Response {
    (status, Json(json!({"error": error, "message": message}))).into_response()
}

pub(super) async fn read(
    AxumState(state): AxumState<AppState>,
    RequireOwner(_): RequireOwner,
    Path(commit): Path<String>,
) -> Response {
    if !valid_commit(&commit) {
        let message = "commit must be a full 40-digit lowercase hexadecimal commit".into();
        return refusal(StatusCode::BAD_REQUEST, "invalid_commit", message);
    }
    let configured = state
        .config
        .host_control
        .as_ref()
        .and_then(|h| h.release_checks.as_ref());
    let Some((config, (owner, name))) =
        configured.and_then(|c| c.owner_and_name().map(|parts| (c, parts)))
    else {
        let message = "this server has no [host_control.release_checks] section".into();
        return refusal(StatusCode::SERVICE_UNAVAILABLE, "not_configured", message);
    };
    let target = ReleaseTarget {
        owner: owner.into(),
        name: name.into(),
        branch: config.branch.clone(),
        workflows: config.workflows.clone(),
    };
    let github = state
        .config
        .delivery
        .as_ref()
        .and_then(|d| d.github.as_ref());
    let read = match GitHubApp::from_config(github) {
        Ok(app) => app.release_checks(&target, &commit).await,
        Err(error) => Err(error),
    };
    let read = match read {
        Ok(read) => read,
        Err(GitHubApiError::Unconfigured) => {
            let message = "this server has no [delivery.github] App to read GitHub with".into();
            return refusal(StatusCode::SERVICE_UNAVAILABLE, "not_configured", message);
        }
        Err(error) => {
            // GitHubApiError never carries a credential.
            tracing::warn!(code = error.code(), "release checks read failed");
            let body = json!({"error": "github_unavailable", "github_error": error.code(), "message": error.to_string()});
            return (StatusCode::BAD_GATEWAY, Json(body)).into_response();
        }
    };
    let rollout = match rollout(&state.store.pool).await {
        Ok(rollout) => rollout,
        Err(failure) => return failure.into_response(),
    };
    let mut not_ready = Vec::new();
    if read.state != ReleaseState::Qualified {
        let state = serde_json::to_value(read.state).unwrap_or_default();
        not_ready.push(format!("checks_{}", state.as_str().unwrap_or("unknown")));
    }
    not_ready.extend(blockers(&rollout, &commit).into_iter().map(str::to_owned));
    let mut body = serde_json::to_value(&read).unwrap_or_default();
    body["rollout"] = rollout;
    body["ready_to_deploy"] = json!(not_ready.is_empty());
    body["not_ready"] = json!(not_ready);
    body["observed_at_ms"] = json!((state.clock)().timestamp_millis());
    (StatusCode::OK, Json(body)).into_response()
}

/// The deployed commit, whether `server.deploy` is on, and the open and last
/// operations, as `server.status` shows them.
async fn rollout(pool: &PgPool) -> Result<Value, Failure> {
    let (settings, _) = aq_role_settings::supervisor_limits(pool)
        .await
        .map_err(|_| Failure::App(AppError::Internal))?;
    let deployed = deployed_commit(pool).await.map_err(db)?;
    let open = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM server_operations WHERE state='requested'"
    ))
    .fetch_optional(pool)
    .await
    .map_err(db)?;
    let last = sqlx::query(&format!("SELECT {COLUMNS} FROM server_operations WHERE state<>'refused' ORDER BY requested_at_ms DESC, operation_id LIMIT 1"))
        .fetch_optional(pool)
        .await
        .map_err(db)?;
    Ok(json!({
        "deployed_commit": deployed,
        "deploy_enabled": settings.server_deploy_enabled == 1,
        "open_operation": open.as_ref().map(|row| brief(&view(row))),
        "last_operation": last.as_ref().map(|row| brief(&view(row))),
    }))
}

/// What, besides the checks, stands against recommending a deploy of `commit` now.
fn blockers(rollout: &Value, commit: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    if !rollout["open_operation"].is_null() {
        out.push("operation_in_progress");
    }
    if rollout["deployed_commit"] == commit {
        out.push("already_deployed");
    }
    let last = &rollout["last_operation"];
    if last["kind"] == "deploy"
        && last["commit"] == commit
        && matches!(last["state"].as_str(), Some("failed" | "rolled_back"))
    {
        out.push("last_deploy_of_commit_failed");
    }
    if rollout["deploy_enabled"] != true {
        out.push("deploy_disabled");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deploy_is_recommended_only_with_no_rollout_in_flight() {
        let commit = "a".repeat(40);
        let idle = json!({"deployed_commit": "b".repeat(40), "deploy_enabled": true, "open_operation": null, "last_operation": null});
        assert!(blockers(&idle, &commit).is_empty());
        let mut busy = idle.clone();
        busy["open_operation"] =
            json!({"kind": "deploy", "commit": "c".repeat(40), "state": "requested"});
        assert_eq!(blockers(&busy, &commit), ["operation_in_progress"]);
        let mut current = idle.clone();
        current["deployed_commit"] = json!(commit);
        assert_eq!(blockers(&current, &commit), ["already_deployed"]);
        let mut failed = idle.clone();
        failed["last_operation"] =
            json!({"kind": "deploy", "commit": commit, "state": "rolled_back"});
        assert_eq!(blockers(&failed, &commit), ["last_deploy_of_commit_failed"]);
        let mut off = idle;
        off["deploy_enabled"] = json!(false);
        assert_eq!(blockers(&off, &commit), ["deploy_disabled"]);
    }
}
