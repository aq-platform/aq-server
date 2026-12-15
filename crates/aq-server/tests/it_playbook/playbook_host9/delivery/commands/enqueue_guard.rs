//! A new result does not authorize undoing a supervisor's dequeue.
use super::*;
use aq_delivery::pull_request_interventions::{self as interventions, Action, Receipt};

async fn dequeue(h: &D, task: Uuid, at: i64) {
    let pool = h.pool().await;
    let mut tx = pool.begin().await.unwrap();
    interventions::lock(&mut tx, h.scope.project_id, 7)
        .await
        .unwrap();
    interventions::record(
        &mut tx,
        &Receipt {
            operation_id: Uuid::new_v4(),
            action: Action::Dequeue,
            project_id: h.scope.project_id,
            repository: "Acme/widgets",
            number: 7,
            reason: "wait for supervisor approval",
            caller_kind: "supervisor",
            caller_id: h.f.actor,
            payload_digest: &"a".repeat(64),
            tasks: &[task],
            response: &json!({}),
            recorded_at_ms: at,
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn retry(h: &D, task: Uuid, enqueue: bool, disposition: &str, at: i64) {
    let pool = h.pool().await;
    let mut tx = pool.begin().await.unwrap();
    let operation = Uuid::new_v4();
    let digest = format!("sha256:{}", "a".repeat(64));
    sqlx::query("INSERT INTO dashboard_operations(operation_id,principal_id,owner_id,kind,scope,request_digest,disposition,response,created_at,updated_at)
        VALUES($1,$2,$2,'task.retry','{}',$3,$4,
          jsonb_build_object('operation_id',$1::text,'request_digest',$3::text,'disposition',$4::text,'scope','{}'::jsonb),
          to_timestamp($5::double precision/1000),to_timestamp($5::double precision/1000))")
        .bind(operation).bind(h.f.actor).bind(digest).bind(disposition).bind(at)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO owner_task_retry_intents(operation_id,project_id,project_revision,task_id,request,next_check_at)
        VALUES($1,$2,1,$3,$4,to_timestamp(1))")
        .bind(operation).bind(h.scope.project_id).bind(task)
        .bind(json!({"payload":{"enqueue":enqueue}}))
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

async fn blocked(h: &D, task: Uuid) -> bool {
    blocked_head(h, task, &oid('a')).await
}

async fn blocked_head(h: &D, task: Uuid, head: &str) -> bool {
    let pool = h.pool().await;
    let mut tx = pool.begin().await.unwrap();
    interventions::enqueue_blocked(&mut tx, h.scope.project_id, 7, task, Some(head))
        .await
        .unwrap()
}

async fn merge(h: &D, task: Uuid) {
    merge_head(h, task, &oid('a')).await;
}

async fn merge_head(h: &D, task: Uuid, head: &str) {
    h.accepted(
        "pull_request.merge",
        json!({
            "task":task,"method":"merge","expected_head_sha":head
        }),
    )
    .await;
    assert_eq!(h.pass().await, 1);
}

/// The merge of `head` that a supervisor dequeue ended, as
/// [`interventions::complete_wait`] leaves it.
async fn dequeued_merge(h: &D, task: Uuid, head: &str, at: i64) {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO playbook_host_operations
         (operation_id,namespace_id,generation,intent_id,command_name,subject_id,
          subject_revision,request,status,output,created_at_ms,completed_at_ms)
         VALUES($1,$2,1,$3,'pull_request.merge',$4,0,$5,'not_mergeable','{}'::jsonb,$6,$6)",
    )
    .bind(id)
    .bind(h.service.namespace.namespace_id)
    .bind(id.to_string())
    .bind(task.to_string())
    .bind(
        json!({"task":task,"project":h.scope.project_id,"pull_request":7,
        "expected_head_sha":head,"pull_request_intervention":"dequeue"}),
    )
    .bind(at)
    .execute(&h.pool().await)
    .await
    .unwrap();
}

/// A retried attempt reports a new current result with `head`.
fn new_result(h: &D, task: Uuid, head: &str) -> Uuid {
    let result = Uuid::new_v4();
    let mut latest = h.port.latest.lock().unwrap();
    let latest = latest.get_mut(&task).unwrap();
    latest.result_id = result;
    latest.head = head.to_owned();
    let mut pending = h.port.pending.lock().unwrap();
    pending
        .iter_mut()
        .find(|p| p.task_id == task)
        .unwrap()
        .result_id = result;
    h.port.known.lock().unwrap().insert((task, result));
    result
}

async fn decision(h: &D, task: Uuid) -> Option<(Uuid, String, Option<String>)> {
    sqlx::query_as("SELECT result_id,decision,reason FROM delivery_decisions WHERE task_id=$1")
        .bind(task)
        .fetch_optional(&h.pool().await)
        .await
        .unwrap()
}

fn merges(fake: &Fake) -> usize {
    fake.log
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.starts_with("merge"))
        .count()
}

#[tokio::test]
async fn a_green_owner_commit_does_not_replace_the_recorded_publication_head() {
    let (h, fake) = harness().await;
    h.limits(DeliveryLimits {
        pr_head_owner_id: Some(42),
        ..DeliveryLimits::default()
    })
    .await;
    let (task, _) = h.stopped(h.scope.project_id, "success");
    h.pull_request(task, "passed", json!([])).await;
    *fake.pr_head.lock().unwrap() = oid('f');
    *fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    let check = h
        .accepted(
            "pull_request.await_checks",
            json!({"task":task,"deadline_ms":600_000}),
        )
        .await;
    assert_eq!(h.pass().await, 1);
    assert_eq!(h.completions().await[0].1["outcome"], "passed");
    let pool = h.pool().await;
    let proof: Value = sqlx::query_scalar(
        "SELECT request->'head_evidence' FROM playbook_host_operations WHERE operation_id=$1",
    )
    .bind(Uuid::parse_str(&check).unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    let checked = oid('f');
    assert_eq!(proof["head"], checked);
    assert_eq!(proof["owner_commits"], 1);

    for legacy in [false, true] {
        let merge = h
            .accepted(
                "pull_request.merge",
                json!({"task":task,"method":"merge","expected_head_sha":oid('a')}),
            )
            .await;
        if legacy {
            // An operation frozen before the fix could hold the checked head.
            sqlx::query(
                "UPDATE playbook_host_operations SET request=request ||
                         jsonb_build_object('pull_request_head',$2::text) WHERE operation_id=$1",
            )
            .bind(Uuid::parse_str(&merge).unwrap())
            .bind(&checked)
            .execute(&pool)
            .await
            .unwrap();
            // A request to refresh that head is not evidence of publication.
            sqlx::query(
                "INSERT INTO delivery_branch_refreshes(task_id,project_id,repository_id,result_head,from_head,
                 base_head,refreshes,queued_at_ms,seen_at_ms,requested_at_ms)
                 VALUES($1,$2,$3,$4,$5,$6,1,$7,$7,$7)",
            )
            .bind(task)
            .bind(h.scope.project_id)
            .bind(default_target().git.repository_id)
            .bind(oid('a'))
            .bind(&checked)
            .bind(oid('b'))
            .bind(h.clock())
            .execute(&pool)
            .await
            .unwrap();
        }
        assert_eq!(h.pass().await, 1);
        let (_, answer) = h
            .completions()
            .await
            .into_iter()
            .find(|(id, _)| *id == merge)
            .unwrap();
        assert_eq!(
            answer,
            json!({"outcome":"refused","output":{"reason":"head_changed"}})
        );
    }
    assert_eq!(merges(&fake), 0);
}

#[tokio::test]
async fn a_base_merge_proof_does_not_allow_a_different_head_or_result() {
    let (h, fake) = harness().await;
    let (task, _) = h.stopped(h.scope.project_id, "success");
    h.pull_request(task, "passed", json!([])).await;
    *fake.pr_head.lock().unwrap() = oid('e');
    *fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    h.accepted(
        "pull_request.await_checks",
        json!({"task":task,"deadline_ms":600_000}),
    )
    .await;
    assert_eq!(h.pass().await, 1);
    assert_eq!(h.completions().await[0].1["outcome"], "passed");

    let frozen = h
        .accepted(
            "pull_request.merge",
            json!({"task":task,"method":"merge","expected_head_sha":oid('a')}),
        )
        .await;
    let pin: String = sqlx::query_scalar(
        "SELECT request->>'pull_request_head' FROM playbook_host_operations WHERE operation_id=$1",
    )
    .bind(Uuid::parse_str(&frozen).unwrap())
    .fetch_one(&h.pool().await)
    .await
    .unwrap();
    assert_eq!(pin, oid('e'));
    *fake.pr_head.lock().unwrap() = oid('f');
    assert_eq!(h.pass().await, 1);
    let refused = json!({"outcome":"refused","output":{"reason":"head_changed"}});
    assert!(h.completions().await.contains(&(frozen, refused.clone())));

    *fake.pr_head.lock().unwrap() = oid('e');
    new_result(&h, task, &oid('a'));
    merge(&h, task).await;
    assert_eq!(h.completions().await[2].1, refused);
    assert_eq!(merges(&fake), 0);
}

#[tokio::test]
async fn a_new_delivery_pending_result_holds_after_supervisor_dequeue() {
    let (h, fake) = harness().await;
    let (task, old) = h.stopped(h.scope.project_id, "success");
    h.pull_request(task, "passed", json!([])).await;
    dequeue(&h, task, h.clock()).await;
    // A new report becomes the current pending result, without an intervention
    // marker on the new delivery operation.
    let result = Uuid::new_v4();
    h.port
        .latest
        .lock()
        .unwrap()
        .get_mut(&task)
        .unwrap()
        .result_id = result;
    h.port
        .pending
        .lock()
        .unwrap()
        .iter_mut()
        .find(|p| p.task_id == task)
        .unwrap()
        .result_id = result;
    h.port.known.lock().unwrap().insert((task, result));
    h.later(1);
    merge(&h, task).await;
    assert_eq!(merges(&fake), 0);
    let held: (Uuid, String, String) =
        sqlx::query_as("SELECT result_id,decision,reason FROM delivery_decisions WHERE task_id=$1")
            .bind(task)
            .fetch_one(&h.pool().await)
            .await
            .unwrap();
    assert_eq!(held, (result, "held".into(), "supervisor_dequeued".into()));
    assert_ne!(result, old.result_id);
    assert_eq!(h.completions().await[0].1["outcome"], "not_mergeable");
}

#[tokio::test]
async fn only_a_later_confirmed_retry_with_enqueue_intent_clears_dequeue() {
    let (h, fake) = harness().await;
    let (task, _) = h.stopped(h.scope.project_id, "success");
    h.pull_request(task, "passed", json!([])).await;
    let at = h.clock();
    retry(&h, task, true, "confirmed", at - 1).await;
    dequeue(&h, task, at).await;
    assert!(blocked(&h, task).await);
    retry(&h, task, true, "confirmed", at).await;
    assert!(blocked(&h, task).await, "approval must follow the dequeue");
    let (other_task, _) = h.stopped(h.scope.project_id, "success");
    retry(&h, other_task, true, "confirmed", at + 1).await;
    assert!(blocked(&h, task).await, "approval is scoped to its task");
    retry(&h, task, false, "confirmed", at + 1).await;
    assert!(blocked(&h, task).await);
    retry(&h, task, true, "pending", at + 2).await;
    assert!(blocked(&h, task).await);
    retry(&h, task, true, "confirmed", at + 3).await;
    assert!(!blocked(&h, task).await);
    merge(&h, task).await;
    assert_eq!(merges(&fake), 1);
    dequeue(&h, task, at + 4).await;
    assert!(
        blocked(&h, task).await,
        "a later dequeue supersedes the approval"
    );
}

#[tokio::test]
async fn unmet_dependencies_hold_before_any_forge_merge_even_after_enqueue_approval() {
    let (h, fake) = harness().await;
    let (task, result) = h.stopped(h.scope.project_id, "success");
    h.pull_request(task, "passed", json!([])).await;
    dequeue(&h, task, h.clock()).await;
    retry(&h, task, true, "confirmed", h.clock() + 1).await;
    *fake.dependencies_unmet.lock().unwrap() = true;
    merge(&h, task).await;
    assert_eq!(merges(&fake), 0);
    let reason: String =
        sqlx::query_scalar("SELECT reason FROM delivery_decisions WHERE result_id=$1")
            .bind(result.result_id)
            .fetch_one(&h.pool().await)
            .await
            .unwrap();
    assert_eq!(reason, "task_dependencies_unmet");
    *fake.dependencies_unmet.lock().unwrap() = false;
    merge(&h, task).await;
    assert_eq!(merges(&fake), 1);
}

/// Task e720 (e318, PR #667): a supervisor dequeued head `a`, a global
/// `task.retry` without enqueue intent ran, and the new attempt's result has
/// a new green, mergeable head `c`. Delivery queues it: the dequeue fenced
/// only the head it removed.
#[tokio::test]
async fn a_retried_result_with_a_new_green_head_is_enqueued_after_supervisor_dequeue() {
    let (h, fake) = harness().await;
    let (task, old) = h.stopped(h.scope.project_id, "success");
    h.pull_request(task, "passed", json!([])).await;
    dequeued_merge(&h, task, &oid('a'), h.clock()).await;
    h.later(1);
    dequeue(&h, task, h.clock()).await;
    h.later(1);
    retry(&h, task, false, "confirmed", h.clock()).await;
    h.later(1);
    let head = oid('c');
    let result = new_result(&h, task, &head);
    *fake.pr_head.lock().unwrap() = head.clone();
    assert!(blocked_head(&h, task, &oid('a')).await, "the dequeued head");
    assert!(!blocked_head(&h, task, &head).await, "a new head");
    merge_head(&h, task, &head).await;
    assert_eq!(merges(&fake), 1);
    assert!(
        fake.log
            .lock()
            .unwrap()
            .contains(&format!("merge merge {head}"))
    );
    assert_ne!(result, old.result_id);
    let held = decision(&h, task).await;
    assert!(
        held.as_ref()
            .is_none_or(|(_, d, r)| d != "held" && r.as_deref() != Some("supervisor_dequeued")),
        "{held:?}"
    );
    assert_ne!(h.completions().await[0].1["outcome"], "not_mergeable");
}

/// The same scenario, but the new result carries the head the supervisor
/// dequeued: it is not queued again, and the hold names the dequeue.
#[tokio::test]
async fn a_supervisor_dequeue_still_holds_a_new_result_on_the_dequeued_head() {
    let (h, fake) = harness().await;
    let (task, _) = h.stopped(h.scope.project_id, "success");
    h.pull_request(task, "passed", json!([])).await;
    dequeued_merge(&h, task, &oid('a'), h.clock()).await;
    h.later(1);
    dequeue(&h, task, h.clock()).await;
    h.later(1);
    retry(&h, task, false, "confirmed", h.clock()).await;
    h.later(1);
    let result = new_result(&h, task, &oid('a'));
    merge(&h, task).await;
    assert_eq!(merges(&fake), 0);
    assert_eq!(
        decision(&h, task).await,
        Some((result, "held".into(), Some("supervisor_dequeued".into())))
    );
    assert_eq!(h.completions().await[0].1["outcome"], "not_mergeable");
    let note: Option<String> = sqlx::query_scalar(
        "SELECT request->>'answer_note' FROM playbook_host_operations
         WHERE command_name='pull_request.merge' AND status='not_mergeable'
         AND NOT request ? 'pull_request_intervention'",
    )
    .fetch_one(&h.pool().await)
    .await
    .unwrap();
    let note = note.unwrap();
    assert!(note.starts_with("supervisor_dequeued: "), "{note}");
    assert!(note.contains(&oid('a')), "{note}");
}
