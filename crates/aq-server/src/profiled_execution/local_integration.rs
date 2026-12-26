//! A fresh unpublished-delivery retry carries the retained implementation.
use super::{results, settlement};
use crate::{
    AppState,
    error::{AppError, db},
};
use aq_admission::Digest;
use aq_delivery::{PublicationMode, local_integration::Plan};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

fn refused() -> AppError {
    AppError::Conflict("retained local integration input changed or unavailable".into())
}
pub(super) async fn available(db: &mut PgConnection) -> Result<bool, AppError> {
    let version: String =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_one(db)
            .await
            .map_err(crate::error::db)?;
    Ok(version.parse::<u32>().map_err(|_| AppError::Internal)? >= 217)
}
pub(super) fn canonical(value: &Value) -> Result<Vec<u8>, AppError> {
    let mut value = value.clone();
    value.sort_all_objects();
    serde_json::to_vec(&value).map_err(|_| AppError::Internal)
}
pub(super) enum Preparation {
    NoReport(Uuid),
    Retained(Box<Plan>),
}

/// Read-only preparation before taking release locks. Missing verified bytes
/// refuse recovery rather than admitting another implementation from scratch.
pub(super) async fn prepare(
    state: &AppState,
    predecessor: Uuid,
    operation: Uuid,
) -> Result<Option<Preparation>, AppError> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let report: Option<Uuid> =
        sqlx::query_scalar("SELECT report_id FROM profiled_result_heads WHERE attempt_id=$1")
            .bind(predecessor)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    let Some(report) = report else {
        return Ok(Some(Preparation::NoReport(predecessor)));
    };
    let result = results::load_locked(state, &mut tx, report).await?;
    let binding = crate::project_bindings::current(state, result.spec.source.project_id)
        .await?
        .binding;
    let named = match &result.spec.source.selection {
        aq_admission::SourceSelection::NamedRef { reference } => reference.as_str(),
        _ => return Ok(None),
    };
    if !binding
        .publication
        .as_ref()
        .is_some_and(|p| p.mode == PublicationMode::FastForward && p.target == named)
    {
        return Ok(None);
    }
    let generation = aq_delivery::binding_refs::current(
        &mut *tx,
        result.spec.source.repository_id,
        result.spec.source.repository_binding_generation,
    )
    .await
    .map_err(db)?;
    if !available(&mut tx).await?
        || !result.is_current_report_head
        || binding.repository_id != result.spec.source.repository_id
        || binding.repository_binding_generation != generation
        || !matches!(
            result.report.outcome,
            aq_admission::transport::ProcessOutcome::Success
        )
    {
        return Err(refused());
    }
    let (source_operation, retained) =
        crate::source_retention::first_confirmed_locked(&mut tx, &result)
            .await?
            .ok_or_else(refused)?;
    let context = settlement::retained_context(&mut tx, &result)
        .await
        .ok_or_else(refused)?;
    let content = aq_profiled_state::task_content::of_snapshot(&context, &result.spec.task)
        .ok_or_else(refused)?;
    let mut plan = Plan {
        operation,
        predecessor,
        report,
        revision: result.receipt.report_digest.as_str().into(),
        project: result.spec.source.project_id,
        repository: binding.repository_id,
        generation: binding.repository_binding_generation,
        task: result.spec.task,
        source_operation,
        source_base: retained.manifest.source.base.hex,
        source_head: retained.manifest.checkpoint.hex,
        original_content: content,
        original_criteria: json!(result.outcome.acceptance_criteria),
        original_checks: result.outcome.required_checks,
        original_conclusion: result.report.conclusion.as_str().into(),
        patch_sha256: String::new(),
        patch_base64: String::new(),
    };
    tx.rollback().await.map_err(db)?;
    let socket = &state
        .source_retention
        .as_ref()
        .ok_or_else(refused)?
        .config
        .git_socket;
    let patch = aq_delivery::diff_patch::read(
        socket,
        aq_delivery::diff_patch::Repository {
            repository_id: plan.repository,
            binding_generation: plan.generation,
        },
        aq_delivery::diff_patch::CommitRange {
            base: &plan.source_base,
            target: &plan.source_head,
        },
        aq_delivery::diff_patch::MAX_PATCH_BYTES,
    )
    .await
    .map_err(|_| refused())?;
    plan.patch_sha256 = patch.sha256;
    plan.patch_base64 = STANDARD.encode(patch.bytes);
    if !plan.validate() {
        return Err(refused());
    }
    Ok(Some(Preparation::Retained(Box::new(plan))))
}
pub(super) async fn record(
    tx: &mut Transaction<'_, Postgres>,
    preparation: &Preparation,
) -> Result<(), AppError> {
    let plan = match preparation {
        Preparation::Retained(plan) => plan.as_ref(),
        Preparation::NoReport(attempt) => {
            // The release now holds the attempt lock. A result may have arrived
            // after preparation, or recorded reports may lack a current head.
            let has_report: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM profiled_result_reports WHERE attempt_id=$1)",
            )
            .bind(attempt)
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?;
            return if has_report { Err(refused()) } else { Ok(()) };
        }
    };
    let head: Option<Uuid> = sqlx::query_scalar(
        "SELECT report_id FROM profiled_result_heads WHERE attempt_id=$1 FOR SHARE",
    )
    .bind(plan.predecessor)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    if head != Some(plan.report) {
        return Err(refused());
    }
    record_input(
        tx,
        (
            plan.operation,
            plan.predecessor,
            plan.report,
            plan.task.task_id,
        ),
        &json!(plan),
    )
    .await
}

