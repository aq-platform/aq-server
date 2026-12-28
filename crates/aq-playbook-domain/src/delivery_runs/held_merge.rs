//! Retire a queue wait whose PR merged outside AQ during a hold.
//! Nothing here approves the held revision or certifies the changed one.
use super::*;
use aq_delivery::{PullRequestState, TaskPullRequest, binding_refs::same_target};

const PROBE_MS: i64 = 5 * 60_000;

pub(super) struct HeldMerge {
    request: Value,
    /// The project's target when the merge was observed.
    target: DeliveryTarget,
    detail: String,
    /// The forge merged the exact pinned head, not a changed one.
    exact: bool,
}

fn valid_sha(sha: &str) -> bool {
    delivery::object_id(sha) && sha.bytes().any(|b| b != b'0')
}

/// The task branch's own PR `number`, merged into the target's base: its
/// merged head and merge SHA, both full object IDs like `expected`.
fn merged<'a>(
    observed: &'a TaskPullRequest,
    target: &DeliveryTarget,
    task: Uuid,
    number: u64,
    expected: &str,
) -> Option<(&'a str, &'a str)> {
    let pr = &observed.pull_request;
    let merge = observed.merge_sha.as_deref()?;
    (pr.number == number
        && pr.state == PullRequestState::Merged
        && pr.base_branch == target.default_branch
        && format!("refs/heads/{}", observed.head_branch) == delivery::task_branch(task)
        && valid_sha(&pr.head_sha)
        && valid_sha(merge)
        && pr.head_sha.len() == expected.len()
        && merge.len() == expected.len())
    .then_some((pr.head_sha.as_str(), merge))
}

fn changed_merge(
    observed: &TaskPullRequest,
    target: &DeliveryTarget,
    task: Uuid,
    number: u64,
    expected: &str,
) -> Option<String> {
    let (head, merge) = merged(observed, target, task, number, expected)?;
    (head != expected).then(|| format!(
        "PR #{number} merged at {head} as {merge} while {expected} was held. Review the changed head with result.delivery.correction.show."
    ))
}

/// Task a2b9c1e0: the exact held head was merged outside AQ, possibly before
/// this merge operation was even created. No dispatch of this wait can merge
/// it again, so the wait is obsolete; the queue hold still gates replay.
fn exact_merge(
    observed: &TaskPullRequest,
    target: &DeliveryTarget,
    task: Uuid,
    number: u64,
    expected: &str,
) -> Option<String> {
    let (head, merge) = merged(observed, target, task, number, expected)?;
    (head == expected).then(|| format!(
        "PR #{number} merged externally at the held head {expected} as {merge} before AQ dispatched this merge. AQ ended the wait without dispatch and kept every hold. Record the merge with result.delivery.merged; its replay waits for the queue hold's release (task.delivery.show)."
    ))
}

fn waiting(request: &Value) -> Option<(ResultReady, u64, &str)> {
    if request["delivery_admission_waited"] != true
        || !request["pull_request_head"].is_null()
        || [
            "delivery_admission_started",
            "queue_enqueue",
            "pull_request_intervention",
            "external_merge_replay",
            "obsolete_merge_wait",
        ]
        .iter()
        .any(|k| request.get(k).is_some())
    {
        return None;
    }
    let origin: ResultReady = serde_json::from_value(request["result_ready"].clone()).ok()?;
    let number = request["pull_request"].as_u64().filter(|n| *n > 0)?;
    let head = request["expected_head_sha"]
        .as_str()
        .filter(|h| valid_sha(h))?;
    (request["project"] == json!(origin.project_id)
        && request["task"] == json!(origin.task_id)
        && request["result_id"] == json!(origin.result_id)
        && request["attempt_id"] == json!(origin.attempt_id))
    .then_some((origin, number, head))
}

// A separate engine database or inaccessible projection is inconclusive.
async fn can_inspect(db: &mut PgConnection) -> sqlx::Result<bool> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_class c
                JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
                WHERE n.nspname='aq_playbooks' AND c.relname='inspection_rows'
                  AND has_schema_privilege(n.oid,'USAGE') AND has_table_privilege(c.oid,'SELECT'))",
    )
    .fetch_one(db)
    .await
}

