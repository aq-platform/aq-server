//! Supervisor authority over playbook sources and internal runs (spec 0012
//! §8). A bearer with the `settings` scope reaches the existing owner handlers
//! as its approving owner, as the read nest does. The bearer is the authority,
//! so the nest has no CSRF header; it is mounted only on the machine listener.
use crate::read::{Auth, Clock, bearer};
use aq_manual_sessions::Error;
use axum::{
    extract::{Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};

/// Internal runs: only below it.
const RUNS: &str = "/api/internal-work/";
/// Playbook sources (spec 0013 §4.4): the list and each source below it. A
/// supervisor may also replace a source's document (PUT) and delete one.
const SOURCES: &str = "/api/playbooks/sources";

fn under(path: &str, document: &str) -> bool {
    path.strip_prefix(document)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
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

fn forwarded(path: &str) -> bool {
    path.starts_with(RUNS) || under(path, SOURCES) || library(path)
}

/// Any other path is 404 before authentication or the inner handler.
/// Playbook-source writes require a global supervisor.
pub async fn gate(State(auth): State<Auth>, mut request: Request, next: Next) -> Response {
    if !forwarded(request.uri().path()) {
        return Error(StatusCode::NOT_FOUND, "no such route").into_response();
    }
    let allowed = match *request.method() {
        Method::GET | Method::HEAD | Method::POST => true,
        Method::PUT | Method::DELETE => {
            under(request.uri().path(), SOURCES) || library(request.uri().path())
        }
        _ => false,
    };
    if !allowed {
        return Error(
            StatusCode::FORBIDDEN,
            "Supervisor admin endpoint does not accept this method here",
        )
        .into_response();
    }
    let permit = match auth(request.headers().clone()).await {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    let path = request.uri().path();
    if (permit.project.is_some() || cfg!(feature = "scoped_playbooks"))
        && under(path, SOURCES)
        && !matches!(*request.method(), Method::GET | Method::HEAD)
    {
        let reason = if cfg!(feature = "scoped_playbooks") {
            "Use the scoped playbook library"
        } else {
            "Global supervisor required"
        };
        return Error(StatusCode::FORBIDDEN, reason).into_response();
    }
    request.extensions_mut().insert(permit.owner);
    request.extensions_mut().insert(permit.supervisor);
    let guard = std::sync::Arc::new(permit.guard);
    if cfg!(feature = "scoped_playbooks") && library(request.uri().path()) {
        request.extensions_mut().insert(guard.clone());
    }
    let response = next.run(request).await;
    // Held through the handler, as for reads: the credential stays live for the write.
    drop(guard);
    response
}

/// Mounts `routes` at `/v1/supervisor/admin` behind [`gate`].
pub fn routes<S: Clone + Send + Sync + 'static>(
    routes: axum::Router<S>,
    pool: sqlx::PgPool,
    clock: Clock,
) -> axum::Router<S> {
    let auth = bearer(pool, clock, "settings");
    axum::Router::new().nest(
        "/v1/supervisor/admin",
        routes.layer(axum::middleware::from_fn_with_state(auth, gate)),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn scoped_library_routes_do_not_open_other_admin_paths() {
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
                super::forwarded(&format!("/api/playbooks/library{suffix}")),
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
            assert!(!super::forwarded(path), "{path}");
        }
    }
}
