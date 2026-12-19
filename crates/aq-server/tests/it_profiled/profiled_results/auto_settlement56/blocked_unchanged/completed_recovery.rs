//! Task 796aa6a6: a stopped no-change attempt whose newest receipt recovery
//! completed (no refusal) never gets a source receipt, because nothing was
//! pushed. `attempt.source_handoff.dispose no_changes` settles it when AQ Git
//! shows the task ref at the prepared head; every other case stays typed.
use super::*;
use aq_server::profiled_execution::disposition::source_handoff::{
    Disposition, Request, dispose, show,
};

struct Setup {
    f: Fixture,
    report: ResultReport,
    peer: TaskRef,
    pool: sqlx::PgPool,
    attempt: Uuid,
    project: Uuid,
    recovery: Uuid,
    actor: aq_server::store::User,
}

/// An unchanged report with quiescent effects, released compute, source still
/// pending and a completed `already_complete` recovery whose handoff was delivered.
async fn setup() -> Setup {
    let (f, report, peer) = Box::pin(blocked(BLOCKED)).await;
    let pool = f.db.pool().await;
    let attempt = report.binding.attempt_id;
    let project = f.selection.lineage.project_id;
    let actor = f.state.store.find_user(f.actor).await.unwrap().unwrap();
    let facts = settlement::record_replacement_facts(&f.state, report.report_id)
        .await
        .unwrap();
    assert!(
        !facts.source_retained && facts.effects_quiescent,
        "{facts:?}"
    );
    sqlx::query("DELETE FROM delivery_decisions WHERE result_id=$1")
        .bind(report.report_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO execution_attempt_slots(attempt_id,node_id,slot) VALUES($1,$2,1) ON CONFLICT DO NOTHING")
        .bind(attempt).bind(f.node.node_id).execute(&pool).await.unwrap();
    let recovery = Uuid::new_v4();
    let target = serde_json::json!({
        "node_id": f.node.node_id, "slot": 1, "machine_id": "fixture",
        "boot_id": f.node.boot_id, "expected_attempt_id": attempt,
        "expected_generation": report.binding.assignment_generation,
    });
    let completed = serde_json::json!({"ok":true,"phase":"receipt_recovery","details":{
        "status":"already_complete","refusal":null,
        "replayed":{"stopped":false,"result":false,"outbox_kinds":[]},
        "release":{"state":"released","at_ms":null},
        "handoff":{"state":"delivered","report_id":report.report_id},
        "inventory_contract":"receipt-inventory-v2"}});
    sqlx::query("INSERT INTO worker_receipt_recoveries(operation_id,actor_id,project_id,node_id,target,reason,
            requested_at_ms,expires_at_ms,receiver_boot_id,dispatched_at_ms,received_at_ms,result)
        VALUES($1,$2,$3,$4,$5,'replay sealed receipts',1,2,$6,1,2,$7)")
        .bind(recovery).bind(f.actor).bind(project).bind(f.node.node_id).bind(&target)
        .bind(f.node.boot_id).bind(&completed).execute(&pool).await.unwrap();
    sqlx::query("UPDATE execution_attempt_compute SET released=true WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&pool)
        .await
        .unwrap();
    // AQ Git holds the task ref at the grant's prepared head (its base).
    *peer.at.lock().unwrap() = Some(f.profiled.source.base.hex.clone());
    Setup {
        f,
        report,
        peer,
        pool,
        attempt,
        project,
        recovery,
        actor,
    }
}

fn request(s: &Setup) -> Request {
    Request {
        operation_id: Uuid::new_v4(),
        recovery_operation_id: s.recovery,
        report_id: s.report.report_id,
        disposition: Disposition::NoChanges,
        git_head: None,
        reason: "no-change attempt; task ref is at the prepared head".into(),
    }
}

async fn holds_and_retention(s: &Setup) -> (bool, String) {
    sqlx::query_as(
        "SELECT a.holds_task,h.state#>>'{retention,kind}'
         FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) WHERE attempt_id=$1",
    )
    .bind(s.attempt)
    .fetch_one(&s.pool)
    .await
    .unwrap()
}

/// A refusal leaves no disposition and the source pending, with the claim held.
async fn refused_with(s: &Setup, blocker: &str) {
    let view = show(&s.f.state, s.project, s.attempt).await.unwrap();
    assert!(
        view["blockers"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(blocker)),
        "{blocker}: {view}"
    );
    assert_eq!(view["eligible"]["no_changes"], false, "{view}");
    assert_eq!(view["eligible"]["retained_source"], false, "{view}");
    let error = dispose(&s.f.state, &s.actor, s.project, s.attempt, &request(s))
        .await
        .unwrap_err();
    assert!(
        matches!(error, aq_server::error::AppError::Conflict(_)),
        "{blocker}: {error:?}"
    );
    let (holds, retention) = holds_and_retention(s).await;
    assert!(holds, "{blocker}");
    assert_ne!(retention, "retained", "{blocker}");
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM source_handoff_dispositions WHERE attempt_id=$1")
            .bind(s.attempt)
            .fetch_one(&s.pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0, "{blocker}");
}

#[tokio::test]
async fn a_completed_no_change_recovery_settles_source_custody_without_abandonment() {
    let s = setup().await;
    let before = show(&s.f.state, s.project, s.attempt).await.unwrap();
    assert_eq!(before["recovery"]["status"], "completed", "{before}");
    assert_eq!(before["recovery"]["worker_status"], "already_complete");
    assert!(before["recovery"]["refusal"].is_null());
    assert_eq!(before["blockers"], serde_json::json!([]), "{before}");
    assert_eq!(
        before["git"]["task_ref_head"],
        before["git"]["prepared_head"]
    );
    assert_eq!(before["eligible"]["no_changes"], true, "{before}");
    // A completed recovery never admits a retained_source disposition.
    assert_eq!(before["eligible"]["retained_source"], false);
    let mut bad = request(&s);
    bad.disposition = Disposition::RetainedSource;
    bad.git_head = Some(s.f.profiled.source.base.hex.clone());
    assert!(
        dispose(&s.f.state, &s.actor, s.project, s.attempt, &bad)
            .await
            .is_err()
    );

    let request = request(&s);
    let done = dispose(&s.f.state, &s.actor, s.project, s.attempt, &request)
        .await
        .unwrap();
    assert_eq!(done["disposition"]["disposition"], "no_changes", "{done}");
    assert_eq!(
        done["disposition"]["recovery_operation_id"],
        serde_json::json!(s.recovery)
    );
    // Custody is reconciled; the result-bearing predecessor still needs retry
    // authority from the ordinary replacement owner.
    assert_eq!(done["release"]["state"], "held", "{done}");
    assert_eq!(
        done["release"]["blocker"],
        "replacement_result_retry_required"
    );
    assert_eq!(holds_and_retention(&s).await, (true, "retained".into()));
    sqlx::query("INSERT INTO task_limit_overrides(operation_id,task_id,attempt_id,hold_code,reason,actor,recorded_at_ms)
        VALUES($1,$2,$3,'replacement_result_retry_required','retry after source disposition','owner',$4)")
        .bind(Uuid::new_v4()).bind(s.f.selection.lineage.task_id).bind(s.attempt).bind(NOW as i64)
        .execute(&s.pool).await.unwrap();
    let done = dispose(&s.f.state, &s.actor, s.project, s.attempt, &request)
        .await
        .unwrap();
    assert_eq!(done["release"]["state"], "released", "{done}");
    let (holds, receipt_id): (bool, String) = sqlx::query_as(
        "SELECT a.holds_task,h.state#>>'{retention,receipt,id}'
         FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) WHERE attempt_id=$1",
    )
    .bind(s.attempt)
    .fetch_one(&s.pool)
    .await
    .unwrap();
    assert!(!holds);
    assert_eq!(
        receipt_id,
        format!("aq.source-handoff-disposition/{}", request.operation_id)
    );
    // Not abandoned: the report stays the head and its result is kept.
    let (abandoned, head, reports): (i64, Uuid, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM profiled_stopped_dispositions WHERE attempt_id=$1),
                (SELECT report_id FROM profiled_result_heads WHERE attempt_id=$1),
                (SELECT count(*) FROM profiled_result_reports WHERE attempt_id=$1)",
    )
    .bind(s.attempt)
    .fetch_one(&s.pool)
    .await
    .unwrap();
    assert_eq!((abandoned, head, reports), (0, s.report.report_id, 1));
    let after = show(&s.f.state, s.project, s.attempt).await.unwrap();
    assert_eq!(after["disposition"], done["disposition"]);
    assert_eq!(after["holds_task"], false);
}

