//! Attempt mutations name an attempt, whose launch pins its project. A task's
//! route history (`task.route.history`, `GET /api/tasks/{id}/routes`) names
//! only the task: its attempts' launches pin the project it is read for.
use axum::{
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use uuid::Uuid;

fn target<'a>(method: &Method, path: &'a str) -> Option<&'a str> {
    if method != Method::POST {
        return None;
    }
    match path.split('/').collect::<Vec<_>>()[..] {
        [
            "",
            "api",
            "execution",
            "attempts",
            id,
            "cancel" | "disposition" | "source-loss-disposition" | "external-settlement",
        ] => Some(id),
        _ => None,
    }
}

pub(super) async fn authorize(
    pool: &sqlx::PgPool,
    project: Uuid,
    method: &Method,
    path: &str,
) -> Result<bool, Response> {
    let Some(id) = target(method, path) else {
        return Ok(false);
    };
    let error = |status, message| crate::read::Refused(status, message).into_response();
    let attempt: Uuid = id
        .parse()
        .map_err(|_| error(StatusCode::BAD_REQUEST, "Invalid attempt ID"))?;
    // The launch's spec names its project; its source observation (never null)
    // pins the same project for a launch whose spec does not carry it.
    let actual: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(l.execution_spec#>>'{lifecycle,project_id}',o.project_id::text)
         FROM profiled_launches l JOIN admission_source_observations o ON o.observation_id=l.source_observation_id
         WHERE l.attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(pool)
    .await
    .map_err(|e| crate::read::Refused::from(aq_manual_sessions::Error::from(e)).into_response())?
    .flatten();
    match actual.and_then(|p| p.parse::<Uuid>().ok()) {
        Some(actual) if actual == project => Ok(true),
        Some(_) => Err(error(
            StatusCode::FORBIDDEN,
            "Project supervisor can act only on its own project",
        )),
        None => Err(error(StatusCode::NOT_FOUND, "Attempt not found")),
    }
}

fn routes_target<'a>(method: &Method, path: &'a str) -> Option<&'a str> {
    if method != Method::GET {
        return None;
    }
    match path.split('/').collect::<Vec<_>>()[..] {
        ["", "api", "tasks", id, "routes"] => Some(id),
        _ => None,
    }
}

/// A project supervisor reads the route history of a task its own project
/// launched, retained and stopped attempts included. A task none of whose
/// attempts this project launched is refused with a precise reason.
pub(super) async fn authorize_routes(
    pool: &sqlx::PgPool,
    project: Uuid,
    method: &Method,
    path: &str,
) -> Result<bool, Response> {
    let Some(id) = routes_target(method, path) else {
        return Ok(false);
    };
    let error = |status, message| crate::read::Refused(status, message).into_response();
    let task: Uuid = id
        .parse()
        .map_err(|_| error(StatusCode::BAD_REQUEST, "Invalid task ID"))?;
    let projects: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT DISTINCT COALESCE(l.execution_spec#>>'{lifecycle,project_id}',o.project_id::text)
         FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
         JOIN admission_source_observations o ON o.observation_id=l.source_observation_id
         WHERE a.task_id=$1",
    )
    .bind(task)
    .fetch_all(pool)
    .await
    .map_err(|e| crate::read::Refused::from(aq_manual_sessions::Error::from(e)).into_response())?;
    let own = project.to_string();
    if projects.is_empty() {
        return Err(error(
            StatusCode::FORBIDDEN,
            "Project supervisor reads route history only for a task its project launched",
        ));
    }
    if projects.iter().all(|p| p.as_deref() == Some(own.as_str())) {
        Ok(true)
    } else {
        Err(error(
            StatusCode::FORBIDDEN,
            "Project supervisor can act only on its own project",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_task_route_history_read_uses_launch_scope() {
        assert_eq!(
            routes_target(&Method::GET, "/api/tasks/id/routes"),
            Some("id")
        );
        assert_eq!(routes_target(&Method::POST, "/api/tasks/id/routes"), None);
        for path in [
            "/api/tasks/id",
            "/api/tasks/id/routes/extra",
            "/api/tasks/routes",
        ] {
            assert_eq!(routes_target(&Method::GET, path), None, "{path}");
        }
    }

    #[test]
    fn only_the_registered_attempt_mutations_use_launch_scope() {
        for verb in [
            "cancel",
            "disposition",
            "source-loss-disposition",
            "external-settlement",
        ] {
            let path = format!("/api/execution/attempts/id/{verb}");
            assert_eq!(target(&Method::POST, &path), Some("id"));
            assert_eq!(target(&Method::GET, &path), None);
        }
        for path in [
            "/api/execution/attempts/id/unknown",
            "/api/execution/attempts/id/disposition/extra",
            "/api/supervisors/id/control",
        ] {
            assert_eq!(target(&Method::POST, path), None);
        }
    }
}
