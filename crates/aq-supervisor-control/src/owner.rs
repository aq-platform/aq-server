//! The owner bridge: a supervisor bearer with the `owner` scope reaches the
//! live owner app in process, as the owner who approved the supervisor.
use crate::read::{Clock, OWN_WORKSPACE, ReadOwner, bearer};
use axum::{
    body::Body,
    extract::{ConnectInfo, Request},
    http::{HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::Value;
use std::net::SocketAddr;
use tower::ServiceExt;

tokio::task_local! {
    /// The approving owner while a bridged request runs. Owner checks that
    /// see only headers (manual agents, supervisor controls) read it.
    pub static DELEGATED_OWNER: ReadOwner;
    static OWNER_CREDENTIAL_DIGEST: String;
}

/// Recheck the precise supervisor lease inside a handler's final write
/// transaction after the bridge dropped the admission locks for I/O.
pub async fn fence(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    at_ms: u64,
) -> Result<Option<ReadOwner>, aq_manual_sessions::Error> {
    let Some(admitted) = crate::read::acting_supervisor() else {
        return Ok(None);
    };
    let revoked =
        || aq_manual_sessions::Error(StatusCode::UNAUTHORIZED, "Supervisor owner lease changed");
    let digest = OWNER_CREDENTIAL_DIGEST
        .try_with(Clone::clone)
        .map_err(|_| revoked())?;
    let current = crate::session::authenticate_digest(tx, &digest, "owner", at_ms)
        .await?
        .ok_or_else(revoked)?;
    if current.actor_id != admitted.actor_id || current.project_id != admitted.project_id {
        return Err(revoked());
    }
    crate::read::owner(tx, current.actor_id).await.map(Some)
}

mod activity;
mod attempts;
mod questions;
mod results;
mod sessions;

pub const PREFIX: &str = "/v1/supervisor/owner";

fn owner_uri(uri: &Uri) -> Option<Uri> {
    uri.path_and_query()
        .map_or("", |p| p.as_str())
        .strip_prefix(PREFIX)
        .unwrap_or_default()
        .parse()
        .ok()
}

async fn action_payload(
    method: &Method,
    uri: &Uri,
    body: Body,
) -> Result<(Option<Value>, Body), StatusCode> {
    if method != Method::POST || uri.path() != "/api/v1/actions" {
        return Ok((None, body));
    }
    // Any body read failure, including the size bound, receives the same response.
    let bytes = axum::body::to_bytes(body, 65536)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let value = serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok((Some(value), Body::from(bytes)))
}

async fn project_body(
    pool: &sqlx::PgPool,
    project: uuid::Uuid,
    target: (&Method, &mut Uri),
    body: Body,
) -> Result<Body, Response> {
    let (method, uri) = target;
    let (json, body) = action_payload(method, uri, body)
        .await
        .map_err(IntoResponse::into_response)?;
    let refusal = || {
        crate::read::Refused(
            StatusCode::FORBIDDEN,
            "Project supervisor can act only on its own project",
        )
        .into_response()
    };
    // worker.capabilities.refresh acts on a node every project shares.
    if uri.path().starts_with("/api/worker-nodes/") {
        return Err(crate::read::Refused(
            StatusCode::FORBIDDEN,
            "Only the owner or the global supervisor can refresh a worker node's capabilities",
        )
        .into_response());
    }
    if library(uri.path()) {
        // The library reads its scope from the database, never a supplied project id.
        return Ok(body);
    }
    if method == Method::GET
        && matches!(
            uri.path(),
            "/api/playbooks/inspection/admissions"
                | "/api/playbooks/inspection/runs"
                | "/api/human/work/project-durations"
        )
    {
        *uri = crate::read::narrow_uri(uri, project, false).ok_or_else(refusal)?;
        return Ok(body);
    }
    if project_playbook_driver(method, uri.path()) {
        // The handler scopes the answer to the delegated supervisor's project.
        return Ok(body);
    }
    if uri.path() == "/api/manual-agents" || uri.path().starts_with("/api/manual-agents/") {
        return Err(aq_manual_sessions::Error(
            StatusCode::FORBIDDEN,
            "Project supervisors cannot operate hand-started sessions",
        )
        .into_response());
    }
    if sessions::authorize(pool, project, method, uri.path()).await? {
        return Ok(body);
    }
    if questions::authorize(pool, project, method, uri, json.as_ref()).await? {
        return Ok(body);
    }
    if results::authorize(pool, project, method, uri.path(), json.as_ref()).await? {
        return Ok(body);
    }
    if attempts::authorize(pool, project, method, uri.path()).await?
        || attempts::authorize_routes(pool, project, method, uri.path()).await?
        || activity::authorize(pool, project, method, uri.path()).await?
    {
        return Ok(body);
    }
    if !names_only(project, method, uri.path(), json.as_ref()) {
        return Err(refusal());
    }
    // Graph actions require an exclusive workspace. These routes bind their
    // data directly to the project.
    if !reads_own_project(project, method, uri.path())
        && !project_result_delivery(method, uri.path())
        && !workspace_withdrawal(method, uri.path())
    {
        let owned = sqlx::query_scalar::<_, bool>(OWN_WORKSPACE)
            .bind(project)
            .fetch_one(pool)
            .await
            .map_err(|e| {
                crate::read::Refused::from(aq_manual_sessions::Error::from(e)).into_response()
            })?;
        if !owned {
            return Err(refusal());
        }
    }
    Ok(body)
}

/// Library handlers validate the authenticated actor against the stored scope.
/// Only these explicit routes are exposed to a project supervisor.
pub(crate) fn library(path: &str) -> bool {
    if !cfg!(feature = "scoped_playbooks") {
        return false;
    }
    let Some(rest) = path.strip_prefix("/api/playbooks/library") else {
        return false;
    };
    if matches!(rest, "" | "/") {
        return true;
    }
    let Some(item) = rest.strip_prefix('/') else {
        return false;
    };
    let mut parts = item.split('/');
    if parts.next().is_none_or(str::is_empty) {
        return false;
    }
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (None | Some("description" | "graph" | "compiles"), None, None, None) => true,
        (Some("compiles"), Some(run), Some("answer" | "restore" | "description"), None) => {
            !run.is_empty()
        }
        _ => false,
    }
}

/// `playbook.status` and `playbook.driver.recover` (task 95309e37). Their
/// handlers answer a project supervisor for its own project only: the status
/// without the engine's global held events, the recovery of its own
/// project's held results without the engine's global recovery.
fn project_playbook_driver(method: &Method, path: &str) -> bool {
    matches!(
        (method, path),
        (&Method::GET, "/api/playbooks/status") | (&Method::POST, "/api/playbooks/recover")
    )
}

fn workspace_withdrawal(method: &Method, path: &str) -> bool {
    method == Method::POST
        && matches!(
            path.split('/').collect::<Vec<_>>().as_slice(),
            [
                "",
                "api",
                "projects",
                _,
                "tasks",
                _,
                "workspace",
                "withdraw"
            ]
        )
}

fn project_result_delivery(method: &Method, path: &str) -> bool {
    match path.split('/').collect::<Vec<_>>().as_slice() {
        [
            "",
            "api",
            "projects",
            _,
            "results",
            _,
            "revisions",
            _,
            "publication",
            "reconcile" | "redispatch" | "open-pull-request",
        ] => method == Method::POST,
        [
            "",
            "api",
            "projects",
            _,
            "results",
            _,
            "revisions",
            _,
            "delivery",
            "overlap" | "independent",
        ] => matches!(*method, Method::GET | Method::POST),
        _ => false,
    }
}

/// These reads are scoped by a project key in AQ storage. `attempt.activity`
/// selects attempts by their launch's project, as `attempt.cancel` does.
fn reads_own_project(project: uuid::Uuid, method: &Method, path: &str) -> bool {
    if let Some(binding) = path
        .strip_suffix("/admission-capacity")
        .or_else(|| path.strip_suffix("/attempt-activity"))
    {
        return reads_own_binding(project, method, binding);
    }
    reads_own_binding(project, method, path)
}

/// Whether the request is the project's binding read.
pub fn reads_own_binding(project: uuid::Uuid, method: &Method, path: &str) -> bool {
    method == Method::GET
        && matches!(path.split('/').collect::<Vec<_>>()[..],
            ["", "api", "projects", id] if id.parse() == Ok(project))
}

/// The owner who approved `p`, when `p` may act as that owner.
pub async fn approving_owner(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    p: &crate::authority::SupervisorPrincipal,
) -> Option<uuid::Uuid> {
    // The owner journal fallback is for the global supervisor only.
    if p.project_id.is_some() || !p.scopes.iter().any(|s| s == "owner") {
        return None;
    }
    crate::read::owner(tx, p.actor_id)
        .await
        .ok()
        .map(|owner| owner.id)
}

/// Whether the request names at least one project and every project it names
/// is `project`: each segment after `projects` in `path` (no query), and for
/// `POST /api/v1/actions` the body's `payload.project_id` and project subject.
/// Replacing the binding (`project.set`) and any `playbook.*` action are
/// refused: either would reach past the project.
pub fn names_only(project: uuid::Uuid, method: &Method, path: &str, body: Option<&Value>) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    // project.set could repoint the binding at another project's workspace.
    if method == Method::POST && matches!(segments[..], ["", "api", "projects", _]) {
        return false;
    }
    // project.delete is for the owner and the global supervisor only.
    if method == Method::POST && matches!(segments[..], ["", "api", "projects", _, "delete"]) {
        return false;
    }
    // Home source approvals are reserved to the owner and global supervisor.
    if method == Method::POST
        && matches!(
            segments[..],
            [
                "",
                "api",
                "projects",
                _,
                "binding",
                "refs",
                "add" | "remove"
            ]
        )
    {
        return false;
    }
    // An unparsable id still counts as named, so it can only refuse.
    let mut named: Vec<Option<uuid::Uuid>> = segments
        .windows(2)
        .filter(|w| w[0] == "projects")
        .map(|w| w[1].parse().ok())
        .collect();
    let id = |v: Option<&Value>| v.and_then(Value::as_str).and_then(|s| s.parse().ok());
    if let (&Method::POST, "/api/v1/actions", Some(body)) = (method, path, body) {
        // Playbook policy is global even when its namespace is this project.
        let kind = body.get("kind").and_then(Value::as_str).unwrap_or_default();
        if kind.starts_with("playbook.") {
            return false;
        }
        if let Some(p) = body.pointer("/payload/project_id") {
            named.push(id(Some(p)));
        }
        if body.pointer("/subject/type").and_then(Value::as_str) == Some("project") {
            named.push(id(body.pointer("/subject/id")));
        }
    }
    !named.is_empty() && named.iter().all(|n| *n == Some(project))
}

