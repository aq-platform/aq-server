//! A real server-side launch lapse followed by a successful unchanged report.
use super::*;
use crate::common::profiled::{NOW, fixture, fixture_on};
use aq_delivery::{commands::SocketGit, git_grant::recover_unchanged};
use aq_server::profiled_execution::closure::settlement::{ClosureSettlement, settle_and_release};
use std::sync::atomic::Ordering;

async fn successor() -> (Fixture, TaskRef, ResultReport, Uuid) {
    let (mut first, _, mut before) = Box::pin(super::super::prepare_before_start(
        fixture().await,
        true,
        None,
        false,
        None,
        true,
        None,
    ))
    .await;
    let prior = before.binding.attempt_id;
    let original = task_ref(&mut first, &mut before).await;
    let operation =
        super::super::auto_settlement56::blocked_unchanged::link_base(&first, &before, &original)
            .await;
    first.time.store((NOW + 2_000) as i64, Ordering::SeqCst);
    assert_eq!(
        settle_and_release(&first.state, prior, None).await.unwrap(),
        ClosureSettlement::Released
    );
    let mut next = Box::pin(fixture_on(
        first.db.clone(),
        Some((first.actor, first.selection.lineage.clone())),
    ))
    .await;
    next.profiled.source = first.profiled.source.clone();
    let offer = &mut next.profiled.offer;
    offer.binding.assignment_generation = 2;
    offer.manifest.bindings.assignment_generation = 2;
    for session in [
        &mut offer.binding.session,
        &mut offer.manifest.bindings.session,
    ] {
        let aq_session_protocol::SessionIdentity::Remote {
            assignment_generation,
            ..
        } = session
        else {
            unreachable!()
        };
        *assignment_generation = 2;
    }
    let (mut f, _, mut report) = Box::pin(super::super::prepare_on(
        next, true, true, None, false, None, true,
    ))
    .await;
    let served = task_ref(&mut f, &mut report).await;
    *served.at.lock().unwrap() = Some(f.profiled.source.base.hex.clone());
    sqlx::query(
        "INSERT INTO profiled_launch_source_exports(attempt_id,operation_id) VALUES($1,$2)",
    )
    .bind(report.binding.attempt_id)
    .bind(operation)
    .execute(&f.db.pool().await)
    .await
    .unwrap();
    report.conclusion = aq_admission::Label::new(
        "Outcome: done; Changes: none; Copied: none; Antigravity exit 0; Result: verified",
    )
    .unwrap();
    (f, served, report, prior)
}

