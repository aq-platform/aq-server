//! Delivery's hold on a human-controlled branch or an unattended retry.
use crate::commands::{Completion, Delivery, DeliveryTarget, task_branch};
use crate::{DeliveryError, Result};
use sqlx::PgConnection;
use uuid::Uuid;

pub const OWNER_DRAFT: &str = "owner_draft";
pub const ACTORLESS_LINEAGE: &str = "actorless_lineage";

/// An automatic retry belongs to the exact result that settlement returned.
/// A playbook return must also have its final delivery decision. An older
/// expiry receipt without the original hold reason does not carry authority.
/// The caller joins settlement as `s` and the result's delivery decision as `d`.
pub const RECORDED_POLICY_RETRY_SQL: &str =
    "(s.disposition='rework_required' AND s.evidence->>'owner_operation_id' IS NULL
      AND NULLIF(btrim(s.reason),'') IS NOT NULL
      AND (s.reason<>'hold_expired' OR s.evidence->>'expired_hold_reason' IS NOT NULL)
      AND CASE WHEN s.evidence->>'decision'='work.return' THEN
        d.decision='returned' AND d.reason=s.reason
      ELSE s.policy_actor='aq.settlement.default-policy@1' END)";

/// AQ opens ready PRs. An open draft on the task branch is a forge-side hold.
/// A branch lookup also finds drafts that AQ has never recorded locally.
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
<<<<<<< HEAD
/// actual owner retry or fresh start of its predecessor, or must be the
/// automatic recovery of a predecessor whose own lineage had one: delivery's
/// `work.return` (for example after `checks_failed`) and settlement rework
/// replace the attempt without an action, and the lineage stays authorized
/// by the action that started it (task 0890c907-cb15-4970-91bc-20261210e151).
/// Execution recovery instead records `profiled_replacement_releases`, even
/// when no result reached settlement. That release also carries the lineage's
/// authorization; it does not supply a new owner action or reset its budget.
/// A chain with no owner or supervisor action anywhere is held, including
/// a recovery of the scheduler's first attempt. Read launch and action
/// history so results retained by older servers get the same check.
=======
/// owner action or a recorded automatic policy decision. Legacy rework rows
/// without the policy's full evidence continue the predecessor's lineage.
>>>>>>> refs/remotes/central/main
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
<<<<<<< HEAD
           )), (EXISTS(
=======
           ) OR EXISTS(
             SELECT 1 FROM profiled_replacement_releases r
             WHERE r.attempt_id=pr.attempt_id AND r.recorded_at_ms<l.offer_expires_at_ms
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
           )), EXISTS(
>>>>>>> refs/remotes/central/main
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

/// Record a protected hold under the caller's result fence. It remains
/// visible until an owner acts, including if the forge later changes again.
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
        Some(OWNER_DRAFT) => return Ok(Some(OWNER_DRAFT)),
        Some(ACTORLESS_LINEAGE) => return Ok(Some(ACTORLESS_LINEAGE)),
        _ => {}
    }
    let draft = match forge {
        Some((delivery, target)) => owner_draft(delivery, target, task).await,
        None => Ok(false),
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