impl DeliveryRuns<'_> {
    /// Before scoped children inherited the root replay, an approved merge
    /// could remain at the queue gate forever. Reconstruct only the marker
    /// for this read. Keep the frozen operation and all admission checks.
    pub(super) async fn waiting_child_replay(
        &self,
        db: &mut PgConnection,
        operation: Uuid,
        request: &Value,
        target: Option<&DeliveryTarget>,
    ) -> Result<Option<String>> {
        if waiting(request).is_none() || !can_inspect(db).await? {
            return Ok(None);
        }
        let Some(target) = target else {
            return Ok(None);
        };
        if !same_target(&mut *db, &request["merge_target"], target).await? {
            return Ok(None);
        }
        let id = sqlx::query_scalar::<_, Uuid>(include_str!("waiting_child.sql"))
            .bind(operation)
            .bind(request)
            .bind(self.namespace.namespace_id)
            .bind(self.namespace.generation)
            .fetch_optional(db)
            .await?;
        Ok(id.map(|id| id.to_string()))
    }

    /// Called before the driver opens its task, PR and attempt transaction.
    /// Claim one infrequent read even if the forge is unavailable. A restart
    /// or a failed read leaves the admission gate unchanged.
    pub(super) async fn observe_held_merge(
        &self,
        operation: Uuid,
        command: &str,
        request: &Value,
        now: i64,
    ) -> Result<Option<HeldMerge>> {
        if command != "pull_request.merge"
            || request["next_held_merge_probe_ms"]
                .as_i64()
                .is_some_and(|time| time > now)
        {
            return Ok(None);
        }
        let Some((origin, number, head)) = waiting(request) else {
            return Ok(None);
        };
        let Some(target) = self.operations.target(origin.project_id).await? else {
            return Ok(None);
        };
        let mut conn = self.pool.acquire().await?;
        if !same_target(&mut conn, &request["merge_target"], &target).await? {
            return Ok(None);
        }
        drop(conn);
        let claimed: Option<Value> = sqlx::query_scalar(
            "UPDATE playbook_host_operations o
             SET request=request || jsonb_build_object('next_held_merge_probe_ms',$3::bigint)
             WHERE operation_id=$1 AND status='running' AND command_name='pull_request.merge'
             AND request=$2 AND subject_id=$4::uuid::text
             AND EXISTS (SELECT 1 FROM delivery_admission_active_holds h
                         WHERE h.task_id=$4 AND h.project_id=$5 AND h.mode='queue')
             AND NOT EXISTS (SELECT 1 FROM delivery_decisions WHERE result_id=$6)
             AND NOT EXISTS (SELECT 1 FROM delivery_approved_merge_dispatches WHERE result_id=$6)
             AND NOT EXISTS (SELECT 1 FROM delivery_admission_releases WHERE result_id=$6)
             AND NOT EXISTS (SELECT 1 FROM delivery_merge_queue_recoveries WHERE task_id=$4)
             AND NOT EXISTS (SELECT 1 FROM delivery_merge_evidence WHERE result_id=$6)
             RETURNING request",
        )
        .bind(operation)
        .bind(request)
        .bind(now.saturating_add(PROBE_MS))
        .bind(origin.task_id)
        .bind(origin.project_id)
        .bind(origin.result_id)
        .fetch_optional(self.pool)
        .await?;
        let Some(request) = claimed else {
            return Ok(None);
        };
        let Some(commands) = self.operations.commands().await else {
            return Ok(None);
        };
        let Ok(Some(pr)) = commands.task_pull_request(&target, number).await else {
            return Ok(None);
        };
        let changed = changed_merge(&pr, &target, origin.task_id, number, head);
        Ok(match changed {
            Some(detail) => Some(HeldMerge {
                request,
                target,
                detail,
                exact: false,
            }),
            None => {
                exact_merge(&pr, &target, origin.task_id, number, head).map(|detail| HeldMerge {
                    request,
                    target: target.clone(),
                    detail,
                    exact: true,
                })
            }
        })
    }

    /// The task gate and current held result are locked. An immutable, exact
    /// external receipt can make this wait obsolete, but cannot approve it.
    /// Only retire a finishing root: a live handler could still consume the
    /// outcome to return or complete the work, bypassing owner review.
    pub(super) async fn retire_external_wait(
        &self,
        db: &mut PgConnection,
        operation: Uuid,
        request: &Value,
        target: &DeliveryTarget,
    ) -> Result<Option<Completion>> {
        let Some((origin, number, head)) = waiting(request) else {
            return Ok(None);
        };
        let task = Task {
            project: origin.project_id,
            task: origin.task_id,
        };
        let Some(proof) = task
            .external_revision(db, origin.result_id, Some(operation))
            .await?
        else {
            return Ok(None);
        };
        if proof.identity.attempt_id != origin.attempt_id
            || proof.identity.head != head
            || proof.receipt.pull_request as u64 != number
            || proof.receipt.merge_operation_id == operation
            || &proof.target != target
            || !same_target(&mut *db, &request["merge_target"], target).await?
        {
            return Ok(None);
        }
        if !can_inspect(db).await? {
            return Ok(None);
        }
        let detail = format!(
            "PR #{number} at {head} merged externally as {}. AQ ended the wait without dispatch. Review the queue hold with task.delivery.show before release.",
            proof.receipt.merge_sha
        );
        // Persist only the operation answer. Admission releases, the original
        // result and replay still belong to their respective owners.
        let changed = sqlx::query(include_str!("retire_external_wait.sql"))
            .bind(operation)
            .bind(request)
            .bind(&detail)
            .bind(self.namespace.namespace_id)
            .bind(self.namespace.generation)
            .bind(origin.project_id)
            .bind(origin.task_id)
            .bind(origin.result_id)
            .bind(proof.receipt.merge_operation_id)
            .execute(db)
            .await?;
        Ok((changed.rows_affected() == 1).then(|| completion(detail)))
    }
}

