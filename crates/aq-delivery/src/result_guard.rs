//! Delivery's hold on a human-controlled branch or an unattended retry.
use crate::commands::{Completion, Delivery, DeliveryTarget, task_branch};
use crate::{DeliveryError, Result};
use sqlx::PgConnection;
use uuid::Uuid;

pub const OWNER_DRAFT: &str = "owner_draft";
pub const ACTORLESS_LINEAGE: &str = "actorless_lineage";
pub use crate::queue_lock::PR_IN_MERGE_QUEUE;

/// An automatic retry belongs to the exact result that settlement returned.
/// A playbook return must also have its final delivery decision. An older
/// expiry receipt without the original hold reason does not carry authority.
/// The caller joins settlement as `s` and the result's delivery decision as `d`.
pub const RECORDED_POLICY_RETRY_SQL: &str =
    "(s.disposition='rework_required' AND s.evidence->>'owner_operation_id' IS NULL
      AND NULLIF(btrim(s.reason),'') IS NOT NULL
      AND (COALESCE(s.evidence->>'requested_reason',s.reason)<>'hold_expired'
           OR s.evidence->>'expired_hold_reason' IS NOT NULL)
      AND CASE WHEN s.evidence->>'decision'='work.return' THEN
        d.decision='returned' AND d.reason=s.reason
      ELSE s.policy_actor='aq.settlement.default-policy@1' END)";

/// AQ opens ready PRs. An open draft on the task branch is a forge-side hold.
/// A branch lookup also finds drafts that AQ has never recorded locally. AQ's
/// own check-run draft counts too: [`checks_draft`] tells it apart.
pub(crate) async fn owner_draft(
    delivery: &Delivery,
    target: &DeliveryTarget,
    task: Uuid,
) -> Result<bool> {
    delivery
        .forge()
        .branch_has_draft(&target.github, &task_branch(task))
        .await
        .map_err(|error| {
            tracing::warn!(%task, %error, "could not verify the task branch's draft state");
            DeliveryError::Transport
        })
}

/// Whether the task's pull request is still the draft AQ opened for a check
/// run its agent started. AQ marks it ready at the next publication, so it is
/// no owner's hold.
async fn checks_draft(db: &mut PgConnection, task: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_pull_requests WHERE task_id=$1 AND checks_draft)",
    )
    .bind(task)
    .fetch_one(db)
    .await
}

/// Ends the recorded owner draft hold of `report` once the forge shows no
/// owner draft on the task branch: the result is then undecided again. A forge
/// that does not answer keeps the hold. Whether the hold ended.
pub async fn end_owner_draft(
    db: &mut PgConnection,
    (task, report): (Uuid, Uuid),
    (delivery, target): (&Delivery, &DeliveryTarget),
) -> Result<bool> {
    if !checks_draft(db, task).await?
        && !matches!(owner_draft(delivery, target, task).await, Ok(false))
    {
        return Ok(false);
    }
    let ended = sqlx::query(
        "DELETE FROM delivery_decisions
         WHERE result_id=$1 AND task_id=$2 AND decision='held' AND reason=$3",
    )
    .bind(report)
    .bind(task)
    .bind(OWNER_DRAFT)
    .execute(db)
    .await?;
    Ok(ended.rows_affected() == 1)
}

/// How one run of a task started, as [`run_start`] reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunStart {
    /// No launch record, or the scheduler admitted the task's first attempt.
    Unattended,
    /// An owner action or a recorded retry policy authorized this launch.
    Authorized,
    /// Delivery or settlement returned the predecessor's result for rework,
    /// or the replacement owner released a failed execution,
    /// and the replacement started without an action of its own: the run
    /// carries whatever authorized the predecessor.
    Recovered(Uuid),
    /// The predecessor ended with neither an action nor a rework.
    Actorless,
}

/// A wait handoff continues the same run. Every other successor needs an
/// owner action or a recorded automatic policy decision. Legacy rework rows
/// without the policy's full evidence continue the predecessor's lineage.
/// Execution recovery can leave a replacement release without a settlement;
/// when a result exists, that release also continues the predecessor's
/// authorization instead of granting a new action or resetting its budget.
async fn actorless(db: &mut PgConnection, task: Uuid, attempt: Uuid) -> sqlx::Result<bool> {
    let mut seen = std::collections::HashSet::new();
    let mut current = attempt;
    loop {
        if !seen.insert(current) {
            // A cycle in the records shows no action that started the chain.
            return Ok(true);
        }
        match run_start(db, task, current).await? {
            RunStart::Authorized => return Ok(false),
            // The attempt itself is a first attempt, or has no launch record.
            RunStart::Unattended => return Ok(current != attempt),
            RunStart::Actorless => return Ok(true),
            RunStart::Recovered(predecessor) => current = predecessor,
        }
    }
}

