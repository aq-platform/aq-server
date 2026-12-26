//! Release authority for a predecessor that produced a result. The B4 receipts
//! establish that replacing it is safe; delivery, an owner retry or a fresh
//! start must authorize it. Until then its result waits on delivery.
use crate::error::{AppError, db};
use aq_delivery::result_guard::RECORDED_POLICY_RETRY_SQL;
use sqlx::PgConnection;
use uuid::Uuid;

/// The store format that records delivery hold reclaims.
const RECLAIM_FORMAT: i32 = 357;

pub(crate) async fn result_hold(
    conn: &mut PgConnection,
    task: Uuid,
    predecessor: Option<Uuid>,
) -> Result<Option<&'static str>, AppError> {
    // Historical stores retain their original scheduling contract. These
    // joins use the current owner-hold, retry, and checkpoint schema.
    let format: i32 =
        sqlx::query_scalar("SELECT value::int FROM meta WHERE key='state_format_version'")
            .fetch_one(&mut *conn)
            .await
            .map_err(db)?;
    if format < aq_machine_control::holds::OWNER_HOLDS_FORMAT as i32 {
        return Ok(None);
    }
    // A delivery hold release that reclaimed a retried attempt's claim
    // (Task aaa2b304) withdraws that retry while the attempt holds the task
    // again: its result waits on delivery as before the retry.
    let reclaimed = if format >= RECLAIM_FORMAT {
        "(p.holds_task AND EXISTS(SELECT 1 FROM delivery_admission_reclaims r WHERE r.attempt_id=p.attempt_id))"
    } else {
        "FALSE"
    };
    let single_start = match predecessor {
        Some(attempt) => aq_machine_control::owner_retry::single_start_lineage(conn, task, attempt)
            .await
            .map_err(db)?,
        None => false,
    };
    let generation = aq_machine_control::current_lineage_sql!(generation "a");
    let block: Option<Option<String>> = sqlx::query_scalar(&format!(
        "WITH prior AS (
           SELECT a.attempt_id,a.holds_task,{generation} AS generation
           FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
           WHERE a.task_id=$1 AND ($2::uuid IS NULL OR a.attempt_id=$2)
             AND (a.holds_task OR NOT profiled_never_granted_valid(a.attempt_id))
           ORDER BY l.offer_expires_at_ms DESC,a.attempt_id DESC LIMIT 1
         )
         SELECT CASE
           -- A prepared offer can outlive the start that consumed this release.
           -- Never-granted offers keep the approval available to one start.
           WHEN $2::uuid IS NOT NULL AND EXISTS(SELECT 1 FROM execution_attempts a WHERE a.task_id=$1
             AND a.kind='profiled_v1' AND {generation}>p.generation
             AND (a.holds_task OR NOT profiled_never_granted_valid(a.attempt_id))) THEN 'held'
           -- Task 20618c9d: a recorded merge of the retained result is its delivery.
           -- Nothing is left to retry: the merge settles the result, and a resume or
           -- an override offers the merged work again to no attempt. Only delivery's
           -- own return of the result still lets a successor start.
           WHEN EXISTS(SELECT 1 FROM delivery_merge_evidence m
                       WHERE m.result_id=h.report_id AND m.task_id=$1)
             AND d.decision IS DISTINCT FROM 'returned' THEN 'held'
           WHEN (NOT {reclaimed} AND (EXISTS(
             SELECT 1 FROM owner_task_retry_intents i
             WHERE i.task_id=$1 AND i.predecessor=p.attempt_id AND i.released_at IS NOT NULL
           ) OR EXISTS(
             SELECT 1 FROM task_limit_overrides o
             WHERE o.task_id=$1 AND o.attempt_id=p.attempt_id
               AND o.recorded_at_ms>=COALESCE(d.decided_at_ms,0)
               AND o.recorded_at_ms>=COALESCE((extract(epoch FROM q.created_at)*1000)::bigint,0)
           ) OR EXISTS(
             SELECT 1 FROM task_fresh_starts f WHERE f.task_id=$1 AND f.attempt_id=p.attempt_id
           ))) OR x.attempt_id IS NOT NULL THEN NULL
           -- Any disposition ends the lineage, an old hold expiry too: nothing
           -- else would wake its released result.
           WHEN d.decision='held' THEN 'held'
           -- Delivery can project an earlier return after redispatch. Only the
           -- settlement establishes when policy authorized the retry.
           WHEN q.created_at IS NOT NULL AND
             COALESCE(s.updated_at_ms,0)<=(extract(epoch FROM q.created_at)*1000)::bigint
             THEN 'redispatch'
           -- A retained wait handoff continues the stopped attempt's run.
           -- Publication binds the one successor to this ready wait atomically.
           WHEN EXISTS(
             SELECT 1 FROM hibernation_suspensions h JOIN agent_wait_resume_intents i USING(wait_id)
             WHERE h.predecessor_attempt_id=p.attempt_id AND h.phase='parked_retained'
               AND h.handoff_attempt_id IS NULL AND i.state='ready'
               AND hibernation_parked_stopped(h.predecessor_attempt_id,h.predecessor_node_id)
           ) THEN NULL
           WHEN EXISTS(SELECT 1 FROM checkpoint_continuation_requests c
                       WHERE c.predecessor=p.attempt_id) THEN NULL
           WHEN EXISTS(SELECT 1 FROM attempt_handoffs f WHERE f.attempt_id=p.attempt_id) THEN NULL
           -- A silence stop below the replacement ceiling leaves its attempt to be
           -- replaced (R23). A cancelled attempt's report is never accepted, so no
           -- delivery of it is awaited; at the ceiling the quarantine holds the task.
           WHEN EXISTS(SELECT 1 FROM profiled_cancellations c
                       WHERE c.attempt_id=p.attempt_id AND c.reason='harness_silence')
             AND NOT EXISTS(SELECT 1 FROM stall_quarantines q WHERE q.attempt_id=p.attempt_id)
             THEN NULL
           -- Delivery's own return starts the next attempt after an owner retry
           -- too: its playbook counts returns against the project's max_returns.
           WHEN s.evidence->>'decision'='work.return' AND {RECORDED_POLICY_RETRY_SQL} THEN NULL
           WHEN $3 THEN 'held'
           WHEN {RECORDED_POLICY_RETRY_SQL} THEN NULL
           WHEN h.report_id IS NULL THEN NULL
           ELSE 'held'
         END
         FROM prior p LEFT JOIN profiled_result_heads h USING(attempt_id)
         LEFT JOIN delivery_decisions d ON d.result_id=h.report_id AND d.task_id=$1
         LEFT JOIN profiled_auto_settlements s ON s.report_id=h.report_id AND s.attempt_id=p.attempt_id
         LEFT JOIN profiled_stopped_dispositions x ON x.attempt_id=p.attempt_id
         LEFT JOIN LATERAL (SELECT max(created_at) AS created_at
           FROM retained_publication_redispatch_requests WHERE report_id=h.report_id) q ON TRUE",
    ))
    .bind(task)
    .bind(predecessor)
    .bind(single_start)
    .fetch_optional(conn)
    .await
    .map_err(db)?;
    // Without delivery's return or an owner's release the result waits on delivery.
    Ok(block.flatten().map(|code| match code.as_str() {
        "redispatch" => aq_delivery::git_grant::PUBLICATION_REDISPATCH_PENDING,
        _ => "delivery_result_held",
    }))
}
