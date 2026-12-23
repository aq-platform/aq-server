use super::*;

// 71a05cb6: hold A at PR N, publish B to the same branch, approve B at N
// before any opening/check operation for B can run.
#[tokio::test]
async fn new_publication_on_the_same_pr_can_be_released() {
    let c = Box::pin(Case::new()).await;
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    c.forge.green_queue.store(true, Ordering::SeqCst);
    *c.forge.branch.lock().unwrap() = Some(None);
    let host = Host::new(&c).await;
    let first = host.announce(c.id.report_id).await;
    host.publish_and_check(&c, &first, &c.id.head).await;
    let queue = hold(
        c.id.project_id,
        c.id.task_id,
        "queue",
        "review current head",
    );
    let held = apply(&c, "task.delivery.hold", queue.clone()).await;
    assert_eq!(held["activation"]["published_head"], c.id.head);
    let old = release(&c, &queue, c.id.report_id, Some(&c.id.head));

    let mut corrected = c.env.report.clone();
    corrected.operation_id = Uuid::new_v4();
    corrected.report_id = Uuid::new_v4();
    corrected.supersedes = Some(c.id.report_id);
    let head = "5".repeat(40);
    let task_ref = c.env._task_ref.as_ref().unwrap();
    *task_ref.at.lock().unwrap() = Some(head.clone());
    let headers = crate::profiled_results::pushed_ref::headers(
        &aq_delivery::git_grant::Pushed::At(aq_delivery::git_grant::PushedRef {
            reference: task_ref.task_ref.clone(),
            head: head.clone(),
        }),
    );
    poll_again(&c);
    let auth = context(&c.env.f).await;
    results::record_pushed(&c.env.f.state, &auth, &corrected, &headers)
        .await
        .unwrap();
    let approval = release(&c, &queue, corrected.report_id, Some(&head));
    assert_eq!(
        command(&c.env.f.state, "task.delivery.release", approval.clone())
            .await
            .0,
        StatusCode::CONFLICT
    );
    let second = host.announce(corrected.report_id).await;
    host.accept(&host.intent(&c, &second, "branch.publish", json!({})))
        .await;
    assert_eq!(host.pass().await, 1);
    let show = apply(
        &c,
        "task.delivery.show",
        json!({"project_id":c.id.project_id,"task_id":c.id.task_id}),
    )
    .await;
    assert_eq!(
        show["holds"][0]["current_revision"],
        json!({"result_id":corrected.report_id,"pull_request":1,"published_head":head})
    );
    assert_eq!(show["holds"][0]["active"], true);
    let mut stale = old;
    stale["operation_id"] = json!(Uuid::new_v4());
    assert_eq!(
        command(&c.env.f.state, "task.delivery.release", stale)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let wrong_head = release(&c, &queue, corrected.report_id, Some(&c.id.head));
    assert_eq!(
        command(&c.env.f.state, "task.delivery.release", wrong_head)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let saved = apply(&c, "task.delivery.release", approval.clone()).await;
    assert_eq!(saved["published_head"], head);
    assert_eq!(apply(&c, "task.delivery.release", approval).await, saved);
    assert_no_enqueue(&c).await;
}

fn withdrawal(c: &Case, hold: &Value) -> Value {
    json!({"project_id":c.id.project_id,"task_id":c.id.task_id,
        "operation_id":Uuid::new_v4(),"hold_id":hold["operation_id"],
        "reason":"Review no longer required"})
}

#[tokio::test]
async fn owner_withdrawal_is_audited_and_permanent() {
    let c = Box::pin(Case::new()).await;
    let queue = hold(
        c.id.project_id,
        c.id.task_id,
        "queue",
        "review current head",
    );
    let held = apply(&c, "task.delivery.hold", queue.clone()).await;
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    c.forge.green_queue.store(true, Ordering::SeqCst);
    *c.forge.branch.lock().unwrap() = Some(None);
    let host = Host::new(&c).await;
    let run = host.announce(c.id.report_id).await;
    host.publish_and_check(&c, &run, &c.id.head).await;
    host.accept(&host.intent(
        &c,
        &run,
        "pull_request.merge",
        json!({"method":"merge","expected_head_sha":c.id.head}),
    ))
    .await;
    assert_eq!(host.pass().await, 0);
    assert_no_enqueue(&c).await;
    let input = withdrawal(&c, &queue);
    let saved = apply(&c, "task.delivery.withdraw", input.clone()).await;
    assert_eq!(saved["actor"], held["owner"]);
    assert_eq!(saved["reason"], input["reason"]);
    assert_eq!(
        apply(&c, "task.delivery.withdraw", input.clone()).await,
        saved
    );
    let mut changed = input;
    changed["reason"] = json!("different reason");
    assert_eq!(
        command(&c.env.f.state, "task.delivery.withdraw", changed)
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(host.pass().await, 0);
    assert_eq!(
        c.forge.enqueues.lock().unwrap().as_slice(),
        std::slice::from_ref(&c.id.head)
    );
    let work = apply(
        &c,
        "task.work",
        json!({"project_id":c.id.project_id,"task_id":c.id.task_id}),
    )
    .await;
    let schema: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/human-graph/v1/schema.json"
    )))
    .unwrap();
    let audit = &work["data"]["delivery_holds"][0]["withdrawal"];
    assert!(aq_agent_api::check(
        &schema,
        &schema["components"]["schemas"]["HumanDeliveryHoldWithdrawal"],
        audit,
    ));
    assert_eq!(*audit, saved);
    let task = aq_delivery::admission_holds::Task {
        project: c.id.project_id,
        task: c.id.task_id,
    };
    let mut db = c.pool.acquire().await.unwrap();
    let revision = task.revision(&mut db).await.unwrap();
    assert_eq!(
        task.gate(&mut db, &revision, true).await.unwrap(),
        (false, false)
    );
    let shown = task.inspect(&mut db, &revision).await.unwrap();
    assert_eq!(shown[0]["active"], false);
    assert_eq!(shown[0]["withdrawal"], saved);
    let mut next = revision;
    next.result_id = Some(Uuid::new_v4());
    assert_eq!(
        task.gate(&mut db, &next, true).await.unwrap(),
        (false, false)
    );
    assert!(
        sqlx::query("DELETE FROM delivery_admission_withdrawals")
            .execute(&mut *db)
            .await
            .is_err()
    );
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn withdrawal_requires_the_hold_owner_or_global_supervisor() {
    use crate::common::supervisor::{supervised, supervisor_token};
    let c = Box::pin(Case::new()).await;
    let state = &c.env.f.state;
    let machine = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state.clone()),
    );
    let project = supervisor_token(state, &c.pool, Some(c.id.project_id)).await;
    let queue = hold(
        c.id.project_id,
        c.id.task_id,
        "queue",
        "review current head",
    );
    apply(&c, "task.delivery.hold", queue.clone()).await;
    let input = withdrawal(&c, &queue);
    assert_eq!(
        supervised(&machine, &project, "task.delivery.withdraw", input.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let global = supervisor_token(state, &c.pool, None).await;
    let (status, saved) =
        supervised(&machine, &global, "task.delivery.withdraw", input.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["actor"]["kind"], "supervisor");
    assert_eq!(
        supervised(&machine, &global, "task.delivery.withdraw", input)
            .await
            .1,
        saved
    );

    let own = hold(c.id.project_id, c.id.task_id, "publish", "review result");
    assert_eq!(
        supervised(&machine, &project, "task.delivery.hold", own.clone())
            .await
            .0,
        StatusCode::OK
    );
    let input = withdrawal(&c, &own);
    assert_eq!(
        command(state, "task.delivery.withdraw", input.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, saved) = supervised(&machine, &project, "task.delivery.withdraw", input).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
}