pub(super) async fn record_input(
    tx: &mut Transaction<'_, Postgres>,
    (operation, predecessor, report, task): (Uuid, Uuid, Uuid, Uuid),
    body: &Value,
) -> Result<(), AppError> {
    let digest = Digest::of(&canonical(body)?);
    sqlx::query("INSERT INTO retained_local_integrations(operation_id,predecessor,report_id,task_id,plan,plan_digest) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING")
        .bind(operation).bind(predecessor).bind(report).bind(task).bind(body).bind(digest.as_str())
        .execute(&mut **tx).await.map_err(db)?;
    let saved: Option<Value> = sqlx::query_scalar(
        "SELECT plan FROM retained_local_integrations WHERE operation_id=$1 AND predecessor=$2",
    )
    .bind(operation)
    .bind(predecessor)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    if saved.as_ref() != Some(body) {
        return Err(refused());
    }
    Ok(())
}
/// Only the newest fresh start's integration belongs to the current lineage.
pub(crate) async fn active(db: &mut PgConnection, task: Uuid) -> Result<Option<Plan>, AppError> {
    if !available(db).await? {
        return Ok(None);
    }
    let row: Option<(Value, String)> = sqlx::query_as(
        "SELECT i.plan,i.plan_digest FROM retained_local_integrations i WHERE i.task_id=$1
         AND i.operation_id=(SELECT operation_id FROM task_fresh_starts WHERE task_id=$1 ORDER BY recorded_at_ms DESC,operation_id DESC LIMIT 1)")
        .bind(task).fetch_optional(db).await.map_err(crate::error::db)?;
    let Some((body, digest)) = row else {
        return Ok(None);
    };
    let plan: Plan = serde_json::from_value(body.clone()).map_err(|_| refused())?;
    if Digest::of(&canonical(&body)?).as_str() != digest || !plan.validate() {
        return Err(refused());
    }
    Ok(Some(plan))
}
const OWNER_RETRIES_FORMAT: i32 = 349;
pub(crate) const ATTEMPT_CONFLICT: &str = "retained_integration_attempt_exhausted";

pub(crate) async fn bind(
    tx: &mut Transaction<'_, Postgres>,
    task: Uuid,
    attempt: Uuid,
    predecessor: Option<Uuid>,
) -> Result<(), AppError> {
    if let Some(plan) = active(tx, task).await? {
        if !has_binding(tx, plan.operation).await? {
            bind_attempt(tx, plan.operation, attempt).await?;
        } else if let Some((operation, predecessor)) = retry_slot(tx, &plan, predecessor).await? {
            sqlx::query("INSERT INTO retained_local_integration_retry_attempts(operation_id,integration_operation,predecessor,attempt_id) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING")
                .bind(operation).bind(plan.operation).bind(predecessor).bind(attempt)
                .execute(&mut **tx).await.map_err(db)?;
            let saved: Option<Uuid> = sqlx::query_scalar("SELECT attempt_id FROM retained_local_integration_retry_attempts WHERE operation_id=$1")
                .bind(operation).fetch_optional(&mut **tx).await.map_err(db)?;
            if saved != Some(attempt) {
                return Err(AppError::Conflict(ATTEMPT_CONFLICT.into()));
            }
        } else {
            // Preserve the original binding's idempotent replay.
            bind_attempt(tx, plan.operation, attempt).await?;
        }
    }
    Ok(())
}
// Immutable evidence: a replay must agree on both unique identities. Do not
// update on conflict, since that would overwrite the first attempt's lineage.
async fn bind_attempt(
    tx: &mut Transaction<'_, Postgres>,
    operation: Uuid,
    attempt: Uuid,
) -> Result<(), AppError> {
    sqlx::query("INSERT INTO retained_local_integration_attempts(operation_id,attempt_id) VALUES($1,$2) ON CONFLICT DO NOTHING")
        .bind(operation).bind(attempt).execute(&mut **tx).await.map_err(db)?;
    let saved: Option<Uuid> = sqlx::query_scalar(
        "SELECT attempt_id FROM retained_local_integration_attempts WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    if saved != Some(attempt) {
        return Err(AppError::Conflict(ATTEMPT_CONFLICT.into()));
    }
    Ok(())
}

async fn has_binding(db: &mut PgConnection, operation: Uuid) -> Result<bool, AppError> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM retained_local_integration_attempts WHERE operation_id=$1)",
    )
    .bind(operation)
    .fetch_one(db)
    .await
    .map_err(crate::error::db)
}

