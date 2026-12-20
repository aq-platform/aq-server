//! Live 2026-12-07 (finding 319cebd9): after `playbook.driver.recover` the
//! delivery playbook completed task 133950ee from result f02c5ec3, whose
//! process outcome was `failed` and which named no source receipt (its
//! copy-back was refused). `work.complete` refuses such a result on every
//! path, holds it with `delivery_result_not_deliverable` and keeps the claim.
use super::*;
use aq_admission::transport::ProcessOutcome;
use aq_playbook_domain::delivery_decisions::{NOT_DELIVERABLE, undeliverable_completions};

/// A delivery-enrolled result with `outcome`, recorded from `source`.
async fn delivery_env(outcome: ProcessOutcome, source: ReportSource) -> AutoEnv {
    let (f, _, mut report) = Box::pin(prepare_with_policy_checks(
        true,
        true,
        None,
        false,
        Some(default_policy("not_required")),
        true,
    ))
    .await;
    report.outcome = outcome;
    Box::pin(finish_auto_env(
        f,
        report,
        axum::http::StatusCode::OK,
        source,
    ))
    .await
}

async fn delivery_decision(env: &AutoEnv) -> Option<(String, Option<String>)> {
    sqlx::query_as("SELECT decision,reason FROM delivery_decisions WHERE result_id=$1")
        .bind(env.report.report_id)
        .fetch_optional(&env.f.db.pool().await)
        .await
        .unwrap()
}

/// The result is held with the new reason, nothing reached Graph, and the
/// attempt still holds the task.
async fn check_held(env: &AutoEnv, cause: &str) {
    let row = settlement_row(&env.f, env.report.report_id).await;
    assert_eq!(
        (row.0.as_str(), row.1.as_deref()),
        ("held", Some(NOT_DELIVERABLE))
    );
    let decision = delivery_decision(env).await.expect("a delivery hold");
    assert_eq!(
        (decision.0.as_str(), decision.1.as_deref()),
        ("held", Some(NOT_DELIVERABLE))
    );
    let evidence: Value =
        sqlx::query_scalar("SELECT evidence FROM profiled_auto_settlements WHERE report_id=$1")
            .bind(env.report.report_id)
            .fetch_one(&env.f.db.pool().await)
            .await
            .unwrap();
    assert_eq!(evidence["refused"], NOT_DELIVERABLE);
    assert_eq!(evidence["cause"], cause);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0, "no Graph completion");
    assert!(env.holds_task().await, "the task stays held");
}

