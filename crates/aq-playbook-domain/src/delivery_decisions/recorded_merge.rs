//! Task a013e310: a playbook `pull_request.merge` recorded the merge of a
//! retained result (aq-worker task f13f3ebb, PR 233), but the operation never
//! completed, so the playbook never reached `work.complete`. The result kept
//! no delivery decision, its attempt held the task, and
//! `result.delivery.merged` refused because the merge was already recorded.
//!
//! The recorded merge is the delivery. [`settle_recorded_merge`] runs the
//! settlement `work.complete` runs and records its decision, once per result.
//! [`settle_recorded_merges`] finds the results stuck like this, and a merge
//! operation whose recorded merge has settled its result answers `merged`
//! ([`merge_settled`]), so the playbook run finishes.
use super::{Decision, DeliverySettlement, Settled, decision, record};
use crate::Result;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// How long a playbook merge operation may still run after it recorded its
/// merge (it only deletes the task branch then) before the result is settled
/// from the recorded merge without it.
pub const RECORDED_MERGE_GRACE_MS: i64 = 10 * 60 * 1000;

/// Settles `result` of `task` from its recorded merge as `work.complete`
/// does: the server's settlement (with all of its fences) and then the
/// `completed` decision. Idempotent: a result with a decision is not settled
/// again, and its decision is answered. Returns the decision on the result
/// afterwards: `None` when no merge of it is recorded or the settlement is
/// still pending (a later call replays it).
pub async fn settle_recorded_merge(
    port: &dyn DeliverySettlement,
    pool: &PgPool,
    now_ms: i64,
    (task, result): (Uuid, Uuid),
) -> Result<Option<String>> {
    let mut tx = crate::bridge_tx(pool).await?;
    let merged: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_merge_evidence WHERE result_id=$1 AND task_id=$2)",
    )
    .bind(result)
    .bind(task)
    .fetch_one(&mut *tx)
    .await?;
    let decided = decision(&mut tx, result).await?;
    tx.commit().await?;
    if !merged || decided.is_some() {
        return Ok(decided.filter(|_| merged));
    }
    if port.complete(result).await? == Settled::Completed {
        let d = Decision {
            task,
            result,
            decision: "completed",
            reason: None,
            detail: None,
            update_from_main: None,
        };
        let mut tx = crate::bridge_tx(pool).await?;
        record(&mut tx, &d, now_ms).await?;
        tx.commit().await?;
    }
    let mut tx = crate::bridge_tx(pool).await?;
    let decided = decision(&mut tx, result).await?;
    tx.commit().await?;
    Ok(decided)
}

/// Settles the results whose merge a playbook `pull_request.merge` recorded
/// at or before `recorded_before_ms`, while that operation still runs, the
/// result has no decision and its attempt still holds the task
/// ([`settle_recorded_merge`]). At most 16 per call, oldest merge first.
/// Returns the tasks completed.
pub async fn settle_recorded_merges(
    port: &dyn DeliverySettlement,
    pool: &PgPool,
    now_ms: i64,
    recorded_before_ms: i64,
) -> Result<Vec<Uuid>> {
    let mut tx = crate::bridge_tx(pool).await?;
    let stuck: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT m.task_id,m.result_id FROM delivery_merge_evidence m
         JOIN playbook_host_operations o ON o.operation_id=m.operation_id
         JOIN profiled_result_reports r ON r.report_id=m.result_id
         JOIN execution_attempts a ON a.attempt_id=r.attempt_id
         WHERE o.command_name='pull_request.merge' AND o.status='running' AND a.holds_task
           AND m.observed_at_ms<=$1
           AND NOT EXISTS(SELECT 1 FROM delivery_decisions d WHERE d.result_id=m.result_id)
         ORDER BY m.observed_at_ms,m.result_id LIMIT 16",
    )
    .bind(recorded_before_ms)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut completed = Vec::new();
    for (task, result) in stuck {
        if completed.contains(&task) {
            continue;
        }
        match settle_recorded_merge(port, pool, now_ms, (task, result)).await {
            Ok(Some(d)) if d == "completed" => completed.push(task),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%task, %result, %error, "recorded merge not settled yet")
            }
        }
    }
    Ok(completed)
}

/// Whether the merge that `operation` recorded for `result` has completed the
/// result. The operation then answers `merged` without another forge or Git
/// step, and the playbook's `work.complete` answers the recorded decision.
pub async fn merge_settled(db: &mut PgConnection, operation: Uuid, result: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_merge_evidence m
           JOIN delivery_decisions d ON d.result_id=m.result_id
         WHERE m.operation_id=$1 AND m.result_id=$2 AND d.decision IN ('completed','evidence_only'))",
    )
    .bind(operation)
    .bind(result)
    .fetch_one(db)
    .await?)
}
