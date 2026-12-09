//! Session inspection uses the immutable attempt launch, never a caller's project hint.
use axum::{
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use uuid::Uuid;

fn target<'a>(method: &Method, path: &'a str) -> Option<(&'a str, bool)> {
    if method != Method::GET {
        return None;
    }
    match path.split('/').collect::<Vec<_>>().as_slice() {
        [
            "",
            "api",
            "observations",
            "sessions",
            id,
            "events" | "usage",
        ] => Some((id, false)),
        ["", "api", "v1", "sessions", id, "operations"] => Some((id, true)),
        _ => None,
    }
}

pub(super) async fn authorize(
    pool: &sqlx::PgPool,
    project: Uuid,
    method: &Method,
    path: &str,
) -> Result<bool, Response> {
    let Some((id, session)) = target(method, path) else {
        return Ok(false);
    };
    let error = |status, message| crate::read::Refused(status, message).into_response();
    let id: Uuid = id
        .parse()
        .map_err(|_| error(StatusCode::BAD_REQUEST, "Invalid session or attempt ID"))?;
    // Source observations retain project identity for older specs without lifecycle data.
    // Every row matching a session must belong to this project; ambiguity fails closed.
    let projects: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT COALESCE(l.execution_spec#>>'{lifecycle,project_id}',o.project_id::text)
         FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
         JOIN admission_source_observations o ON o.observation_id=l.source_observation_id
         WHERE (NOT $2 AND a.attempt_id=$1) OR ($2 AND a.session_id=$1)",
    )
    .bind(id)
    .bind(session)
    .fetch_all(pool)
    .await
    .map_err(|e| crate::read::Refused::from(aq_manual_sessions::Error::from(e)).into_response())?;
    if projects.is_empty() {
        return Err(error(StatusCode::NOT_FOUND, "Session or attempt not found"));
    }
    let own = project.to_string();
    if projects.iter().all(|p| p.as_deref() == Some(own.as_str())) {
        Ok(true)
    } else {
        Err(error(
            StatusCode::FORBIDDEN,
            "Project supervisor cannot read another project's session",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_session_inspection_reads_resolve_launch_scope() {
        for (path, session) in [
            ("/api/observations/sessions/id/events", false),
            ("/api/observations/sessions/id/usage", false),
            ("/api/v1/sessions/id/operations", true),
        ] {
            assert_eq!(target(&Method::GET, path), Some(("id", session)));
            assert_eq!(target(&Method::POST, path), None);
            assert_eq!(target(&Method::GET, &format!("{path}/extra")), None);
        }
        assert_eq!(target(&Method::GET, "/api/manual-agents/id"), None);
        assert_eq!(target(&Method::GET, "/api/v1/swarm"), None);
    }

    #[tokio::test]
    async fn owner_bridge_distinguishes_manual_mutations_from_swarm_scope_refusals() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .unwrap();
        for (method, path, code) in [
            (Method::GET, "/api/v1/swarm", "supervisor_refused"),
            (
                Method::POST,
                "/api/manual-agents/id/stop",
                "manual_session_refused",
            ),
            (
                Method::POST,
                "/api/execution/attempts/id/unknown",
                "supervisor_refused",
            ),
            (
                Method::GET,
                "/api/manual-agents-other",
                "supervisor_refused",
            ),
        ] {
            let mut uri = path.parse().unwrap();
            let response = super::super::project_body(
                &pool,
                Uuid::from_u128(1),
                (&method, &mut uri),
                axum::body::Body::empty(),
            )
            .await
            .unwrap_err();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let out: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(out["error"], code, "{path}: {out}");
        }
    }
}
