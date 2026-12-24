//! Task 5b1f3e0e (review-marketplace, 2026-12-21): two results reached the
//! target branch while their tasks were held on `graph_version_conflict`, and
//! a migration landed before its prerequisites' migrations. The merge step
//! must not land a result whose completion Graph refused, nor one whose
//! prerequisite tasks are not delivered, and a hold that appears after AQ
//! enqueued the pull request must take it back out of the merge queue.
use super::*;
use aq_profiled_state::graph_completion::{self, VERSION_CONFLICT};

/// The settlement state Graph's refusal leaves: held on a version conflict.
async fn hold_on_version_conflict(c: &Case) {
    let mut tx = c.pool.begin().await.unwrap();
    graph_completion::fence_transaction(&mut tx, "aq.settlement-owner.auto.1")
        .await
        .unwrap();
    graph_completion::record_noncompletion(
        &mut tx,
        c.id.report_id,
        c.id.attempt_id,
        ("aq.settlement.default-policy@1", "held", VERSION_CONFLICT),
        &json!({"decided_by":"graph","reason":VERSION_CONFLICT}),
        NOW as i64,
    )
    .await
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();
}

/// A published, green result with a merge intent accepted for its PR.
async fn ready_to_merge() -> (Case, Host) {
    let c = Box::pin(Case::new()).await;
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    c.forge.green_queue.store(true, Ordering::SeqCst);
    *c.forge.branch.lock().unwrap() = Some(None);
    let host = Host::new(&c).await;
    let run = host.announce(c.id.report_id).await;
    host.publish_and_check(&c, &run, &c.id.head).await;
    let merge = host.intent(
        &c,
        &run,
        "pull_request.merge",
        json!({"method":"merge","expected_head_sha":c.id.head}),
    );
    host.accept(&merge).await;
    (c, host)
}

async fn merge_answer(c: &Case) -> (String, Option<String>) {
    sqlx::query_as(
        "SELECT status,output->>'diagnostic' FROM playbook_host_operations
         WHERE command_name='pull_request.merge' AND subject_id=$1",
    )
    .bind(c.id.task_id.to_string())
    .fetch_one(&c.pool)
    .await
    .unwrap()
}

async fn decision(c: &Case) -> (String, String) {
    sqlx::query_as("SELECT decision,reason FROM delivery_decisions WHERE result_id=$1")
        .bind(c.id.report_id)
        .fetch_one(&c.pool)
        .await
        .unwrap()
}

fn merged_or_queued(c: &Case) -> bool {
    !c.forge.enqueues.lock().unwrap().is_empty()
}

#[tokio::test]
async fn a_result_held_on_graph_version_conflict_is_not_merged() {
    let c = Box::pin(Case::new()).await;
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    c.forge.green_queue.store(true, Ordering::SeqCst);
    *c.forge.branch.lock().unwrap() = Some(None);
    let host = Host::new(&c).await;
    let run = host.announce(c.id.report_id).await;
    host.publish_and_check(&c, &run, &c.id.head).await;
    hold_on_version_conflict(&c).await;
    let merge = host.intent(
        &c,
        &run,
        "pull_request.merge",
        json!({"method":"merge","expected_head_sha":c.id.head}),
    );
    host.accept(&merge).await;
    assert_eq!(host.pass().await, 1, "the merge ends without a forge write");
    assert_no_enqueue(&c).await;
    assert_eq!(merge_answer(&c).await.0, "not_mergeable");
    assert_eq!(decision(&c).await, ("held".into(), VERSION_CONFLICT.into()));
    let landed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_merge_evidence WHERE result_id=$1)",
    )
    .bind(c.id.report_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert!(!landed);
    assert!(c.env.holds_task().await);
}

