//! A retained integration attempt's own CI receipt (`result.integration.submit`).
//!
//! The attempt runs the applicable checks in its sandbox on the exact head it
//! hands in and submits the commands and exit codes. The receipt is bound to
//! the caller's own attempt, its current assignment generation, the current
//! retained integration and one head. Settlement applies it to that attempt's
//! result only when the result's retained head and generation match, so no
//! supervisor relay of `result.integration.check` is needed. A receipt is CI
//! evidence only. It never approves a human phase and never bypasses
//! publication, delivery or owner gates, which settlement still applies.
use super::{local_integration, results, settlement};
use crate::{
    AppState,
    error::{AppError, db},
};
use aq_delivery::{
    local_integration::{self as input, CiCommand},
    source_checks::hex40,
};
use aq_profiled_state::result_facts::CheckVerdict;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

/// The migration that adds `retained_integration_attempt_receipts`.
const RECEIPTS_FORMAT: i32 = 368;
/// The evidence kind settlement records for an applied receipt.
pub const KIND: &str = "integration_attempt_ci_receipt";

/// The caller, as its attempt credential binds it. Never taken from the body.
#[derive(Clone, Copy, Debug)]
pub struct Caller {
    pub attempt_id: Uuid,
    pub task_id: Uuid,
    pub project_id: Uuid,
    /// The assignment generation of the credential's binding.
    pub assignment_generation: u64,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    /// Omitted: the server chooses one. A replay is matched by head and body.
    #[serde(default)]
    pub operation_id: Option<Uuid>,
    pub assignment_generation: u64,
    pub head: String,
    pub commands: Vec<CiCommand>,
}

fn refused(reason: &str) -> AppError {
    AppError::Conflict(format!("integration check receipt refused: {reason}"))
}

async fn available(conn: &mut PgConnection) -> Result<bool, AppError> {
    sqlx::query_scalar("SELECT value::int >= $1 FROM meta WHERE key='state_format_version'")
        .bind(RECEIPTS_FORMAT)
        .fetch_one(conn)
        .await
        .map_err(db)
}

/// Whether `attempt` is an attempt of the current integration `operation`.
async fn bound(conn: &mut PgConnection, operation: Uuid, attempt: Uuid) -> Result<bool, AppError> {
    let first: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM retained_local_integration_attempts WHERE operation_id=$1 AND attempt_id=$2)",
    )
    .bind(operation)
    .bind(attempt)
    .fetch_one(&mut *conn)
    .await
    .map_err(db)?;
    if first || !local_integration::retries_available(&mut *conn).await? {
        return Ok(first);
    }
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM retained_local_integration_retry_attempts WHERE integration_operation=$1 AND attempt_id=$2)")
        .bind(operation).bind(attempt).fetch_one(conn).await.map_err(db)
}

