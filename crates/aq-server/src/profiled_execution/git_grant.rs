//! Spec 0016 §5.2: the offer's git grant and the
//! worker route `/v1/git/<repository>/…` to central aq-git, behind the node
//! credential and the `AQ-Attempt` header. See `aq_delivery::git_grant`.
use crate::{AppState, error::AppError, profiled_execution::source::Observation};
use aq_delivery::{
    commands::SocketGit,
    git_grant::{GitGrant, Lookup, Refusal},
};
use axum::extract::{Path, Request, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use uuid::Uuid;

pub(crate) mod history;
pub(crate) mod workspaces;

fn socket(state: &AppState) -> Option<&std::path::Path> {
    state.config.delivery.as_ref()?.git_http_socket.as_deref()
}
/// Freeze the grant of an enrolled offer before publishing the attempt.
pub(super) async fn offer(
    state: &AppState,
    source: &Observation,
    task: Uuid,
) -> Result<GitGrant, AppError> {
    let (Some(_), Some(retention)) = (socket(state), state.source_retention.as_ref()) else {
        return Err(AppError::Maintenance(
            "enrolled git endpoint unavailable".into(),
        ));
    };
    let git = SocketGit::new(&retention.config.git_socket);
    if let Some(grant) = crate::playbooks::host_adapters::delivery_repairs::grant(
        state,
        &source.admission,
        task,
        &git,
    )
    .await?
    {
        return Ok(grant);
    }
    let grant =
        aq_delivery::git_grant::offer(&state.store.pool, &git, &source.admission, task).await;
    grant.map_err(|error| {
        tracing::warn!(%task, code = %error.code, "git grant not issued");
        AppError::Conflict("git grant unavailable".into())
    })
}
/// Spec 0016 §5.1: a new result report's pushed ref is the attempt's task ref
/// at its reported head; recorded for the report before the report itself.
pub(super) async fn confirm(
    state: &AppState,
    node: Uuid,
    report: &aq_admission::transport::ResultReport,
    headers: &axum::http::HeaderMap,
) -> Result<(), AppError> {
    use aq_delivery::git_grant::{PushedRefusal, confirm_headers};
    let retention = state.source_retention.as_ref();
    let socket = retention.map(|r| &r.config.git_socket);
    let git = SocketGit::new(socket.cloned().unwrap_or_default());
    match confirm_headers(&state.store.pool, &git, node, report, headers).await {
        Ok(()) => Ok(()),
        Err(PushedRefusal::BadRequest(why)) => Err(AppError::BadRequest(why.into())),
        Err(PushedRefusal::Refused(why)) => Err(AppError::Conflict(why.into())),
        // Not server maintenance: the typed cause is the response code and the
        // logged upload refusal reason. The stopped-attempt settlement bounds
        // the wait (`stopped_settlement::SOURCE_VERIFY_LIMIT_MS`).
        Err(refusal @ PushedRefusal::Unavailable) => Err(AppError::Unavailable {
            cause: refusal.cause(),
            message: "aq-git did not answer for the pushed task ref; resend the same report".into(),
        }),
        Err(refusal @ PushedRefusal::GitRefused) => Err(AppError::Unavailable {
            cause: refusal.cause(),
            message: "aq-git refused to show the pushed task ref under the attempt's repository binding; resend the same report".into(),
        }),
    }
}
pub fn routes(state: AppState) -> axum::Router<AppState> {
    let operations = state
        .source_retention
        .as_ref()
        .map(|r| &*r.config.git_socket);
    let (pool, clock) = (&state.store.pool, &state.clock);
    let routes = aq_supervisor_control::git_routes(pool, clock, socket(&state), operations);
    let routes = routes.route("/v1/git/{repository}/{*path}", any(proxy));
    let routes = routes.route("/v1/git/grants/{attempt}", get(grant));
    routes.merge(workspaces::routes()).with_state(state)
}
/// Discovery returns the frozen grant to its node even on replay. Smart HTTP
/// separately requires a live grant.
async fn grant(
    State(state): State<AppState>,
    Path(attempt): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<serde_json::Value>, AppError> {
    let node = crate::worker_api::authenticate_context(&state, &headers).await?;
    workspaces::extensions::verify_attempt(&state, attempt, &node).await?;
    match aq_delivery::git_grant::lookup(&state.store.pool, attempt, node.id()).await {
        Ok(Lookup::Granted(grant)) => {
            let mut body = serde_json::to_value(grant).map_err(|_| AppError::Internal)?;
            // Old workers reject unknown fields. Only negotiate the extension on Home.
            if headers.get("aq-git-history").is_some_and(|v| v == "1") {
                let history = aq_delivery::git_grant::history::frozen(&state.store.pool, attempt)
                    .await
                    .map_err(|_| AppError::Maintenance("Git history unavailable".into()))?;
                body["allow_merge"] = serde_json::json!(history.allow_merge);
                body["optional_history"] = serde_json::json!(history.optional_history);
                body["branches"] = serde_json::json!(history.branches);
            }
            Ok(axum::Json(body))
        }
        Ok(Lookup::Absent) => Err(AppError::NotFound("no git grant".into())),
        Ok(Lookup::WrongNode) => Err(AppError::Forbidden("git grant node mismatch".into())),
        Err(_) => Err(AppError::Maintenance("git grants unavailable".into())),
    }
}
async fn proxy(
    State(state): State<AppState>,
    Path((repository, path)): Path<(Uuid, String)>,
    request: Request,
) -> Result<Response, AppError> {
    let node = crate::worker_api::authenticate_context(&state, request.headers()).await?;
    let socket = socket(&state).ok_or_else(|| AppError::NotFound("no git endpoint".into()))?;
    if request
        .headers()
        .contains_key(crate::repository_seeds::SEED_HEADER)
    {
        return seed_fetch(&state, socket, node.id(), (repository, &path), request).await;
    }
    let (pool, route) = (&state.store.pool, (repository, path.as_str()));
    #[cfg(not(feature = "project_environments"))]
    use aq_delivery::git_grant::serve;
    #[cfg(feature = "project_environments")]
    use aq_environments::git::serve;
    serve(pool, socket, node.id(), route, request)
        .await
        .map(|response| response.map(axum::body::Body::new).into_response())
        .map_err(refusal)
}

/// A node's background seed fetch: `AQ-Node-Seed: <repository_id>` and no
/// attempt. Only a fetch, and only of a repository the seed reply lists for
/// this node; forwarded under the fixed read grant.
async fn seed_fetch(
    state: &AppState,
    socket: &std::path::Path,
    node: Uuid,
    (repository, path): (Uuid, &str),
    request: Request,
) -> Result<Response, AppError> {
    use crate::repository_seeds::{SEED_HEADER, entitled};
    let headers = request.headers();
    if headers.contains_key(aq_delivery::git_grant::ATTEMPT_HEADER)
        || headers.contains_key("aq-environment-job")
    {
        return Err(AppError::BadRequest(
            "a seed fetch names no attempt or environment job".into(),
        ));
    }
    let named = (headers.get(SEED_HEADER))
        .and_then(|v| Uuid::try_parse(v.to_str().ok()?).ok())
        .ok_or_else(|| {
            AppError::BadRequest("the AQ-Node-Seed header must name the repository".into())
        })?;
    if named != repository {
        return Err(AppError::Forbidden(
            "the seed names another repository".into(),
        ));
    }
    let query = request.uri().query();
    if aq_delivery::git_grant::route(request.method(), path, query).map_err(refusal)?
        || query == Some("service=git-receive-pack")
    {
        return Err(AppError::Forbidden("a seed may only fetch".into()));
    }
    if !entitled(state, node, repository).await? {
        return Err(AppError::Forbidden(
            "repository not seeded for this node".into(),
        ));
    }
    aq_delivery::git_grant::serve_read(&state.store.pool, socket, repository, path, request)
        .await
        .map(|response| response.map(axum::body::Body::new).into_response())
        .map_err(refusal)
}

fn refusal(error: Refusal) -> AppError {
    match error {
        Refusal::NotFound => AppError::NotFound("not a git route".into()),
        Refusal::Forbidden(why) => AppError::Forbidden(why.into()),
        Refusal::StaleLease => AppError::Conflict("the task ref is not at the lease".into()),
        Refusal::TooLarge => AppError::PayloadTooLarge("push exceeds max_push_bytes".into()),
        Refusal::BadRequest(why) => AppError::BadRequest(why.into()),
        Refusal::Unavailable => AppError::Maintenance("git endpoint unavailable".into()),
    }
}
