//! H5 retained parking -> compute release -> durable native successor handoff.
//!
//! A RetainedSuspended parking report AQ recorded, together with the
//! predecessor's own recorded stopped-writer proof, releases its compute: the
//! slot can be reused and the machine counts it as drained (SQL proof
//! `hibernation_parked_stopped`, migration 0230). Neither fact alone releases
//! anything. The predecessor keeps its task claim and its open wait (question)
//! until the wait has a ready outcome. Only then may B4 release the claim and
//! the native poll publish one successor, which this module records in the
//! publication transaction as the only attempt that can receive the
//! continuation.
use super::*;

/// Why a task whose claim holder is suspended is not offered yet.
pub const SUSPENDED: &str = "hibernation_suspended";

/// Whether the store has the 0230 proof (fixture profiles of older formats do not).
async fn proof_installed(conn: &mut sqlx::PgConnection) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT to_regprocedure('hibernation_parked_stopped(uuid,uuid)') IS NOT NULL",
    )
    .fetch_one(conn)
    .await
    .map_err(db)
}

/// The 0230 proof, false on a schema without it.
pub(crate) async fn parked_stopped_locked(
    conn: &mut sqlx::PgConnection,
    attempt: Uuid,
    node: Uuid,
) -> Result<bool> {
    if !proof_installed(conn).await? {
        return Ok(false);
    }
    sqlx::query_scalar("SELECT hibernation_parked_stopped($1,$2)")
        .bind(attempt)
        .bind(node)
        .fetch_one(&mut *conn)
        .await
        .map_err(db)
}

/// The predecessor's open suspension, as the handoff gate reads it.
struct Open {
    phase: String,
    stopped: bool,
    ready: bool,
    deadline_ms: u64,
}
async fn open_suspension(conn: &mut sqlx::PgConnection, predecessor: Uuid) -> Result<Option<Open>> {
    if !proof_installed(conn).await? {
        return Ok(None);
    }
    let Some(row) = sqlx::query(
        "SELECT s.phase,(s.intent->>'deadline_ms')::BIGINT AS deadline_ms,\
         hibernation_parked_stopped(s.predecessor_attempt_id,s.predecessor_node_id) AS stopped,\
         EXISTS(SELECT 1 FROM agent_wait_resume_intents i WHERE i.wait_id=s.wait_id AND i.state='ready') AS ready \
         FROM hibernation_suspensions s WHERE s.predecessor_attempt_id=$1 AND s.phase<>'acknowledged'",
    )
    .bind(predecessor)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db)?
    else {
        return Ok(None);
    };
    Ok(Some(Open {
        phase: row.get("phase"),
        stopped: row.get("stopped"),
        ready: row.get("ready"),
        deadline_ms: u64::try_from(row.get::<i64, _>("deadline_ms")).unwrap_or(0),
    }))
}

/// Whether the claim of `predecessor` must stay where it is. `None` lets the
/// B4 replacement owner decide as before: no open suspension, a lapsed
/// directive, or a retained stopped predecessor whose wait outcome is ready.
pub(crate) async fn claim_hold(
    conn: &mut sqlx::PgConnection,
    predecessor: Uuid,
    now: u64,
) -> Result<Option<&'static str>> {
    let Some(open) = open_suspension(conn, predecessor).await? else {
        return Ok(None);
    };
    let ready = open.phase == "parked_retained" && open.stopped && open.ready;
    let lapsed = open.phase == "directed" && now >= open.deadline_ms;
    Ok((!ready && !lapsed).then_some(SUSPENDED))
}

