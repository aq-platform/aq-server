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

#[tokio::test]
async fn a_prerequisite_added_after_enqueue_withdraws_the_queued_merge() {
    let (c, host) = Box::pin(ready_to_merge()).await;
    assert_eq!(host.pass().await, 0);
    assert!(merged_or_queued(&c), "the merge was enqueued");
    host.ops.prerequisites_unmet.store(true, Ordering::SeqCst);
    poll_again(&c);
    assert_eq!(host.pass().await, 1);
    assert_eq!(*c.forge.dequeues.lock().unwrap(), [1]);
    assert_eq!(
        decision(&c).await,
        ("held".into(), "task_dependencies_unmet".into())
    );
}
