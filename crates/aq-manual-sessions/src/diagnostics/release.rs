//! Bind an owner's release to one continuous worker-reported hold.
use super::*;
use aq_machine_control::slot_availability::{SlotAvailabilityState, latest};
use sqlx::PgConnection;

enum Hold {
    Unknown,
    Absent,
    Held(Value),
}

// The caller holds the node allocation lock. Pin the machine report as well
// so a new observation cannot replace it between validation and claim.
async fn current(conn: &mut PgConnection, node: Uuid, slot: u32) -> Result<Hold> {
    if sqlx::query("SELECT node_id FROM node_machine_reports WHERE node_id=$1 FOR SHARE")
        .bind(node)
        .fetch_optional(&mut *conn)
        .await?
        .is_none()
    {
        return Ok(Hold::Unknown);
    }
    let seen = latest(conn, node, now() as u64)
        .await
        .map_err(management::storage)?;
    let Some(report) = seen
        .report
        .filter(|_| seen.state == SlotAvailabilityState::Fresh)
    else {
        return Ok(Hold::Unknown);
    };
    let mut holds = report.unavailable.iter().filter(|s| s.slot == slot);
    Ok(match (holds.next(), holds.next()) {
        (None, _) => Hold::Absent,
        (Some(s), None) => Hold::Held(json!({
            "boot_id":report.boot_id, "since_ms":s.since_ms, "code":s.code
        })),
        _ => Hold::Unknown,
    })
}

pub(super) async fn target(conn: &mut PgConnection, node: Uuid, slot: u32) -> Result<Value> {
    let Hold::Held(target) = current(conn, node, slot).await? else {
        return Err(conflict("The worker does not report this slot as held"));
    };
    // A release archives the slot's state: never while an attempt there holds
    // its task on the boot that reports the hold (or on an unknown boot). An
    // attempt launched on an older boot cannot outlive the reboot; releasing
    // its slot from the newer boot is how its stop is proven (reboot_stop).
    let holds_task: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM execution_attempt_slots s JOIN execution_attempts a USING(attempt_id)
         LEFT JOIN profiled_launches l ON l.attempt_id=a.attempt_id
         WHERE s.node_id=$1 AND s.slot=$2 AND a.node_id=$1 AND a.holds_task
           AND COALESCE(l.launch_binding#>>'{session,boot_id}'=$3, true))",
    )
    .bind(node)
    .bind(slot as i32)
    .bind(target["boot_id"].as_str().unwrap_or_default())
    .fetch_one(&mut *conn)
    .await?;
    if holds_task {
        return Err(conflict(
            "An attempt on this slot still holds its task; settle it before releasing the slot",
        ));
    }
    Ok(target)
}

pub(super) async fn dispatchable(
    conn: &mut PgConnection,
    node: Uuid,
    receiver: &str,
) -> Result<Option<Uuid>> {
    // Only a queued, unassigned order can be retired. A running order may
    // have reached the worker even when no receipt has arrived yet.
    let Some(row) = sqlx::query(
        "SELECT id,slot,slot_release_target,status FROM worker_diagnostic_jobs
         WHERE node_id=$1 AND kind=$2 AND result IS NULL AND
           ((status='queued' AND receiver_id IS NULL) OR (status='running' AND receiver_id=$3))
         FOR UPDATE",
    )
    .bind(node)
    .bind(SLOT_RELEASE)
    .bind(receiver)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(None);
    };
    let id: Uuid = row.get("id");
    let running = row.get::<&str, _>("status") == "running";
    let target: Option<Value> = row.get("slot_release_target");
    let error = match current(conn, node, row.get::<i32, _>("slot") as u32).await? {
        Hold::Unknown => return Ok(None),
        // A receiver re-polls for its operation to resend a cached receipt.
        Hold::Absent if running => return Ok(Some(id)),
        Hold::Absent => "slot_not_reported_held",
        Hold::Held(hold) if target.as_ref() == Some(&hold) => return Ok(Some(id)),
        Hold::Held(_) if running || target.is_none() => return Ok(None),
        Hold::Held(_) => "hold_changed",
    };
    sqlx::query(
        "UPDATE worker_diagnostic_jobs SET status='completed',result=$2,updated_at_ms=$3
         WHERE id=$1 AND status='queued' AND receiver_id IS NULL AND result IS NULL",
    )
    .bind(id)
    .bind(json!({"ok":false,"phase":"dispatch","error":error}))
    .bind(now())
    .execute(conn)
    .await?;
    Ok(None)
}
