use super::*;
use std::sync::atomic::Ordering;

// Claim release advances the execution row revision. Snapshot the historical fields.
async fn historical_records(f: &Fixture, attempt: Uuid) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'attempt', to_jsonb(a) - ARRAY['holds_task','record_revision'],
            'hot', h.state - 'effects',
            'launch', to_jsonb(l),
            'journal', to_jsonb(j),
            'binding', to_jsonb(b),
            'stop', to_jsonb(s))
         FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
         JOIN profiled_authority_hot h USING(attempt_id)
         JOIN profiled_owner_journals j USING(attempt_id)
         JOIN profiled_stopped_receipts s USING(attempt_id)
         LEFT JOIN agent_launch_bindings b USING(attempt_id)
         WHERE a.attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&f.db.pool().await)
    .await
    .unwrap()
}

async fn refuse(f: &Fixture, attempt: Uuid, custody: Uuid, code: &str) {
    let before = historical_records(f, attempt).await;
    let (status, body) = dispose(f, attempt, Uuid::new_v4(), custody).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], code, "{body}");
    assert!(held(f, attempt).await);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM profiled_stopped_dispositions WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&f.db.pool().await)
    .await
    .unwrap();
    assert_eq!(count, 0);
    assert_eq!(historical_records(f, attempt).await, before);
}

#[tokio::test]
async fn material_absent_records_exactly_one_receipt_and_keeps_the_original_records() {
    let (mut f, start) = stopped_attempt().await;
    let (_dir, _head, peer) = central(&mut f, &start).await;
    let local = custody(&f, &start, false).await;
    let attempt = start.binding.attempt_id;
    let pool = f.db.pool().await;
    sqlx::query(
        "INSERT INTO agent_launch_bindings(attempt_id,node_id,binding,profile,context,revoked)
                 VALUES($1,$2,'{}','{}','{}',true)",
    )
    .bind(attempt)
    .bind(f.node.node_id)
    .execute(&pool)
    .await
    .unwrap();

    let before = historical_records(&f, attempt).await;
    let op = Uuid::new_v4();
    let (status, receipt) = dispose(&f, attempt, op, local.operation_id).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["stop_receipt_digest"], local.stop_receipt_digest);
    assert_eq!(receipt["source_loss"]["local"], json!(local));
    assert_eq!(
        receipt["source_loss"]["effects_receipt"]["receipt"]["id"],
        format!("aq.stopped-effects/{attempt}")
    );
    assert_eq!(historical_records(&f, attempt).await, before);
    assert!(!held(&f, attempt).await);

    let receipts: Vec<Value> =
        sqlx::query_scalar("SELECT receipt FROM profiled_stopped_dispositions WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(receipts.as_slice(), std::slice::from_ref(&receipt));
    assert_eq!(
        dispose(&f, attempt, op, local.operation_id).await,
        (StatusCode::OK, receipt)
    );
    let (status, body) = dispose(&f, attempt, op, Uuid::new_v4()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "source_loss_operation_conflict");
    let (status, body) = dispose(&f, attempt, Uuid::new_v4(), local.operation_id).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "source_loss_already_disposed");
    peer.abort();
}

