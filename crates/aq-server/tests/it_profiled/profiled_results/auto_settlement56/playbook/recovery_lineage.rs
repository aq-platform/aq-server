//! Task 0890c907-cb15-4970-91bc-20261210e151: an owner or supervisor
//! `task.retry` authorizes the lineage it starts. Delivery's automatic
//! recovery of a failed check (`work.return`, then a replacement without an
//! action of its own) carries that authorization, so the recovery's result is
//! not held as `actorless_lineage`. Legacy rework without any authorization
//! still is; recorded automatic policy retries also authorize a launch.
use super::*;
use aq_delivery::result_guard::ACTORLESS_LINEAGE;

/// Copy the fixture's launched attempt as an earlier launch of the same task.
pub(super) async fn earlier_launch(
    tx: &mut sqlx::PgConnection,
    attempt: Uuid,
    prior: Uuid,
    before: i64,
) {
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,kind,state,holds_task)
        SELECT $2,task_id,node_id,$3,$4,kind,state,false FROM execution_attempts WHERE attempt_id=$1")
        .bind(attempt).bind(prior).bind(Uuid::new_v4()).bind(Uuid::new_v4())
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO profiled_launches
        SELECT (jsonb_populate_record(NULL::profiled_launches,to_jsonb(l)||
            jsonb_build_object('attempt_id',$2::uuid,'offer_expires_at_ms',l.offer_expires_at_ms-$3))).*
        FROM profiled_launches l WHERE l.attempt_id=$1")
        .bind(attempt).bind(prior).bind(before).execute(&mut *tx).await.unwrap();
}

/// The settlement row delivery's `work.return` leaves on a result it sent
/// back for rework, here after a failed CI check.
async fn returned_for_checks(tx: &mut sqlx::PgConnection, attempt: Uuid) {
    let evidence = json!({"policy_actor": "aq.settlement.default-policy@1", "decided_by": "playbook",
        "decision": "work.return", "reason": "checks_failed"});
    sqlx::query("INSERT INTO profiled_auto_settlements(report_id,attempt_id,policy_actor,disposition,reason,evidence,created_at_ms,updated_at_ms)
        VALUES($1,$2,'aq.settlement.default-policy@1','rework_required','checks_failed',$3,1,1)")
        .bind(Uuid::new_v4()).bind(attempt).bind(evidence)
        .execute(&mut *tx).await.unwrap();
}

/// A confirmed `task.retry` whose released intent names `predecessor`.
async fn released_retry(tx: &mut sqlx::PgConnection, env: &AutoEnv, predecessor: Uuid) {
    let operation = Uuid::new_v4();
    let digest = format!("sha256:{}", "b".repeat(64));
    sqlx::query("INSERT INTO dashboard_operations(
        operation_id,principal_id,owner_id,kind,scope,request_digest,disposition,response,created_at,updated_at)
        VALUES($1,$2,$2,'task.retry','{}',$3,'confirmed',
            jsonb_build_object('operation_id',$1::text,'request_digest',$3::text,'disposition','confirmed','scope','{}'::jsonb),
            to_timestamp(1),to_timestamp(1))")
        .bind(operation).bind(env.f.actor).bind(digest).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO owner_task_retry_intents(
        operation_id,project_id,project_revision,task_id,predecessor,request,next_check_at,released_at)
        VALUES($1,$2,1,$3,$4,'{}',to_timestamp(1),to_timestamp(1))")
        .bind(operation).bind(env.f.selection.lineage.project_id)
        .bind(env.f.selection.lineage.task_id).bind(predecessor)
        .execute(&mut *tx).await.unwrap();
}

/// Launch order on the task: `released` (the attempt a retry released, or
/// the task's first attempt without one), `retried` (its replacement, whose
/// result failed a check and was returned), then the fixture's attempt, the
/// automatic recovery that finished. Answers the recovery result's hold.
async fn recovery_after_failed_check(retry: bool) -> (AutoEnv, Settled, Option<String>) {
    recovery_after_failure(retry, false, false).await
}

/// An execution failure may never reach settlement. Its B4 release is the
/// durable proof of recovery, rather than a `rework_required` result (#661).
async fn recovery_after_failure(
    retry: bool,
    execution_failure: bool,
    retained_result: bool,
) -> (AutoEnv, Settled, Option<String>) {
    let env = auto_env("not_required", axum::http::StatusCode::OK).await;
    let pool = env.f.db.pool().await;
    let (released, retried) = (Uuid::new_v4(), Uuid::new_v4());
    let attempt = env.report.binding.attempt_id;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    earlier_launch(&mut tx, attempt, released, 2).await;
    earlier_launch(&mut tx, attempt, retried, 1).await;
    if retry {
        released_retry(&mut tx, &env, released).await;
    } else {
        // The scheduler's first attempt also failed a check and was returned.
        returned_for_checks(&mut tx, released).await;
    }
    if retained_result {
        // Execution recovery may have retained a report without ever settling it.
        // Preserve that distinction: a no-result release is itself authorized
        // by current policy, while this edge must inherit earlier authorization.
        let report = Uuid::new_v4();
        // Copy writable columns only; PostgreSQL derives the phase attempt ID.
        sqlx::query(
            "INSERT INTO profiled_result_reports(
                report_id,attempt_id,node_id,operation_id,supersedes,report_bytes,
                report_digest,receipt_bytes,outcome_artifact_id,result_origin_kind,
                origin_execution_receipt_digest,origin_stopped_ack_bytes_digest)
            SELECT $3,$2,r.node_id,$4,r.supersedes,r.report_bytes,
                r.report_digest,r.receipt_bytes,r.outcome_artifact_id,r.result_origin_kind,
                r.origin_execution_receipt_digest,r.origin_stopped_ack_bytes_digest
            FROM profiled_result_reports r WHERE r.report_id=$1",
        )
        .bind(env.report.report_id)
        .bind(retried)
        .bind(report)
        .bind(Uuid::new_v4())
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("INSERT INTO profiled_result_heads(attempt_id,report_id) VALUES($1,$2)")
            .bind(retried)
            .bind(report)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    if execution_failure {
        sqlx::query("INSERT INTO profiled_replacement_releases(attempt_id,task_id,reason,
            stop_receipt_digest,retained_source_receipt_digest,effect_reconciliation_receipt_digest,
            attempts_started,recorded_at_ms)
            VALUES($1,$2,'failed_attempt_replacement',repeat('a',64),repeat('b',64),repeat('c',64),2,1)")
            .bind(retried).bind(env.f.selection.lineage.task_id)
            .execute(&mut *tx).await.unwrap();
    } else {
        returned_for_checks(&mut tx, retried).await;
    }
    tx.commit().await.unwrap();

    if execution_failure {
        // The recovery published a result, but its required CI shard failed.
        // Delivery consequently invokes work.return(checks_failed).
        sqlx::query(
            "INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,
            checks_state,checks_failed,checks_log_head,checks_log_tail,updated_at_ms)
            VALUES($1,228,'https://example.test/pr/228','open','mergeable','failed',
            '[\"tests (shard 3/6)\"]',$2,'tests (shard 3/6): failed', $3)",
        )
        .bind(env.f.selection.lineage.task_id)
        .bind(&env.checkpoint)
        .bind(NOW as i64)
        .execute(&pool)
        .await
        .unwrap();
    }
    let settled = send_back(&env, "checks_failed").await;
    let reason: Option<Option<String>> = sqlx::query_scalar(
        "SELECT reason FROM delivery_decisions WHERE result_id=$1 AND decision='held'",
    )
    .bind(env.report.report_id)
    .fetch_optional(&pool)
    .await
    .unwrap();
    (env, settled, reason.flatten())
}

