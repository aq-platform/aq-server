//! A restarted receiver can read an older sealed journal. Ask once per
//! receiver boot and assignment, after explicit jobs have had priority.
use super::*;

pub(in crate::diagnostics) async fn inspect(
    conn: &mut PgConnection,
    node: Uuid,
    boot: Uuid,
    receiver: &str,
) -> Result<Option<Value>> {
    // The authenticated receiver poll already holds the node allocation lock.
    // Start from live reservations. Never derive an assignment from inventory.
    let candidate: Option<DbJson<Target>> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'machine_id',COALESCE(n.machine_key,r.report#>>'{machine,key}'),
            'node_id',c.node_id,'slot',s.slot,'expected_attempt_id',c.attempt_id,
            'boot_id',l.launch_binding#>>'{session,boot_id}',
            'expected_generation',l.launch_binding->'assignment_generation')
         FROM execution_attempt_compute c
         JOIN nodes n ON n.id=c.node_id
         JOIN node_machine_reports r USING(node_id)
         JOIN execution_attempt_slots s USING(node_id,attempt_id)
         JOIN profiled_launches l USING(attempt_id)
         JOIN profiled_authority_hot h USING(attempt_id)
         WHERE c.node_id=$1 AND NOT c.released AND h.state->>'status'='cancelling'
           AND h.state->'revoked'='true'::jsonb
           AND l.launch_binding#>>'{session,boot_id}' <> ($2::uuid)::text
           AND COALESCE(n.machine_key,r.report#>>'{machine,key}') IS NOT NULL
           AND NOT EXISTS(SELECT FROM held_slot_stop_proofs p WHERE p.attempt_id=c.attempt_id)
           AND NOT EXISTS(SELECT FROM held_slot_diagnostics d WHERE d.node_id=c.node_id
               AND ((d.result IS NULL AND d.unavailable_reason IS NULL) OR
                   (d.receiver_boot_id=$2 AND d.target->>'expected_attempt_id'=c.attempt_id::text
                    AND (d.result IS NOT NULL OR d.requested_at_ms>$3))))
           AND NOT EXISTS(SELECT FROM worker_receipt_recoveries w WHERE w.node_id=c.node_id
               AND w.result IS NULL AND w.unavailable_reason IS NULL AND w.expires_at_ms>$4)
           AND NOT EXISTS(SELECT FROM worker_diagnostic_jobs j WHERE j.node_id=c.node_id
               AND j.status IN ('queued','running'))
         ORDER BY s.slot LIMIT 1",
    )
    .bind(node)
    .bind(boot)
    .bind(now() - 300_000)
    .bind(now())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(DbJson(target)) = candidate else {
        return Ok(None);
    };
    if !target.valid()
        || !matches!(
            target
                .current_hold(conn, Some(boot), false, now(), Purpose::Diagnosis)
                .await?,
            Hold::Present { since: None, .. }
        )
    {
        return Ok(None);
    }
    // Attribute this automatic inspection to the polling node. Keep the
    // usual assignment, receiver, evidence window and receipt checks.
    let req = Request {
        operation_id: Uuid::new_v4(),
        target,
    };
    request(conn, node, None, req).await?;
    dispatch(conn, node, receiver).await
}
