//! A scoped supervisor request for the enrolled worker to compare and replay its own receipts.
//!
//! The job travels on the diagnostics poll with the shape of `held_slot_diagnosis_v1` and goes
//! only to a receiver naming `receipt_recovery_v1`. The worker replays through the ordinary
//! Started/Stopped/result endpoints; this module writes no execution state. Its acknowledgment
//! is kept only when a claimed success matches the central stop, result and delivery facts.
use super::{
    held_slot::{self, Hold, Purpose, Target},
    *,
};
use aq_machine_control::allocation;
use sqlx::{PgConnection, types::Json as DbJson};
mod report;
pub(super) mod restart;
use report::Report;
pub(super) const KIND: &str = "receipt_recovery_v1";
/// A receiver naming this kind can return its saved report for a job whose hold has cleared.
pub(super) const CACHED: &str = "receipt_recovery_cached_v1";
/// Supports checking the newly issued Stopped acknowledgement against the sealed outbox.
pub(super) const ACK: &str = "receipt_recovery_ack_v1";
pub(super) const PHASE: &str = "receipt_recovery";
// A claimed receiver command can run for 100 seconds before reporting.
const CLAIMED_WINDOW_MS: i64 = 300_000;
const WINDOW_MS: i64 = 60_000;
const REPORT_BYTES: usize = 4096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    operation_id: Uuid,
    /// Kept in the server audit only; never sent to the worker.
    reason: String,
    target: Target,
}

pub async fn show(conn: &mut PgConnection, scope: Option<Uuid>, id: Uuid) -> Result<Value> {
    let (project, mut observation): (Uuid, Value) = sqlx::query_as(
        "SELECT project_id,jsonb_build_object(
            'operation_id',operation_id,'target',target,'project_id',project_id,'reason',reason,
            'requested_at_ms',requested_at_ms,'received_at_ms',received_at_ms,'result',result,
            'blocker',CASE WHEN result IS NULL AND expires_at_ms<=$2
                THEN COALESCE(unavailable_reason,'recovery_expired') ELSE unavailable_reason END,
            'status',CASE WHEN result IS NOT NULL THEN
                    CASE WHEN (result->>'ok')::boolean THEN 'completed' ELSE 'refused' END
                WHEN unavailable_reason IS NOT NULL OR expires_at_ms<=$2 THEN 'unavailable'
                WHEN dispatched_at_ms IS NULL THEN 'queued' ELSE 'running' END)
         FROM worker_receipt_recoveries WHERE operation_id=$1",
    )
    .bind(id)
    .bind(now())
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(missing)?;
    held_slot::require_project(scope, Some(project))?;
    // Keep the historical response intact even after ordinary settlement.
    // Never borrow evidence from a newer occupant of this slot.
    observation["current_attempt"] =
        sqlx::query_scalar(include_str!("recovery/current_attempt.sql"))
            .bind(id)
            .bind(project)
            .fetch_optional(conn)
            .await?
            .unwrap_or(Value::Null);
    Ok(observation)
}

/// A reason to review a draft dependency, never authorization to remove it.
/// Use the same exact assignment check as the supervisor's status read.
pub async fn reconciled_gate(
    db: &mut PgConnection,
    project: Uuid,
    operation: Uuid,
    gate: Uuid,
) -> sqlx::Result<Option<String>> {
    let current: Option<Value> = sqlx::query_scalar(include_str!("recovery/current_attempt.sql"))
        .bind(operation)
        .bind(project)
        .fetch_optional(db)
        .await?;
    let Some(current) = current else {
        return Ok(None);
    };
    if current["receipts_reconciled"] != true || current["holds_task"] != false {
        return Ok(None);
    }
    let (Some(report), Some(head)) = (current["report_id"].as_str(), current["git_head"].as_str())
    else {
        return Ok(None);
    };
    Ok(Some(format!(
        "draft dependency {gate}, historical receipt recovery {operation}, report {report}, retained Git head {head}, stop and quiescent effects verified, compute and claim released"
    )))
}