impl HeldMerge {
    /// A changed head must still be the held published revision. An exact
    /// merge may also have no open revision left: a check wait that saw the
    /// merge recorded the PR as merged before this operation was created.
    pub(super) fn matches(&self, revision: &Revision, target: Option<&DeliveryTarget>) -> bool {
        let unpublished =
            self.exact && revision.pull_request.is_none() && revision.published_head.is_none();
        target == Some(&self.target)
            && (unpublished
                || (self.request["pull_request"] == json!(revision.pull_request)
                    && self.request["expected_head_sha"] == json!(revision.published_head)))
    }

    /// The caller rechecked the active gate, binding, published revision and
    /// current result under their locks. Recheck the exact operation too.
    pub(super) async fn retire(
        self,
        db: &mut PgConnection,
        operation: Uuid,
        origin: &ResultReady,
        now: i64,
    ) -> Result<Option<Completion>> {
        let current: Option<Uuid> = sqlx::query_scalar(
            "SELECT operation_id FROM playbook_host_operations
             WHERE operation_id=$1 AND status='running' AND request=$2
             AND NOT EXISTS (SELECT 1 FROM delivery_merge_evidence WHERE result_id=$3)
             AND NOT EXISTS (SELECT 1 FROM delivery_approved_merge_dispatches WHERE result_id=$3)
             AND NOT EXISTS (SELECT 1 FROM delivery_admission_releases WHERE result_id=$3)
             AND NOT EXISTS (SELECT 1 FROM delivery_merge_queue_recoveries WHERE task_id=$4)
             FOR UPDATE",
        )
        .bind(operation)
        .bind(&self.request)
        .bind(origin.result_id)
        .bind(origin.task_id)
        .fetch_optional(&mut *db)
        .await?;
        // A changed head needs the owner's correction review. The exact head
        // keeps its queue hold, and its external merge receipt may replay
        // after release, so it is held as a forge refusal that a recorded
        // merge resolves. Neither hold expires or returns the task.
        let reason = if self.exact {
            "not_mergeable"
        } else {
            "policy"
        };
        if current.is_none()
            || !delivery_decisions::record(
                db,
                &delivery_decisions::Decision {
                    task: origin.task_id,
                    result: origin.result_id,
                    decision: "held",
                    reason: Some(reason),
                    detail: Some(&self.detail),
                    update_from_main: None,
                },
                now,
            )
            .await?
        {
            return Ok(None);
        }
        if self.exact {
            // The forge's answer, as a check wait records it. A cached open PR
            // would otherwise invite a held-result recheck to rejoin delivery.
            sqlx::query(
                "UPDATE delivery_pull_requests SET state='merged',updated_at_ms=$3
                 WHERE task_id=$1 AND number=$2 AND state<>'merged'",
            )
            .bind(origin.task_id)
            .bind(self.request["pull_request"].as_i64())
            .bind(now)
            .execute(&mut *db)
            .await?;
        }
        // Completion is sealed in a second transaction. Preserve the answer
        // across a crash between recording the hold and sealing it.
        sqlx::query("UPDATE playbook_host_operations SET request=request || jsonb_build_object('obsolete_merge_wait',$2::text) WHERE operation_id=$1")
            .bind(operation).bind(&self.detail).execute(db).await?;
        Ok(Some(completion(self.detail)))
    }
}

