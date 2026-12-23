//! Owner Work evidence from the delivery driver's existing check and merge polls.
use super::*;
use crate::policy::PullRequest;
use sqlx::{Acquire, PgConnection};
use std::time::Duration;

const OBSERVATION_MS: i64 = 60_000;

struct Poll<'a> {
    head: &'a str,
    url: Option<&'a str>,
    checks: Option<CheckProgress>,
    code: Option<&'static str>,
    queue_position: Option<u64>,
    confirmed: bool,
    may_need_branch: bool,
}

impl Poll<'_> {
    fn unknown() -> Self {
        Self {
            head: "",
            url: None,
            checks: None,
            code: None,
            queue_position: None,
            confirmed: false,
            may_need_branch: false,
        }
    }
}

pub(super) async fn checks(
    db: &mut PgConnection,
    frozen: FrozenCommand<'_>,
    scope: TaskOperation<'_>,
    delivery: &Delivery,
    seen: Option<&PullRequestObserved>,
    now: i64,
) {
    let poll = match seen {
        Some(seen) => Poll {
            head: seen.hold_head.as_deref().unwrap_or_default(),
            url: seen.url.as_deref(),
            checks: seen.required_progress,
            code: (seen.state == "open"
                && seen.checks_state == "pending"
                && seen
                    .required_progress
                    .is_some_and(|progress| progress.running))
            .then_some("checks_running"),
            queue_position: None,
            confirmed: seen.hold_head.is_none()
                || seen.checks_head.is_some()
                || seen.state != "open"
                || seen.mergeable == "conflicting",
            may_need_branch: seen.hold_head.is_some() && seen.state != "merged",
        },
        None => Poll::unknown(),
    };
    record(db, frozen, scope, delivery, poll, now).await;
}