pub async fn request(
    conn: &mut PgConnection,
    actor: Uuid,
    scope: Option<Uuid>,
    req: Request,
) -> Result<Value> {
    valid_id(req.operation_id)?;
    if !req.target.valid()
        || req.reason.trim().is_empty()
        || req.reason.chars().count() > 512
        || req.reason.chars().any(char::is_control)
    {
        return Err(bad("Invalid receipt recovery target or reason"));
    }
    let id = req.operation_id;
    let node = req.target.node_id;
    lock_operation(conn, id).await?;
    allocation::lock(conn, node)
        .await
        .map_err(management::storage)?;
    let prior: Option<(Uuid, Uuid, DbJson<Target>, String)> = sqlx::query_as(
        "SELECT actor_id,project_id,target,reason FROM worker_receipt_recoveries WHERE operation_id=$1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((prior_actor, project, target, reason)) = prior {
        held_slot::require_project(scope, Some(project))?;
        if prior_actor != actor || target.0 != req.target || reason != req.reason {
            return Err(conflict(
                "Receipt recovery operation differs from retained request",
            ));
        }
        return show(conn, scope, id).await;
    }
    let project = req.target.project(conn).await?;
    held_slot::require_project(scope, project)?;
    let project = project.ok_or_else(missing)?;
    let other: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM held_slot_diagnostics WHERE operation_id=$1
         UNION ALL SELECT 1 FROM worker_diagnostic_jobs WHERE id=$1)",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    if other {
        return Err(conflict("Operation already used for a worker check"));
    }
    let at = now();
    let (boot, since, blocker) = match req
        .target
        .current_hold(conn, None, false, at, Purpose::ReceiptRecovery(id))
        .await?
    {
        Hold::Missing(why) => (None, None, Some(why)),
        Hold::Present { boot, since } => (
            Some(boot),
            since,
            held_slot::receiver_unavailable(conn, node, boot, at, KIND).await?,
        ),
    };
    sqlx::query(
        "UPDATE worker_receipt_recoveries SET unavailable_reason='recovery_expired'
         WHERE node_id=$1 AND expires_at_ms<=$2 AND result IS NULL AND unavailable_reason IS NULL",
    )
    .bind(node)
    .bind(at)
    .execute(&mut *conn)
    .await?;
    let inserted = sqlx::query(
        "INSERT INTO worker_receipt_recoveries(operation_id,actor_id,project_id,node_id,target,
            reason,receiver_boot_id,hold_since_ms,requested_at_ms,expires_at_ms,unavailable_reason)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(actor)
    .bind(project)
    .bind(node)
    .bind(DbJson(req.target))
    .bind(req.reason)
    .bind(boot)
    .bind(since)
    .bind(at)
    .bind(at + WINDOW_MS)
    .bind(blocker)
    .execute(&mut *conn)
    .await?;
    if inserted.rows_affected() != 1 {
        return Err(conflict("A receipt recovery already owns this worker"));
    }
    show(conn, scope, id).await
}

pub(super) async fn dispatch(
    conn: &mut PgConnection,
    node: Uuid,
    reads_cache: bool,
    compares_ack: bool,
) -> Result<Option<Value>> {
    let at = now();
    let job = sqlx::query(
        "SELECT operation_id,target,project_id,receiver_boot_id,hold_since_ms,dispatched_at_ms
         FROM worker_receipt_recoveries
         WHERE node_id=$1 AND expires_at_ms>$2 AND result IS NULL AND unavailable_reason IS NULL
         FOR UPDATE",
    )
    .bind(node)
    .bind(at)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(job) = job else { return Ok(None) };
    let id: Uuid = job.try_get("operation_id")?;
    let target: Target = job.try_get::<DbJson<Target>, _>("target")?.0;
    let boot: Option<Uuid> = job.try_get("receiver_boot_id")?;
    // An older poll must not consume or invalidate the capable receiver's continuation.
    if !compares_ack
        && let Some(boot) = boot
        && restart::continuation(conn, node, boot, id)
            .await?
            .as_deref()
            == Some(&target)
    {
        return Ok(None);
    }
    let why = if target.project(conn).await? != Some(job.try_get("project_id")?) {
        Some("assignment_changed")
    } else {
        match target
            .current_hold(conn, boot, false, at, Purpose::ReceiptRecovery(id))
            .await?
        {
            Hold::Missing(why) => Some(why),
            Hold::Present { since, .. } if since != job.try_get("hold_since_ms")? => {
                Some("hold_changed")
            }
            Hold::Present { .. } => None,
        }
    };
    // Once the worker clears a hold, only its saved report can be requested.
    let claimed = job.try_get::<Option<i64>, _>("dispatched_at_ms")?.is_some();
    let cached = claimed
        && reads_cache
        && matches!(
            why,
            Some("slot_not_reported_held" | "hold_changed" | "stale_boot")
        );
    if let Some(why) = why.filter(|_| !cached) {
        sqlx::query(
            "UPDATE worker_receipt_recoveries SET unavailable_reason=$2 WHERE operation_id=$1",
        )
        .bind(id)
        .bind(why)
        .execute(conn)
        .await?;
        return Ok(None);
    }
    sqlx::query(
        "UPDATE worker_receipt_recoveries SET
            expires_at_ms=CASE WHEN dispatched_at_ms IS NULL THEN $3 ELSE expires_at_ms END,
            dispatched_at_ms=COALESCE(dispatched_at_ms,$2)
         WHERE operation_id=$1",
    )
    .bind(id)
    .bind(at)
    .bind(at + CLAIMED_WINDOW_MS)
    .execute(conn)
    .await?;
    Ok(Some(json!({
        "operation_id":id, "kind":if cached { CACHED } else { KIND }, "node_id":node,
        "boot_id":target.boot_id, "slot":target.slot,
        "expected_attempt_id":target.expected_attempt_id,
        "expected_generation":target.expected_generation,
    })))
}

