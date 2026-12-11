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
    if !available(&mut tx).await?
        || !result.is_current_report_head
        || binding.repository_id != result.spec.source.repository_id
        || binding.repository_binding_generation != result.spec.source.repository_binding_generation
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
pub(crate) async fn bind(
    tx: &mut Transaction<'_, Postgres>,
    task: Uuid,
    attempt: Uuid,
) -> Result<(), AppError> {
    if let Some(plan) = active(tx, task).await? {
        sqlx::query("INSERT INTO retained_local_integration_attempts(operation_id,attempt_id) VALUES($1,$2)")
            .bind(plan.operation).bind(attempt).execute(&mut **tx).await.map_err(db)?;
    }
    Ok(())
}
pub(super) async fn exhausted(db: &mut PgConnection, task: Uuid) -> Result<bool, AppError> {
    let Some(plan) = active(db, task).await? else {
        return Ok(false);
    };
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM retained_local_integration_attempts WHERE operation_id=$1)",
    )
    .bind(plan.operation)
    .fetch_one(db)
    .await
    .map_err(crate::error::db)
}
