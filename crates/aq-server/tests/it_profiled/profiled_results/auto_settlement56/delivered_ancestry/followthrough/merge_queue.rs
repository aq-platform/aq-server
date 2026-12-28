use super::*;

async fn queued(held: &Held, pool: &sqlx::PgPool, deadline: u64) -> Uuid {
    let env = &held.env;
    let lineage = &env.f.selection.lineage;
    let operation = Uuid::new_v4();
    let namespace = Uuid::new_v4();
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest) VALUES($1,1,'merge-wait',$2,$3,$4,repeat('a',64),repeat('b',64))")
        .bind(namespace).bind(lineage.workspace_id).bind(lineage.project_id).bind(env.f.actor)
        .execute(pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,created_at_ms) VALUES($1,$2,1,$3,'pull_request.merge',$4,0,$5,'running',$6)")
        .bind(operation).bind(namespace).bind(operation.to_string()).bind(lineage.task_id.to_string())
        .bind(json!({"result_ready":{"result_id":env.report.report_id,
            "attempt_id":env.report.binding.attempt_id,"task_id":lineage.task_id,
            "project_id":lineage.project_id},"expected_head_sha":held.head,
            "pull_request":678,"queue_deadline_at_ms":deadline}))
        .bind(NOW as i64).execute(pool).await.unwrap();
    operation
}