// An override belongs to the exact latest predecessor in this integration.
// The immutable consumption row permits one successor, including concurrent polls.
async fn retry_slot(
    db: &mut PgConnection,
    plan: &Plan,
    predecessor: Option<Uuid>,
) -> Result<Option<(Uuid, Uuid)>, AppError> {
    if !retries_available(db).await? {
        return Ok(None);
    }
    let predecessor = match predecessor {
        Some(attempt) => Some(attempt),
        None => aq_machine_control::owner_retry::predecessor(db, plan.task.task_id)
            .await
            .map_err(|_| AppError::Internal)?,
    };
    sqlx::query_as("SELECT o.operation_id,o.attempt_id FROM task_limit_overrides o
        WHERE o.task_id=$1 AND o.attempt_id=$2 AND o.hold_code='retained_integration_attempt_exhausted'
        AND (EXISTS(SELECT 1 FROM retained_local_integration_attempts a WHERE a.operation_id=$3 AND a.attempt_id=o.attempt_id)
          OR EXISTS(SELECT 1 FROM retained_local_integration_retry_attempts a WHERE a.integration_operation=$3 AND a.attempt_id=o.attempt_id)
          OR o.attempt_id=$4 OR profiled_never_granted_valid(o.attempt_id))
        AND NOT EXISTS(SELECT 1 FROM retained_local_integration_retry_attempts a WHERE a.operation_id=o.operation_id)
        ORDER BY o.recorded_at_ms,o.operation_id LIMIT 1")
        .bind(plan.task.task_id).bind(predecessor).bind(plan.operation).bind(plan.predecessor)
        .fetch_optional(db).await.map_err(crate::error::db)
}

pub(crate) async fn retries_available(db: &mut PgConnection) -> Result<bool, AppError> {
    sqlx::query_scalar("SELECT value::int >= $1 FROM meta WHERE key='state_format_version'")
        .bind(OWNER_RETRIES_FORMAT)
        .fetch_one(db)
        .await
        .map_err(crate::error::db)
}

pub(super) async fn owner_retry_ready(db: &mut PgConnection, task: Uuid) -> Result<bool, AppError> {
    let Some(plan) = active(db, task).await? else {
        return Ok(false);
    };
    Ok(retry_slot(db, &plan, None).await?.is_some())
}

pub(crate) async fn exhausted(db: &mut PgConnection, task: Uuid) -> Result<bool, AppError> {
    let Some(plan) = active(db, task).await? else {
        return Ok(false);
    };
    Ok(has_binding(db, plan.operation).await? && retry_slot(db, &plan, None).await?.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Connection;

    #[tokio::test]
    async fn attempt_binding_replays_and_refuses_both_identity_conflicts() {
        let database = crate::test_support::TestDb::create().await;
        let mut conn = PgConnection::connect_with(&database.options())
            .await
            .unwrap();
        // Use the actual retained-input schema, including both unique keys and
        // the immutability trigger, with only its referenced parent identities.
        sqlx::raw_sql(
            "CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT);
             CREATE TABLE execution_attempts(attempt_id UUID PRIMARY KEY);
             CREATE TABLE profiled_result_reports(report_id UUID PRIMARY KEY);",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let version = crate::test_support::migration("retained_local_integrations");
        let (_, migration) = crate::migration_catalog::MIGRATIONS
            .iter()
            .find(|(number, _)| *number as u32 == version)
            .unwrap();
        sqlx::raw_sql(migration).execute(&mut conn).await.unwrap();
        let operations = [Uuid::new_v4(), Uuid::new_v4()];
        let attempts = [Uuid::new_v4(), Uuid::new_v4()];
        for (operation, attempt) in operations.into_iter().zip(attempts) {
            sqlx::query("INSERT INTO execution_attempts VALUES($1)")
                .bind(attempt)
                .execute(&mut conn)
                .await
                .unwrap();
            sqlx::query("INSERT INTO profiled_result_reports VALUES($1)")
                .bind(attempt)
                .execute(&mut conn)
                .await
                .unwrap();
            sqlx::query("INSERT INTO retained_local_integrations VALUES($1,$2,$2,$3,'{}',$4)")
                .bind(operation)
                .bind(attempt)
                .bind(Uuid::new_v4())
                .bind("a".repeat(64))
                .execute(&mut conn)
                .await
                .unwrap();
        }
        for _ in 0..2 {
            let mut tx = conn.begin().await.unwrap();
            bind_attempt(&mut tx, operations[0], attempts[0])
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        for (operation, attempt) in [(operations[0], attempts[1]), (operations[1], attempts[0])] {
            let mut tx = conn.begin().await.unwrap();
            assert!(matches!(
                bind_attempt(&mut tx, operation, attempt).await,
                Err(AppError::Conflict(reason)) if reason == ATTEMPT_CONFLICT
            ));
            // A unique violation would abort the transaction. A typed refusal
            // must leave the original immutable binding readable and unchanged.
            let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
                "SELECT operation_id,attempt_id FROM retained_local_integration_attempts",
            )
            .fetch_all(&mut *tx)
            .await
            .unwrap();
            assert_eq!(rows, vec![(operations[0], attempts[0])]);
            tx.rollback().await.unwrap();
        }
    }
}