#[tokio::test]
async fn material_present_takes_precedence_and_refuses_with_typed_codes() {
    let (mut f, start) = stopped_attempt().await;
    let (_dir, head, peer) = central(&mut f, &start).await;
    let attempt = start.binding.attempt_id;
    let missing = Uuid::new_v4();
    refuse(&f, attempt, missing, "source_loss_local_absence_unproven").await;

    let present = custody(&f, &start, true).await;
    refuse(
        &f,
        attempt,
        present.operation_id,
        "source_loss_local_custody_present",
    )
    .await;
    assert_eq!(state(&f, &start).await["effects"]["kind"], "quiescent");

    let absent = custody(&f, &start, false).await;
    *head.lock().unwrap() = Some(f.profiled.source.base.hex.clone());
    refuse(&f, attempt, missing, "source_loss_central_custody_present").await;
    assert_eq!(
        *head.lock().unwrap(),
        Some(f.profiled.source.base.hex.clone())
    );

    let pool = f.db.pool().await;
    let transfer = Uuid::new_v4();
    sqlx::query("INSERT INTO source_transfers(transfer_id,attempt_id,node_id,repository_id,artifact_id,import_operation_id,manifest,state)
                 VALUES($1,$2,$3,gen_random_uuid(),gen_random_uuid(),gen_random_uuid(),'{}','import_pending')")
        .bind(transfer)
        .bind(attempt)
        .bind(f.node.node_id)
        .execute(&pool)
        .await
        .unwrap();
    refuse(
        &f,
        attempt,
        absent.operation_id,
        "source_loss_transfer_in_flight",
    )
    .await;
    let transfer_state: String =
        sqlx::query_scalar("SELECT state FROM source_transfers WHERE transfer_id=$1")
            .bind(transfer)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(transfer_state, "import_pending");
    sqlx::query(
        "UPDATE source_transfers SET state='rejected',staging_released=true WHERE transfer_id=$1",
    )
    .bind(transfer)
    .execute(&pool)
    .await
    .unwrap();
    *head.lock().unwrap() = None;
    sqlx::query("UPDATE delivery_git_grants SET pushed_heads=ARRAY[$2] WHERE attempt_id=$1")
        .bind(attempt)
        .bind("a".repeat(40))
        .execute(&pool)
        .await
        .unwrap();
    refuse(
        &f,
        attempt,
        absent.operation_id,
        "source_loss_git_push_unresolved",
    )
    .await;
    sqlx::query(
        "INSERT INTO environment_try_refs(attempt_id,repository_id,binding_generation)
                 SELECT attempt_id,repository_id,1 FROM delivery_git_grants WHERE attempt_id=$1",
    )
    .bind(attempt)
    .execute(&pool)
    .await
    .unwrap();
    refuse(
        &f,
        attempt,
        absent.operation_id,
        "source_loss_central_custody_present",
    )
    .await;

    sqlx::query("INSERT INTO lfs_checkpoint_imports(import_operation_id,attempt_id,checkpoint_operation_id,node_id,
                    repository_id,binding_generation,base,head,task_ref,transfer_id,artifact_handle,bundle_size,bundle_sha256,state)
                 SELECT gen_random_uuid(),$1,gen_random_uuid(),$2,repository_id,1,base,$3,task_ref,gen_random_uuid(),
                    gen_random_uuid(),1,$4,'staged' FROM delivery_git_grants WHERE attempt_id=$1")
        .bind(attempt)
        .bind(f.node.node_id)
        .bind("b".repeat(40))
        .bind("c".repeat(64))
        .execute(&pool)
        .await
        .unwrap();
    refuse(
        &f,
        attempt,
        absent.operation_id,
        "source_loss_transfer_in_flight",
    )
    .await;
    peer.abort();
}

#[tokio::test]
async fn source_loss_requires_a_fresh_report_resolved_effects_and_no_result() {
    let (mut f, start) = stopped_attempt().await;
    let (_dir, _head, peer) = central(&mut f, &start).await;
    let attempt = start.binding.attempt_id;
    let local = custody(&f, &start, false).await;
    f.time.fetch_add(60_001, Ordering::SeqCst);
    refuse(
        &f,
        attempt,
        local.operation_id,
        "source_loss_local_absence_stale",
    )
    .await;

    let fresh = custody(&f, &start, false).await;
    let pool = f.db.pool().await;
    sqlx::query(
        "INSERT INTO agent_launch_bindings(attempt_id,node_id,binding,profile,context,revoked)
                 VALUES($1,$2,'{}','{}','{}',true)",
    )
    .bind(attempt)
    .bind(f.node.node_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO agent_graph_operations(operation_id,attempt_id,node_id,request,payload_digest,mapped,policy,status,phase,created_at_ms,retained_bytes)
                 VALUES(gen_random_uuid(),$1,$2,'{}',$3,'{}','{}','{}','unknown',1,2)")
        .bind(attempt)
        .bind(f.node.node_id)
        .bind("a".repeat(64))
        .execute(&pool)
        .await
        .unwrap();
    refuse(
        &f,
        attempt,
        fresh.operation_id,
        "source_loss_effects_unresolved",
    )
    .await;

    // A historical report without its projected head still belongs to result settlement.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,report_bytes,report_digest,receipt_bytes,outcome_artifact_id)
                 VALUES(gen_random_uuid(),$1,$2,gen_random_uuid(),'{}',encode(sha256('{}'::bytea),'hex'),'{}',gen_random_uuid())")
        .bind(attempt)
        .bind(f.node.node_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    refuse(
        &f,
        attempt,
        fresh.operation_id,
        "source_loss_result_reported",
    )
    .await;
    peer.abort();
}

#[tokio::test]
async fn custody_reports_require_node_auth_and_the_original_stop_and_assignment() {
    let (f, start) = stopped_attempt().await;
    let local = custody(&f, &start, false).await;
    let operation = Uuid::new_v4();
    let mut wrong_stop = local.clone();
    wrong_stop.operation_id = operation;
    wrong_stop.stop_receipt_digest = "b".repeat(64);
    let mut wrong_assignment = local.clone();
    wrong_assignment.operation_id = operation;
    wrong_assignment.binding.assignment_generation += 1;
    let mut wrong_boot = local.clone();
    wrong_boot.operation_id = operation;
    wrong_boot.boot_id = Uuid::new_v4();
    for (report, code) in [
        (wrong_stop, "source_custody_stop_receipt_mismatch"),
        (wrong_assignment, "source_custody_assignment_mismatch"),
        (wrong_boot, "source_custody_stale_boot"),
    ] {
        let (status, body) = post_custody(&f, &report, Some(&f.credential)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], code, "{body}");
    }
    assert_eq!(
        post_custody(&f, &local, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post_custody(&f, &local, Some(&f.credential)).await,
        (StatusCode::OK, json!(local))
    );
    let mut changed = local.clone();
    changed.checkpoints_present = true;
    let (status, body) = post_custody(&f, &changed, Some(&f.credential)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "source_custody_operation_conflict");
    let rows: Vec<Value> =
        sqlx::query_scalar("SELECT report FROM stopped_source_custody WHERE attempt_id=$1")
            .bind(start.binding.attempt_id)
            .fetch_all(&f.db.pool().await)
            .await
            .unwrap();
    assert_eq!(rows, [json!(local)]);
}