pub(super) fn completion(detail: String) -> Completion {
    Completion {
        diagnostic: Some("obsolete_merge_wait"),
        detail: Some(detail),
        ..Completion::new("not_mergeable", json!({}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_delivery::{GitHubRepository, Mergeability, PullRequest, commands::GitTarget};

    #[test]
    fn only_the_same_task_pr_merged_elsewhere_at_a_different_head_can_end_a_wait() {
        let task = Uuid::new_v4();
        let target = DeliveryTarget {
            git: GitTarget {
                repository_id: Uuid::new_v4(),
                binding_generation: 1,
            },
            github: GitHubRepository {
                owner: "owner".into(),
                name: "repo".into(),
            },
            default_branch: "main".into(),
        };
        let observed = TaskPullRequest {
            head_branch: format!("aq/{task}"),
            merge_sha: Some("e".repeat(40)),
            pull_request: PullRequest {
                number: 12,
                url: "https://example.invalid/12".into(),
                head_sha: "b".repeat(40),
                base_branch: "main".into(),
                base_sha: "c".repeat(40),
                state: PullRequestState::Merged,
                mergeability: Mergeability::Unknown,
            },
        };
        let changed = |pr: &TaskPullRequest| changed_merge(pr, &target, task, 12, &"a".repeat(40));
        assert!(changed(&observed).is_some());
        let edits: &[fn(&mut TaskPullRequest)] = &[
            |p| p.pull_request.state = PullRequestState::Open,
            |p| p.pull_request.state = PullRequestState::Closed,
            |p| p.pull_request.number = 11,
            |p| p.pull_request.base_branch = "release".into(),
            |p| p.head_branch = "other".into(),
            |p| p.pull_request.head_sha = "a".repeat(40),
            |p| p.pull_request.head_sha = "0".repeat(40),
            |p| p.pull_request.head_sha = "truncated".into(),
            |p| p.merge_sha = None,
            |p| p.merge_sha = Some("0".repeat(40)),
        ];
        for edit in edits {
            let mut pr = observed.clone();
            edit(&mut pr);
            assert!(changed(&pr).is_none(), "{pr:?}");
        }

        // The exact held head is the other, disjoint answer.
        let held = "a".repeat(40);
        let exact = |pr: &TaskPullRequest| exact_merge(pr, &target, task, 12, &held);
        assert!(exact(&observed).is_none(), "a changed head is not exact");
        let mut at_head = observed.clone();
        at_head.pull_request.head_sha = held.clone();
        let detail = exact(&at_head).unwrap();
        assert!(detail.contains(&held) && detail.contains(&"e".repeat(40)));
        assert!(changed(&at_head).is_none());
        for edit in edits {
            let mut pr = at_head.clone();
            edit(&mut pr);
            if pr.pull_request.head_sha != held {
                assert!(exact(&pr).is_none(), "{pr:?}");
            }
        }
    }
}