#[tokio::test]
async fn a_version_conflict_after_enqueue_withdraws_the_queued_merge() {
    let (c, host) = Box::pin(ready_to_merge()).await;
    assert_eq!(host.pass().await, 0);
    assert!(merged_or_queued(&c), "the merge was enqueued");
    hold_on_version_conflict(&c).await;
    poll_again(&c);
    assert_eq!(host.pass().await, 1);
    assert_eq!(*c.forge.dequeues.lock().unwrap(), [1]);
    assert_eq!(merge_answer(&c).await.0, "not_mergeable");
    assert_eq!(decision(&c).await, ("held".into(), VERSION_CONFLICT.into()));
    // Task daa6cfd5: a hold that cannot clear by itself stays a named
    // delivery hold with its required action, and nothing re-enqueues.
    assert_eq!(
        withdrawals(&c).await,
        [(VERSION_CONFLICT.into(), false, None, 1, c.id.head.clone())]
    );
    let shown = readiness_withdrawal(&c).await.expect("shown in readiness");
    assert_eq!(shown["hold_code"], VERSION_CONFLICT);
    assert_eq!(shown["wake_condition"], "owner_action");
    assert!(
        shown["required_action"]
            .as_str()
            .unwrap()
            .contains("task.retry with enqueue")
    );
    assert_eq!(publication_withdrawal(&c).await, Some(shown));
    for _ in 0..3 {
        poll_again(&c);
        host.pass().await;
    }
    assert_eq!(
        c.forge.enqueues.lock().unwrap().len(),
        1,
        "never re-enqueued"
    );
}

#[tokio::test]
async fn a_result_is_not_merged_before_its_prerequisite_tasks_results() {
    let (c, host) = Box::pin(ready_to_merge()).await;
    host.ops.prerequisites_unmet.store(true, Ordering::SeqCst);
    assert_eq!(host.pass().await, 1);
    assert_no_enqueue(&c).await;
    assert_eq!(merge_answer(&c).await.0, "not_mergeable");
    assert_eq!(
        decision(&c).await,
        ("held".into(), "task_dependencies_unmet".into())
    );
    assert!(c.forge.dequeues.lock().unwrap().is_empty());
}

/// Task daa6cfd5: the merge gate's withdrawals of the task, oldest first:
/// reason, transient, resolution, pull request and head.
async fn withdrawals(c: &Case) -> Vec<(String, bool, Option<String>, i64, String)> {
    sqlx::query_as(
        "SELECT reason,transient,resolution,pull_request,head FROM delivery_queue_withdrawals
         WHERE task_id=$1 AND result_id=$2 ORDER BY withdrawn_at_ms",
    )
    .bind(c.id.task_id)
    .bind(c.id.report_id)
    .fetch_all(&c.pool)
    .await
    .unwrap()
}

/// The withdrawal reason `task.work` readiness shows, schema-checked.
async fn readiness_withdrawal(c: &Case) -> Option<Value> {
    let work = apply(
        c,
        "task.work",
        json!({"project_id":c.id.project_id,"task_id":c.id.task_id}),
    )
    .await;
    let schema: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/human-graph/v1/schema.json"
    )))
    .unwrap();
    assert!(
        aq_agent_api::check(&schema, &schema, &work),
        "schema: {work}"
    );
    let reasons = work["data"]["readiness"]["reasons"].as_array()?;
    let shown = reasons
        .iter()
        .find(|r| r["code"] == "aq_merge_gate_withdrawal")?
        .clone();
    assert_eq!(shown["blocker_owner"], "aq_delivery");
    assert_eq!(shown["task_id"], json!(c.id.task_id));
    assert_eq!(shown["result_id"], json!(c.id.report_id));
    assert_eq!(shown["result_revision"], json!(c.id.revision));
    assert_eq!(shown["pull_request"], 1);
    assert_eq!(shown["head"], json!(c.id.head));
    assert!(shown["withdrawn_at_ms"].as_i64().unwrap() > 0);
    Some(shown)
}

/// The withdrawal `result.publication.show` lists in its delivery holds.
async fn publication_withdrawal(c: &Case) -> Option<Value> {
    let shown = apply(
        c,
        "result.publication.show",
        json!({"project_id":c.id.project_id,"report_id":c.id.report_id,"revision":c.id.revision,
            "repository_id":c.id.repository_id}),
    )
    .await;
    shown["delivery_holds"]
        .as_array()?
        .iter()
        .find(|h| h["code"] == "aq_merge_gate_withdrawal")
        .cloned()
}

async fn withdrawal_comments(c: &Case) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM task_comments WHERE task_id=$1 AND author_kind='system'
         AND body LIKE 'AQ delivery withdrew pull request #1 %'",
    )
    .bind(c.id.task_id)
    .fetch_one(&c.pool)
    .await
    .unwrap()
}

async fn merge_status(c: &Case) -> String {
    merge_answer(c).await.0
}