pub(super) async fn merge(
    db: &mut PgConnection,
    frozen: FrozenCommand<'_>,
    (scope, expected_head): (TaskOperation<'_>, &str),
    delivery: &Delivery,
    observation: &MergeObservation,
    outcome: &MergeAttempt,
    now: i64,
) {
    let mut poll = Poll::unknown();
    if let Some(PullRequest {
        number,
        head_sha,
        url,
        state,
        base_branch,
        ..
    }) = &observation.pull
    {
        if head_sha != expected_head
            || Some(*number) != frozen.request["pull_request"].as_u64()
            || base_branch != &scope.target.default_branch
        {
            poll.confirmed = true;
        } else {
            poll.head = head_sha;
            poll.url = Some(url);
            poll.confirmed = match outcome {
                MergeAttempt::Confirmed(_) => true,
                MergeAttempt::Enqueued(_)
                | MergeAttempt::InvalidMergeCommit(_)
                | MergeAttempt::QueueReady
                | MergeAttempt::EnqueueDeferred
                | MergeAttempt::Unconfirmed(Step::Retry(_)) => false,
                MergeAttempt::Unconfirmed(Step::Done(done)) => {
                    *state != PullRequestState::Open
                        || !matches!(
                            done.output["reason"].as_str(),
                            Some("unreachable" | "no_pull_request")
                        )
                }
            };
            poll.may_need_branch = *state != PullRequestState::Merged
                && !matches!(outcome, MergeAttempt::Confirmed(_));
            if let Some(progress) = observation.required_progress {
                poll.checks = Some(progress);
                poll.confirmed = true;
                poll.code = progress.running.then_some("checks_running");
            }
            if let Some(entry) = observation
                .queue_entry
                .as_ref()
                .or(observation.queue_membership.as_ref())
            {
                poll.confirmed = true;
                poll.code = Some("merge_queued");
                poll.queue_position = entry.position;
            }
        }
    }
    record(db, frozen, scope, delivery, poll, now).await;
}

async fn record(
    db: &mut PgConnection,
    frozen: FrozenCommand<'_>,
    scope: TaskOperation<'_>,
    delivery: &Delivery,
    mut poll: Poll<'_>,
    now: i64,
) {
    let request = frozen.request;
    let origin = &request["result_ready"];
    let ids = |key: &str| origin[key].as_str()?.parse::<Uuid>().ok();
    let Some((attempt, result, project, number)) = (|| {
        Some((
            ids("attempt_id")?,
            ids("result_id")?,
            ids("project_id")?,
            request["pull_request"].as_i64()?,
        ))
    })() else {
        return;
    };
    if ids("task_id") != Some(scope.task)
        || request["project"].as_str().and_then(|id| id.parse().ok()) != Some(project)
        || number <= 0
    {
        return;
    }

    let branch = if poll.may_need_branch {
        tokio::time::timeout(
            Duration::from_secs(1),
            delivery.observe_task_branch(scope.target, scope.task),
        )
        .await
        .ok()
        .and_then(Result::ok)
    } else {
        None
    };
    let branch_present = branch.as_ref().is_some_and(Option::is_some);
    match branch.as_ref() {
        Some(None) => {
            poll.code = Some("branch_missing");
            poll.confirmed = true;
            poll.queue_position = None;
        }
        Some(Some(head)) if head != poll.head => {
            poll.code = None;
            poll.checks = None;
            poll.confirmed = true;
        }
        _ => {}
    }
    let deadline = request[if frozen.name == "pull_request.merge" {
        "queue_deadline_at_ms"
    } else {
        "deadline_at_ms"
    }]
    .as_i64();
    // A forge observation is expected to be revisited by the driver. Bound
    // its life even if polling stops before the operation deadline.
    let expires = now.saturating_add(OBSERVATION_MS);
    let valid_until = deadline.map_or(expires, |deadline| expires.min(deadline));
    let checks = poll
        .checks
        .map(|c| json!({"passed": c.passed, "total": c.total}));
    let position = poll.queue_position.and_then(|p| i64::try_from(p).ok());
    let binding_generation = i64::try_from(scope.target.git.binding_generation).ok();
    let repository = scope.target.git.repository_id;

    // An optional observation cannot abort the delivery transaction,
    // including on stores which predate the observation table.
    let saved = async {
        let mut tx = db.begin().await?;
        let write = if poll.confirmed {
            sqlx::query(
                "INSERT INTO work_delivery_observations
                 (result_id,attempt_id,project_id,task_id,repository_id,binding_generation,
                  pull_request,head,pr_url,code,observed_at_ms,last_poll_at_ms,valid_until_ms,
                  checks,queue_position)
                 SELECT $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$11,$12,$13,$14
                   FROM profiled_result_heads h JOIN execution_attempts a USING (attempt_id)
                  WHERE h.report_id=$1 AND a.attempt_id=$2 AND a.task_id=$4 AND a.holds_task
                    AND a.state#>>'{offer,manifest,bindings,project_id}'=$3::uuid::text
                 ON CONFLICT (result_id) DO UPDATE SET
                   head=EXCLUDED.head, pr_url=EXCLUDED.pr_url, code=EXCLUDED.code,
                   observed_at_ms=EXCLUDED.observed_at_ms, last_poll_at_ms=EXCLUDED.last_poll_at_ms,
                   valid_until_ms=EXCLUDED.valid_until_ms, stale=false,
                   checks=CASE WHEN EXCLUDED.checks IS NULL AND EXCLUDED.code='merge_queued'
                               AND (work_delivery_observations.repository_id,work_delivery_observations.binding_generation,
                                    work_delivery_observations.pull_request,work_delivery_observations.head)
                                   =(EXCLUDED.repository_id,EXCLUDED.binding_generation,EXCLUDED.pull_request,EXCLUDED.head)
                               THEN work_delivery_observations.checks ELSE EXCLUDED.checks END,
                   queue_position=EXCLUDED.queue_position,
                   repository_id=EXCLUDED.repository_id, binding_generation=EXCLUDED.binding_generation,
                   pull_request=EXCLUDED.pull_request
                 WHERE work_delivery_observations.last_poll_at_ms<=EXCLUDED.last_poll_at_ms
                   AND (work_delivery_observations.attempt_id,work_delivery_observations.project_id,
                        work_delivery_observations.task_id)=(EXCLUDED.attempt_id,EXCLUDED.project_id,EXCLUDED.task_id)",
            )
            .bind(result).bind(attempt).bind(project).bind(scope.task)
            .bind(repository).bind(binding_generation).bind(number).bind(poll.head).bind(poll.url)
            .bind(poll.code).bind(now).bind(valid_until).bind(checks).bind(position)
            .execute(&mut *tx).await
        } else {
            sqlx::query(
                "UPDATE work_delivery_observations SET stale=true,last_poll_at_ms=$8,
                      code=CASE WHEN $9 AND code='branch_missing' THEN NULL ELSE code END
                 WHERE result_id=$1 AND attempt_id=$2 AND project_id=$3 AND task_id=$4
                   AND repository_id=$5 AND binding_generation=$6 AND pull_request=$7
                   AND last_poll_at_ms<=$8",
            )
            .bind(result).bind(attempt).bind(project).bind(scope.task)
            .bind(repository).bind(binding_generation).bind(number).bind(now).bind(branch_present)
            .execute(&mut *tx).await
        };
        if let Err(error) = write {
            tx.rollback().await?;
            return Err(error);
        }
        tx.commit().await
    }.await;
    if let Err(error) = saved {
        tracing::debug!(task = %scope.task, %error, "Work forge observation deferred");
    }
}

/// Refresh only an existing, exact delivery observation. This is optional UI
/// evidence, never a delivery receipt. No history is inferred from the audit log.
pub async fn record_queue(
    db: &mut PgConnection,
    project: Uuid,
    number: u64,
    entry: Option<(&str, Option<u64>)>,
    now: i64,
    repeat_ms: u64,
) {
    let (head, position) = entry.unzip();
    let position = position.flatten().and_then(|p| i64::try_from(p).ok());
    let until = now
        .saturating_add(repeat_ms as i64)
        .saturating_add(OBSERVATION_MS);
    let saved = async {
        let mut tx = db.begin().await?;
        sqlx::query(
            "UPDATE work_delivery_observations f
                SET code=CASE WHEN $3::text IS NOT NULL THEN 'merge_queued' END,
                    queue_position=$4, stale=false, observed_at_ms=$5, last_poll_at_ms=$5,
                    valid_until_ms=$6
               FROM execution_attempts a
               JOIN profiled_result_heads h USING(attempt_id)
               JOIN delivery_pull_requests pr USING(task_id)
               JOIN project_execution_bindings b ON b.project_id=$1
              WHERE a.holds_task AND a.attempt_id=f.attempt_id AND a.task_id=f.task_id
                AND h.report_id=f.result_id AND pr.number=f.pull_request
                AND f.project_id=$1 AND f.pull_request=$2 AND f.last_poll_at_ms<=$5
                AND b.binding->>'repository_id'=f.repository_id::text
                AND b.binding->>'repository_binding_generation'=f.binding_generation::text
                AND (($3::text IS NULL AND f.code='merge_queued') OR
                     (f.head=$3 AND pr.state='open' AND (pr.checks_head IS NULL OR pr.checks_head=f.head)))",
        )
        .bind(project).bind(number as i64).bind(head).bind(position).bind(now).bind(until)
        .execute(&mut *tx).await?;
        tx.commit().await
    }.await;
    if let Err(error) = saved {
        tracing::debug!(%project, number, %error, "Work queue observation deferred");
    }
}

impl Delivery {
    /// A held PR no longer has a running merge operation. The existing
    /// exact-head REST recheck can still observe its live queue membership.
    pub async fn observe_held_queue(
        &self,
        db: &mut PgConnection,
        project: Uuid,
        target: &DeliveryTarget,
        pull: &PullRequest,
        now: i64,
        repeat_ms: u64,
    ) {
        let entry = if pull.state == PullRequestState::Open {
            let Ok(entry) = self.github.queue_membership(&target.github, pull).await else {
                return;
            };
            entry.map(|e| (pull.head_sha.as_str(), e.position))
        } else {
            None
        };
        record_queue(db, project, pull.number, entry, now, repeat_ms).await;
    }
}
