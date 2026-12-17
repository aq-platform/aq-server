//! Retry authority for a predecessor that produced a result. The B4 receipts
//! establish that replacing it is safe; delivery or a retry must authorize it.
use crate::error::{AppError, db};
use aq_delivery::result_guard::RECORDED_POLICY_RETRY_SQL;
use sqlx::PgConnection;
use uuid::Uuid;

pub(crate) const RETRY_REQUIRED: &str = "replacement_result_retry_required";

pub(crate) async fn result_retry_hold(
    conn: &mut PgConnection,
    task: Uuid,
    predecessor: Option<Uuid>,
) -> Result<Option<&'static str>, AppError> {
    Ok(result_block(conn, task, predecessor)
        .await?
        .map(|(reason, _)| reason))
}

// Return the actual predecessor selected by admission, including on a fresh
// assessment after a historical hold expiry.
async fn result_block(
    conn: &mut PgConnection,
    task: Uuid,
    predecessor: Option<Uuid>,
) -> Result<Option<(&'static str, Uuid)>, AppError> {
    // Historical stores retain their original scheduling contract. These
    // joins use the current owner-hold, retry, and checkpoint schema.
    let current: bool =
        sqlx::query_scalar("SELECT value::int >= $1 FROM meta WHERE key='state_format_version'")
            .bind(aq_machine_control::holds::OWNER_HOLDS_FORMAT as i32)
            .fetch_one(&mut *conn)
            .await
            .map_err(db)?;
    if !current {
        return Ok(None);
    }
    let single_start = match predecessor {
        Some(attempt) => aq_machine_control::owner_retry::single_start_lineage(conn, task, attempt)
            .await
            .map_err(db)?,
        None => false,
    };
    let generation = aq_machine_control::current_lineage_sql!(generation "a");
    let block: Option<(Option<String>, Uuid)> = sqlx::query_as(&format!(
        "WITH prior AS (
           SELECT a.attempt_id,{generation} AS generation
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
             AND (a.holds_task OR NOT profiled_never_granted_valid(a.attempt_id))) THEN 'retry'
           WHEN EXISTS(
             SELECT 1 FROM owner_task_retry_intents i
             WHERE i.task_id=$1 AND i.predecessor=p.attempt_id AND i.released_at IS NOT NULL
           ) OR EXISTS(
             SELECT 1 FROM task_limit_overrides o
             WHERE o.task_id=$1 AND o.attempt_id=p.attempt_id
               AND o.recorded_at_ms>=COALESCE(d.decided_at_ms,0)
               AND o.recorded_at_ms>=COALESCE((extract(epoch FROM q.created_at)*1000)::bigint,0)
           ) OR EXISTS(
             SELECT 1 FROM task_fresh_starts f WHERE f.task_id=$1 AND f.attempt_id=p.attempt_id
           ) OR x.receipt->>'reason'<>'hold_expired' THEN NULL
           WHEN d.decision='held' THEN 'held'
           WHEN x.attempt_id IS NOT NULL AND h.report_id IS NOT NULL THEN 'retry'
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
           WHEN $3 THEN 'retry'
           WHEN {RECORDED_POLICY_RETRY_SQL} THEN NULL
           WHEN h.report_id IS NULL THEN NULL
           ELSE 'retry'
         END, p.attempt_id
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
    Ok(block.and_then(|(code, attempt)| {
        let reason = match code?.as_str() {
            "held" => "delivery_result_held",
            "redispatch" => aq_delivery::git_grant::PUBLICATION_REDISPATCH_PENDING,
            _ => RETRY_REQUIRED,
        };
        Some((reason, attempt))
    }))
}

/// This is an observation only. A release can arrive after the previous claim
/// ended, so recording another persistent task hold would outlive its cause.
pub(crate) async fn retry_review(
    pool: &sqlx::PgPool,
    project: Uuid,
    task: Uuid,
    now: u64,
) -> Result<Option<(Uuid, Uuid)>, AppError> {
    let mut tx = pool.begin().await.map_err(db)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let has_report: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM execution_attempts a JOIN profiled_result_heads USING(attempt_id)
          WHERE a.task_id=$1) AND NOT EXISTS(SELECT FROM execution_attempts WHERE task_id=$1 AND holds_task)"
    ).bind(task).fetch_one(&mut *tx).await.map_err(db)?;
    if !has_report {
        return Ok(None);
    }
    let assessment = super::assess_task_in(&mut tx, task, now).await?;
    let predecessor = match assessment {
        super::Assessment::Fresh => None,
        super::Assessment::Replace(r) if !r.waiting_for_launch_release() => Some(r.predecessor),
        _ => return Ok(None),
    };
    let Some((RETRY_REQUIRED, attempt)) = result_block(&mut tx, task, predecessor).await? else {
        return Ok(None);
    };
    sqlx::query_as(
        "SELECT attempt_id, report_id FROM profiled_result_heads JOIN profiled_launches USING(attempt_id)
         WHERE attempt_id=$1 AND execution_spec#>>'{lifecycle,project_id}'=$2"
    ).bind(attempt).bind(project.to_string()).fetch_optional(&mut *tx).await.map_err(db)
}
