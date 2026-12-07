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
