//! A task branch locked by the forge's merge queue (task 36719f1d).
//!
//! GitHub refuses every push to the branch of a pull request that is in the
//! merge queue. When a newer result of the task is ready while the pull
//! request is queued at an older head, a push only collects refusals, and the
//! queue keeps testing (and may merge) the stale head. Before dispatching a
//! publication, delivery reads the pull request and its queue entry:
//!
//! - The queued head is the head AQ itself last published for the task (the
//!   publication lease), or the owner or a supervisor explicitly requested
//!   this publication (`result.publication.redispatch`): the new result
//!   supersedes the queued head. Delivery dequeues it, records the withdrawal
//!   ([`crate::queue_withdrawals::SUPERSEDED`], a task comment and the
//!   readiness reason) and publishes on its next pass. The new head then goes
//!   through the normal checks and merge, which enqueue it again. A withdrawal
//!   AQ records is not an owner or supervisor dequeue, so it fences nothing.
//! - Otherwise (another head was queued, or GitHub refused the dequeue)
//!   delivery sends no push. It holds the result as [`PR_IN_MERGE_QUEUE`],
//!   naming the pull request, the queued head and the new head, for the
//!   project or global supervisor. The hold ends by itself once the pull
//!   request is no longer queued; a supervisor's `pull_request.dequeue` or
//!   `result.publication.redispatch` resolves it.
//!
//! A forge that cannot be read here does not stop the publication: the push
//! is sent, and a refusal is classified from the forge afterwards
//! ([`classify_refusal`]).
use crate::commands::{Completion, Delivery, DeliveryTarget, Step};
use crate::policy::PullRequestState;
use crate::queue_withdrawals;
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

/// The delivery hold of a result whose pull request is in the merge queue at
/// another head, and the rejection class of a push the queue refused.
pub const PR_IN_MERGE_QUEUE: &str = "pr_branch_in_merge_queue";
/// The rejection class of a push refused while the pull request was queued.
pub const MERGE_QUEUE_LOCKED: &str = "merge_queue_locked";

/// The pull request of the task branch as the forge's merge queue holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedHead {
    pub pull_request: u64,
    /// The pull request head the queue entry is for.
    pub queued_head: String,
}

impl QueuedHead {
    /// The hold's detail: the pull request, both heads and what resolves it.
    pub fn detail(&self, new_head: &str, cause: &str) -> String {
        format!(
            "pull request #{} is in the merge queue at head {}; the new result head is {}; {cause}. GitHub refuses pushes to a queued pull request's branch, so AQ sent none. AQ publishes by itself once the pull request leaves the queue; a supervisor can run pull_request.dequeue for #{}, or result.publication.redispatch for this result to let delivery dequeue the stale head and publish.",
            self.pull_request, self.queued_head, new_head, self.pull_request,
        )
    }
}

/// Whether the forge shows pull request `number` open on the target's default
/// branch, queued at a head other than `new_head`. `Err`: the forge did not
/// answer.
pub async fn queued_elsewhere(
    delivery: &Delivery,
    target: &DeliveryTarget,
    number: u64,
    new_head: Option<&str>,
) -> Result<Option<QueuedHead>, ()> {
    let forge = delivery.forge();
    let pull = forge
        .pull_request(&target.github, number)
        .await
        .map_err(|_| ())?;
    if pull.number != number
        || pull.state != PullRequestState::Open
        || pull.base_branch != target.default_branch
        || new_head == Some(pull.head_sha.as_str())
    {
        return Ok(None);
    }
    let entry = forge
        .queue_membership(&target.github, &pull)
        .await
        .map_err(|_| ())?;
    Ok(entry.map(|_| QueuedHead {
        pull_request: number,
        queued_head: pull.head_sha,
    }))
}

/// Record the hold of `report`, naming the queue entry in its detail.
pub(crate) async fn record_hold(
    db: &mut PgConnection,
    (task, report): (Uuid, Uuid),
    detail: &str,
    now_ms: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,detail,decided_at_ms)
         VALUES($1,$2,'held',$3,$4,$5) ON CONFLICT(result_id) DO UPDATE
         SET reason=EXCLUDED.reason,detail=EXCLUDED.detail,decided_at_ms=EXCLUDED.decided_at_ms
         WHERE delivery_decisions.task_id=$2 AND delivery_decisions.decision='held'
           AND delivery_decisions.reason IS DISTINCT FROM EXCLUDED.reason",
    )
    .bind(report)
    .bind(task)
    .bind(PR_IN_MERGE_QUEUE)
    .bind(crate::commands::bounded_text(detail, 1024))
    .bind(now_ms.max(1))
    .execute(db)
    .await?;
    Ok(())
}

/// Ends the recorded [`PR_IN_MERGE_QUEUE`] hold of `report` once the forge
/// shows its pull request out of the merge queue (dequeued, merged or closed):
/// the result is undecided again. A forge that does not answer keeps the hold.
/// Whether the hold ended.
pub async fn end_hold(
    db: &mut PgConnection,
    (task, report): (Uuid, Uuid),
    (delivery, target): (&Delivery, &DeliveryTarget),
) -> crate::Result<bool> {
    let number: Option<i64> =
        sqlx::query_scalar("SELECT number FROM delivery_pull_requests WHERE task_id=$1")
            .bind(task)
            .fetch_optional(&mut *db)
            .await?;
    if let Some(number) = number.and_then(|n| u64::try_from(n).ok()) {
        match queued_elsewhere(delivery, target, number, None).await {
            Ok(None) => {}
            Ok(Some(_)) | Err(()) => return Ok(false),
        }
    }
    let ended = sqlx::query(
        "DELETE FROM delivery_decisions
         WHERE result_id=$1 AND task_id=$2 AND decision='held' AND reason=$3",
    )
    .bind(report)
    .bind(task)
    .bind(PR_IN_MERGE_QUEUE)
    .execute(db)
    .await?;
    Ok(ended.rows_affected() == 1)
}

