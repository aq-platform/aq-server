//! A new result on a task branch whose earlier pull request already finished
//! (task 5e6ef613, observed on task 25a7152b). The finished pull request
//! (merged or closed, at another head) cannot carry the new result. Before,
//! the publication was frozen with that pull request and a lease that did not
//! match the forge branch. Its read-only preflight refused `no_branch` on every
//! run, and nothing bounded those refusals.
//!
//! Now, when the host accepts `branch.publish`, it retires such a pull request.
//! The request leases on the head the forge branch is at now and names no pull
//! request. `pull_request.open` then skips every retired number and opens a new
//! pull request for the same branch. A preflight refusal that still repeats
//! for one exact result is bounded. After Settings
//! `delivery-limits.publication_refusal_limit` of them, the result is held for
//! its supervisor ([`REFUSAL_HOLD`]).
use super::{Delivery, DeliveryTarget, accepted_head};
use crate::DeliveryError;
use crate::policy::{PullRequest, PullRequestState};
pub use crate::retained_publication::REFUSAL_HOLD;
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// A finished pull request of an earlier result of the task branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredPullRequest {
    pub number: u64,
    /// The new publication's lease: the head the forge branch is at now
    /// (`None`: the branch is gone, so the publication creates it).
    pub lease: Option<String>,
}

/// Whether `pr` is finished and carries neither the result head `result` nor
/// the head `refreshed` that a refresh AQ recorded for it.
pub fn finished_elsewhere(pr: &PullRequest, result: &str, refreshed: Option<&str>) -> bool {
    pr.state != PullRequestState::Open
        && pr.head_sha != result
        && refreshed != Some(pr.head_sha.as_str())
}

impl Delivery {
    /// The task's recorded pull request `number`, read from the forge, when an
    /// earlier result finished it ([`finished_elsewhere`]), with the head the
    /// forge branch is at now. Returns `None` when either read fails, so the
    /// request is frozen as before.
    pub async fn retired_pull_request(
        &self,
        target: &DeliveryTarget,
        (task, number): (Uuid, u64),
        (result, refreshed): (&str, Option<&str>),
    ) -> Option<RetiredPullRequest> {
        let pr = self
            .github
            .pull_request(&target.github, number)
            .await
            .ok()?;
        if pr.number != number || !finished_elsewhere(&pr, result, refreshed) {
            return None;
        }
        let lease = self.observe_task_branch(target, task).await.ok()?;
        Some(RetiredPullRequest { number, lease })
    }
}

/// For `branch.publish` of `result` on `task`: the task's recorded pull request
/// if an earlier result finished it. Reads the row, the recorded refresh and
/// the forge, and writes nothing.
pub async fn retirement(
    pool: &PgPool,
    delivery: &Delivery,
    target: &DeliveryTarget,
    task: Uuid,
    result: &str,
) -> Result<Option<RetiredPullRequest>, DeliveryError> {
    if result.is_empty() {
        return Ok(None);
    }
    let known: Option<i64> =
        sqlx::query_scalar("SELECT number FROM delivery_pull_requests WHERE task_id=$1")
            .bind(task)
            .fetch_optional(pool)
            .await?;
    let Some(number) = known.and_then(|n| u64::try_from(n).ok()) else {
        return Ok(None);
    };
    let refreshed = accepted_head(pool, Some(task), result).await?;
    Ok(delivery
        .retired_pull_request(target, (task, number), (result, refreshed.as_deref()))
        .await)
}

/// The pull requests that publications of `task` retired. `pull_request.open`
/// never reuses them.
pub(super) async fn retired_numbers(pool: &PgPool, task: Uuid) -> Result<Vec<u64>, sqlx::Error> {
    let numbers: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT (request->>'retired_pull_request')::bigint FROM playbook_host_operations
         WHERE command_name='branch.publish' AND status='published' AND subject_id=$1::text
         AND jsonb_typeof(request->'retired_pull_request')='number' ORDER BY 1",
    )
    .bind(task)
    .fetch_all(pool)
    .await?;
    Ok(numbers
        .into_iter()
        .filter_map(|n| u64::try_from(n).ok())
        .collect())
}

