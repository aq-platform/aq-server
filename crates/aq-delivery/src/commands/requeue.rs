//! Recovery of an invalid merge-group commit within an admitted merge. Each
//! mutation is reserved in PostgreSQL before it is sent. An interrupted or
//! ambiguous dispatch is observed to its deadline instead of being resent.
use super::host::{MergeStep, record_refresh};
use super::*;
use crate::DeliveryError;
use crate::policy::{PullRequest, QueueAction};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, types::Json};

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub(super) enum Recovery {
    RetryReady {
        removal: InvalidQueueRemoval,
        from: String,
    },
    Retrying {
        removal: InvalidQueueRemoval,
        from: String,
    },
    Refreshing {
        removal: InvalidQueueRemoval,
        from: String,
        base: String,
    },
    Refreshed {
        removal: InvalidQueueRemoval,
        head: String,
    },
    Requeued {
        removal: InvalidQueueRemoval,
        head: String,
    },
}

impl Completion {
    pub(super) fn invalid_merge_commit_unrecovered(gate: String) -> Self {
        Self {
            diagnostic: Some("invalid_merge_commit_unrecovered"),
            detail: Some(bounded_text(&gate, 512).to_owned()),
            ..Self::new("not_mergeable", json!({}))
        }
    }
}

fn gate(detail: impl Into<String>) -> MergeAttempt {
    MergeAttempt::Unconfirmed(Step::Done(Completion::invalid_merge_commit_unrecovered(
        detail.into(),
    )))
}

fn retry(detail: impl Into<String>) -> MergeAttempt {
    MergeAttempt::Unconfirmed(Step::Retry(detail.into()))
}

pub(super) struct QueueRecovery<'a> {
    pub(super) merge: &'a MergeStep<'a>,
    pub(super) delivery: &'a Delivery,
    pub(super) target: &'a DeliveryTarget,
    pub(super) number: u64,
    pub(super) identity: &'a Value,
    pub(super) result: &'a str,
    pub(super) observation: MergeObservation,
}