/// Mounts `{PREFIX}/{*rest}` for every method; each request is forwarded to
/// `owner_app` at `/{rest}` with the owner's identity and none of the caller's.
pub fn routes<S: Clone + Send + Sync + 'static>(
    owner_app: axum::Router,
    pool: sqlx::PgPool,
    clock: Clock,
) -> axum::Router<S> {
    let auth = bearer(pool.clone(), clock, "owner");
    let bridge = any(move |request: Request| {
        let (auth, owner_app, pool) = (auth.clone(), owner_app.clone(), pool.clone());
        async move {
            let permit = match auth(request.headers().clone()).await {
                Ok(p) => p,
                Err(e) => return crate::read::Refused::from(e).into_response(),
            };
            let (parts, body) = request.into_parts();
            let mut uri = match owner_uri(&parts.uri) {
                Some(uri) => uri,
                None => return StatusCode::BAD_REQUEST.into_response(),
            };
            // Scoped authoring never writes supervisor credentials. Keep admission
            // fenced through the library transaction, including legacy path aliases.
            let scoped = cfg!(feature = "scoped_playbooks")
                && (uri.path() == "/api/playbooks" || uri.path().starts_with("/api/playbooks/"));
            let guard = scoped.then_some(permit.guard).map(std::sync::Arc::new);
            if scoped
                && (uri.path() == "/api/playbooks/sources"
                    || uri.path().starts_with("/api/playbooks/sources/"))
                && !matches!(parts.method, Method::GET | Method::HEAD)
            {
                return StatusCode::FORBIDDEN.into_response();
            }
            // Result and attempt evidence names no project: storage decides
            // what a project supervisor reads (`result.list`, `attempt.show`).
            let evidence = crate::read::evidence(&parts.method, uri.path());
            let scoped_evidence = evidence.is_some() && permit.project.is_some();
            let body = match (evidence, permit.project) {
                (Some(target), project) => {
                    match crate::read::scope_evidence(&pool, target, &mut uri, project).await {
                        Ok(()) => body,
                        Err(refusal) => return refusal.into_response(),
                    }
                }
                (None, Some(project)) => {
                    match project_body(&pool, project, (&parts.method, &mut uri), body).await {
                        Ok(body) => body,
                        Err(response) => return response,
                    }
                }
                (None, None) => body,
            };
            // A fresh request: the outer router's path params and matched
            // path would otherwise leak into the owner app's routing.
            let mut forwarded = Request::new(body);
            *forwarded.method_mut() = parts.method;
            *forwarded.uri_mut() = uri;
            *forwarded.version_mut() = parts.version;
            *forwarded.headers_mut() = parts.headers;
            let headers = forwarded.headers_mut();
            for name in ["authorization", "cookie", "x-aq-dev-email"] {
                headers.remove(name);
            }
            headers.insert("x-aq-request", HeaderValue::from_static("1"));
            if let Some(peer) = parts.extensions.get::<ConnectInfo<SocketAddr>>() {
                forwarded.extensions_mut().insert(*peer);
            }
            if scoped_evidence {
                forwarded.extensions_mut().insert(crate::read::ProjectScope);
            }
            forwarded.extensions_mut().insert(permit.owner.clone());
            forwarded.extensions_mut().insert(permit.supervisor);
            // A scoped restore retains this fence through owner publication,
            // even if the outer HTTP request is cancelled.
            if let Some(guard) = &guard {
                forwarded.extensions_mut().insert(guard.clone());
            }
            let response: Response = OWNER_CREDENTIAL_DIGEST
                .scope(
                    permit.credential_digest,
                    DELEGATED_OWNER.scope(
                        permit.owner,
                        crate::read::DELEGATED_SUPERVISOR
                            .scope(permit.supervisor, owner_app.oneshot(forwarded)),
                    ),
                )
                .await
                .unwrap_or_else(|never| match never {});
            response
        }
    });
    // A literal path: the route review scans sources for `.route("…"`.
    axum::Router::new().route("/v1/supervisor/owner/{*rest}", bridge)
}