pub(super) async fn save(conn: &mut PgConnection, node: Uuid, id: Uuid, body: Value) -> Result<()> {
    if serde_json::to_vec(&body).map_or(true, |bytes| bytes.len() > REPORT_BYTES) {
        return Err(bad("Invalid receipt recovery report"));
    }
    let report: Report =
        serde_json::from_value(body.clone()).map_err(|_| bad("Invalid receipt recovery report"))?;
    report.verify()?;
    let row = sqlx::query(
        "SELECT target,result FROM worker_receipt_recoveries
         WHERE operation_id=$1 AND node_id=$2 AND dispatched_at_ms IS NOT NULL FOR UPDATE",
    )
    .bind(id)
    .bind(node)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(missing)?;
    if let Some(old) = row.try_get::<Option<Value>, _>("result")? {
        return if old == body {
            Ok(())
        } else {
            Err(conflict("Receipt recovery acknowledgment changed"))
        };
    }
    // A delivered handoff names the current central report; a success also needs the
    // recorded stop on this node and released compute. The worker's word alone proves neither.
    if let Some(report_id) = report.delivered_report() {
        let target = row.try_get::<DbJson<Target>, _>("target")?.0;
        let matches: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM profiled_result_heads h
                JOIN delivery_result_facts f USING(attempt_id,report_id)
                JOIN profiled_stopped_receipts s USING(attempt_id)
                JOIN execution_attempt_compute c USING(attempt_id)
             WHERE h.attempt_id=$1 AND h.report_id=$2 AND s.node_id=$3 AND c.node_id=$3
               AND (NOT $4 OR c.released))",
        )
        .bind(target.expected_attempt_id)
        .bind(report_id)
        .bind(node)
        .bind(report.ok)
        .fetch_one(&mut *conn)
        .await?;
        if !matches {
            return Err(conflict("Receipt recovery delivery evidence changed"));
        }
    }
    sqlx::query(
        "UPDATE worker_receipt_recoveries SET result=$2,received_at_ms=$3,unavailable_reason=NULL
         WHERE operation_id=$1",
    )
    .bind(id)
    .bind(body)
    .bind(now())
    .execute(conn)
    .await?;
    Ok(())
}

/// Current reports after `after` whose handoff an accepted exact-binding recovery
/// (`recovered` or `already_complete`) proved delivered, while their stopped attempt
/// still lacks retained source or quiescent effects. `only` limits it to one report.
/// A trigger for the facts owner, never proof of custody or authority to replay.
pub async fn delivered_handoffs(
    conn: &mut PgConnection,
    after: Option<Uuid>,
    limit: i64,
    only: Option<Uuid>,
) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(include_str!("recovery/delivered_handoff.sql"))
        .bind(after)
        .bind(limit)
        .bind(only)
        .fetch_all(conn)
        .await
}

/// Classify a missed source handoff for a stopped claim. Only the caller
/// knows whether the source is still missing after ordinary reconciliation.
pub async fn source_handoff(
    pool: &sqlx::PgPool,
    attempt: Uuid,
    project: Uuid,
    now: i64,
) -> sqlx::Result<String> {
    Ok(
        sqlx::query_scalar(include_str!("recovery/source_handoff.sql"))
            .bind(attempt)
            .bind(project)
            .bind(now)
            .fetch_optional(pool)
            .await?
            .unwrap_or_else(|| "no_matching_request".into()),
    )
}
