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
    let pool = h.pool().await;
    let mut tx = pool.begin().await.unwrap();
    interventions::enqueue_blocked(&mut tx, h.scope.project_id, 7, task)
        .await
        .unwrap()
}

async fn merge(h: &D, task: Uuid) {
    h.accepted(
        "pull_request.merge",
        json!({
            "task":task,"method":"merge","expected_head_sha":oid('a')
        }),
    )
    .await;
    assert_eq!(h.pass().await, 1);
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