#[cfg(test)]
mod tests {
    use super::{names_only, reads_own_project};
    use axum::http::Method;
    use serde_json::json;
    use uuid::Uuid;

    const P: Uuid = Uuid::from_u128(1);
    const Q: Uuid = Uuid::from_u128(2);

    #[tokio::test]
    async fn playbook_admission_reads_pin_the_supervisors_project() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://localhost/unused")
            .unwrap();
        let path = "/api/playbooks/inspection/admissions";
        for (query, expected) in [
            (
                "?limit=5".to_owned(),
                Some(format!("limit=5&project_id={P}")),
            ),
            (format!("?project_id={P}"), Some(format!("project_id={P}"))),
            (format!("?project_id={Q}"), None),
            (format!("?project_id={P}&project_id={Q}"), None),
            (format!("?project%5Fid={Q}"), None),
        ] {
            let mut uri = format!("{path}{query}").parse().unwrap();
            let result = super::project_body(
                &pool,
                P,
                (&Method::GET, &mut uri),
                axum::body::Body::empty(),
            )
            .await;
            match expected {
                Some(expected) => {
                    assert!(result.is_ok());
                    assert_eq!(uri.query(), Some(expected.as_str()));
                }
                None => assert_eq!(
                    result.unwrap_err().status(),
                    axum::http::StatusCode::FORBIDDEN
                ),
            }
        }
    }

    #[tokio::test]
    async fn project_duration_reads_refuse_queries_outside_the_supervisors_project() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://localhost/unused")
            .unwrap();
        for query in [
            format!("project_id={P}"),
            format!("project_id={Q}"),
            format!("project_id={P}&project_id={Q}"),
            format!("project%5Fid={Q}"),
        ] {
            let mut uri = format!("/api/human/work/project-durations?{query}")
                .parse()
                .unwrap();
            let result = super::project_body(
                &pool,
                P,
                (&Method::GET, &mut uri),
                axum::body::Body::empty(),
            )
            .await;
            if query == format!("project_id={P}") {
                assert!(result.is_ok());
            } else {
                assert_eq!(
                    result.unwrap_err().status(),
                    axum::http::StatusCode::FORBIDDEN
                );
            }
        }
    }

    /// `worker.capabilities.refresh` and its receipt read are for the owner and
    /// the global supervisor: a project supervisor gets a refusal naming them.
    #[tokio::test]
    async fn worker_capability_refresh_refuses_a_project_supervisor_with_its_reason() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://localhost/unused")
            .unwrap();
        for (method, path) in [
            (
                Method::POST,
                "/api/worker-nodes/capabilities/refresh".to_owned(),
            ),
            (
                Method::GET,
                format!("/api/worker-nodes/capabilities/refreshes/{Q}"),
            ),
        ] {
            assert!(!names_only(P, &method, &path, None));
            let mut uri = path.parse().unwrap();
            let refused =
                super::project_body(&pool, P, (&method, &mut uri), axum::body::Body::empty())
                    .await
                    .unwrap_err();
            assert_eq!(refused.status(), axum::http::StatusCode::FORBIDDEN);
            let body = axum::body::to_bytes(refused.into_body(), 4096)
                .await
                .unwrap();
            let text = String::from_utf8(body.to_vec()).unwrap();
            assert!(
                text.contains("Only the owner or the global supervisor can refresh"),
                "{text}"
            );
        }
    }

    #[test]
    fn scoped_library_routes_do_not_open_other_playbook_paths() {
        let enabled = cfg!(feature = "scoped_playbooks");
        for suffix in [
            "",
            "/",
            "/id",
            "/id/description",
            "/id/graph",
            "/id/compiles",
            "/id/compiles/2/answer",
            "/id/compiles/2/restore",
            "/id/compiles/2/description",
        ] {
            assert_eq!(
                super::library(&format!("/api/playbooks/library{suffix}")),
                enabled,
                "{suffix}"
            );
        }
        for path in [
            "/api/playbooks",
            "/api/playbooks/libraryish",
            "/api/playbooks/library/id/other",
            "/api/playbooks/library/id/compiles/2/answer/other",
            "/api/playbooks/inspection",
            "/api/settings",
        ] {
            assert!(!super::library(path), "{path}");
        }
    }

    #[test]
    fn workspace_withdrawal_is_scoped_to_its_home_project() {
        let path = format!("/api/projects/{P}/tasks/{Q}/workspace/withdraw");
        assert!(super::workspace_withdrawal(&Method::POST, &path));
        assert!(!super::workspace_withdrawal(&Method::GET, &path));
        assert!(names_only(P, &Method::POST, &path, None));
        assert!(!names_only(Q, &Method::POST, &path, None));
    }

    #[test]
    fn names_only_accepts_the_own_project_path() {
        let path = format!("/api/human/projects/{P}/tasks");
        assert!(names_only(P, &Method::GET, &path, None));
    }

    /// `pull_request.close` and `.dequeue` are for the owner and the global
    /// supervisor: their path names no project, so a project supervisor is
    /// refused even for a pull request of its own project.
    #[test]
    fn pull_request_interventions_refuse_every_project_supervisor() {
        for path in ["/api/pull-requests/close", "/api/pull-requests/dequeue"] {
            assert!(!names_only(P, &Method::POST, path, None));
            assert!(!reads_own_project(P, &Method::POST, path));
            assert!(!super::project_result_delivery(&Method::POST, path));
        }
    }

    #[test]
    fn project_storage_reads_skip_the_shared_workspace_check() {
        let own = format!("/api/projects/{P}");
        assert!(reads_own_project(P, &Method::GET, &own));
        assert!(reads_own_project(
            P,
            &Method::GET,
            &format!("{own}/admission-capacity")
        ));
        assert!(!reads_own_project(
            Q,
            &Method::GET,
            &format!("{own}/admission-capacity")
        ));
        for suffix in ["admission-capacity", "attempt-activity"] {
            let read = format!("{own}/{suffix}");
            assert!(names_only(P, &Method::GET, &read, None), "{read}");
            assert!(reads_own_project(P, &Method::GET, &read), "{read}");
            let other = format!("/api/projects/{Q}/{suffix}");
            assert!(!names_only(P, &Method::GET, &other, None), "{other}");
            assert!(!reads_own_project(P, &Method::GET, &other), "{other}");
            assert!(!reads_own_project(P, &Method::POST, &read), "{read}");
        }
        assert!(!reads_own_project(P, &Method::POST, &own));
        assert!(!reads_own_project(
            P,
            &Method::GET,
            &format!("/api/projects/{Q}")
        ));
        assert!(!reads_own_project(
            P,
            &Method::GET,
            &format!("{own}/disable")
        ));
        assert!(!reads_own_project(
            P,
            &Method::GET,
            &format!("/api/human/projects/{P}/tasks")
        ));
    }

    #[test]
    fn parser_operations_refuse_project_supervisors() {
        for suffix in [
            "check",
            "upload",
            "release",
            "authorize",
            "rollback",
            "verify-fresh",
        ] {
            let path = format!("/api/intelligence/parsers/{suffix}");
            assert!(!names_only(P, &Method::POST, &path, None));
            assert!(!reads_own_project(P, &Method::POST, &path));
        }
    }

    #[test]
    fn names_only_refuses_another_or_no_project() {
        for path in [
            format!("/api/human/projects/{Q}/tasks"),
            "/api/v1/swarm".into(),
            format!("/api/x/projects/{P}/y/projects/{Q}"),
            "/api/human/projects/not-a-uuid/tasks".into(),
        ] {
            assert!(!names_only(P, &Method::GET, &path, None), "{path}");
        }
    }

    #[test]
    fn project_supervisors_cannot_inspect_nudge_or_restart_supervisors() {
        for target in [P, Q] {
            for (method, tool) in [
                (Method::GET, "inspect"),
                (Method::POST, "nudge"),
                (Method::POST, "restart"),
            ] {
                let path = format!("/api/supervisors/{target}/{tool}");
                assert!(!names_only(P, &method, &path, None), "{method} {path}");
            }
        }
    }

    /// `project.delete` is the owner's and the global supervisor's: a project
    /// supervisor deletes no project, not even its own.
    #[test]
    fn project_supervisors_cannot_delete_a_project() {
        for target in [P, Q] {
            let path = format!("/api/projects/{target}/delete");
            assert!(!names_only(P, &Method::POST, &path, None), "{path}");
        }
        // Its own project's other mutations stay as they were.
        assert!(names_only(
            P,
            &Method::POST,
            &format!("/api/projects/{P}/disable"),
            None
        ));
    }

    #[test]
    fn project_supervisors_cannot_change_home_ref_approvals() {
        for target in [P, Q] {
            for action in ["add", "remove"] {
                let path = format!("/api/projects/{target}/binding/refs/{action}");
                assert!(!names_only(P, &Method::POST, &path, None), "{path}");
            }
        }
    }

    /// `server.restart` and `server.deploy` name no project: only the owner and
    /// the global supervisor reach them.
    #[test]
    fn project_supervisors_cannot_restart_or_deploy_the_server() {
        for path in ["/api/server/restart", "/api/server/deploy"] {
            assert!(!names_only(P, &Method::POST, path, None), "{path}");
        }
        // `server.release_checks` is the global supervisor's read before a deploy.
        let read = format!("/api/server/release-checks/{}", "a".repeat(40));
        assert!(!names_only(P, &Method::GET, &read, None), "{read}");
        // So is `server.logs`: a host log shows every project's work.
        assert!(!names_only(P, &Method::GET, "/api/server/logs", None));
    }

    /// `supervisor.owner_escalate` and its status read name no project, even
    /// when the body names the supervisor's own: only the global supervisor
    /// reaches the owner directly.
    #[test]
    fn project_supervisors_cannot_escalate_to_the_owner_directly() {
        let body = json!({"project_id": P.to_string()});
        assert!(!names_only(
            P,
            &Method::POST,
            "/api/owner-escalations",
            Some(&body)
        ));
        let show = format!("/api/owner-escalations/{Q}/revisions/1");
        assert!(!names_only(P, &Method::GET, &show, None));
    }

    /// `question.ask` for a supervisor names the project in its path, so a
    /// project supervisor asks the owner about its own project only.
    #[test]
    fn project_supervisors_ask_the_owner_only_about_their_own_project() {
        let path = |p| format!("/api/projects/{p}/owner-questions");
        assert!(names_only(P, &Method::POST, &path(P), None));
        assert!(!names_only(P, &Method::POST, &path(Q), None));
        assert!(!names_only(
            P,
            &Method::POST,
            "/api/projects/not-a-uuid/owner-questions",
            None
        ));
    }

    /// `attempt.settle_closed_launch` names its project in the path; the owner handler then
    /// refuses an attempt launched in another project.
    #[test]
    fn closed_launch_settlement_reaches_only_its_own_project() {
        let a = Uuid::from_u128(3);
        let path = |p| format!("/api/execution/projects/{p}/attempts/{a}/closed-launch-settlement");
        assert!(names_only(P, &Method::POST, &path(P), None));
        assert!(!names_only(P, &Method::POST, &path(Q), None));
    }

    #[test]
    fn retained_publication_inspection_and_recovery_stay_in_the_supervisors_project() {
        let result = Uuid::from_u128(3);
        for suffix in [
            "publication",
            "publication/reconcile",
            "publication/redispatch",
            "publication/open-pull-request",
            "integration/check",
            "delivery/ancestry",
            "delivery/merged",
        ] {
            let path = |project| {
                format!(
                    "/api/projects/{project}/results/{result}/revisions/{}/{suffix}",
                    "a".repeat(64)
                )
            };
            let method = if suffix == "publication" {
                Method::GET
            } else {
                Method::POST
            };
            assert!(names_only(P, &method, &path(P), None));
            assert!(!names_only(P, &method, &path(Q), None));
        }
    }

    #[test]
    fn names_only_matches_case_insensitively() {
        let path = format!("/api/human/projects/{}/tasks", P.to_string().to_uppercase());
        assert!(names_only(P, &Method::GET, &path, None));
    }

    #[test]
    fn names_only_reads_action_bodies() {
        let task = Uuid::from_u128(9);
        for (body, expected) in [
            (
                json!({"subject":{"type":"task","id":task},"payload":{"project_id":P}}),
                true,
            ),
            (
                json!({"subject":{"type":"task","id":task},"payload":{"project_id":Q}}),
                false,
            ),
            (
                json!({"subject":{"type":"project","id":P},"payload":{}}),
                true,
            ),
            (
                json!({"subject":{"type":"project","id":P},"payload":{"project_id":Q}}),
                false,
            ),
            (
                json!({"subject":{"type":"task","id":task},"payload":{}}),
                false,
            ),
        ] {
            let named = names_only(P, &Method::POST, "/api/v1/actions", Some(&body));
            assert_eq!(named, expected, "{body}");
        }
    }

    #[test]
    fn names_only_refuses_binding_replacement_and_playbook_actions() {
        let path = format!("/api/projects/{P}");
        assert!(names_only(P, &Method::GET, &path, None));
        assert!(!names_only(P, &Method::POST, &path, None));
        let disable = format!("/api/projects/{P}/disable");
        assert!(names_only(P, &Method::POST, &disable, None));
        for kind in ["playbook.run.start", "playbook.activation.rollback"] {
            let body =
                json!({"kind":kind,"subject":{"type":"project","id":P},"payload":{"project_id":P}});
            assert!(
                !names_only(P, &Method::POST, "/api/v1/actions", Some(&body)),
                "{kind}"
            );
        }
    }

    /// A project supervisor may pause and resume its own project, and no other.
    #[test]
    fn a_project_supervisor_pauses_and_resumes_only_its_own_project() {
        for verb in ["pause", "resume"] {
            let path = |project| format!("/api/projects/{project}/{verb}");
            assert!(names_only(P, &Method::POST, &path(P), None), "{verb}");
            assert!(!names_only(P, &Method::POST, &path(Q), None), "{verb}");
            assert!(!names_only(
                P,
                &Method::POST,
                &format!("/api/projects/{verb}"),
                None
            ));
        }
    }

    #[test]
    fn names_only_ignores_queries() {
        assert!(!names_only(P, &Method::GET, "/api/v1/tasks/overview", None));
    }
}
