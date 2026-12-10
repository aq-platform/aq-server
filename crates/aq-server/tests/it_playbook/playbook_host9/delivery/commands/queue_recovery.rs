use super::*;
use aq_delivery::{
    InvalidQueueRemoval, MergeRefusal, QueueAction,
    commands::{default_branch_checks::HeadChecks, task_branch},
    github::GitHubApiError,
};

#[derive(Default)]
pub(super) struct Queue {
    removal: Option<InvalidQueueRemoval>,
    admissions: Vec<String>,
    refreshes: Vec<(String, String, String)>,
    pub(super) default_checks: Option<HeadChecks>,
}

impl Queue {
    pub(super) fn merge(
        &mut self,
        action: QueueAction<'_>,
        expected: &str,
        head: &str,
        state: PullRequestState,
        merge_sha: &str,
    ) -> MergeOutcome {
        assert_eq!(expected, head);
        match state {
            PullRequestState::Merged => {
                return MergeOutcome::Merged {
                    sha: merge_sha.to_owned(),
                };
            }
            PullRequestState::Closed => {
                return MergeOutcome::Refused {
                    reason: MergeRefusal::Closed,
                    message: "closed".into(),
                };
            }
            PullRequestState::Open => {}
        }
        match (action, &self.removal) {
            (QueueAction::Observe(anchor), Some(last)) if last == anchor => {
                MergeOutcome::QueueReady
            }
            (QueueAction::Enqueue(anchor), Some(last)) if last == anchor => {
                self.admissions.push(head.to_owned());
                MergeOutcome::Enqueued {
                    enqueued_at_ms: anchor.created_at_ms + 1_000,
                }
            }
            (_, Some(last)) => MergeOutcome::InvalidMergeCommit(last.clone()),
            (QueueAction::Normal, None) => {
                self.admissions.push(head.to_owned());
                MergeOutcome::Queued
            }
            _ => MergeOutcome::Queued,
        }
    }

    pub(super) fn refresh(
        &mut self,
        pr: &PullRequest,
        branch: &str,
        removal: &InvalidQueueRemoval,
    ) -> GitHubResult<()> {
        assert_eq!(self.removal.as_ref(), Some(removal));
        self.refreshes
            .push((branch.to_owned(), pr.head_sha.clone(), pr.base_sha.clone()));
        // GitHub can accept the refresh while losing its HTTP reply.
        Err(GitHubApiError::Status {
            status: 502,
            message: "response lost".into(),
        })
    }
}