/// Publication of the successor that takes over a released suspended
/// predecessor's task: the first committed one becomes the only attempt the
/// continuation can attach to. Same transaction as the successor's insert.
pub(crate) async fn bind_successor_locked(
    tx: &mut Transaction<'_, Postgres>,
    predecessor: Uuid,
    successor: Uuid,
    at: u64,
) -> Result<()> {
    // A lapsed directive (B4 as before) has no retained continuation to hand off.
    if open_suspension(tx, predecessor)
        .await?
        .is_none_or(|open| open.phase != "parked_retained")
    {
        return Ok(());
    }
    let bound = sqlx::query(
        "UPDATE hibernation_suspensions SET handoff_attempt_id=$2,updated_at_ms=$3 \
         WHERE predecessor_attempt_id=$1 AND phase='parked_retained' AND handoff_attempt_id IS NULL \
         AND hibernation_parked_stopped(predecessor_attempt_id,predecessor_node_id) \
         AND EXISTS(SELECT 1 FROM agent_wait_resume_intents i WHERE i.wait_id=hibernation_suspensions.wait_id AND i.state='ready') \
         AND NOT EXISTS(SELECT 1 FROM execution_attempts a WHERE a.attempt_id=$1 AND a.holds_task)",
    )
    .bind(predecessor)
    .bind(successor)
    .bind(ms(at))
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    let bound_to: Option<Option<Uuid>> = sqlx::query_scalar(
        "SELECT handoff_attempt_id FROM hibernation_suspensions WHERE predecessor_attempt_id=$1 AND phase<>'acknowledged'",
    )
    .bind(predecessor)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    if bound.rows_affected() != 1 && bound_to.flatten() != Some(successor) {
        return Err(conflict(
            "suspended predecessor is not ready for a successor",
        ));
    }
    Ok(())
}

/// What retained parking released, as the owner and tests read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParkingRelease {
    pub continuation_id: Uuid,
    pub predecessor_attempt_id: Uuid,
    pub phase: String,
    /// The 0230 proof: retained parking plus recorded stopped-writer proof.
    pub compute_released: bool,
    /// The predecessor's slot can be assigned again (the publication gate).
    pub slot_free: bool,
    /// The machine runs no agent, so installers that wait for a drained
    /// machine (server subscription logins) may proceed.
    pub drain_eligible: bool,
    /// The predecessor still holds the task claim.
    pub task_claim_held: bool,
    /// The wait's outcome is ready for a successor.
    pub outcome_ready: bool,
    /// The one native successor the claim was handed off to.
    pub handoff_attempt_id: Option<Uuid>,
}

pub async fn parking_release(state: &AppState, continuation_id: Uuid) -> Result<ParkingRelease> {
    let mut tx = begin(state).await?;
    let row = sqlx::query(
        "SELECT s.predecessor_attempt_id,s.predecessor_node_id,s.phase,s.handoff_attempt_id,a.holds_task,\
         EXISTS(SELECT 1 FROM agent_wait_resume_intents i WHERE i.wait_id=s.wait_id AND i.state='ready') AS ready \
         FROM hibernation_suspensions s JOIN execution_attempts a ON a.attempt_id=s.predecessor_attempt_id \
         WHERE s.continuation_id=$1",
    )
    .bind(continuation_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .ok_or_else(|| AppError::NotFound("suspension not found".into()))?;
    let attempt: Uuid = row.get("predecessor_attempt_id");
    let node: Uuid = row.get("predecessor_node_id");
    let compute_released = parked_stopped_locked(&mut tx, attempt, node).await?;
    let slot: Option<i32> =
        sqlx::query_scalar("SELECT slot FROM execution_attempt_slots WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    let slot = u32::try_from(slot.unwrap_or(1)).unwrap_or(1);
    let slot_free = crate::profiled_execution::compute::free_locked(&mut tx, node, slot).await?;
    let capacity = aq_machine_control::management::capacity(&mut tx, node)
        .await
        .map_err(crate::machine_api::mapped)?;
    let out = ParkingRelease {
        continuation_id,
        predecessor_attempt_id: attempt,
        phase: row.get("phase"),
        compute_released,
        slot_free,
        drain_eligible: capacity.machine_used == 0,
        task_claim_held: row.get("holds_task"),
        outcome_ready: row.get("ready"),
        handoff_attempt_id: row.get("handoff_attempt_id"),
    };
    // Read only: the compute witness set above is transaction-local.
    tx.rollback().await.map_err(db)?;
    Ok(out)
}
