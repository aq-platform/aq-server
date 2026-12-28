//! A result comment names its result, not its project: the project is the one
//! the result's pinned revisions were recorded for. Global supervisors and
//! direct owners bypass this gate.
use axum::{
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::Value;
use uuid::Uuid;

fn error(status: StatusCode, message: &'static str) -> Response {
    crate::read::Refused(status, message).into_response()
}

/// Handle only `result.comment`. Every result the request names (its result
/// subject and `payload.result_id`) must belong to `project`.
pub(super) async fn authorize(
    pool: &sqlx::PgPool,
    project: Uuid,
    method: &Method,
    path: &str,
    body: Option<&Value>,
) -> Result<bool, Response> {
    let Some(body) = body.filter(|b| {
        method == Method::POST
            && path == "/api/v1/actions"
            && b.get("kind").and_then(Value::as_str) == Some("result.comment")
    }) else {
        return Ok(false);
    };
    let invalid = || error(StatusCode::BAD_REQUEST, "Invalid result ID");
    if body.pointer("/subject/type").and_then(Value::as_str) != Some("result") {
        return Err(invalid());
    }
    let id = |pointer| {
        body.pointer(pointer)
            .map(|v| v.as_str().and_then(|s| s.parse::<Uuid>().ok()))
    };
    let subject = id("/subject/id").flatten().ok_or_else(invalid)?;
    let mut results = vec![subject];
    if let Some(named) = id("/payload/result_id") {
        results.push(named.ok_or_else(invalid)?);
    }
    for result in results {
        let projects: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT project_id FROM result_revision_pins WHERE result_id=$1 OR report_id=$1",
        )
        .bind(result)
        .fetch_all(pool)
        .await
        .map_err(|e| {
            crate::read::Refused::from(aq_manual_sessions::Error::from(e)).into_response()
        })?;
        match projects[..] {
            [] => return Err(error(StatusCode::NOT_FOUND, "Result not found")),
            [actual] if actual == project => {}
            _ => {
                return Err(error(
                    StatusCode::FORBIDDEN,
                    "Result belongs to another project",
                ));
            }
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn result_gate_handles_only_result_comments_with_a_result_subject() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .unwrap();
        let project = Uuid::from_u128(1);
        for (method, path, body) in [
            (
                Method::POST,
                "/api/v1/actions",
                json!({"kind":"task.activate"}),
            ),
            (
                Method::POST,
                "/api/v1/actions",
                json!({"kind":"result.follow"}),
            ),
            (
                Method::GET,
                "/api/v1/actions",
                json!({"kind":"result.comment"}),
            ),
            (Method::POST, "/api/other", json!({"kind":"result.comment"})),
        ] {
            assert!(
                !authorize(&pool, project, &method, path, Some(&body))
                    .await
                    .unwrap()
            );
        }
        let id = Uuid::from_u128(2);
        for body in [
            json!({"kind":"result.comment"}),
            json!({"kind":"result.comment","subject":{"type":"project","id":project}}),
            json!({"kind":"result.comment","subject":{"type":"result","id":"bad"}}),
            json!({"kind":"result.comment","subject":{"type":"result","id":id},"payload":{"result_id":"bad"}}),
        ] {
            assert_eq!(
                authorize(
                    &pool,
                    project,
                    &Method::POST,
                    "/api/v1/actions",
                    Some(&body)
                )
                .await
                .unwrap_err()
                .status(),
                StatusCode::BAD_REQUEST
            );
        }
    }
}
