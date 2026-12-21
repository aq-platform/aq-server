use super::*;
use aq_delivery::commands::open_retained_pull_request;

async fn stranded() -> Case {
    let case = Box::pin(Case::new()).await;
    let original = case
        .original_with(case.request(), json!({"head":case.id.head}))
        .await;
    sqlx::query("UPDATE playbook_host_operations SET status='published' WHERE operation_id=$1")
        .bind(original)
        .execute(&case.pool)
        .await
        .unwrap();
    *case.forge.branch.lock().unwrap() = Some(Some(case.id.head.clone()));
    *case.forge.fresh_main.lock().unwrap() = Some("c".repeat(40));
    let mut old = Forge::pull_request(421, &"5".repeat(40));
    old.state = aq_delivery::PullRequestState::Merged;
    *case.forge.fresh_old.lock().unwrap() = Some(old);
    sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,checks_failed,updated_at_ms) VALUES($1,421,'https://example.invalid/pull/421','merged','unknown','none','[]',$2)")
        .bind(case.id.task_id).bind(NOW as i64).execute(&case.pool).await.unwrap();
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','pull_request_closed',$3)")
        .bind(case.id.report_id).bind(case.id.task_id).bind(NOW as i64).execute(&case.pool).await.unwrap();
    case
}
async fn open(case: &Case, op: Uuid) -> Value {
    open_retained_pull_request(
        &case.pool,
        &case.delivery,
        &case.target,
        &case.id,
        op,
        case.env.f.actor,
        NOW as i64,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn merged_at_another_head_opens_records_and_resumes_delivery_with_stable_replay() {
    let case = Box::pin(stranded()).await;
    let op = Uuid::new_v4();
    let receipt = open(&case, op).await;
    assert_eq!(receipt["state"], "opened");
    assert_eq!(receipt["number"], 422);
    assert_eq!(receipt["hold_cleared"], true);
    assert_eq!(open(&case, op).await, receipt);
    assert_eq!(
        open(&case, Uuid::new_v4()).await["reason"],
        "open_pull_request_exists"
    );
    assert_eq!(case.forge.opened.lock().unwrap().len(), 1);
    let row: (i64, String) =
        sqlx::query_as("SELECT number,state FROM delivery_pull_requests WHERE task_id=$1")
            .bind(case.id.task_id)
            .fetch_one(&case.pool)
            .await
            .unwrap();
    assert_eq!(row, (422, "open".into()));
    let held: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$1)")
            .bind(case.id.report_id)
            .fetch_one(&case.pool)
            .await
            .unwrap();
    assert!(!held);
    use aq_playbook_domain::delivery_store::{DeliveryPort, PgDelivery};
    let pending = PgDelivery(case.pool.clone())
        .pending(Some(&[case.id.project_id]), 10)
        .await
        .unwrap();
    assert!(
        pending.iter().any(|p| p.result_id == case.id.report_id),
        "normal delivery can announce this result again"
    );
    assert_eq!(
        case.duplicate().await.outcome,
        "published",
        "ordinary delivery reuses the exact publication"
    );
    let opened = case
        .delivery
        .pull_request_open(
            &case.target,
            case.id.task_id,
            aq_delivery::commands::OpenPullRequest {
                title: "Task",
                body: "Result",
                known_pr: Some(422),
                retired: &[],
                draft: false,
            },
        )
        .await;
    assert!(matches!(opened, aq_delivery::commands::Step::Done(c) if c.output["number"] == 422));
    let revision = aq_delivery::admission_holds::Task {
        project: case.id.project_id,
        task: case.id.task_id,
    }
    .revision(&mut case.pool.acquire().await.unwrap())
    .await
    .unwrap();
    assert_eq!(revision.pull_request, Some(422));
    assert_eq!(
        revision.published_head.as_deref(),
        Some(case.id.head.as_str())
    );
    assert!(case.journal.pushes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn head_on_target_refuses_and_replays_the_same_receipt() {
    let case = Box::pin(stranded()).await;
    *case.forge.ancestry.lock().unwrap() = Some((case.id.head.clone(), "c".repeat(40)));
    let op = Uuid::new_v4();
    let receipt = open(&case, op).await;
    assert_eq!(receipt["reason"], "result_head_already_on_target");
    *case.forge.ancestry.lock().unwrap() = None;
    assert_eq!(open(&case, op).await, receipt);
    assert!(case.forge.opened.lock().unwrap().is_empty());
}

#[tokio::test]
async fn existing_open_pull_request_refuses_without_clearing_the_hold() {
    let case = Box::pin(stranded()).await;
    *case.forge.fresh_existing.lock().unwrap() = Some(Forge::pull_request(420, &case.id.head));
    let op = Uuid::new_v4();
    let receipt = open(&case, op).await;
    assert_eq!(receipt["reason"], "open_pull_request_exists");
    *case.forge.fresh_existing.lock().unwrap() = None;
    assert_eq!(open(&case, op).await, receipt);
    assert!(case.forge.opened.lock().unwrap().is_empty());
    let held: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$1 AND reason='pull_request_closed')")
        .bind(case.id.report_id).fetch_one(&case.pool).await.unwrap();
    assert!(held);
}

#[tokio::test]
async fn interrupted_create_recovers_the_pr_and_rejects_changed_operation_identity() {
    let case = Box::pin(stranded()).await;
    let op = Uuid::new_v4();
    // An authorized operation whose forge create landed before its DB receipt.
    let request = json!({"identity":case.id,"actor_id":case.env.f.actor,"target":case.target});
    sqlx::query("INSERT INTO retained_pull_request_openings(operation_id,task_id,report_id,request,prepared) VALUES($1,$2,$3,$4,$5)")
        .bind(op).bind(case.id.task_id).bind(case.id.report_id).bind(request)
        .bind(json!({"previous_pull_request":421,"title":"Task","body":"Result"}))
        .execute(&case.pool).await.unwrap();
    *case.forge.fresh_existing.lock().unwrap() = Some(Forge::pull_request(422, &case.id.head));
    assert_eq!(open(&case, op).await["number"], 422);
    assert!(case.forge.opened.lock().unwrap().is_empty());
    assert!(matches!(
        open_retained_pull_request(
            &case.pool,
            &case.delivery,
            &case.target,
            &case.id,
            op,
            Uuid::new_v4(),
            NOW as i64
        )
        .await,
        Err(aq_delivery::DeliveryError::IdempotencyConflict)
    ));
}
