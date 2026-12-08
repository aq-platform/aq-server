//! Owner Work evidence from the delivery driver's existing check and merge polls.
use super::*;
use crate::policy::PullRequest;
use sqlx::{Acquire, PgConnection};
use std::time::Duration;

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
    scope: TaskOperation<'_>,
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
        let expected_head = frozen.request["pull_request_head"]
            .as_str()
            .or(frozen.request["expected_head_sha"].as_str());
        if Some(head_sha.as_str()) != expected_head
            || Some(*number) != frozen.request["pull_request"].as_u64()
            || base_branch != &scope.target.default_branch
        {
            poll.confirmed = true;
        } else {
            poll.head = head_sha;
            poll.url = Some(url);
            poll.confirmed = match outcome {
                MergeAttempt::Confirmed(_) => true,
                MergeAttempt::Unconfirmed(Step::Retry(_))
                | MergeAttempt::InvalidMergeCommit(_)
                | MergeAttempt::QueueReady
                | MergeAttempt::EnqueueDeferred => false,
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
            if let Some(entry) = &observation.queue_entry {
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
    let expires = now.saturating_add(60_000);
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
