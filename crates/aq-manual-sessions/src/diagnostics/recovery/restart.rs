//! Recover only original acknowledged receipts from a proven stopped journal.
//! Never synthesize execution, effect or retention facts from a diagnosis.
use super::*;

pub(in crate::diagnostics) async fn verified(
    conn: &mut PgConnection,
    target: &Target,
    boot: Uuid,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM held_slot_stop_proofs p
            JOIN held_slot_diagnostics d USING(operation_id)
            WHERE p.attempt_id=$1 AND d.node_id=$2 AND d.receiver_boot_id=$3
              AND d.hold_since_ms IS NULL AND d.target=$4)",
    )
    .bind(target.expected_attempt_id)
    .bind(target.node_id)
    .bind(boot)
    .bind(DbJson(target))
    .fetch_one(conn)
    .await?)
}

pub(in crate::diagnostics) async fn continuation(
    conn: &mut PgConnection,
    node: Uuid,
    boot: Uuid,
    operation: Uuid,
) -> Result<Option<DbJson<Target>>> {
    Ok(sqlx::query_scalar(include_str!("continuation.sql"))
        .bind(node)
        .bind(boot)
        .bind(operation)
        .bind(now())
        .fetch_optional(conn)
        .await?)
}

// Called after explicit work on an authenticated idle poll with the node lock.
// The only continuation after a refusal requires the paired durable stop,
// a new receiver boot and the ability to verify regenerated acknowledgements.
pub(in crate::diagnostics) async fn replay(
    conn: &mut PgConnection,
    node: Uuid,
    boot: Uuid,
    reads_cache: bool,
    compares_ack: bool,
) -> Result<Option<Value>> {
    let target: Option<DbJson<Target>> = sqlx::query_scalar(
        "SELECT d.target FROM execution_attempt_compute c
         JOIN held_slot_stop_proofs p USING(attempt_id)
         JOIN held_slot_diagnostics d USING(operation_id)
         JOIN profiled_authority_hot h USING(attempt_id)
         WHERE c.node_id=$1 AND NOT c.released AND d.node_id=c.node_id
           AND d.receiver_boot_id=$2 AND d.hold_since_ms IS NULL
           AND d.target->>'boot_id'<>($2::uuid)::text
           AND h.state->>'status'='cancelling' AND h.state->'revoked'='true'::jsonb
           AND NOT EXISTS(SELECT FROM worker_receipt_recoveries w WHERE w.node_id=$1
               AND ((w.result IS NULL AND w.unavailable_reason IS NULL AND w.expires_at_ms>$3)
                  OR (w.target=d.target AND w.receiver_boot_id=$2 AND
                      (w.result IS NOT NULL OR w.requested_at_ms>$3-300000))))
           AND NOT EXISTS(SELECT FROM worker_diagnostic_jobs j WHERE j.node_id=$1
               AND j.status IN ('queued','running'))
           AND NOT EXISTS(SELECT FROM held_slot_diagnostics pending WHERE pending.node_id=$1
               AND pending.result IS NULL AND pending.unavailable_reason IS NULL AND pending.expires_at_ms>$3)
         ORDER BY d.requested_at_ms LIMIT 1",
    )
    .bind(node)
    .bind(boot)
    .bind(now())
    .fetch_optional(&mut *conn)
    .await?;
    let operation_id = Uuid::new_v4();
    let target = match target {
        Some(target) => target,
        None if compares_ack => {
            let Some(target) = continuation(conn, node, boot, operation_id).await? else {
                return Ok(None);
            };
            target
        }
        None => return Ok(None),
    }
    .0;
    if !matches!(
        target
            .current_hold(
                conn,
                Some(boot),
                false,
                now(),
                Purpose::ReceiptRecovery(operation_id)
            )
            .await?,
        Hold::Present { since: None, .. }
    ) {
        return Ok(None);
    }
    let req = Request {
        operation_id,
        target,
        reason: "Check the original acknowledged receipts after confirmed stop on a previous boot"
            .into(),
    };
    request(conn, node, None, req).await?;
    dispatch(conn, node, reads_cache, compares_ack).await
}