/// Bounds repeated identical refusals of one exact result's publication that
/// were made before dispatch (`publication_not_dispatched`). These do not reach
/// aq-git, so the dispatch bound in [`crate::retained_publication`] does not
/// count them. This refusal is counted with the earlier ones that have the
/// same reason since the result's last `result.publication.redispatch`. At
/// Settings `publication_refusal_limit`, the result is held as [`REFUSAL_HOLD`]
/// for its supervisor and is not announced again. A decision already recorded
/// on the result is kept. Returns whether this call recorded the hold.
pub(super) async fn hold_repeated_refusal(
    pool: &PgPool,
    db: &mut PgConnection,
    (operation, request): (Uuid, &Value),
    reason: &str,
    now_ms: i64,
) -> Result<bool, DeliveryError> {
    let (Some(report), Some(task)) = (
        request["result_ready"]["result_id"].as_str(),
        request["task"]
            .as_str()
            .and_then(|t| Uuid::parse_str(t).ok()),
    ) else {
        return Ok(false);
    };
    let Ok(report) = Uuid::parse_str(report) else {
        return Ok(false);
    };
    let earlier: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM playbook_host_operations WHERE command_name='branch.publish'
         AND status='refused' AND operation_id<>$2 AND request#>>'{result_ready,result_id}'=$1::text
         AND split_part(request->>'answer_note', ':', 1)='publication_not_dispatched' AND output->>'reason'=$3
         AND completed_at_ms > COALESCE((SELECT (extract(epoch FROM max(created_at))*1000)::bigint
           FROM retained_publication_redispatch_requests WHERE report_id=$1),0)",
    )
    .bind(report)
    .bind(operation)
    .bind(reason)
    .fetch_one(&mut *db)
    .await?;
    let limit = crate::main_sync::limits(pool)
        .await
        .map(|limits| limits.publication_refusal_limit)
        .unwrap_or_else(|_| {
            aq_role_settings::delivery::DeliveryLimits::default().publication_refusal_limit
        });
    if u64::try_from(earlier.saturating_add(1)).unwrap_or(u64::MAX) < limit {
        return Ok(false);
    }
    let held = sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held',$3,$4) ON CONFLICT(result_id) DO NOTHING")
        .bind(report)
        .bind(task)
        .bind(REFUSAL_HOLD)
        .bind(now_ms.max(1))
        .execute(&mut *db)
        .await?
        .rows_affected()
        == 1;
    if held {
        tracing::warn!(target: "aq_delivery_dispatch", %operation, result = %report, %task, reason,
            refused = earlier.saturating_add(1), "delivery held a result whose publication was refused before dispatch the Settings-bounded number of times");
    }
    Ok(held)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Mergeability;

    fn pr(state: PullRequestState, head: char) -> PullRequest {
        PullRequest {
            number: 442,
            url: "https://github.com/Acme/widgets/pull/442".into(),
            head_sha: head.to_string().repeat(40),
            base_branch: "main".into(),
            base_sha: "c".repeat(40),
            state,
            mergeability: Mergeability::Unknown,
        }
    }

    #[test]
    fn only_a_finished_pull_request_of_another_head_is_retired() {
        let (result, old) = ("9".repeat(40), "5".repeat(40));
        // Task 25a7152b: PR #442 merged at the earlier attempt's head.
        assert!(finished_elsewhere(
            &pr(PullRequestState::Merged, '5'),
            &result,
            None
        ));
        assert!(finished_elsewhere(
            &pr(PullRequestState::Closed, '5'),
            &result,
            None
        ));
        // An open pull request takes the new head itself.
        assert!(!finished_elsewhere(
            &pr(PullRequestState::Open, '5'),
            &result,
            None
        ));
        // A pull request that merged this exact result is its publication.
        assert!(!finished_elsewhere(
            &pr(PullRequestState::Merged, '9'),
            &result,
            None
        ));
        // So is one at a refresh AQ recorded for this result.
        assert!(!finished_elsewhere(
            &pr(PullRequestState::Merged, '5'),
            &result,
            Some(&old)
        ));
    }
}
