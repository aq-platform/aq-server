use super::*;
use aq_server::{
    agent_access::questions::{self, DecisionRevision},
    execution::profiled::{Effects, Retention},
    profiled_execution::{expiry::check_checkpoint_recovery, replacement as scheduler},
};
use axum::http::StatusCode;

#[tokio::test]
async fn checkpoint_approval_survives_lost_notification_and_settles_once() {
    // Shared synthetic stopped-result fixture. No provider, browser, or
    // publication is involved. The retained commit is the unchanged base.
    let env = Box::pin(auto_env_source(
        "not_required",
        StatusCode::OK,
        ReportSetup {
            changed: false,
            keep_checks: false,
            ..ReportSetup::default()
        },
    ))
    .await;
    let pool = env.f.db.pool().await;
    let report = env.report.report_id;
    let attempt = env.report.binding.attempt_id;
    let task = env.f.selection.lineage.task_id;
    let project = env.f.selection.lineage.project_id;
    let workspace = env.f.selection.lineage.workspace_id;
    let node = env.f.node.node_id;
    let at = NOW as i64 + 1;
    env.f.time.store(at, Ordering::SeqCst);
    replacement::seed_native_offer_clock(&pool, attempt).await;

    // Seed the safe-release evidence at the checkpoint boundary. The normal
    // replacement owner would be able to release this finished predecessor.
    let mut tx = pool.begin().await.unwrap();
    let mut hot = aq_profiled_state::result_reads::lock_hot_state(&mut tx, attempt)
        .await
        .unwrap();
    hot.retention = Retention::Retained {
        receipt: artifact("synthetic-retention", b"checkpoint"),
    };
    hot.effects = Effects::Quiescent {
        receipt: artifact("synthetic-effects", b"quiescent"),
    };
    aq_profiled_state::result_reads::save_hot_state(&mut tx, attempt, &hot)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let assessment = scheduler::assess_task(&env.f.state, task, at as u64)
        .await
        .unwrap();
    let candidate = assessment
        .replacement()
        .unwrap_or_else(|| panic!("expected a releasable predecessor, got {assessment:?}"));
    assert_eq!(candidate.predecessor, attempt);
    assert!(candidate.needs_release);

    let decision = Uuid::new_v4();
    let revision: String =
        sqlx::query_scalar("SELECT report_revision FROM result_revision_pins WHERE report_id=$1")
            .bind(report)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO question_decisions
        (decision_id,attempt_id,operation_id,node_id,project_id,workspace_id,task_id,session,attempt_generation,
         question,question_digest,subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms,options)
        VALUES($1,$2,$3,$4,$5,$6,$7,$8,1,'Approve this checkpoint?','synthetic','1',1,'pending',$9,$10,$11,$12)")
        .bind(decision).bind(attempt).bind(Uuid::new_v4()).bind(node).bind(project).bind(workspace)
        .bind(task).bind(json!(env.report.binding.session)).bind(at + 60_000).bind(Uuid::new_v4()).bind(at)
        .bind(json!([
            {"option_id":"approve","label":"Approve","checkpoint_action":"approve"},
            {"option_id":"request_changes","label":"Request changes","checkpoint_action":"request_changes"}
        ]))
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO question_checkpoints VALUES($1,$2,$3,'explicit')")
        .bind(decision)
        .bind(report)
        .bind(&revision)
        .execute(&pool)
        .await
        .unwrap();
    let walkthrough = Uuid::new_v4();
    let ci = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO checkpoint_evidence_receipts
        (receipt_id,report_id,report_revision,commit_oid,kind,passed,recorded_at_ms,valid_until_ms)
        VALUES($1,$3,$4,$5,'walkthrough',true,$6,NULL),($2,$3,$4,$5,'ci',true,$6,$7)",
    )
    .bind(walkthrough)
    .bind(ci)
    .bind(report)
    .bind(&revision)
    .bind(&env.checkpoint)
    .bind(at)
    .bind(at + 60_000)
    .execute(&pool)
    .await
    .unwrap();

    let dependent = Uuid::new_v4();
    let mut downstream = env.recovery.active.lock().unwrap().clone();
    downstream["id"] = json!(dependent);
    env.recovery.downstream.lock().unwrap().push(downstream);
    assert!(env.holds_task().await);
    assert!(!env.recovery.has_receipt.load(Ordering::SeqCst));

    let mut answer = pool.begin().await.unwrap();
    let (_, recorded) = questions::answer_choice_in(
        &env.f.state,
        &mut answer,
        env.f.actor,
        DecisionRevision::new(decision, 1),
        Uuid::new_v4(),
        "approve",
    )
    .await
    .unwrap();
    assert!(recorded.is_some());
    answer.commit().await.unwrap();
    drop(recorded); // Lose the process-local notification.

    let restarted = aq_server::AppState {
        store: env
            .f
            .state
            .store
            .clone()
            .with_pool_for_testing(env.f.db.pool().await),
        ..env.f.state.clone()
    };
    assert_eq!(
        scheduler::assess_task(&restarted, task, at as u64)
            .await
            .unwrap()
            .blocked(),
        Some("checkpoint_recovery_pending")
    );
    // A candidate selected before the answer loses to the new checkpoint
    // gate even when its internal release checks would otherwise pass.
    assert!(matches!(
        scheduler::release(&restarted, task, candidate).await,
        Err(aq_server::error::AppError::Conflict(reason)) if reason == "checkpoint_recovery_pending"
    ));
    check_checkpoint_recovery(&restarted).await.unwrap();
    check_checkpoint_recovery(&restarted).await.unwrap();

    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        env.recovery.ready_reads.lock().unwrap().as_slice(),
        &[(dependent, true)]
    );
    assert!(!env.holds_task().await);
    let (disposition, dispatches, evidence): (String, i32, Value) = sqlx::query_as(
        "SELECT disposition,dispatch_count,evidence FROM profiled_auto_settlements WHERE report_id=$1",
    ).bind(report).fetch_one(&pool).await.unwrap();
    assert_eq!((disposition.as_str(), dispatches), ("confirmed", 1));
    assert_eq!(evidence["checkpoint"]["result"]["revision"], revision);
    assert_eq!(evidence["checkpoint"]["walkthrough_id"], json!(walkthrough));
    assert_eq!(evidence["checkpoint"]["ci_id"], json!(ci));
    let (evaluations, attempts, releases, continuations): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM checkpoint_evaluations WHERE decision_id=$1 AND state='settled'),
                (SELECT count(*) FROM execution_attempts WHERE task_id IN ($2,$3)),
                (SELECT count(*) FROM profiled_replacement_releases WHERE task_id=$2),
                (SELECT count(*) FROM checkpoint_continuation_requests WHERE predecessor=$4)",
    ).bind(decision).bind(task).bind(dependent).bind(attempt).fetch_one(&pool).await.unwrap();
    assert_eq!(
        (evaluations, attempts, releases, continuations),
        (1, 1, 0, 0)
    );
}
