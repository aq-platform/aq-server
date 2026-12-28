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
//!
//! It also reports the candidate's production feature string (`CARGO_FEATURES`
//! in `server-image.yml` at the commit) against the deployed commit's, and
//! warns `production_features_changed` when they differ: the host release
//! adapter pins that string and fails the deploy's build until the owner
//! updates it. The warning does not change `ready_to_deploy`.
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
    let (app, read) = match GitHubApp::from_config(github) {
        Ok(app) => {
            let read = app.release_checks(&target, &commit).await;
            (Some(app), read)
        }
        Err(error) => (None, Err(error)),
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
    let deployed = rollout["deployed_commit"]
        .as_str()
        .filter(|c| valid_commit(c))
        .map(str::to_owned);
    let features = match &app {
        Some(app) => production_features(app, &target, &commit, deployed.as_deref()).await,
        None => features_report(&commit, deployed.as_deref(), Err("github_unconfigured")),
    };
    let warnings = feature_warnings(&features);
    let mut body = serde_json::to_value(&read).unwrap_or_default();
    body["rollout"] = rollout;
    body["production_features"] = features;
    body["warnings"] = json!(warnings);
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

/// The candidate's and the deployed commit's production feature strings.
/// A failed read is reported in the block, never as a failed release check.
async fn production_features(
    app: &GitHubApp,
    target: &ReleaseTarget,
    commit: &str,
    deployed: Option<&str>,
) -> Value {
    let commits: Vec<&str> = match deployed {
        Some(d) if d != commit => vec![commit, d],
        _ => vec![commit],
    };
    let read = match app.production_features(target, &commits).await {
        Ok(read) => {
            let candidate = read.first().cloned().flatten();
            let current = match deployed {
                Some(d) if d != commit => read.get(1).cloned().flatten(),
                Some(_) => candidate.clone(),
                None => None,
            };
            Ok((candidate, current))
        }
        Err(error) => {
            tracing::warn!(code = error.code(), "production feature read failed");
            Err(error.code())
        }
    };
    features_report(commit, deployed, read)
}

/// The `production_features` block: `changed` is `null` when either string is unknown.
fn features_report(
    commit: &str,
    deployed: Option<&str>,
    read: Result<(Option<String>, Option<String>), &'static str>,
) -> Value {
    let (candidate, current, error) = match read {
        Ok((candidate, current)) => (candidate, current, None),
        Err(code) => (None, None, Some(code)),
    };
    let changed = match (&candidate, &current) {
        (Some(a), Some(b)) => json!(a != b),
        _ => Value::Null,
    };
    let mut out = json!({
        "workflow": aq_delivery::github::release_checks::FEATURES_WORKFLOW,
        "commit": commit,
        "features": candidate,
        "deployed_commit": deployed,
        "deployed_features": current,
        "changed": changed,
    });
    if let Some(code) = error {
        out["error"] = json!(code);
    }
    out
}

/// Advisory notes for the supervisor to relay before `server.deploy`.
fn feature_warnings(features: &Value) -> Vec<&'static str> {
    match features["changed"].as_bool() {
        Some(true) => vec!["production_features_changed"],
        Some(false) => vec![],
        None => vec!["production_features_unknown"],
    }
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
    fn a_changed_production_feature_string_is_a_warning_not_a_blocker() {
        let (commit, deployed) = ("a".repeat(40), "b".repeat(40));
        let read = |c: &str, d: &str| Ok((Some(c.to_owned()), Some(d.to_owned())));
        let changed = features_report(&commit, Some(&deployed), read("x,y", "x,y,z"));
        assert_eq!(changed["features"], "x,y");
        assert_eq!(changed["deployed_features"], "x,y,z");
        assert_eq!(changed["deployed_commit"], deployed.as_str());
        assert_eq!(changed["changed"], true);
        assert_eq!(changed["workflow"], ".github/workflows/server-image.yml");
        assert_eq!(feature_warnings(&changed), ["production_features_changed"]);
        let same = features_report(&commit, Some(&deployed), read("x,y", "x,y"));
        assert_eq!(same["changed"], false);
        assert!(feature_warnings(&same).is_empty());
        for unknown in [
            features_report(&commit, None, Ok((Some("x".into()), None))),
            features_report(&commit, Some(&deployed), Err("github_status")),
        ] {
            assert!(unknown["changed"].is_null());
            assert_eq!(feature_warnings(&unknown), ["production_features_unknown"]);
        }
        let failed = features_report(&commit, Some(&deployed), Err("github_status"));
        assert_eq!(failed["error"], "github_status");
    }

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