#[tokio::test]
async fn invalid_queue_commit_recovers_the_approved_result_once() {
    let (h, fake) = harness().await;
    h.activated().await;
    let (task, origin) = h.stopped(h.scope.project_id, "success");
    h.pull_request(task, "passed", json!([])).await;
    *fake.queue.lock().unwrap() = Some(Queue::default());
    *fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    let guard = json!({"task": task, "method": "merge", "expected_head_sha": oid('a')});
    let operation = h.accepted("pull_request.merge", guard).await;
    let poll = DeliveryLimits::default().github_poll_interval_ms as i64;
    assert_eq!(h.pass().await, 0, "initial admission");
    let remove = |id: &str| {
        fake.queue.lock().unwrap().as_mut().unwrap().removal = Some(InvalidQueueRemoval {
            id: id.to_owned(),
            created_at_ms: h.clock(),
        });
    };
    h.later(poll);
    remove("first-invalid");
    *fake.pr_base.lock().unwrap() = oid('c');
    assert_eq!(h.pass().await, 0, "unchanged retry");
    h.later(poll);
    assert_eq!(h.pass().await, 0, "the same removal is observed again");
    assert!(
        fake.queue
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .refreshes
            .is_empty()
    );

    h.later(poll);
    remove("second-invalid");
    *fake.pr_base.lock().unwrap() = oid('f');
    *fake.mergeability.lock().unwrap() = Mergeability::Behind;
    // Lose this host step after its GitHub request. A concurrent observer
    // yields, and the independently committed reservation survives rollback.
    let pool = h.pool().await;
    let operation_id = Uuid::parse_str(&operation).unwrap();
    let request: Value =
        sqlx::query_scalar("SELECT request FROM playbook_host_operations WHERE operation_id=$1")
            .bind(operation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let delivery = Delivery::new(fake.clone(), fake.clone());
    let target = default_target();
    let frozen =
        aq_delivery::commands::FrozenCommand::new(operation_id, "pull_request.merge", &request);
    let runtime = aq_delivery::commands::DeliveryRuntime {
        service: Some(&delivery),
        target: Some(&target),
    };
    let mut first = pool.begin().await.unwrap();
    assert_eq!(
        aq_delivery::commands::run_step(&pool, &mut first, runtime, frozen, h.clock())
            .await
            .unwrap(),
        None
    );
    let mut concurrent = pool.begin().await.unwrap();
    assert_eq!(
        aq_delivery::commands::run_step(&pool, &mut concurrent, runtime, frozen, h.clock())
            .await
            .unwrap(),
        None
    );
    concurrent.rollback().await.unwrap();
    first.rollback().await.unwrap();
    h.later(poll);
    assert_eq!(h.pass().await, 0);
    let state: Value =
        sqlx::query_scalar("SELECT state FROM delivery_merge_queue_recoveries WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state["phase"], "refreshing");
    assert_eq!(state["from"], oid('a'));
    assert_eq!(state["base"], oid('f'));
    assert_eq!(
        fake.queue.lock().unwrap().as_ref().unwrap().refreshes,
        [(task_branch(task), oid('a'), oid('f'))]
    );

    // A later base movement and the old removal do not change the verified pin.
    *fake.parents.lock().unwrap() = vec![oid('a'), oid('f')];
    *fake.pr_head.lock().unwrap() = oid('e');
    *fake.pr_base.lock().unwrap() = oid('1');
    *fake.checks.lock().unwrap() = (ChecksState::Pending, vec![]);
    h.later(poll);
    assert_eq!(h.pass().await, 0, "verify the refreshed head");
    let accepted = aq_delivery::commands::accepted_head(&pool, Some(task), &oid('a'))
        .await
        .unwrap();
    assert_eq!(accepted, Some(oid('e')));
    let admissions = || {
        fake.queue
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .admissions
            .clone()
    };
    h.later(poll);
    assert_eq!(h.pass().await, 0, "pending checks cannot enqueue");
    assert_eq!(admissions(), [oid('a'), oid('a')]);

    *fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    h.later(poll);
    assert_eq!(h.pass().await, 0, "enqueue at the verified head");
    h.later(poll);
    assert_eq!(
        h.pass().await,
        0,
        "a delayed old removal does not enqueue again"
    );
    assert_eq!(admissions(), [oid('a'), oid('a'), oid('e')]);
    let enqueue_record: Value = sqlx::query_scalar(
        "SELECT request->'queue_enqueue' FROM playbook_host_operations WHERE operation_id=$1",
    )
    .bind(operation_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(enqueue_record["head"], oid('e'));
    assert_eq!(enqueue_record["pull_request"], 7);

    *fake.pr_state.lock().unwrap() = PullRequestState::Merged;
    fake.queue.lock().unwrap().as_mut().unwrap().default_checks = Some(HeadChecks {
        head: oid('d'),
        state: ChecksState::Passed,
        failing: vec![],
    });
    h.later(poll);
    assert_eq!(h.pass().await, 1);
    assert_eq!(
        h.completions().await,
        [(operation, json!({"outcome":"merged","output":{}}))]
    );
    let receipt: (i64, Uuid, Uuid, String, String) = sqlx::query_as(
        "SELECT pull_request,attempt_id,result_id,expected_head_sha,merge_sha FROM delivery_merge_evidence WHERE task_id=$1",
    ).bind(task).fetch_one(&pool).await.unwrap();
    assert_eq!(
        receipt,
        (7, origin.attempt_id, origin.result_id, oid('a'), oid('d'))
    );
    let checked_head: (String, String, Uuid) = sqlx::query_as(
        "SELECT head,state,merged_by_task FROM default_branch_checks WHERE project_id=$1",
    )
    .bind(h.scope.project_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(checked_head, (oid('d'), "green".into(), task));
    assert_eq!(
        h.run(
            "complete-recovered-merge",
            "work.complete",
            json!({"task": task, "result_id": origin.result_id}),
        )
        .await
        .outcome,
        "completed"
    );
    let branch = task_branch(task);
    assert_eq!(
        *fake.log.lock().unwrap(),
        [
            format!("delete central {branch}"),
            format!("delete {branch}")
        ]
    );
}

#[tokio::test]
async fn an_exhausted_queue_recovery_waits_for_merge_evidence_even_if_the_head_is_green() {
    let (h, forge) = harness().await;
    let (attempt, task, result, _) = seed_recoverable_hold(&h, "not_mergeable").await;
    seed_held_pull_request(&h, (attempt, task, result)).await;
    let operation = Uuid::new_v4();
    let request = json!({
        "expected_head_sha": oid('a'),
        "result_ready": {"result_id": result, "attempt_id": attempt},
        "answer_note": "invalid_merge_commit_unrecovered: GitHub did not confirm queue admission",
    });
    sqlx::query(
        "INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms)
         VALUES($1,$2,1,$3,'pull_request.merge',$4,3,$5,'not_mergeable','{}',$6,$6)",
    )
    .bind(operation)
    .bind(h.service.namespace.namespace_id)
    .bind(operation.to_string())
    .bind(task.to_string())
    .bind(request)
    .bind(h.clock())
    .execute(&h.pool().await)
    .await
    .unwrap();

    *forge.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    h.later(120_000);
    assert_eq!(
        h.asked().await,
        0,
        "green checks cannot restart exhausted recovery"
    );

    *forge.pr_state.lock().unwrap() = PullRequestState::Merged;
    h.later(120_000);
    assert_eq!(
        h.asked().await,
        1,
        "an observed merge still rejoins delivery"
    );
}
