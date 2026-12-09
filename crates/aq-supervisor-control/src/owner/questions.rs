//! Task questions carry their project in the decision row, rather than the URL.
//! There is no separate owner-only question category; all task questions follow
//! this project scope. Global supervisors and direct owners bypass this gate.
use axum::{
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde_json::Value;
use uuid::Uuid;

fn error(status: StatusCode, message: &'static str) -> Response {
    crate::read::Refused(status, message).into_response()
}

/// Handle only the question inbox, detail and answer routes. These use relational
/// project IDs and do not depend on exclusive ownership of a Graph workspace.
pub(super) async fn authorize(
    pool: &sqlx::PgPool,
    project: Uuid,
    method: &Method,
    uri: &mut Uri,
    body: Option<&Value>,
) -> Result<bool, Response> {
    const LIST: &str = "/api/questions/decisions";
    let decision = match (method, uri.path()) {
        (&Method::GET, LIST) => {
            let query = crate::read::narrowed(uri.query(), project, false).ok_or_else(|| {
                error(
                    StatusCode::FORBIDDEN,
                    "Question list must stay within the supervisor's project",
                )
            })?;
            *uri = format!("{LIST}?{query}")
                .parse()
                .map_err(|_| error(StatusCode::BAD_REQUEST, "Invalid question list query"))?;
            return Ok(true);
        }
        (&Method::GET, path) if path.starts_with(&format!("{LIST}/")) => path
            .strip_prefix(&format!("{LIST}/"))
            .and_then(|id| id.parse::<Uuid>().ok()),
        (&Method::POST, "/api/v1/actions")
            if matches!(
                body.and_then(|b| b.get("kind")).and_then(Value::as_str),
                Some("question.answer" | "question.comment_decide")
            ) =>
        {
            body.filter(|b| b.pointer("/subject/type").and_then(Value::as_str) == Some("decision"))
                .and_then(|b| b.pointer("/subject/id"))
                .and_then(Value::as_str)
                .and_then(|id| id.parse().ok())
        }
        _ => return Ok(false),
    }
    .ok_or_else(|| error(StatusCode::BAD_REQUEST, "Invalid question decision ID"))?;
    let actual: Option<Uuid> =
        sqlx::query_scalar("SELECT project_id FROM question_decisions WHERE decision_id=$1")
            .bind(decision)
            .fetch_optional(pool)
            .await
            .map_err(|e| {
                crate::read::Refused::from(aq_manual_sessions::Error::from(e)).into_response()
            })?;
    match actual {
        Some(actual) if actual == project => Ok(true),
        Some(_) => Err(error(
            StatusCode::FORBIDDEN,
            "Question belongs to another project",
        )),
        None => Err(error(StatusCode::NOT_FOUND, "Question decision not found")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn question_lists_are_narrowed_and_cannot_override_project() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .unwrap();
        let project = Uuid::from_u128(1);
        for query in [
            "",
            "?state=closed&limit=2&cursor=opaque",
            "?project_id=00000000-0000-0000-0000-000000000001",
        ] {
            let mut uri = format!("/api/questions/decisions{query}").parse().unwrap();
            assert!(
                authorize(&pool, project, &Method::GET, &mut uri, None)
                    .await
                    .unwrap()
            );
            assert!(
                uri.query()
                    .unwrap()
                    .contains(&format!("project_id={project}"))
            );
            if !query.is_empty() && !query.contains("project_id") {
                assert!(uri.query().unwrap().starts_with(&query[1..]));
            }
        }
        for query in [
            "project_id=00000000-0000-0000-0000-000000000002",
            "project_id=bad",
            "project%5fid=other",
            "project_id=00000000-0000-0000-0000-000000000001&project_id=00000000-0000-0000-0000-000000000002",
        ] {
            let mut uri = format!("/api/questions/decisions?{query}").parse().unwrap();
            assert_eq!(
                authorize(&pool, project, &Method::GET, &mut uri, None)
                    .await
                    .unwrap_err()
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
    }

    #[tokio::test]
    async fn question_gate_handles_only_exact_question_operations() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .unwrap();
        let project = Uuid::from_u128(1);
        let mut uri = "/api/v1/actions".parse().unwrap();
        assert!(
            !authorize(
                &pool,
                project,
                &Method::POST,
                &mut uri,
                Some(&serde_json::json!({"kind":"task.activate"}))
            )
            .await
            .unwrap()
        );
        for body in [
            serde_json::json!({"kind":"question.answer"}),
            serde_json::json!({"kind":"question.answer", "subject":{"type":"project", "id":project}}),
            serde_json::json!({"kind":"question.comment_decide"}),
            serde_json::json!({"kind":"question.comment_decide", "subject":{"type":"project", "id":project}}),
        ] {
            assert_eq!(
                authorize(&pool, project, &Method::POST, &mut uri, Some(&body))
                    .await
                    .unwrap_err()
                    .status(),
                StatusCode::BAD_REQUEST
            );
        }
        let mut uri = "/api/questions/decisions/not-an-id".parse().unwrap();
        assert_eq!(
            authorize(&pool, project, &Method::GET, &mut uri, None)
                .await
                .unwrap_err()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
}