impl QueueRecovery<'_> {
    pub(super) async fn load(
        &self,
        db: &mut PgConnection,
    ) -> Result<Option<(i64, Json<Recovery>)>, DeliveryError> {
        let same = crate::binding_refs::same_target_sql("target", "$3");
        Ok(sqlx::query_as(&format!(
            "SELECT deadline_ms, state FROM delivery_merge_queue_recoveries
             WHERE task_id=$1 AND result_head=$2 AND {same} AND pull_request=$4"
        ))
        .bind(self.merge.task)
        .bind(self.result)
        .bind(self.identity)
        .bind(self.number as i64)
        .fetch_optional(db)
        .await?)
    }

    async fn queue<'a>(
        &mut self,
        mut guard: MergeGuard<'a>,
        action: QueueAction<'a>,
    ) -> MergeAttempt {
        guard.queue.action = action;
        self.observation = MergeObservation {
            dispatch: self.observation.dispatch.take(),
            ..MergeObservation::default()
        };
        self.delivery
            .merge_on_github(
                self.target,
                (self.merge.frozen.operation, self.number),
                guard,
                &mut self.observation,
            )
            .await
    }

    pub(super) async fn advance(
        &mut self,
        pool: &PgPool,
        mut guard: MergeGuard<'_>,
        recovery: Option<&(i64, Json<Recovery>)>,
    ) -> Result<MergeAttempt, DeliveryError> {
        let Some((deadline, Json(recovery))) = recovery else {
            return match self.queue(guard, QueueAction::Normal).await {
                MergeAttempt::InvalidMergeCommit(_) if self.merge.frozen.hold_approved => Ok(gate(
                    "the approved revision was removed from the merge queue",
                )),
                MergeAttempt::InvalidMergeCommit(removal) if !guard.queue.give_up => {
                    if self.merge.frozen.request.get("merge_target") != Some(self.identity) {
                        return Ok(gate(
                            "the approved merge did not pin the repository for recovery",
                        ));
                    }
                    self.begin(pool, guard, removal).await
                }
                MergeAttempt::InvalidMergeCommit(_) => Ok(gate(
                    "the merge wait ended after an invalid merge-group commit",
                )),
                MergeAttempt::EnqueueDeferred => Ok(retry(
                    "waiting for an earlier migration to leave the merge queue",
                )),
                attempt => Ok(attempt),
            };
        };

        guard.queue.give_up = self.merge.now_ms >= *deadline;
        let removal = match recovery {
            Recovery::Refreshing {
                removal,
                from,
                base,
            } => {
                return self
                    .observe_refresh(pool, guard, removal, (from, base))
                    .await;
            }
            Recovery::RetryReady { removal, .. }
            | Recovery::Retrying { removal, .. }
            | Recovery::Refreshed { removal, .. }
            | Recovery::Requeued { removal, .. } => removal,
        };
        let attempt = self.queue(guard, QueueAction::Observe(removal)).await;
        let retrying = matches!(recovery, Recovery::Retrying { .. });
        Ok(match attempt {
            MergeAttempt::InvalidMergeCommit(repeated) if retrying && !guard.queue.give_up => {
                return self.start_refresh(pool, guard, repeated).await;
            }
            MergeAttempt::InvalidMergeCommit(_) if retrying => gate(
                "the unchanged retry was removed with an invalid merge-group commit at the deadline",
            ),
            MergeAttempt::InvalidMergeCommit(_)
                if matches!(recovery, Recovery::RetryReady { .. }) =>
            {
                gate("the queue changed before the unchanged head could be retried")
            }
            MergeAttempt::InvalidMergeCommit(_) => {
                gate("the queue rejected the refreshed head with an invalid merge-group commit")
            }
            MergeAttempt::QueueReady
                if !guard.queue.give_up
                    && matches!(
                        recovery,
                        Recovery::RetryReady { .. } | Recovery::Refreshed { .. }
                    ) =>
            {
                return self.try_enqueue(pool, guard, recovery, removal).await;
            }
            MergeAttempt::QueueReady | MergeAttempt::Unconfirmed(Step::Retry(_))
                if guard.queue.give_up && self.observation.queue_entry.is_none() =>
            {
                let detail = match recovery {
                    Recovery::RetryReady { .. } => {
                        "the unchanged head could not be retried before the deadline"
                    }
                    Recovery::Retrying { .. } => {
                        "the unchanged retry did not merge before the deadline"
                    }
                    Recovery::Refreshed { .. } => {
                        "the verified head was not eligible to enqueue before the deadline"
                    }
                    Recovery::Requeued { .. } => {
                        "the verified head did not merge before the deadline"
                    }
                    Recovery::Refreshing { .. } => {
                        unreachable!("handled before the queue observation")
                    }
                };
                gate(detail)
            }
            MergeAttempt::QueueReady => retry("waiting for GitHub to confirm the reserved enqueue"),
            attempt => attempt,
        })
    }

    /// Re-read the exact head, destination and required checks before reserving a write.
    async fn eligible(
        &self,
        guard: MergeGuard<'_>,
    ) -> std::ops::ControlFlow<MergeAttempt, PullRequest> {
        use std::ops::ControlFlow::{Break, Continue};
        let checks = match self
            .delivery
            .github
            .checks(&self.target.github, self.number, None)
            .await
        {
            Ok(checks) => checks,
            Err(e) => {
                return Break(retry(format!(
                    "read required checks before queue recovery: {}",
                    e.code()
                )));
            }
        };
        let pr = checks.pull_request;
        if pr.state == PullRequestState::Closed {
            return Break(MergeAttempt::Unconfirmed(Step::Done(Completion::refused(
                "no_pull_request",
            ))));
        }
        if pr.number != self.number
            || pr.head_sha != guard.expected_head
            || pr.base_branch != self.target.default_branch
        {
            return Break(MergeAttempt::Unconfirmed(Step::Done(
                Completion::merge_head_changed(),
            )));
        }
        if pr.state == PullRequestState::Merged {
            return Break(retry("confirm the pull request merge"));
        }
        if pr.mergeability == Mergeability::Conflict {
            return Break(MergeAttempt::Unconfirmed(Step::Done(Completion::new(
                "conflict",
                json!({}),
            ))));
        }
        if checks.state == ChecksState::Failed {
            let log = if guard.check_log_bytes > 0 && !checks.failed.is_empty() {
                self.delivery
                    .github
                    .failed_check_log(
                        &self.target.github,
                        &pr.head_sha,
                        &checks.failed,
                        guard.check_log_bytes,
                    )
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            let mut completion =
                Delivery::merge_group_failed(self.number, &pr.head_sha, &checks.failed, log);
            completion.diagnostic = Some("head_checks_failed");
            return Break(MergeAttempt::Unconfirmed(Step::Done(completion)));
        }
        if checks.state == ChecksState::Pending || pr.mergeability == Mergeability::Unknown {
            return Break(retry(
                "waiting for required checks and mergeability before queue recovery",
            ));
        }
        if !checks.merge_queue || pr.mergeability == Mergeability::Blocked {
            return Break(gate(
                "the pull request is blocked or the base no longer requires the queue",
            ));
        }
        Continue(pr)
    }

    async fn begin(
        &mut self,
        pool: &PgPool,
        guard: MergeGuard<'_>,
        removal: InvalidQueueRemoval,
    ) -> Result<MergeAttempt, DeliveryError> {
        let deadline = self.merge.frozen.request["queue_deadline_at_ms"]
            .as_i64()
            .ok_or(DeliveryError::InvalidInput("queue_deadline_at_ms"))?;
        let ready = Recovery::RetryReady {
            removal: removal.clone(),
            from: guard.expected_head.to_owned(),
        };
        let inserted = sqlx::query(
            "INSERT INTO delivery_merge_queue_recoveries
             (task_id,result_head,target,pull_request,state,deadline_ms)
             VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
        )
        .bind(self.merge.task)
        .bind(self.result)
        .bind(self.identity)
        .bind(self.number as i64)
        .bind(Json(&ready))
        .bind(deadline)
        .execute(pool)
        .await?;
        if inserted.rows_affected() == 0 {
            return Ok(retry("observe the recorded queue recovery"));
        }
        self.try_enqueue(pool, guard, &ready, &removal).await
    }

    async fn try_enqueue(
        &mut self,
        pool: &PgPool,
        guard: MergeGuard<'_>,
        ready: &Recovery,
        removal: &InvalidQueueRemoval,
    ) -> Result<MergeAttempt, DeliveryError> {
        if let std::ops::ControlFlow::Break(attempt) = self.eligible(guard).await {
            return Ok(attempt);
        }
        let next = if matches!(ready, Recovery::Refreshed { .. }) {
            Recovery::Requeued {
                removal: removal.clone(),
                head: guard.expected_head.to_owned(),
            }
        } else {
            Recovery::Retrying {
                removal: removal.clone(),
                from: guard.expected_head.to_owned(),
            }
        };
        self.save_state(pool, &next).await?;
        // The adapter re-reads the PR and queue, and only enqueues if this
        // removal is still the latest event and there is no active entry.
        Ok(
            match self.queue(guard, QueueAction::Enqueue(removal)).await {
                MergeAttempt::EnqueueDeferred => {
                    // The observation failed before dispatch, so the next
                    // look may still enqueue if the anchor is current.
                    self.save_state(pool, ready).await?;
                    retry("the queue state changed before enqueue")
                }
                MergeAttempt::InvalidMergeCommit(_) | MergeAttempt::QueueReady => {
                    retry("the queue changed before enqueue")
                }
                attempt => attempt,
            },
        )
    }

    async fn start_refresh(
        &self,
        pool: &PgPool,
        guard: MergeGuard<'_>,
        removal: InvalidQueueRemoval,
    ) -> Result<MergeAttempt, DeliveryError> {
        let pr = match self.eligible(guard).await {
            std::ops::ControlFlow::Continue(pr) => pr,
            std::ops::ControlFlow::Break(attempt) => return Ok(attempt),
        };
        if pr.base_sha.len() != 40 || !object_id(&pr.base_sha) || pr.base_sha == pr.head_sha {
            return Ok(gate(
                "GitHub did not report a valid base to merge into the branch",
            ));
        }
        let next = Recovery::Refreshing {
            removal: removal.clone(),
            from: pr.head_sha.clone(),
            base: pr.base_sha.clone(),
        };
        let mut tx = pool.begin().await?;
        self.save_state(&mut *tx, &next).await?;

        self.record(
            &mut tx,
            Refreshed::Requested {
                from: pr.head_sha.clone(),
                base: pr.base_sha.clone(),
            },
        )
        .await?;
        tx.commit().await?;

        let branch = task_branch(self.merge.task);
        Ok(
            match self
                .delivery
                .github
                .refresh_queue_branch(&self.target.github, &pr, &branch, &removal)
                .await
            {
                Ok(()) => retry("waiting for GitHub to update the approved branch"),
                Err(GitHubApiError::Invalid { message })
                    if message.to_ascii_lowercase().contains("conflict") =>
                {
                    MergeAttempt::Unconfirmed(Step::Done(Completion::new("conflict", json!({}))))
                }
                Err(GitHubApiError::Invalid { message }) => {
                    gate(format!("GitHub refused the branch refresh: {message}"))
                }
                Err(
                    e @ (GitHubApiError::Transport(_)
                    | GitHubApiError::Retryable { .. }
                    | GitHubApiError::Status {
                        status: 500..=599, ..
                    }),
                ) => retry(format!(
                    "observe the uncertain branch refresh: {}",
                    e.code()
                )),
                Err(e) => gate(format!("GitHub refused the branch refresh: {}", e.code())),
            },
        )
    }

    async fn observe_refresh(
        &mut self,
        pool: &PgPool,
        guard: MergeGuard<'_>,
        removal: &InvalidQueueRemoval,
        (from, base): (&str, &str),
    ) -> Result<MergeAttempt, DeliveryError> {
        let pr = match self
            .delivery
            .github
            .pull_request(&self.target.github, self.number)
            .await
        {
            Ok(pr) => pr,
            Err(e) => {
                return Ok(if guard.queue.give_up {
                    gate(format!("could not verify the refreshed head: {}", e.code()))
                } else {
                    retry(format!("read the refreshed pull request: {}", e.code()))
                });
            }
        };
        if pr.state == PullRequestState::Closed {
            return Ok(MergeAttempt::Unconfirmed(Step::Done(Completion::refused(
                "no_pull_request",
            ))));
        }
        if pr.number != self.number || pr.base_branch != self.target.default_branch {
            return Ok(gate(
                "the pull request changed destination during the branch refresh",
            ));
        }
        if pr.head_sha == from {
            if pr.mergeability == Mergeability::Conflict {
                return Ok(MergeAttempt::Unconfirmed(Step::Done(Completion::new(
                    "conflict",
                    json!({}),
                ))));
            }
            match self.queue(guard, QueueAction::Observe(removal)).await {
                confirmed @ MergeAttempt::Confirmed(_) => return Ok(confirmed),
                MergeAttempt::Unconfirmed(Step::Done(completion))
                    if completion.output["reason"] != "head_changed" =>
                {
                    return Ok(MergeAttempt::Unconfirmed(Step::Done(completion)));
                }
                _ => {}
            }
            return Ok(if guard.queue.give_up {
                gate(format!(
                    "GitHub did not produce a branch merge of {base} into {from} before the deadline"
                ))
            } else {
                retry("waiting for the reserved branch refresh")
            });
        }
        if pr.head_sha.len() != 40 || !object_id(&pr.head_sha) {
            return Ok(gate("GitHub did not report a valid refreshed head"));
        }
        match self
            .delivery
            .github
            .commit_parents(&self.target.github, &pr.head_sha)
            .await
        {
            Ok(parents) if matches!(parents.as_slice(), [first, second] if first == from && second == base) =>
                {}
            Ok(_) => {
                return Ok(gate(format!(
                    "the new pull request head is not a merge of {base} into {from}"
                )));
            }
            Err(e) => {
                return Ok(if guard.queue.give_up {
                    gate(format!(
                        "could not verify the refreshed commit's parents: {}",
                        e.code()
                    ))
                } else {
                    retry(format!("read the refreshed commit's parents: {}", e.code()))
                });
            }
        }
        let next = Recovery::Refreshed {
            removal: removal.clone(),
            head: pr.head_sha.clone(),
        };
        let mut tx = pool.begin().await?;
        self.save_state(&mut *tx, &next).await?;
        self.record(&mut tx, Refreshed::Merged(pr.head_sha)).await?;
        tx.commit().await?;
        Ok(retry(
            "verified the branch refresh; check its eligibility for the queue",
        ))
    }

    async fn save_state<'e>(
        &self,
        db: impl sqlx::PgExecutor<'e>,
        next: &Recovery,
    ) -> Result<(), DeliveryError> {
        // The host's repository lock is held while reading and advancing this
        // row. This transaction commits independently, before any forge write.
        let same = crate::binding_refs::same_target_sql("target", "$3");
        let updated = sqlx::query(&format!(
            "UPDATE delivery_merge_queue_recoveries SET state=$5
             WHERE task_id=$1 AND result_head=$2 AND {same} AND pull_request=$4"
        ))
        .bind(self.merge.task)
        .bind(self.result)
        .bind(self.identity)
        .bind(self.number as i64)
        .bind(Json(next))
        .execute(db)
        .await?
        .rows_affected();
        if updated != 1 {
            return Err(DeliveryError::Protocol);
        }
        Ok(())
    }

    async fn record(
        &self,
        db: &mut PgConnection,
        refreshed: Refreshed,
    ) -> Result<(), DeliveryError> {
        record_refresh(
            db,
            self.result,
            (self.merge.project, self.merge.task, self.target),
            &refreshed,
            self.merge.now_ms,
        )
        .await
    }
}