#[tokio::test]
async fn a_completed_recovery_is_refused_when_the_task_ref_moved_or_is_missing() {
    let s = setup().await;
    *s.peer.at.lock().unwrap() = Some("f".repeat(40));
    refused_with(&s, "task_ref_not_at_prepared_head").await;
    *s.peer.at.lock().unwrap() = None;
    refused_with(&s, "task_ref_not_at_prepared_head").await;
}

#[tokio::test]
async fn a_completed_recovery_is_refused_while_effects_are_live() {
    let s = setup().await;
    sqlx::query(
        "UPDATE profiled_authority_hot SET state=jsonb_set(state,'{effects}','{\"kind\":\"pending\",\"count\":1}')
         WHERE attempt_id=$1",
    )
    .bind(s.attempt)
    .execute(&s.pool)
    .await
    .unwrap();
    // The ledger cannot be re-proven quiescent during the command.
    sqlx::query("UPDATE agent_launch_bindings SET profile='{}'::jsonb WHERE attempt_id=$1")
        .bind(s.attempt)
        .execute(&s.pool)
        .await
        .unwrap();
    refused_with(&s, "effects_not_quiescent").await;
}

#[tokio::test]
async fn a_completed_recovery_is_refused_while_compute_is_held() {
    let s = setup().await;
    sqlx::query("UPDATE execution_attempt_compute SET released=false WHERE attempt_id=$1")
        .bind(s.attempt)
        .execute(&s.pool)
        .await
        .unwrap();
    refused_with(&s, "compute_held").await;
}

#[tokio::test]
async fn a_missing_pending_or_unfinished_recovery_is_refused() {
    let s = setup().await;
    // Still awaiting the receiver: not a completed recovery.
    sqlx::query(
        "UPDATE worker_receipt_recoveries SET result=NULL,received_at_ms=NULL WHERE operation_id=$1",
    )
    .bind(s.recovery)
    .execute(&s.pool)
    .await
    .unwrap();
    refused_with(&s, "no_eligible_recovery").await;
    // A completed recovery whose worker reported something still missing.
    sqlx::query(
        "UPDATE worker_receipt_recoveries SET received_at_ms=2,
            result='{\"ok\":true,\"details\":{\"status\":\"missing\",\"refusal\":null}}'::jsonb
         WHERE operation_id=$1",
    )
    .bind(s.recovery)
    .execute(&s.pool)
    .await
    .unwrap();
    refused_with(&s, "no_eligible_recovery").await;
    sqlx::query("DELETE FROM worker_receipt_recoveries WHERE operation_id=$1")
        .bind(s.recovery)
        .execute(&s.pool)
        .await
        .unwrap();
    refused_with(&s, "no_eligible_recovery").await;
}