#[tokio::test]
async fn queued_merge_with_running_then_green_checks_waits_until_merge_deadline() {
    let held = Box::pin(granted()).await;
    let env = &held.env;
    let pool = authorize(&held).await;
    let deadline = OVERDUE + 60 * 60_000;
    let operation = queued(&held, &pool, deadline).await;
    let source = admitted(env).await;
    sqlx::query("INSERT INTO work_delivery_observations(result_id,attempt_id,project_id,task_id,repository_id,binding_generation,pull_request,head,code,observed_at_ms,last_poll_at_ms,valid_until_ms,checks,queue_position) VALUES($1,$2,$3,$4,$5,$6,678,$7,'merge_queued',$8,$8,$9,$10,1)")
        .bind(env.report.report_id).bind(env.report.binding.attempt_id)
        .bind(source.project_id).bind(env.f.selection.lineage.task_id)
        .bind(source.repository_id).bind(source.repository_binding_generation as i64)
        .bind(&held.head).bind(OVERDUE as i64).bind((OVERDUE + 60_000) as i64)
        .bind(json!({"passed":2,"total":3})).execute(&pool).await.unwrap();
    for passed in [2, 3] {
        sqlx::query("UPDATE work_delivery_observations SET checks=$2 WHERE result_id=$1")
            .bind(env.report.report_id)
            .bind(json!({"passed":passed,"total":3}))
            .execute(&pool)
            .await
            .unwrap();
        sweep(&held).await;
        let ledger = ledger(&pool).await;
        assert!(ledger.findings.is_empty(), "{ledger:?}");
        assert!(ledger.outbox.is_empty());
    }
    let (status, answer) = held.observe(held.receipt(Uuid::new_v4(), 0)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    let text = answer.to_string();
    assert!(text.contains("merge_in_flight"), "{text}");
    assert!(text.contains(&operation.to_string()), "{text}");
    assert!(text.contains("PR #678"), "{text}");
    assert!(!text.contains("publication_in_flight"), "{text}");
    assert_eq!(held.decision().await, None);
    assert_eq!(held.receipts().await, 0);
    assert!(env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn recorded_merge_with_unfinished_cleanup_allows_eligible_external_settlement() {
    use super::super::external_settlement::{request, settle};

    let held = Box::pin(granted()).await;
    held.history(intact());
    let env = &held.env;
    let report = env.report.report_id;
    let attempt = env.report.binding.attempt_id;
    let lineage = &env.f.selection.lineage;
    let pool = env.f.db.pool().await;
    let operation = queued(&held, &pool, NOW + 60_000).await;
    let params = request();

    let (status, refusal) = settle(&env.f, attempt, &params).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(refusal["error"], "merge_in_flight");
    assert!(refusal.to_string().contains(&operation.to_string()));
    assert!(held.git.operations().is_empty());

    // The driver commits this evidence before branch cleanup and host completion.
    let merge_sha = "6".repeat(40);
    sqlx::query(
        "INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,attempt_id,result_id,
         pull_request,target,target_ref,expected_head_sha,merge_sha,observed_at_ms)
         VALUES($1,$2,$3,$4,$5,678,'{}','refs/heads/main',$6,$7,$8)",
    )
    .bind(operation)
    .bind(lineage.project_id)
    .bind(lineage.task_id)
    .bind(attempt)
    .bind(report)
    .bind(&held.head)
    .bind(&merge_sha)
    .bind(NOW as i64)
    .execute(&pool)
    .await
    .unwrap();

    let (status, receipt) = settle(&env.f, attempt, &params).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["disposition"], "delivered_externally");
    assert_eq!(receipt["operation_id"], params["operation_id"]);
    assert!(!env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    let retained: (String, String) = sqlx::query_as(
        "SELECT o.status,m.merge_sha FROM playbook_host_operations o
         JOIN delivery_merge_evidence m USING(operation_id) WHERE o.operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(retained, ("running".into(), merge_sha));
    assert_eq!(settle(&env.f, attempt, &params).await, (status, receipt));
}

#[tokio::test]
async fn expired_merge_queue_wait_names_operation_pr_and_merge_next_action() {
    let held = Box::pin(granted()).await;
    let pool = authorize(&held).await;
    let operation = queued(&held, &pool, OVERDUE - 1).await;
    sweep(&held).await;
    let ledger = ledger(&pool).await;
    assert_eq!(ledger.findings.len(), 1, "{ledger:?}");
    let finding = ledger.findings.values().next().unwrap();
    assert_eq!(
        finding.cause.stage,
        aq_stall_ladder::followthrough::Stage::Merge
    );
    assert!(
        finding
            .evidence
            .iter()
            .any(|e| e.contains(&operation.to_string()) && e.contains("PR #678"))
    );
    assert!(
        finding
            .next_action
            .contains("inspect the merge queue and required checks")
    );
    assert!(!finding.next_action.contains("driver.recover"));
    assert!(!finding.next_action.contains("publication.reconcile"));
    assert!(finding.actions.is_empty());
    assert_eq!(held.decision().await, None);
    assert!(held.env.holds_task().await);
}

#[tokio::test]
async fn merge_waiting_for_admission_names_the_gate_instead_of_ci() {
    let held = Box::pin(granted()).await;
    let pool = authorize(&held).await;
    let lineage = &held.env.f.selection.lineage;
    let hold = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO delivery_admission_holds
         (hold_id,project_id,task_id,mode,reason,release_condition,owner,activation,recorded_at_ms)
         VALUES($1,$2,$3,'queue','migration predecessor','verify the migration order',$4,'{}',$5)",
    )
    .bind(hold)
    .bind(lineage.project_id)
    .bind(lineage.task_id)
    .bind(json!({"kind":"owner","id":held.env.f.actor}))
    .bind(NOW as i64)
    .execute(&pool)
    .await
    .unwrap();
    let operation = queued(&held, &pool, OVERDUE - 1).await;
    sweep(&held).await;
    let ledger = ledger(&pool).await;
    let finding = ledger.findings.values().next().unwrap();
    for expected in [
        "task.delivery.show",
        "verify the migration order",
        "PR #678",
        &hold.to_string(),
        &operation.to_string(),
    ] {
        assert!(finding.next_action.contains(expected), "{finding:?}");
    }
    assert!(!finding.next_action.contains("required checks"));
    assert!(finding.actions.is_empty());
    assert!(held.env.holds_task().await);
}
