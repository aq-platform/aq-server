//! What the owner is shown about a source (spec 0013 §4.4): the playbook in
//! effect with its cases, whether a rollback is offered, and the latest run.
//! Text here is for the owner: sentences, never step ids or digests.
use crate::{Result, SourceRecord, complete::rollback_target, store};
use serde_json::{Value, json};
use sqlx::{PgPool, Row, types::Json};

fn column<T>(row: &sqlx::postgres::PgRow, name: &str) -> Result<Option<T>>
where
    T: for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
{
    Ok(row.try_get::<Option<T>, _>(name)?)
}

fn json_column(row: &sqlx::postgres::PgRow, name: &str) -> Result<Value> {
    Ok(column::<Json<Value>>(row, name)?.map_or(Value::Null, |v| v.0))
}

async fn active(pool: &PgPool, source: &str) -> Result<(Value, Value)> {
    let row = sqlx::query(
        "SELECT artifact_digest,comparison,cases,activated_at_ms,finished_at_ms,
                (SELECT COALESCE(jsonb_agg(jsonb_build_object(
                    'name', s.child_name, 'binding', s.binding, 'purpose', s.purpose,
                    'artifact', r.artifact_digest, 'cases', COALESCE(r.cases, '[]'::jsonb),
                    'step_count', (SELECT count(*) FROM jsonb_object_keys(r.artifact#>'{content,playbook,steps}'))
                ) ORDER BY s.child_name), '[]'::jsonb)
                 FROM playbook_authoring_runs r JOIN playbook_sources s ON r.source_id=s.id
                 WHERE r.parent_run_id=a.id AND r.active AND s.deleted_at_ms IS NULL) AS children
         FROM playbook_authoring_runs a WHERE source_id=$1 AND status='saved' AND active",
    )
    .bind(source)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok((Value::Null, json!([])));
    };
    let since = column::<i64>(&row, "activated_at_ms")?.or(column(&row, "finished_at_ms")?);
    let previous = rollback_target(pool, source, false).await?;
    let cases = match json_column(&row, "cases")? {
        Value::Array(cases) => Value::Array(cases),
        _ => json!([]),
    };
    let active = json!({
        "artifact": column::<String>(&row, "artifact_digest")?,
        "since_ms": since.unwrap_or(0).max(0),
        "comparison": json_column(&row, "comparison")?,
        "can_rollback": previous.is_some(),
        "previous": previous.map(|(_, _, since)| json!({"since_ms": since.unwrap_or(0).max(0)})),
        "cases": cases,
    });
    Ok((active, json_column(&row, "children")?))
}

async fn latest(pool: &PgPool, source: &str, now_ms: i64) -> Result<Value> {
    let columns = "id,status,question,unable,refusal,internal_task_id,created_at_ms,finished_at_ms";
    let columns = format!("{columns},refusal_code");
    let row = sqlx::query(&format!(
        "SELECT {columns} FROM playbook_authoring_runs WHERE source_id=$1 ORDER BY id DESC LIMIT 1",
    ))
    .bind(source)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(Value::Null);
    };
    let created: i64 = row.try_get("created_at_ms")?;
    let finished = column::<i64>(&row, "finished_at_ms")?;
    let latest = json!({
        "run": row.try_get::<i64, _>("id")?.to_string(),
        "status": row.try_get::<String, _>("status")?,
        "question": json_column(&row, "question")?,
        "unable": json_column(&row, "unable")?,
        "refusal": column::<String>(&row, "refusal")?,
        "internal_task_id": column::<uuid::Uuid>(&row, "internal_task_id")?,
        "created_at_ms": created.max(0),
        "finished_at_ms": finished,
        "elapsed_ms": (finished.unwrap_or(now_ms) - created).max(0),
    });
    if let Some(code) = column::<String>(&row, "refusal_code")? {
        let mut latest = latest;
        latest["refusal_code"] = json!(code);
        return Ok(latest);
    }
    Ok(latest)
}

/// The `SourceView` of one source; `now_ms` is the server clock.
pub async fn view(pool: &PgPool, source: &SourceRecord, now_ms: i64) -> Result<Value> {
    let (active, children) = active(pool, &source.id).await?;
    Ok(json!({
        "id": source.id,
        "kind": source.kind,
        "binding": source.binding,
        "purpose": source.purpose,
        "revision": source.revision,
        "active": active,
        "children": children,
        "owner_tests": crate::owner_tests::list(pool, &source.id).await?,
        "latest": latest(pool, &source.id, now_ms).await?,
    }))
}

/// `{items: [SourceView]}` of every source.
pub async fn list(pool: &PgPool, now_ms: i64) -> Result<Value> {
    let mut items = vec![];
    for source in store::list(pool).await? {
        items.push(view(pool, &source, now_ms).await?);
    }
    Ok(json!({"items": items}))
}
