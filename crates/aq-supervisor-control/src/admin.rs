//! Supervisor authority over Intelligence settings and internal runs (spec 0012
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

/// The routing switch, the routing document, the level documents, the
/// source-retention limits and the internal work default and overrides: each
/// at its own path and below it.
const DOCUMENTS: [&str; 5] = [
    "/api/settings/routing",
    "/api/settings/routing-document",
    "/api/settings/intelligence-profiles",
    "/api/settings/internal-work",
    SOURCE_LIMITS,
];
/// The source-retention byte limits: a supervisor that finds the staging cap
/// exhausted can raise it without the owner editing a file.
const SOURCE_LIMITS: &str = "/api/settings/source-retention-limits";
/// Settings a supervisor saves with PUT or removes with DELETE, as the owner
/// does: the routing document, the level documents and the source-retention
/// limits.
const WRITTEN: [&str; 3] = [
    "/api/settings/routing-document",
    "/api/settings/intelligence-profiles",
    SOURCE_LIMITS,
];
/// Internal runs: only below it.
const RUNS: &str = "/api/internal-work/";
/// Playbook sources (spec 0013 §4.4): the list and each source below it. A
/// supervisor may also replace a source's document (PUT) and delete one.
const SOURCES: &str = "/api/playbooks/sources";

fn under(path: &str, document: &str) -> bool {
    path.strip_prefix(document)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn forwarded(path: &str) -> bool {
    path.starts_with(RUNS)
        || under(path, SOURCES)
        || DOCUMENTS.iter().any(|document| under(path, document))
}

/// Any other path is 404 before authentication or the inner handler.
/// Global settings and playbook-source writes require a global supervisor.
pub async fn gate(State(auth): State<Auth>, mut request: Request, next: Next) -> Response {
    if !forwarded(request.uri().path()) {
        return Error(StatusCode::NOT_FOUND, "no such route").into_response();
    }
    let allowed = match *request.method() {
        Method::GET | Method::HEAD | Method::POST => true,
        Method::PUT | Method::DELETE => {
            let path = request.uri().path();
            under(path, SOURCES) || WRITTEN.iter().any(|document| under(path, document))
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
    if permit.project.is_some()
        && (DOCUMENTS.iter().any(|document| under(path, document))
            || (under(path, SOURCES) && !matches!(*request.method(), Method::GET | Method::HEAD)))
    {
        return Error(StatusCode::FORBIDDEN, "Global supervisor required").into_response();
    }
    request.extensions_mut().insert(permit.owner);
    request.extensions_mut().insert(permit.supervisor);
    let response = next.run(request).await;
    // Held through the handler, as for reads: the credential stays live for the write.
    drop(permit.guard);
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