/// How the run containing `attempt` started. Its first attempt is found
/// through wait handoffs. Its predecessor is the attempt the launch's own
/// selection decision replaced (`inputs.replacement.predecessor_attempt_id`),
/// as the owner or supervisor `task.retry` intent names it. Without that
/// record it is the task's previous launch that was not a never-granted
/// offer: an offer that expired unclaimed between the retry's release and the
/// replacement is not what the retry released, and the B4 history skips it
/// too (task 0890c907-cb15-4970-91bc-20261210e032).
async fn run_start(db: &mut PgConnection, task: Uuid, attempt: Uuid) -> sqlx::Result<RunStart> {
    let row: Option<(Option<Uuid>, bool, bool)> = sqlx::query_as(&format!(
        "WITH RECURSIVE lineage(attempt_id) AS (
           SELECT $2::uuid
           UNION
           SELECT h.predecessor_attempt_id FROM lineage
           JOIN hibernation_suspensions h ON h.handoff_attempt_id=lineage.attempt_id
           JOIN execution_attempts a ON a.attempt_id=h.predecessor_attempt_id AND a.task_id=$1
         )
         SELECT pr.attempt_id, pr.attempt_id IS NOT NULL AND (EXISTS(
             SELECT 1 FROM owner_task_retry_intents i JOIN dashboard_operations d USING(operation_id)
             WHERE i.task_id=$1 AND i.predecessor=pr.attempt_id AND d.kind='task.retry'
               AND i.released_at IS NOT NULL
               AND extract(epoch FROM i.released_at)*1000 < l.offer_expires_at_ms
           ) OR EXISTS(
             SELECT 1 FROM task_fresh_starts f WHERE f.task_id=$1 AND f.attempt_id=pr.attempt_id
               AND f.recorded_at_ms < l.offer_expires_at_ms
           ) OR EXISTS(
             SELECT 1 FROM task_limit_overrides o JOIN dashboard_operations d USING(operation_id)
             WHERE o.task_id=$1 AND o.attempt_id=pr.attempt_id AND o.recorded_at_ms<l.offer_expires_at_ms
               AND d.kind IN ('task.retry','task.dependency.add')
           ) OR EXISTS(
             SELECT 1 FROM profiled_stopped_dispositions s WHERE s.task_id=$1 AND s.attempt_id=pr.attempt_id
               AND (s.receipt->>'recorded_at_ms')::bigint < l.offer_expires_at_ms
           ) OR EXISTS(
             SELECT 1 FROM profiled_replacement_releases r
             WHERE r.attempt_id=pr.attempt_id AND r.task_id=$1
               AND r.recorded_at_ms<l.offer_expires_at_ms
               AND NOT EXISTS(SELECT 1 FROM profiled_result_heads h WHERE h.attempt_id=pr.attempt_id)
           ) OR EXISTS(
             SELECT 1 FROM checkpoint_continuation_requests c WHERE c.predecessor=pr.attempt_id
           ) OR EXISTS(
             SELECT 1 FROM attempt_handoffs f WHERE f.attempt_id=pr.attempt_id
           ) OR EXISTS(
             SELECT 1 FROM profiled_result_heads h JOIN profiled_auto_settlements s USING(attempt_id,report_id)
             LEFT JOIN delivery_decisions d ON d.result_id=s.report_id AND d.task_id=$1
             WHERE h.attempt_id=pr.attempt_id AND s.updated_at_ms<l.offer_expires_at_ms
               AND {RECORDED_POLICY_RETRY_SQL}
           )), (EXISTS(
             SELECT 1 FROM profiled_auto_settlements s
             WHERE s.attempt_id=pr.attempt_id AND s.disposition='rework_required'
               AND s.updated_at_ms < l.offer_expires_at_ms
           ) OR EXISTS(
             SELECT 1 FROM profiled_replacement_releases r
             WHERE r.attempt_id=pr.attempt_id AND r.task_id=$1
               AND r.recorded_at_ms < l.offer_expires_at_ms
           ))
           FROM lineage JOIN profiled_launches l USING(attempt_id)
           JOIN execution_attempts a USING(attempt_id)
           LEFT JOIN LATERAL (
             SELECT COALESCE((
               SELECT r.attempt_id FROM intelligence_decisions d JOIN execution_attempts r
                 ON r.attempt_id=(d.decision#>>'{{inputs,replacement,predecessor_attempt_id}}')::uuid
               WHERE d.decision_id=l.decision_id AND r.task_id=a.task_id AND r.attempt_id<>a.attempt_id
             ),(
               SELECT p.attempt_id FROM execution_attempts p JOIN profiled_launches pl USING(attempt_id)
               WHERE p.task_id=a.task_id AND (pl.offer_expires_at_ms,p.attempt_id)<(l.offer_expires_at_ms,a.attempt_id)
                 AND (p.holds_task OR NOT profiled_never_granted_valid(p.attempt_id))
               ORDER BY pl.offer_expires_at_ms DESC,p.attempt_id DESC LIMIT 1
             )) AS attempt_id
           ) pr ON TRUE
           WHERE a.task_id=$1 AND NOT EXISTS(
             SELECT 1 FROM hibernation_suspensions h WHERE h.handoff_attempt_id=a.attempt_id
           )",
    ))
    .bind(task)
    .bind(attempt)
    .fetch_optional(db)
    .await?;
    Ok(match row {
        None | Some((None, _, _)) => RunStart::Unattended,
        Some((Some(_), true, _)) => RunStart::Authorized,
        Some((Some(predecessor), false, true)) => RunStart::Recovered(predecessor),
        Some((Some(_), false, false)) => RunStart::Actorless,
    })
}

