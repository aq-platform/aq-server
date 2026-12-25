use super::*;
use crate::model::{Artifact, Operation};

pub(super) async fn artifact(
    pool: &PgPool,
    id: &str,
    compile: Option<i64>,
) -> Result<Option<Artifact>> {
    let value: Option<Value> = sqlx::query_scalar(
        "SELECT artifact FROM playbook_authoring_runs WHERE source_id=$1
         AND (($2::bigint IS NULL AND active) OR id=$2) AND artifact IS NOT NULL ORDER BY id DESC LIMIT 1",
    ).bind(id).bind(compile).fetch_optional(pool).await?;
    value
        .map(|v| serde_json::from_value(v).map_err(|_| Error::Corrupt))
        .transpose()
}

pub(super) async fn called_by(pool: &PgPool, id: &str, access: Access) -> Result<Value> {
    let binding: String = sqlx::query_scalar("SELECT binding FROM playbook_sources WHERE id=$1")
        .bind(id)
        .fetch_one(pool)
        .await?;
    let rows: Vec<(String, String, Value)> = sqlx::query_as(
        "SELECT s.id,COALESCE(s.name,s.id),r.artifact FROM playbook_sources s
         JOIN playbook_authoring_runs r ON r.source_id=s.id AND r.active WHERE s.deleted_at_ms IS NULL AND (NOT $1 OR s.project_id IS NOT DISTINCT FROM $2::uuid) ORDER BY s.id",
    ).bind(access.0.is_some()).bind(access.project()).fetch_all(pool).await?;
    let mut callers = Vec::new();
    for (id, name, value) in rows {
        let a: Artifact = serde_json::from_value(value).map_err(|_| Error::Corrupt)?;
        for (step, op) in &a.content.playbook.steps {
            if let Operation::Call { dependency, .. } = &op.op
                && a.content
                    .dependencies
                    .get(dependency)
                    .is_some_and(|d| d.binding == binding)
            {
                callers.push(json!({"playbook_id": id, "playbook_name": name, "step_id": step}));
            }
        }
    }
    Ok(json!(callers))
}

pub(super) async fn list<S: Server, O, E: From<Error>>(
    State(s): State<S>,
    _: O,
    _: Access,
    Path(id): Path<String>,
) -> std::result::Result<Json<Value>, E> {
    parent(s.as_ref(), &id).await?;
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id',id::text,'status',CASE status WHEN 'question' THEN 'needs_answer'
          WHEN 'superseded' THEN 'failed' ELSE status END,
         'created_at_ms',created_at_ms,'finished_at_ms',finished_at_ms,
         'by',COALESCE(started_by,jsonb_build_object('kind','agent','name','Earlier compile')),
         'edited_by',(SELECT e.edited_by FROM playbook_library_edits e WHERE e.source_id=r.source_id AND e.revision=r.source_revision), 'artifact',artifact_digest,
         'active',active,'abilities_changed',COALESCE(comparison->>'change'='abilities',false),
         'message',COALESCE(refusal,question->>'question',unable->>'reason',
          (SELECT count(*) || ' earlier example situation(s) could not run against the new playbook and were retired at the owner''s answer.'
           FROM playbook_authoring_runs m, jsonb_array_elements(m.comparison#>'{cases,retired}')
           WHERE m.id=r.id OR m.parent_run_id=r.id HAVING count(*)>0)),
         'differences',differences)
         FROM playbook_authoring_runs r WHERE source_id=$1 AND parent_run_id IS NULL ORDER BY created_at_ms DESC,id DESC",
    ).bind(id).fetch_all(s.as_ref()).await.map_err(Error::from)?;
    Ok(Json(json!({"items": rows})))
}

pub(super) async fn description<S: Server, O, E: From<Error>>(
    State(s): State<S>,
    _: O,
    _: Access,
    Path((id, cid)): Path<(String, i64)>,
) -> std::result::Result<Json<Value>, E> {
    parent(s.as_ref(), &id).await?;
    let markdown: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(markdown,description,'') FROM playbook_authoring_runs WHERE source_id=$1 AND id=$2 AND parent_run_id IS NULL",
    ).bind(id).bind(cid).fetch_optional(s.as_ref()).await.map_err(Error::from)?;
    let markdown = markdown.ok_or_else(|| Error::NotFound("There is no such compile".into()))?;
    Ok(Json(json!({"markdown": markdown})))
}

#[derive(Deserialize)]
pub(super) struct GraphQuery {
    compile: Option<i64>,
}

pub(super) async fn graph<S: Server, O, E: From<Error>>(
    State(s): State<S>,
    _: O,
    access: Access,
    Path(id): Path<String>,
    Query(query): Query<GraphQuery>,
    axum::Extension(cache): axum::Extension<GraphCache>,
) -> std::result::Result<Response, E> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM playbook_sources WHERE id=$1 AND deleted_at_ms IS NULL)",
    )
    .bind(&id)
    .fetch_one(s.as_ref())
    .await
    .map_err(Error::from)?;
    if !exists {
        return Err(Error::NotFound(format!("There is no playbook {id}")).into());
    }
    let bytes = cache.graph(s.as_ref(), &id, query.compile, access).await?;
    Ok((
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        bytes,
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Answer {
    answer: Choice,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Choice {
    Keep,
    Intended,
}

pub(super) async fn answer<S: Server, O, E: From<Error>>(
    State(s): State<S>,
    _: O,
    _: Access,
    Path((id, cid)): Path<(String, i64)>,
    Json(body): Json<Answer>,
) -> std::result::Result<StatusCode, E> {
    parent(s.as_ref(), &id).await?;
    crate::complete::answer_compile(&s, &id, cid, matches!(body.answer, Choice::Intended)).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn restore<S: Server, O: Into<Uuid>, E: From<Error>>(
    State(s): State<S>,
    owner: O,
    guard: Option<axum::Extension<crate::complete::Admission>>,
    access: Access,
    Path((id, cid)): Path<(String, i64)>,
) -> std::result::Result<StatusCode, E> {
    parent(s.as_ref(), &id).await?;
    let by = access.by(s.as_ref(), owner.into()).await?;
    crate::complete::restore_by(&s, &id, cid, by, guard.map(|g| g.0)).await?;
    Ok(StatusCode::NO_CONTENT)
}