/// Records the caller's receipt. With the attempt's result already recorded,
/// the head must be its retained head and settlement runs again at once;
/// otherwise the receipt waits for the result the attempt hands in.
pub async fn submit(state: &AppState, caller: Caller, q: Submission) -> Result<Value, AppError> {
    if !input::valid_commands(&q.commands) || !hex40(&q.head) || q.assignment_generation == 0 {
        return Err(AppError::BadRequest(
            "executed CI commands, a 40-hex head and the assignment generation are required".into(),
        ));
    }
    if q.operation_id.is_some_and(|id| id.is_nil()) {
        return Err(AppError::BadRequest("operation_id must not be nil".into()));
    }
    if q.assignment_generation != caller.assignment_generation {
        return Err(refused(&format!(
            "stale assignment generation {}; this attempt's current generation is {}",
            q.assignment_generation, caller.assignment_generation
        )));
    }
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    if !available(&mut tx).await? {
        return Err(AppError::Maintenance(
            "integration check receipts need a newer state format".into(),
        ));
    }
    let task: Option<Uuid> =
        sqlx::query_scalar("SELECT task_id FROM execution_attempts WHERE attempt_id=$1")
            .bind(caller.attempt_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    if task != Some(caller.task_id) {
        return Err(refused("the attempt does not belong to this task"));
    }
    let plan = local_integration::active(&mut tx, caller.task_id)
        .await?
        .filter(|plan| plan.project == caller.project_id)
        .ok_or_else(|| refused("this task has no current retained integration"))?;
    if !bound(&mut tx, plan.operation, caller.attempt_id).await? {
        return Err(refused(
            "this attempt is not the current retained integration attempt",
        ));
    }
    let report: Option<Uuid> =
        sqlx::query_scalar("SELECT report_id FROM profiled_result_heads WHERE attempt_id=$1")
            .bind(caller.attempt_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    if let Some(report) = report {
        let result = results::load_locked(state, &mut tx, report).await?;
        if result.report.binding.attempt_id != caller.attempt_id
            || !result.is_current_report_head
            || result.report.binding.assignment_generation != q.assignment_generation
        {
            return Err(refused(
                "the attempt's result belongs to another assignment",
            ));
        }
        if !result
            .outcome
            .required_checks
            .contains(&input::required_check())
        {
            return Err(refused(
                "the attempt's result requires no integration check",
            ));
        }
        let (_, source) = crate::source_retention::first_confirmed_locked(&mut tx, &result)
            .await?
            .ok_or_else(|| refused("the attempt's result has no retained head yet"))?;
        if source.manifest.checkpoint.hex != q.head {
            return Err(refused(&format!(
                "head {} is not the result's retained head {}",
                q.head, source.manifest.checkpoint.hex
            )));
        }
    }
    let verdict = if input::passed(&q.commands) {
        "passed"
    } else {
        "failed"
    };
    let commands = serde_json::to_value(&q.commands).map_err(|_| AppError::Internal)?;
    let generation = i64::try_from(q.assignment_generation).map_err(|_| AppError::Internal)?;
    let operation = q.operation_id.unwrap_or_else(Uuid::new_v4);
    sqlx::query("INSERT INTO retained_integration_attempt_receipts(attempt_id,head,assignment_generation,integration_operation,operation_id,verdict,commands,recorded_at_ms)
        VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING")
        .bind(caller.attempt_id).bind(&q.head).bind(generation).bind(plan.operation)
        .bind(operation).bind(verdict).bind(&commands).bind((state.clock)().timestamp_millis())
        .execute(&mut *tx).await.map_err(db)?;
    let saved: Option<(i64, Uuid, Uuid, Value)> = sqlx::query_as(
        "SELECT assignment_generation,integration_operation,operation_id,commands
         FROM retained_integration_attempt_receipts WHERE attempt_id=$1 AND head=$2",
    )
    .bind(caller.attempt_id)
    .bind(&q.head)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let Some((saved_generation, saved_plan, saved_operation, saved_commands)) = saved else {
        // Another operation ID took the unique key for a different head.
        return Err(refused("operation_id is already used by another receipt"));
    };
    if (saved_generation, saved_plan, &saved_commands) != (generation, plan.operation, &commands)
        || q.operation_id.is_some_and(|id| id != saved_operation)
    {
        return Err(refused(
            "a different receipt is already recorded for this head",
        ));
    }
    tx.commit().await.map_err(db)?;
    let receipt = json!({"kind":KIND,"operation_id":saved_operation,"attempt_id":caller.attempt_id,
        "assignment_generation":q.assignment_generation,"head":q.head,"commands":saved_commands,
        "verdict":verdict,"integration":plan.evidence()});
    // Settlement re-reads every fact and applies the normal gates; HumanOwner
    // policies stay pending with their own decision owner.
    let status = match report {
        None => None,
        Some(report) => match state.delivery() {
            Some(delivery) => {
                settlement::publication::deliver_then_settle(state, &delivery, report).await?
            }
            None => settlement::settle_after_record(state, report).await?,
        },
    };
    Ok(
        json!({"receipt":receipt,"verdict":verdict,"result_recorded":report.is_some(),"settlement":status}),
    )
}

/// The receipt settlement applies to `result` at `checkpoint`, if any: the
/// result's own attempt, its assignment generation, that head, and an
/// integration that is still the task's current one and binds the attempt.
pub(crate) async fn verdict_locked(
    tx: &mut Transaction<'_, Postgres>,
    result: &results::RecordedResult,
    checkpoint: &str,
) -> Result<Option<(CheckVerdict, Value)>, AppError> {
    if !available(tx).await? {
        return Ok(None);
    }
    let attempt = result.report.binding.attempt_id;
    // An unreadable integration input never yields evidence; it stays missing.
    let Ok(Some(plan)) = local_integration::active(tx, result.spec.task.task_id).await else {
        return Ok(None);
    };
    if plan.project != result.spec.source.project_id || !bound(tx, plan.operation, attempt).await? {
        return Ok(None);
    }
    let generation = i64::try_from(result.report.binding.assignment_generation)
        .map_err(|_| AppError::Internal)?;
    let row: Option<(Uuid, String, Value)> = sqlx::query_as(
        "SELECT operation_id,verdict,commands FROM retained_integration_attempt_receipts
         WHERE attempt_id=$1 AND head=$2 AND assignment_generation=$3 AND integration_operation=$4",
    )
    .bind(attempt)
    .bind(checkpoint)
    .bind(generation)
    .bind(plan.operation)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let Some((operation, verdict, commands)) = row else {
        return Ok(None);
    };
    let verdict = match verdict.as_str() {
        "passed" => CheckVerdict::Passed,
        "failed" => CheckVerdict::Failed,
        _ => return Err(AppError::Internal),
    };
    let evidence = json!({"kind":KIND,"operation_id":operation,"head":checkpoint,
        "assignment_generation":generation,"commands":commands,"integration_operation":plan.operation});
    Ok(Some((verdict, evidence)))
}