/// Record a protected hold under the caller's result fence. An owner draft
/// hold ends when the forge shows the draft gone, asked again on every call;
/// an actorless one remains until an owner acts.
pub async fn hold_if_protected(
    db: &mut PgConnection,
    (task, attempt, report): (Uuid, Uuid, Uuid),
    forge: Option<(&Delivery, &DeliveryTarget)>,
    now_ms: i64,
) -> Result<Option<&'static str>> {
    let recorded: Option<String> = sqlx::query_scalar(
        "SELECT reason FROM delivery_decisions WHERE result_id=$1 AND task_id=$2 AND decision='held'",
    )
    .bind(report)
    .bind(task)
    .fetch_optional(&mut *db)
    .await?
    .flatten();
    match recorded.as_deref() {
        Some(OWNER_DRAFT) => {
            let ended = match forge {
                Some(forge) => end_owner_draft(db, (task, report), forge).await?,
                None => false,
            };
            if !ended {
                return Ok(Some(OWNER_DRAFT));
            }
        }
        Some(ACTORLESS_LINEAGE) => return Ok(Some(ACTORLESS_LINEAGE)),
        // Task 36719f1d: no push while the pull request is still queued at
        // another head; asked of the forge again on every call.
        Some(PR_IN_MERGE_QUEUE) => {
            let ended = match forge {
                Some(forge) => crate::queue_lock::end_hold(db, (task, report), forge).await?,
                None => false,
            };
            if !ended {
                return Ok(Some(PR_IN_MERGE_QUEUE));
            }
        }
        _ => {}
    }
    let draft = match forge {
        Some((delivery, target)) if !checks_draft(db, task).await? => {
            owner_draft(delivery, target, task).await
        }
        _ => Ok(false),
    };
    let reason = if matches!(draft, Ok(true)) {
        OWNER_DRAFT
    } else if actorless(db, task, attempt).await? {
        ACTORLESS_LINEAGE
    } else {
        draft?;
        return Ok(None);
    };
    record_hold(db, task, report, reason, now_ms).await?;
    Ok(Some(reason))
}

pub(crate) async fn record_hold(
    db: &mut PgConnection,
    task: Uuid,
    report: Uuid,
    reason: &'static str,
    now_ms: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms)
         VALUES($1,$2,'held',$3,$4) ON CONFLICT(result_id) DO UPDATE
         SET reason=EXCLUDED.reason,decided_at_ms=EXCLUDED.decided_at_ms
         WHERE delivery_decisions.task_id=$2 AND delivery_decisions.decision='held'
           AND delivery_decisions.reason IS DISTINCT FROM EXCLUDED.reason",
    )
    .bind(report)
    .bind(task)
    .bind(reason)
    .bind(now_ms.max(1))
    .execute(db)
    .await?;
    Ok(())
}

pub(crate) fn completion(reason: &'static str) -> Completion {
    Completion {
        diagnostic: Some(reason),
        ..Completion::refused("unreachable")
    }
}