#[tokio::test]
async fn a_recovery_of_a_retried_execution_failure_can_return_after_its_required_check_fails() {
    let (env, settled, reason) = recovery_after_failure(true, true, true).await;
    assert_ne!(reason.as_deref(), Some(ACTORLESS_LINEAGE));
    assert_eq!(settled, Settled::Returned);
    assert_eq!(
        settlement_row(&env.f, env.report.report_id).await.0,
        "rework_required",
        "checks_failed returns automatically without another supervisor retry"
    );
    let mut db = env.f.db.pool().await.acquire().await.unwrap();
    assert!(
        aq_playbook_domain::delivery_store::result_wait(&mut db, env.report.binding.attempt_id)
            .await
            .unwrap()
            .is_none(),
        "no owner_retry_authorized wait blocks normal budgeted replacement"
    );
}

#[tokio::test]
async fn a_recorded_no_result_recovery_can_return_without_an_owner_retry() {
    let (_, settled, reason) = recovery_after_failure(false, true, false).await;
    assert_ne!(reason.as_deref(), Some(ACTORLESS_LINEAGE));
    assert_eq!(settled, Settled::Returned);
}

#[tokio::test]
async fn an_execution_recovery_with_a_result_but_no_authorization_is_still_held_actorless() {
    let (_, settled, reason) = recovery_after_failure(false, true, true).await;
    assert_eq!(reason.as_deref(), Some(ACTORLESS_LINEAGE));
    assert_eq!(settled, Settled::Stale);
}

#[tokio::test]
async fn a_recovery_of_a_retried_attempt_that_failed_a_check_is_not_held_actorless() {
    let (env, settled, reason) = recovery_after_failed_check(true).await;
    assert_ne!(reason.as_deref(), Some(ACTORLESS_LINEAGE));
    assert_eq!(settled, Settled::Returned);
    assert_eq!(
        settlement_row(&env.f, env.report.report_id).await.0,
        "rework_required",
        "the recovery's result follows the normal return, not a hold"
    );
}

#[tokio::test]
async fn a_recovery_of_a_lineage_without_any_owner_action_is_still_held_actorless() {
    let (env, settled, reason) = recovery_after_failed_check(false).await;
    assert_eq!(reason.as_deref(), Some(ACTORLESS_LINEAGE));
    assert_eq!(settled, Settled::Stale);
    let mut db = env.f.db.pool().await.acquire().await.unwrap();
    let (held, _) =
        aq_playbook_domain::delivery_store::result_wait(&mut db, env.report.binding.attempt_id)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(held, env.report.report_id);
}