#[tokio::test]
async fn successful_unchanged_push_after_lapse_confirms_only_the_original_base() {
    let (f, served, report, _) = Box::pin(successor()).await;
    let base = f.profiled.source.base.hex.clone();
    let at = Pushed::At(PushedRef {
        reference: served.task_ref.clone(),
        head: base.clone(),
    });
    let auth = context(&f).await;
    let pool = f.db.pool().await;
    // A successful, proven predecessor release does not change the restrictions
    // on the new result. In particular a refused copy-back has no evidence.
    let mut refused = report.clone();
    refused.conclusion =
        aq_admission::Label::new("Changes: none (copy-back refused); failed").unwrap();
    let mut failed = report.clone();
    failed.outcome = aq_admission::transport::ProcessOutcome::Failed;
    for rejected in [refused, failed] {
        let git = SocketGit::new(served.dir().join("git.sock"));
        aq_delivery::git_grant::confirm_headers(
            &pool,
            &git,
            f.node.node_id,
            &rejected,
            &headers(&at),
        )
        .await
        .unwrap();
        assert!(
            aq_delivery::git_grant::pushed_of(&pool, report.report_id)
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(*served.calls.lock().unwrap(), 0);
    results::record_pushed(&f.state, &auth, &report, &headers(&at))
        .await
        .unwrap();
    let bound = aq_delivery::git_grant::pushed_of(&pool, report.report_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bound.head, base);
    assert_eq!(*served.calls.lock().unwrap(), 1);
}

#[tokio::test]
async fn redispatch_after_lapse_needs_intact_release_and_no_prior_work() {
    let (f, served, report, prior) = Box::pin(successor()).await;
    let auth = context(&f).await;
    let pool = f.db.pool().await;
    results::record(&f.state, &auth, &report).await.unwrap();
    let git = SocketGit::new(served.dir().join("git.sock"));

    // Alter one fact at a time in a rolled-back synthetic ledger. A valid
    // current branch cannot compensate for any missing prior proof.
    for invalidate in [
        "UPDATE delivery_git_grants SET lease=base WHERE attempt_id=$1",
        "UPDATE delivery_git_grants SET update_from_main=true WHERE attempt_id=$1",
        "UPDATE profiled_authority_hot SET state=jsonb_set(state,'{stop,kind}','\"stopped\"') WHERE attempt_id=$1",
        "UPDATE profiled_authority_hot SET state=jsonb_set(state,'{revoked}','false') WHERE attempt_id=$1",
        "UPDATE profiled_replacement_releases SET stop_receipt_digest=repeat('0',64) WHERE attempt_id=$1",
        "UPDATE profiled_replacement_releases SET retained_source_receipt_digest=repeat('1',64) WHERE attempt_id=$1",
        "UPDATE profiled_replacement_releases SET effect_reconciliation_receipt_digest=repeat('2',64) WHERE attempt_id=$1",
        "INSERT INTO agent_graph_operations(operation_id,attempt_id,node_id,request,payload_digest,mapped,policy,status,phase,created_at_ms,retained_bytes)
         SELECT gen_random_uuid(),attempt_id,node_id,'{}',repeat('1',64),'{}','{}','{}','confirmed',1,1 FROM execution_attempts WHERE attempt_id=$1",
        "UPDATE profiled_authority_hot SET state=jsonb_set(state,'{revoked}','true') WHERE attempt_id<>$1",
        "UPDATE profiled_started_receipts SET attempt_id=$1 WHERE attempt_id<>$1",
        "UPDATE delivery_git_grants SET task_ref=task_ref||'-different' WHERE attempt_id=$1",
        "UPDATE delivery_git_grants SET base=repeat('6',40) WHERE attempt_id=$1",
        "DELETE FROM profiled_replacement_releases WHERE attempt_id=$1",
        "DELETE FROM profiled_launch_source_exports WHERE attempt_id=$1",
        "UPDATE profiled_launches SET launch_binding=jsonb_set(launch_binding,'{assignment_generation}','3') WHERE attempt_id=$1",
        "INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head) SELECT gen_random_uuid(),attempt_id,task_ref,base FROM delivery_git_grants WHERE attempt_id=$1",
    ] {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query(invalidate)
                .bind(prior)
                .execute(&mut *tx)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        assert!(
            !recover_unchanged(&mut tx, &git, &report).await.unwrap(),
            "{invalidate}"
        );
        tx.rollback().await.unwrap();
    }
    assert_eq!(*served.calls.lock().unwrap(), 0);
    let mut tx = pool.begin().await.unwrap();
    *served.at.lock().unwrap() = Some("4".repeat(40));
    assert!(recover_unchanged(&mut tx, &git, &report).await.is_err());
    *served.at.lock().unwrap() = Some(f.profiled.source.base.hex.clone());
    assert!(recover_unchanged(&mut tx, &git, &report).await.unwrap());
    assert!(!recover_unchanged(&mut tx, &git, &report).await.unwrap());
    // The savepoint must retain these locks for the caller's transaction.
    for table in [
        "execution_attempts",
        "profiled_replacement_releases",
        "profiled_authority_hot",
        "profiled_launch_source_exports",
        "delivery_git_grants",
    ] {
        let locked = sqlx::query(&format!(
            "SELECT 1 FROM {table} WHERE attempt_id=$1 FOR UPDATE NOWAIT"
        ))
        .bind(prior)
        .fetch_one(&pool)
        .await
        .unwrap_err();
        assert_eq!(
            locked.as_database_error().unwrap().code().as_deref(),
            Some("55P03"),
            "{table}"
        );
    }
    tx.commit().await.unwrap();
    check_missing_head_redispatch(&f, &report, Some(prior)).await;
}

#[tokio::test]
async fn owner_redispatch_rechecks_git_and_repairs_a_held_result_once() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let (f, served, report, _) = Box::pin(successor()).await;
    let auth = context(&f).await;
    let receipt = results::record(&f.state, &auth, &report).await.unwrap();
    let id = report.report_id;
    let pool = f.db.pool().await;
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms)
                 VALUES($1,$2,'held','policy',1)",
    )
    .bind(id)
    .bind(f.selection.lineage.task_id)
    .execute(&pool)
    .await
    .unwrap();
    observe_missing_head(&f, id).await;
    let app = aq_server::build_admin_router(f.state.clone());
    let params = json!({
        "project_id": f.selection.lineage.project_id, "repository_id": f.profiled.source.repository_id,
        "report_id": id, "revision": receipt.report_digest.as_str(), "operation_id": Uuid::new_v4()
    });
    let redispatch = async || {
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/commands/result.publication.redispatch")
                    .header("x-aq-dev-email", "owner@localhost")
                    .header("x-aq-request", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"params":params}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 262144).await.unwrap()).unwrap();
        (status, body)
    };
    *served.at.lock().unwrap() = Some("4".repeat(40));
    assert!(!redispatch().await.0.is_success());
    assert!(
        aq_delivery::git_grant::pushed_of(&pool, id)
            .await
            .unwrap()
            .is_none()
    );
    *served.at.lock().unwrap() = Some(f.profiled.source.base.hex.clone());
    let (status, queued) = redispatch().await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    assert_eq!(queued["state"], "queued");
    assert_eq!(queued["hold_cleared"], true);
    assert_eq!(redispatch().await, (status, queued));
    assert_eq!(*served.calls.lock().unwrap(), 2);
    assert_eq!(record_count(&pool, id).await, 1);
}
