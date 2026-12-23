//! Additional history is part of the frozen Home offer, never resolved from
//! client-supplied Git arguments or the role/project as it happens to be today.
use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct History {
    pub allow_merge: bool,
    pub optional_history: bool,
    pub branches: BTreeMap<String, Pin>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Pin {
    pub head: String,
    pub retention_handle: Uuid,
}

pub async fn frozen(pool: &PgPool, attempt: Uuid) -> sqlx::Result<History> {
    let value: Option<sqlx::types::Json<History>> = sqlx::query_scalar(
        "SELECT scope->'home_history' FROM task_workspace_offer_fences
         WHERE attempt_id=$1 AND scope ? 'home_history'",
    )
    .bind(attempt)
    .fetch_optional(pool)
    .await?;
    Ok(value.map(|v| v.0).unwrap_or_default())
}

#[derive(Clone)]
pub(super) struct Retained(pub Uuid);

// Called after the live grant check, for this attempt's Home repository only.
pub(super) async fn authorize<B>(
    pool: &PgPool,
    attempt: Uuid,
    request: &mut Request<B>,
) -> Result<(), Refusal> {
    if let Some(value) = request.headers().get("aq-fetch-retained") {
        let handle = value
            .to_str()
            .ok()
            .and_then(|v| Uuid::try_parse(v).ok())
            .ok_or(Refusal::BadRequest("invalid Git retention handle"))?;
        let history = frozen(pool, attempt)
            .await
            .map_err(|_| Refusal::Unavailable)?;
        if !history
            .branches
            .values()
            .any(|pin| pin.retention_handle == handle)
        {
            return Err(Refusal::Forbidden("branch outside attempt grant"));
        }
        request.extensions_mut().insert(Retained(handle));
    }
    Ok(())
}

/// The frozen history alias of a retained result named as verification input.
pub fn result_alias(report: Uuid) -> String {
    format!("requested/results/{report}")
}

/// The frozen history alias of the head of pull request `number`, which a
/// task names as its starting point.
pub fn pull_request_alias(number: u64) -> String {
    format!("requested/pull/{number}")
}

/// The task branch (`refs/heads/aq/<task>`) of the AQ task whose open pull request is `number` in
/// this project's repository, read from AQ's records only. `Ok(None)` when
/// AQ recorded no such pull request; `Err(state)` when the latest recorded
/// one is no longer open.
pub async fn pull_request_branch(
    db: impl sqlx::PgExecutor<'_>,
    source: &SourceAdmission,
    number: u64,
) -> sqlx::Result<Option<Result<String, String>>> {
    let number = i64::try_from(number).unwrap_or(-1);
    let row: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT pr.task_id,pr.state FROM delivery_pull_requests pr
         WHERE pr.number=$1 AND EXISTS (
           SELECT 1 FROM delivery_pushed_results p
           JOIN profiled_launches l ON l.attempt_id=p.attempt_id
           WHERE p.task_ref=$4||pr.task_id::text
             AND l.execution_spec#>>'{lifecycle,project_id}'=$2::uuid::text
             AND l.execution_spec#>>'{source,repository_id}'=$3::uuid::text)
         ORDER BY pr.state='open' DESC,pr.updated_at_ms DESC,pr.task_id LIMIT 1",
    )
    .bind(number)
    .bind(source.project_id)
    .bind(source.repository_id)
    .bind(TASK_BRANCH_PREFIX)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(task, state)| {
        if state == "open" {
            Ok(task_branch(task))
        } else {
            Err(state)
        }
    }))
}

/// Why a named result cannot be pinned from central aq-git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultGap {
    /// No recorded result of this project's repository binding names a head.
    NotFound,
    /// Only the task ref holds the head. aq-git has no retention handle for
    /// it, so it cannot be fetched by handle and is not pinned.
    TaskRefOnly { task_ref: String },
    /// The result's central checkpoint receipt is not retained.
    NotRetained,
}

/// The exact head of recorded result `report` and the aq-git retention
/// handle of its central checkpoint, read from AQ's records only. The caller
/// still asks aq-git whether the handle holds the head. Nothing is published,
/// enqueued or released.
pub async fn retained_result(
    db: impl sqlx::PgExecutor<'_>,
    source: &SourceAdmission,
    report: Uuid,
) -> sqlx::Result<Result<Pin, ResultGap>> {
    let generation = i64::try_from(source.repository_binding_generation).unwrap_or(-1);
    let row = sqlx::query(
        "SELECT p.head,p.task_ref,p.source_receipt_id,s.artifact_id,s.state
         FROM delivery_pushed_results p
         JOIN profiled_result_reports r ON r.report_id=p.report_id AND r.attempt_id=p.attempt_id
         JOIN profiled_launches l ON l.attempt_id=p.attempt_id
         LEFT JOIN source_transfers s
           ON s.import_operation_id=p.source_receipt_id AND s.attempt_id=p.attempt_id
          AND s.repository_id=$3
         WHERE p.report_id=$1 AND p.head IS NOT NULL
           AND l.execution_spec#>>'{lifecycle,project_id}'=$2::uuid::text
           AND l.execution_spec#>>'{source,repository_id}'=$3::uuid::text
           AND l.execution_spec#>>'{source,repository_binding_generation}'=$4::bigint::text",
    )
    .bind(report)
    .bind(source.project_id)
    .bind(source.repository_id)
    .bind(generation)
    .fetch_optional(db)
    .await?;
    let Some(row) = row else {
        return Ok(Err(ResultGap::NotFound));
    };
    let head: String = row.get("head");
    if row.get::<Option<Uuid>, _>("source_receipt_id").is_none() {
        return Ok(Err(ResultGap::TaskRefOnly {
            task_ref: row.get("task_ref"),
        }));
    }
    match (
        row.get::<Option<Uuid>, _>("artifact_id"),
        row.get::<Option<String>, _>("state").as_deref(),
    ) {
        (Some(retention_handle), Some("retained")) if !retention_handle.is_nil() => Ok(Ok(Pin {
            head,
            retention_handle,
        })),
        _ => Ok(Err(ResultGap::NotRetained)),
    }
}