/// The identity of the result a publication is about, as the host resolved it.
pub(crate) struct Publication<'a> {
    pub operation: Uuid,
    pub request: &'a Value,
    pub project: Uuid,
    pub task: Uuid,
    pub attempt: Uuid,
    pub report: Uuid,
    pub head: &'a str,
    /// The owner or a supervisor explicitly requested this publication.
    pub explicit: bool,
}

/// Before the first dispatch of a publication: `None` to go on and push,
/// `Some(step)` when the task's pull request is in the merge queue at another
/// head. A superseded queued head is dequeued and the operation runs again on
/// the next pass ([`Step::Retry`]); anything else is held without a push.
pub(crate) async fn before_dispatch(
    db: &mut PgConnection,
    (delivery, target): (&Delivery, &DeliveryTarget),
    p: &Publication<'_>,
    now_ms: i64,
) -> crate::Result<Option<Step>> {
    let Some(number) = p.request["pull_request"].as_u64() else {
        return Ok(None);
    };
    let queued = match queued_elsewhere(delivery, target, number, Some(p.head)).await {
        Ok(Some(queued)) => queued,
        Ok(None) => return Ok(None),
        Err(()) => {
            tracing::warn!(task = %p.task, pull_request = number,
                "could not read the task pull request's merge queue entry before publishing");
            return Ok(None);
        }
    };
    let lease = p.request["expected_old"].as_str();
    let supersedes = p.explicit || lease == Some(queued.queued_head.as_str());
    let cause = if supersedes {
        match delivery.withdraw_from_queue(target, number).await {
            // It left the queue since the read: publish now.
            Ok(false) => return Ok(None),
            Ok(true) => {
                record_withdrawal(db, p, &queued, now_ms).await?;
                tracing::info!(target: "aq_delivery_dispatch", operation = %p.operation,
                    task = %p.task, pull_request = number, queued = %queued.queued_head,
                    head = %p.head, "delivery dequeued a superseded merge queue head before publishing");
                return Ok(Some(Step::Retry(
                    "dequeued the superseded merge queue head; publish on the next pass".into(),
                )));
            }
            Err(()) => "the queued head is superseded, but GitHub did not accept AQ's dequeue",
        }
    } else if lease.is_none() {
        "AQ has no recorded publication of the queued head"
    } else {
        "the queued head is not the head AQ last published for this task, so AQ does not dequeue it by itself"
    };
    let detail = queued.detail(p.head, cause);
    record_hold(db, (p.task, p.report), &detail, now_ms).await?;
    tracing::warn!(target: "aq_delivery_dispatch", operation = %p.operation, task = %p.task,
        pull_request = number, queued = %queued.queued_head, head = %p.head,
        "delivery held a publication whose pull request is in the merge queue at another head");
    Ok(Some(Step::Done(
        crate::retained_publication::pre_dispatch_refusal(PR_IN_MERGE_QUEUE),
    )))
}

async fn record_withdrawal(
    db: &mut PgConnection,
    p: &Publication<'_>,
    queued: &QueuedHead,
    now_ms: i64,
) -> crate::Result<()> {
    let mut tx = sqlx::Connection::begin(&mut *db).await?;
    queue_withdrawals::record(
        &mut tx,
        &queue_withdrawals::Withdrawal {
            operation: p.operation,
            enqueued_at_ms: 0,
            project: p.project,
            task: p.task,
            attempt: p.attempt,
            result: p.report,
            task_version: p.request["result_ready"]["version"].as_i64().unwrap_or(0),
            pull_request: queued.pull_request,
            head: &queued.queued_head,
            reason: queue_withdrawals::SUPERSEDED,
            now_ms,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// A push the remote refused, classified: aq-git's class when it gave one,
/// otherwise [`MERGE_QUEUE_LOCKED`] when the forge shows the pull request
/// queued at another head, otherwise `unclassified`. A queue-locked refusal
/// also holds the result, so delivery does not push again into the queue.
pub(crate) async fn classify_refusal(
    db: &mut PgConnection,
    (delivery, target): (&Delivery, &DeliveryTarget),
    p: &Publication<'_>,
    completion: &mut Completion,
    now_ms: i64,
) -> crate::Result<()> {
    if completion.outcome != "refused"
        || !matches!(completion.diagnostic, Some("remote_rejected" | "rejected"))
    {
        return Ok(());
    }
    if completion
        .rejection_class
        .is_some_and(|class| class != "unknown")
    {
        return Ok(());
    }
    let queued = match p.request["pull_request"].as_u64() {
        Some(number) => queued_elsewhere(delivery, target, number, Some(p.head))
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let Some(queued) = queued else {
        completion.rejection_class = Some(completion.rejection_class.unwrap_or("unclassified"));
        return Ok(());
    };
    completion.rejection_class = Some(MERGE_QUEUE_LOCKED);
    let detail = queued.detail(p.head, "the remote refused the push while it was queued");
    record_hold(db, (p.task, p.report), &detail, now_ms).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hold_detail_names_the_pull_request_both_heads_and_the_remedy() {
        let queued = QueuedHead {
            pull_request: 1142,
            queued_head: "6".repeat(40),
        };
        let detail = queued.detail(&"c".repeat(40), "the cause");
        assert!(detail.contains("#1142"));
        assert!(detail.contains(&"6".repeat(40)));
        assert!(detail.contains(&"c".repeat(40)));
        assert!(detail.contains("pull_request.dequeue"));
        assert!(detail.contains("result.publication.redispatch"));
        assert!(detail.len() <= 1024);
    }
}
