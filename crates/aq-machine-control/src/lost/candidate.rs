//! Rediscover a lost guardian after the original journal has gone missing.
//! Discovery conveys no stop authority. Only the node can prove teardown.
use crate::{Error, closed_launch, slot_availability};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(serde::Deserialize)]
pub struct Receiver {
    pub boot_id: Option<Uuid>,
}

#[derive(serde::Serialize)]
pub struct Candidate {
    pub attempt_id: Uuid,
    slot: i32,
    assignment_generation: i64,
    boot_id: Uuid,
    guardian: Value,
}

/// Read under the node lock. Check the same predicates again at release,
/// after locking the attempt. Never return an entire Started request.
pub async fn candidate(
    conn: &mut PgConnection,
    node: Uuid,
    boot: Uuid,
) -> Result<Option<Candidate>, Error> {
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let obs = slot_availability::latest(conn, node, now).await?;
    let Some(report) = obs.report.filter(|r| {
        obs.state == slot_availability::SlotAvailabilityState::Fresh && r.boot_id == boot
    }) else {
        return Ok(None);
    };
    let rows = sqlx::query_as::<_, (Uuid, i32, i64, Uuid, Value)>(
        "SELECT c.attempt_id, s.slot::int AS slot,
            (l.launch_binding->>'assignment_generation')::bigint AS assignment_generation,
            (l.launch_binding#>>'{session,boot_id}')::uuid AS boot_id,
            convert_from(r.request_bytes,'utf8')::jsonb#>'{observation,guardian}' AS guardian
         FROM execution_attempt_compute c
         JOIN execution_attempts a USING(node_id,attempt_id)
         JOIN execution_attempt_slots s USING(node_id,attempt_id)
         JOIN profiled_launches l USING(attempt_id)
         JOIN profiled_authority_hot h USING(attempt_id)
         JOIN profiled_started_receipts r USING(attempt_id)
         JOIN LATERAL (
             SELECT target, result, receiver_boot_id, hold_since_ms
             FROM held_slot_diagnostics
             WHERE node_id=c.node_id AND target->>'expected_attempt_id'=c.attempt_id::text
             ORDER BY requested_at_ms DESC, operation_id DESC LIMIT 1
         ) d ON true
         WHERE c.node_id=$1 AND NOT c.released AND a.holds_task AND a.kind='profiled_v1'
           AND h.state->>'status'='cancelling' AND h.state->'revoked'='true'::jsonb
           AND jsonb_typeof(h.state->'grant')='object'
           AND h.state#>>'{stop,kind}' IN ('running','unknown')
           AND l.launch_binding#>>'{session,node_id}'=$1::uuid::text
           AND l.launch_binding#>>'{session,boot_id}'<>$2::uuid::text
           AND convert_from(r.request_bytes,'utf8')::jsonb#>'{observation,guardian,intent,session}'
               =l.launch_binding->'session'
           AND d.receiver_boot_id=$2 AND d.hold_since_ms IS NULL
           AND d.target->>'node_id'=c.node_id::text AND d.target->>'slot'=s.slot::text
           AND d.target->>'boot_id'=l.launch_binding#>>'{session,boot_id}'
           AND d.target->'expected_generation'=l.launch_binding->'assignment_generation'
           AND d.result->>'status'='observed'
           AND d.result#>>'{diagnosis,available_slot,state}'='unknown'
           AND d.result#>>'{diagnosis,available_slot,reason}' IN ('journal_missing','journal_attempt_missing')
           AND d.result#>>'{diagnosis,available_slot,reused_by_attempt_id}' IS NULL
           AND EXISTS(SELECT FROM profiled_launch_source_exports x WHERE x.attempt_id=c.attempt_id)
           AND NOT EXISTS(SELECT FROM profiled_stopped_receipts t WHERE t.attempt_id=c.attempt_id)
           AND NOT EXISTS(SELECT FROM profiled_result_reports p WHERE p.attempt_id=c.attempt_id)
           AND NOT EXISTS(SELECT FROM held_slot_stop_proofs p WHERE p.attempt_id=c.attempt_id)
         ORDER BY s.slot",
    )
    .bind(node)
    .bind(boot)
    .fetch_all(&mut *conn)
    .await?;
    for (attempt_id, slot, assignment_generation, boot_id, guardian) in rows {
        if !report.unavailable.iter().any(|s| s.slot as i32 == slot)
            && !closed_launch::effects_present(conn, attempt_id).await?
        {
            return Ok(Some(Candidate {
                attempt_id,
                slot,
                assignment_generation,
                boot_id,
                guardian,
            }));
        }
    }
    Ok(None)
}