/// A queued merge whose prerequisite task became undelivered after AQ
/// enqueued it, and that AQ withdrew from the merge queue.
async fn withdrawn_for_prerequisite() -> (Case, Host) {
    let (c, host) = Box::pin(ready_to_merge()).await;
    assert_eq!(host.pass().await, 0);
    assert!(merged_or_queued(&c), "the merge was enqueued");
    host.ops.prerequisites_unmet.store(true, Ordering::SeqCst);
    poll_again(&c);
    assert_eq!(
        host.pass().await,
        0,
        "a transient hold keeps the merge pending"
    );
    assert_eq!(*c.forge.dequeues.lock().unwrap(), [1]);
    (c, host)
}

#[tokio::test]
async fn a_prerequisite_added_after_enqueue_withdraws_the_queued_merge() {
    let (c, host) = Box::pin(withdrawn_for_prerequisite()).await;
    assert_eq!(merge_status(&c).await, "running");
    // Task daa6cfd5: the withdrawal is durable and visible to supervisors.
    assert_eq!(
        withdrawals(&c).await,
        [(
            "task_dependencies_unmet".into(),
            true,
            None,
            1,
            c.id.head.clone()
        )]
    );
    let shown = readiness_withdrawal(&c).await.expect("shown in readiness");
    assert_eq!(shown["hold_code"], "task_dependencies_unmet");
    assert_eq!(shown["transient"], true);
    assert_eq!(shown["wake_condition"], "merge_gate_hold_clears");
    assert!(
        shown["message"]
            .as_str()
            .unwrap()
            .contains("not an owner or supervisor dequeue")
    );
    assert_eq!(publication_withdrawal(&c).await, Some(shown));
    assert_eq!(withdrawal_comments(&c).await, 1);
    // While the hold lasts the merge waits; nothing withdraws or records again.
    for _ in 0..2 {
        poll_again(&c);
        assert_eq!(host.pass().await, 0);
    }
    assert_eq!(*c.forge.dequeues.lock().unwrap(), [1]);
    assert_eq!(withdrawals(&c).await.len(), 1);
    assert_eq!(withdrawal_comments(&c).await, 1);
    assert_eq!(c.forge.enqueues.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_cleared_transient_hold_re_enqueues_the_same_head_exactly_once() {
    let (c, host) = Box::pin(withdrawn_for_prerequisite()).await;
    host.ops.prerequisites_unmet.store(false, Ordering::SeqCst);
    poll_again(&c);
    assert_eq!(host.pass().await, 0);
    assert_eq!(
        *c.forge.enqueues.lock().unwrap(),
        [c.id.head.clone(), c.id.head.clone()],
        "the same head went back into the queue"
    );
    assert_eq!(
        withdrawals(&c).await,
        [(
            "task_dependencies_unmet".into(),
            true,
            Some("re_enqueued".into()),
            1,
            c.id.head.clone()
        )]
    );
    assert_eq!(readiness_withdrawal(&c).await, None);
    assert_eq!(publication_withdrawal(&c).await, None);
    // Replays and later looks never enqueue it again.
    for _ in 0..3 {
        poll_again(&c);
        assert_eq!(host.pass().await, 0);
    }
    assert_eq!(c.forge.enqueues.lock().unwrap().len(), 2);
    assert_eq!(merge_status(&c).await, "running");
    let enqueue: Value = sqlx::query_scalar(
        "SELECT request->'queue_enqueue' FROM playbook_host_operations
         WHERE command_name='pull_request.merge' AND subject_id=$1",
    )
    .bind(c.id.task_id.to_string())
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(enqueue["head"], json!(c.id.head));
}

#[tokio::test]
async fn a_transient_hold_that_becomes_a_settlement_conflict_stays_a_named_hold() {
    let (c, host) = Box::pin(withdrawn_for_prerequisite()).await;
    host.ops.prerequisites_unmet.store(false, Ordering::SeqCst);
    hold_on_version_conflict(&c).await;
    poll_again(&c);
    assert_eq!(host.pass().await, 1);
    assert_eq!(merge_status(&c).await, "not_mergeable");
    assert_eq!(c.forge.enqueues.lock().unwrap().len(), 1, "not re-enqueued");
    assert_eq!(
        withdrawals(&c).await,
        [(VERSION_CONFLICT.into(), false, None, 1, c.id.head.clone())]
    );
    let shown = readiness_withdrawal(&c).await.expect("shown in readiness");
    assert_eq!(shown["wake_condition"], "owner_action");
}
