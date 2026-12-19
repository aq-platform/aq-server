use super::*;
use aq_delivery::retained_publication::{self as publication, HOST_REFUSAL_HOLD};

async fn retained(h: &D, original: &Pending) -> publication::Identity {
    let pool = h.pool().await;
    let revision: String =
        sqlx::query_scalar("SELECT report_digest FROM profiled_result_reports WHERE report_id=$1")
            .bind(original.result_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    publication::identity(
        &mut pool.acquire().await.unwrap(),
        original.project_id,
        original.result_id,
        &revision,
        Uuid::from_u128(1),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn permanent_publication_identity_conflict_holds_until_supervisor_redispatch() {
    let (h, fake) = harness().await;
    let (task, original) = h.stopped(h.scope.project_id, "success");
    h.seed_publication_result(&identity(task, &original, &oid('a')))
        .await;
    dispatch::eligible(&h, &original).await;
    let id = retained(&h, &original).await;
    let pool = h.pool().await;
    // As in e734, a previous publication was refused before it reached aq-git.
    let prior = Uuid::new_v4();
    let mut request = identity(task, &original, &id.head);
    request["result_ready"]["task_id"] = json!(task);
    request["result_ready"]["project_id"] = json!(original.project_id);
    request["answer_note"] = json!("publication_not_dispatched");
    sqlx::query(
        "INSERT INTO playbook_host_operations
         (operation_id,namespace_id,generation,intent_id,command_name,subject_id,
          subject_revision,request,status,output,created_at_ms,completed_at_ms)
         VALUES($1,$2,1,$3,'branch.publish',$4,0,$5,'refused','{\"reason\":\"unreachable\"}',$6,$6)",
    )
    .bind(prior)
    .bind(h.service.namespace.namespace_id)
    .bind(prior.to_string())
    .bind(task.to_string())
    .bind(request)
    .bind(h.clock())
    .execute(&pool)
    .await
    .unwrap();
    h.activated().await;
    assert_eq!(h.asked().await, 1);
    let (_, event, _) = h.service.outbox(&h.runtime, 0, 16).await.unwrap()[0];
    let shown = publication::inspect(&pool, &id, None).await.unwrap();
    assert_eq!(shown["waiting_events"][0]["event_id"], json!(event));
    assert_eq!(shown["waiting_events"][0]["status"], "pending");

    let mut intent = h.intent("publish-conflict", "branch.publish", json!({"task": task}));
    intent.run = h.event_run(task).await;
    h.acknowledge_ready(Some(std::slice::from_ref(&intent.run)), true)
        .await;
    let deadline = intent.deadline_at_ms;
    intent.deadline_at_ms = h.clock() - 1;
    let original_reply = h
        .service
        .host_retained(h.grant, 1, &intent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original_reply.outcome, "expired");
    // The same intent key with a different absolute deadline has a different
    // server request digest. The earlier request never admitted an operation.
    let expired = intent.clone();
    intent.deadline_at_ms = deadline;
    assert_eq!(h.try_run(&intent).await.unwrap_err(), Error::Conflict);
    let shown = publication::inspect(&pool, &id, None).await.unwrap();
    assert_eq!(shown["operations"].as_array().unwrap().len(), 1);
    assert_eq!(shown["operations"][0]["operation_id"], json!(prior));
    assert_eq!(shown["waiting_events"], json!([]));
    assert_eq!(shown["delivery_decision"]["decision"], "held");
    assert_eq!(shown["delivery_decision"]["reason"], HOST_REFUSAL_HOLD);
    let detail: String =
        sqlx::query_scalar("SELECT detail FROM delivery_decisions WHERE result_id=$1")
            .bind(original.result_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        detail,
        "command=branch.publish class=permanent code=identity_conflict"
    );
    assert_eq!(shown["host_refusal"]["class"], "permanent");
    assert_eq!(shown["host_refusal"]["code"], "identity_conflict");
    let owner_gate = || {
        sqlx::query_scalar::<_, Option<String>>("SELECT task_owner_hold_reason($1)")
            .bind(task)
            .fetch_one(&pool)
    };
    assert_eq!(
        owner_gate().await.unwrap().as_deref(),
        Some("delivery_policy_held")
    );

    let mut another = intent.clone();
    another.id = "another-publication".into();
    assert_eq!(
        h.try_run(&another).await.unwrap_err(),
        Error::PublicationHeld
    );
    let watched_from = h.clock();
    h.later(3_600_000);
    assert_eq!(h.asked().await, 0);
    let expired_hold = aq_server::playbooks::domain::delivery_decisions::expire_hold(
        h.settle.as_ref(),
        &pool,
        h.f.actor,
        h.clock(),
        (60_000, watched_from),
    )
    .await
    .unwrap();
    assert_eq!(expired_hold, None);
    assert!(h.settle.calls.lock().unwrap().is_empty());
    assert!(fake.log.lock().unwrap().is_empty());
    let request = publication::authorize_redispatch(&pool, &id, Uuid::new_v4(), h.f.actor)
        .await
        .unwrap();
    assert_eq!(request["state"], "queued");
    assert_eq!(request["hold_cleared"], true);
    assert_eq!(owner_gate().await.unwrap(), None);
    assert_eq!(h.try_run(&intent).await.unwrap_err(), Error::Conflict);
    let shown = publication::inspect(&pool, &id, None).await.unwrap();
    assert!(shown["delivery_decision"].is_null(), "{shown}");
    assert_eq!(
        h.service
            .host_retained(h.grant, 1, &expired)
            .await
            .unwrap()
            .unwrap()
            .output,
        original_reply.output
    );

    let driver = start(&h).await;
    let recovery = Recovery {
        h,
        fake,
        driver,
        task,
        original,
    };
    let published = recovery.until_published(original.result_id).await;
    assert_ne!(published.run, intent.run);
    assert_eq!(published.output.unwrap()["head"], id.head);
    let shown = publication::inspect(&pool, &id, None).await.unwrap();
    assert_eq!(shown["redispatches"][0]["state"], "dispatched");
    let operations = shown["operations"].as_array().unwrap();
    assert_eq!(operations.len(), 2, "{shown}");
    assert!(
        operations
            .iter()
            .any(|op| op["operation_id"] == json!(published.operation))
    );
    assert_eq!(recovery.pushes().len(), 1);
    recovery.driver.stop().await.unwrap();
}

#[tokio::test]
async fn a_stale_publication_contract_is_detected_and_held() {
    let (h, fake) = harness().await;
    let (task, original) = h.stopped(h.scope.project_id, "success");
    h.seed_publication_result(&identity(task, &original, &oid('a')))
        .await;
    let id = retained(&h, &original).await;
    let mut intent = h.intent("stale-contract", "branch.publish", json!({"task": task}));
    intent.run = h.event_run(task).await;
    // The source pin and the deployed 2.3.0 catalog agree. Model a sealed
    // artifact carrying an actual contract drift to exercise host validation.
    let pinned = request::pinned_catalog(&builtin::delivery(false)).unwrap();
    assert_eq!(intent.command, pinned.commands["branch.publish"]);
    intent.command.deadline_ms -= 1;
    assert_eq!(h.try_run(&intent).await.unwrap_err(), Error::Invalid);
    let pool = h.pool().await;
    let shown = publication::inspect(&pool, &id, None).await.unwrap();
    assert_eq!(shown["host_refusal"]["class"], "permanent");
    assert_eq!(shown["host_refusal"]["code"], "invalid_request");
    assert_eq!(shown["delivery_decision"]["reason"], HOST_REFUSAL_HOLD);
    assert_eq!(shown["operations"], json!([]));
    assert!(fake.log.lock().unwrap().is_empty());

    // The decision still carries the refusal after the event is pruned.
    assert_eq!(
        sqlx::query("DELETE FROM playbook_outbox WHERE (engine_receipt->'runs') ? $1")
            .bind(&intent.run)
            .execute(&pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    let shown = publication::inspect(&pool, &id, None).await.unwrap();
    assert_eq!(shown["host_refusal"]["code"], "invalid_request");
}
