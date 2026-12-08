//! `supervisor.activity` names a conversation, whose scope pins its project:
//! a project supervisor reads its own conversation's activity and no other,
//! the global supervisor's included. Global supervisors and direct owners
//! bypass this gate.
use axum::{
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use uuid::Uuid;

/// The conversation an activity read names, if `path` is one.
pub(super) fn target<'a>(method: &Method, path: &'a str) -> Option<&'a str> {
    if method != Method::GET {
        return None;
    }
    match path.split('/').collect::<Vec<_>>()[..] {
        ["", "api", "supervisors", id, "activity"] => Some(id),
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
    let error = |status, message| aq_manual_sessions::Error(status, message).into_response();
    let conversation: Uuid = id
        .parse()
        .map_err(|_| error(StatusCode::BAD_REQUEST, "Invalid conversation ID"))?;
    let scope: Option<Option<Uuid>> = sqlx::query_scalar(
        "SELECT project_id FROM supervisor_conversation_ids WHERE conversation_id=$1",
    )
    .bind(conversation)
    .fetch_optional(pool)
    .await
    .map_err(|e| aq_manual_sessions::Error::from(e).into_response())?;
    match scope {
        Some(Some(actual)) if actual == project => Ok(true),
        Some(_) => Err(error(
            StatusCode::FORBIDDEN,
            "Project supervisor can read only its own project's activity",
        )),
        None => Err(error(StatusCode::NOT_FOUND, "Supervisor not found")),
    }
}

#[cfg(test)]
mod tests {
    use super::target;
    use axum::http::Method;

    #[test]
    fn only_the_activity_read_is_a_target() {
        let id = uuid::Uuid::from_u128(7).to_string();
        let path = format!("/api/supervisors/{id}/activity");
        assert_eq!(target(&Method::GET, &path), Some(id.as_str()));
        assert_eq!(target(&Method::POST, &path), None);
        for other in ["inspect", "nudge", "restart", "control"] {
            assert_eq!(
                target(&Method::GET, &format!("/api/supervisors/{id}/{other}")),
                None
            );
        }
        assert_eq!(
            target(&Method::GET, &format!("/api/supervisors/{id}/activity/x")),
            None
        );
    }
}