/// A completion that a run before the guard left for the result, which a
/// recovered or redriven run replays: `prepared` (never sent) or `possible`
/// (perhaps sent, its answer lost).
async fn left_by_an_earlier_run(env: &AutoEnv, disposition: &str, sent: i32) {
    let pool = env.f.db.pool().await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('aq.settlement_owner','aq.settlement-owner.auto.1',true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    let lineage = &env.f.selection.lineage;
    let operation = Uuid::new_v4();
    let payload = serde_json::to_vec(&json!({
        "idempotency_key": format!("aq-auto-settlement-v1:{operation}"),
        "reason": format!("Playbook accepted retained result {}", env.report.report_id),
        "operations": [{"op": "update_node", "id": lineage.task_id,
            "expected_version": env.expected_version, "patch": {"task_state": "completed"}}],
    }))
    .unwrap();
    let evidence = json!({"policy_actor": "aq.settlement.default-policy@1", "decided_by": "playbook", "decision": "work.complete"});
    sqlx::query("INSERT INTO profiled_auto_settlements(report_id,attempt_id,policy_actor,disposition,evidence,operation_id,workspace_id,task_id,expected_version,expected_content_revision,payload_bytes,dispatch_count,created_at_ms,updated_at_ms) VALUES($1,$2,'aq.settlement.default-policy@1',$3,$4,$5,$6,$7,$8,0,$9,$10,$11,$11)")
        .bind(env.report.report_id)
        .bind(env.report.binding.attempt_id)
        .bind(disposition)
        .bind(evidence)
        .bind(operation)
        .bind(lineage.workspace_id)
        .bind(lineage.task_id)
        .bind(i64::try_from(env.expected_version).unwrap())
        .bind(payload)
        .bind(sent)
        .bind(NOW as i64)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn a_failed_result_never_completes_its_task() {
    let env = delivery_env(
        ProcessOutcome::Failed,
        ReportSource::Pushed { changed: true },
    )
    .await;
    assert_eq!(complete(&env).await, Settled::NotDeliverable);
    check_held(&env, "process_outcome_not_success").await;
    // A redriven run asks again: the same refusal, nothing written or sent.
    assert_eq!(complete(&env).await, Settled::NotDeliverable);
    check_held(&env, "process_outcome_not_success").await;
    // The supervisor can still send it back for rework.
    assert_eq!(send_back(&env, "policy").await, Settled::Returned);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_unsourced_result_never_completes_its_task() {
    let env = delivery_env(ProcessOutcome::Success, ReportSource::Unpushed).await;
    assert!(env.report.source_receipt_ids.is_empty());
    assert_eq!(complete(&env).await, Settled::NotDeliverable);
    check_held(&env, "no_source_receipt").await;
}

/// P54: a result that changed nothing has no source to receipt, so the guard
/// lets it complete its task; its custody is the task branch at the lease.
#[tokio::test]
async fn a_result_that_changed_nothing_is_deliverable_without_a_source_receipt() {
    let (f, _, mut report) = Box::pin(prepare_with_policy_checks(
        true,
        true,
        None,
        false,
        Some(default_policy("not_required")),
        true,
    ))
    .await;
    report.outcome = ProcessOutcome::Success;
    report.conclusion = Label::new(
        "Outcome: done; Changes: none; Copied: none; Codex exit 0; Result: nothing to change",
    )
    .unwrap();
    let env = Box::pin(finish_auto_env(
        f,
        report,
        axum::http::StatusCode::OK,
        ReportSource::Unpushed,
    ))
    .await;
    assert!(env.report.source_receipt_ids.is_empty());
    let settled = complete(&env).await;
    assert_ne!(settled, Settled::NotDeliverable);
    assert!(
        delivery_decision(&env)
            .await
            .is_none_or(|d| d.1.as_deref() != Some(NOT_DELIVERABLE)),
        "{settled:?}"
    );
}

#[tokio::test]
async fn a_dangling_receipt_claim_holds_the_successful_result_ready() {
    let receipt = Uuid::new_v4();
    let env = delivery_env(
        ProcessOutcome::Success,
        ReportSource::UnverifiedReceipt(receipt),
    )
    .await;
    assert_eq!(env.report.source_receipt_ids, [receipt]);
    assert_eq!(complete(&env).await, Settled::Pending);
    check_held(&env, "source_not_retained").await;
    let reason = result_facts::work_reasons(&env)
        .await
        .into_iter()
        .find(|reason| reason["code"] == "result_ready")
        .expect("visible completion hold");
    assert_eq!(reason["missing_evidence"], json!(["retained_source"]));
    retained_checkpoint_at(&env.f, &env.report, receipt, &env.checkpoint).await;
    assert_eq!(complete(&env).await, Settled::Completed);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn retention_cannot_complete_a_result_until_effects_and_delivery_are_proven() {
    let (f, _, report) = Box::pin(prepare_with_policy_checks(
        true,
        true,
        Some(read_only_profile()),
        false,
        Some(default_policy("required")),
        true,
    ))
    .await;
    let env = Box::pin(finish_auto_env(
        f,
        report,
        axum::http::StatusCode::OK,
        ReportSource::Pushed { changed: true },
    ))
    .await;
    assert_eq!(complete(&env).await, Settled::Pending);
    check_held(&env, "effects_unknown").await;
    super::super::replacement::seed_agent_binding(&env, &read_only_profile()).await;
    assert_eq!(complete(&env).await, Settled::Pending);
    check_held(&env, "delivery_evidence_missing").await;
    record_merge(&env).await;
    assert_eq!(complete(&env).await, Settled::Completed);
    let mut db = env.f.db.pool().await.acquire().await.unwrap();
    let shown = aq_profiled_state::replacement_sql::inspect(
        &mut db,
        env.report.binding.attempt_id,
        NOW + 1,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(shown["retention"]["kind"], "retained", "{shown}");
    assert_eq!(shown["effects"]["kind"], "quiescent", "{shown}");
    assert_eq!(shown["replacement"]["released"], true, "{shown}");
    assert!(
        !shown["replacement"]["blockers"]
            .as_array()
            .unwrap()
            .contains(&json!("claim_release_unknown"))
    );
}

#[tokio::test]
async fn the_incident_result_is_refused_after_recovery_without_a_send() {
    // f02c5ec3 reported failure and pushed the unchanged launch base.
    // A previous run had already prepared a completion before recovery.
    let env = delivery_env(
        ProcessOutcome::Failed,
        ReportSource::Pushed { changed: false },
    )
    .await;
    assert!(env.report.source_receipt_ids.is_empty());
    left_by_an_earlier_run(&env, "prepared", 0).await;
    assert_eq!(complete(&env).await, Settled::NotDeliverable);
    check_held(&env, "process_outcome_not_success").await;
    assert_eq!(complete(&env).await, Settled::NotDeliverable);
    check_held(&env, "process_outcome_not_success").await;
}

#[tokio::test]
async fn a_possibly_sent_completion_of_a_failed_result_is_not_replayed() {
    let env = delivery_env(
        ProcessOutcome::Failed,
        ReportSource::Pushed { changed: true },
    )
    .await;
    left_by_an_earlier_run(&env, "possible", 1).await;
    assert_eq!(complete(&env).await, Settled::NotDeliverable);
    check_held(&env, "process_outcome_not_success").await;
    assert!(env.recovery.lookups.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_successful_sourced_result_still_completes_its_task() {
    let env = delivery_env(
        ProcessOutcome::Success,
        ReportSource::Pushed { changed: true },
    )
    .await;
    assert!(
        env.report.source_receipt_ids.is_empty(),
        "the push is the receipt"
    );
    record_merge(&env).await;
    assert_eq!(complete(&env).await, Settled::Completed);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    check_graph_completion(&env);
    assert_eq!(
        settlement_row(&env.f, env.report.report_id).await.0,
        "confirmed"
    );
    assert!(!env.holds_task().await, "the receipt releases the claim");
    assert_eq!(delivery_decision(&env).await, None);
    let mut db = env.f.db.pool().await.acquire().await.unwrap();
    let audit = undeliverable_completions(&mut db).await.unwrap();
    assert!(audit.iter().all(|c| c.report_id != env.report.report_id));
}

#[tokio::test]
async fn the_audit_lists_a_task_completed_from_a_failed_unsourced_result() {
    let env = delivery_env(ProcessOutcome::Failed, ReportSource::Unpushed).await;
    // What a completion before the guard left: confirmed, with a receipt.
    left_by_an_earlier_run(&env, "possible", 1).await;
    let pool = env.f.db.pool().await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('aq.settlement_owner','aq.settlement-owner.auto.1',true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_auto_settlements SET disposition='confirmed',receipt='{}'::jsonb WHERE report_id=$1")
        .bind(env.report.report_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut db = pool.acquire().await.unwrap();
    let audit = undeliverable_completions(&mut db).await.unwrap();
    let found = audit
        .iter()
        .find(|c| c.report_id == env.report.report_id)
        .expect("listed");
    assert_eq!(found.task_id, env.f.selection.lineage.task_id);
    assert_eq!(found.attempt_id, env.report.binding.attempt_id);
    assert_eq!(found.process_outcome.as_deref(), Some("failed"));
    assert_eq!(
        (found.source_receipts, found.pushed_head.as_deref()),
        (0, None)
    );
    assert_eq!(found.decided_by.as_deref(), Some("playbook"));
    // Read-only: the completed task is not reopened, and a replay says so.
    assert_eq!(complete(&env).await, Settled::Completed);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
}

async fn completed_before_guard(env: &AutoEnv) {
    left_by_an_earlier_run(env, "possible", 1).await;
    let mut tx = env.f.db.pool().await.begin().await.unwrap();
    aq_profiled_state::graph_completion::fence_transaction(&mut tx, "aq.settlement-owner.auto.1")
        .await
        .unwrap();
    let lineage = &env.f.selection.lineage;
    aq_profiled_state::graph_completion::confirm(
        &mut tx,
        env.report.report_id,
        env.report.binding.attempt_id,
        NOW as i64,
        json!({"task_id":lineage.task_id, "workspace_id":lineage.workspace_id,
            "version":env.expected_version + 1, "content_revision":2}),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    env.recovery.set_task(|node| {
        node["task_state"] = json!("completed");
        node["version"] = json!(env.expected_version + 1);
        node["content_revision"] = json!(2);
    });
    env.recovery.cas.store(true, Ordering::SeqCst);
}

async fn reopen(env: &AutoEnv, operation: Uuid, report: Uuid) -> Value {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let lineage = &env.f.selection.lineage;
    let version = (env.expected_version + 1).to_string();
    let action = json!({"operation_id":operation,"kind":"task.reopen",
        "subject":{"type":"task","id":lineage.task_id,"revision":version},
        "expected_versions":{"task":version},
        "reason":"Recover the completed result whose source was never imported",
        "payload":{"operation_id":operation,"project_id":lineage.project_id,
            "expected_version":version,"unretained_result_id":report}});
    let response = aq_server::build_admin_router(env.f.state.clone())
        .oneshot(
            axum::http::Request::post("/api/v1/actions")
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(action.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

#[cfg(feature = "supervisor_full_access")]
async fn reopen_as_supervisor(env: &AutoEnv, operation: Uuid) -> Value {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let pool = env.f.db.pool().await;
    let conversation: Uuid =
        sqlx::query_scalar("SELECT conversation_id FROM global_supervisor_conversation")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("UPDATE supervisor_controls SET enabled=true,approved_by=$2,profile='{}' WHERE conversation_id=$1")
        .bind(conversation).bind(env.f.actor).execute(&pool).await.unwrap();
    let instance = Uuid::new_v4();
    sqlx::query("INSERT INTO supervisor_sessions(conversation_id,instance_id,phase,harness,provider,model,reasoning,cli_session_id,started_at_ms,heartbeat_at_ms)
                 VALUES($1,$2,'running','claude','anthropic','fixture','default','fixture',$3,$3)")
        .bind(conversation).bind(instance).bind(NOW as i64).execute(&pool).await.unwrap();
    let token = aq_supervisor_control::session::issue_credential(
        &pool,
        conversation,
        instance,
        60_000,
        NOW,
    )
    .await
    .map_err(|error| error.1)
    .unwrap();
    let lineage = &env.f.selection.lineage;
    let body = json!({"operation_id":operation,
        "reason":"Recover the completed result whose source was never imported",
        "params":{"project_id":lineage.project_id,"task_id":lineage.task_id,
            "expected_version":(env.expected_version + 1).to_string(),
            "unretained_result_id":env.report.report_id}});
    let state = env.f.state.clone();
    let app = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state),
    );
    let response = app
        .oneshot(
            axum::http::Request::post("/api/v1/commands/task.reopen")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

#[tokio::test]
async fn reopening_an_unretained_completion_is_versioned_idempotent_and_audited() {
    let env = delivery_env(
        ProcessOutcome::Success,
        ReportSource::UnverifiedReceipt(Uuid::new_v4()),
    )
    .await;
    completed_before_guard(&env).await;
    let pool = env.f.db.pool().await;
    let audit = undeliverable_completions(&mut pool.acquire().await.unwrap())
        .await
        .unwrap();
    assert!(
        audit
            .iter()
            .any(|row| row.report_id == env.report.report_id)
    );
    let wrong = reopen(&env, Uuid::new_v4(), Uuid::new_v4()).await;
    assert_eq!(
        wrong["data"]["reason"], "unretained_completion_not_found",
        "{wrong}"
    );
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);

    let operation = Uuid::new_v4();
    #[cfg(feature = "supervisor_full_access")]
    let observed = reopen_as_supervisor(&env, operation).await;
    #[cfg(not(feature = "supervisor_full_access"))]
    let observed = reopen(&env, operation, env.report.report_id).await;
    assert_eq!(observed["data"]["disposition"], "confirmed", "{observed}");
    let replay = reopen(&env, operation, env.report.report_id).await;
    assert_eq!(replay["data"]["disposition"], "confirmed", "{replay}");
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    let retained = env.bodies.lock().unwrap()[0].clone();
    assert_eq!(retained["operations"][0]["patch"]["task_state"], "active");
    let fresh: (Uuid, String, String, String) = sqlx::query_as(
        "SELECT operation_id,hold_code,actor,reason FROM task_fresh_starts WHERE attempt_id=$1",
    )
    .bind(env.report.binding.attempt_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(fresh.0, operation);
    assert_eq!(fresh.1, "unretained_completion");
    assert_eq!(fresh.2, env.f.actor.to_string());
    assert_eq!(fresh.3, retained["reason"].as_str().unwrap());
    assert_eq!(
        settlement_row(&env.f, env.report.report_id).await.0,
        "confirmed"
    );
    let assessment = aq_server::profiled_execution::replacement::assess_task(
        &env.f.state,
        env.f.selection.lineage.task_id,
        NOW + 1,
    )
    .await
    .unwrap();
    assert!(matches!(
        assessment,
        aq_profiled_state::replacement::Assessment::Fresh
    ));
}

#[tokio::test]
async fn reopening_refuses_a_completion_with_server_retained_source() {
    let env = delivery_env(
        ProcessOutcome::Success,
        ReportSource::Pushed { changed: true },
    )
    .await;
    completed_before_guard(&env).await;
    let observed = reopen(&env, Uuid::new_v4(), env.report.report_id).await;
    assert_eq!(
        observed["data"]["reason"], "result_source_already_retained",
        "{observed}"
    );
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_completed_merge_backfills_pending_retention_without_inventing_an_import() {
    let unknown = Uuid::new_v4();
    let env = delivery_env(
        ProcessOutcome::Success,
        ReportSource::UnverifiedReceipt(unknown),
    )
    .await;
    completed_before_guard(&env).await;
    record_merge(&env).await;
    let pool = env.f.db.pool().await;
    let attempt = env.report.binding.attempt_id;
    let mut cursor = None;
    aq_server::profiled_execution::expiry::check_completed_facts(&env.f.state, &mut cursor)
        .await
        .unwrap();
    assert_eq!(cursor, Some(env.report.report_id));
    let mut db = pool.acquire().await.unwrap();
    let shown = aq_profiled_state::replacement_sql::inspect(&mut db, attempt, NOW + 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        shown["retention"]["receipt"]["id"],
        format!("aq.delivery-merge/{}", env.report.report_id)
    );
    assert_eq!(shown["effects"]["kind"], "quiescent");
    assert_eq!(shown["replacement"]["released"], true);
    let transfer_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM source_transfers WHERE import_operation_id=$1)",
    )
    .bind(unknown)
    .fetch_one(&mut *db)
    .await
    .unwrap();
    assert!(!transfer_exists);
    let refused = reopen(&env, Uuid::new_v4(), env.report.report_id).await;
    assert_eq!(
        refused["data"]["reason"], "result_source_already_retained",
        "{refused}"
    );
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
}
