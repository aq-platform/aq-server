//! Real result, settlement and admission owners, synthetic launch export and AQ Git peer.
use super::super::pushed_ref::{TaskRef, headers, task_ref};
use super::*;
use aq_delivery::git_grant::{Pushed, PushedRef};
use aq_server::profiled_execution::{replacement as admission, source_exports};

const BLOCKED: &str =
    "Outcome: blocked; Changes: none; Copied: none; Codex exit 0; Result: missing input";

async fn blocked(conclusion: &str) -> (Fixture, ResultReport, TaskRef) {
    with_context(conclusion, false).await
}

pub(super) async fn with_context(
    conclusion: &str,
    snapshot: bool,
) -> (Fixture, ResultReport, TaskRef) {
    let (mut f, start, mut report) = Box::pin(prepare_with_policy_checks(
        true,
        false,
        None,
        snapshot,
        Some(default_policy("not_required")),
        !snapshot,
    ))
    .await;
    let auth = context(&f).await;
    let mut stop = common::native_started::stop_request(&start);
    stop.evidence.reason = transport::StopReason::Reconciliation;
    stopped::record(&f.state, &auth, &stop).await.unwrap();
    report.stop = stop.evidence;
    report.outcome = transport::ProcessOutcome::Failed;
    report.conclusion = Label::new(conclusion).unwrap();
    let served = task_ref(&mut f, &mut report).await;
    let pushed = Pushed::At(PushedRef {
        reference: served.task_ref.clone(),
        head: f.profiled.source.base.hex.clone(),
    });
    // Only an unchanged checkout claims the base as its push. The negative
    // cases with unknown or changed output have no push confirmation.
    let request_headers = if aq_delivery::git_grant::reports_no_changes(&report) {
        headers(&pushed)
    } else {
        Default::default()
    };
    results::record_pushed(&f.state, &auth, &report, &request_headers)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms)
                 VALUES($1,$2,'held','policy',$3)",
    )
    .bind(report.report_id)
    .bind(f.selection.lineage.task_id)
    .bind(NOW as i64)
    .execute(&f.db.pool().await)
    .await
    .unwrap();
    super::replacement::seed_native_offer_clock(&f.db.pool().await, report.binding.attempt_id)
        .await;
    (f, report, served)
}

pub(crate) async fn link_base(f: &Fixture, report: &ResultReport, served: &TaskRef) -> Uuid {
    let source = &f.profiled.source;
    let operation = Uuid::new_v4();
    let request = source_exports::Request {
        schema_version: 1,
        operation_id: operation,
        project_id: f.selection.lineage.project_id,
        project_revision: 1,
        repository_id: source.repository_id,
        logical_identity: source.logical_identity.clone(),
        binding_generation: source.binding_generation,
        base: source.base.clone(),
        source_retention_handle: Uuid::new_v4(),
        source_observation: f.profiled.offer.manifest.bindings.source.clone(),
    };
    let token = source_exports::synthetic_reserved_export(request.clone(), 2097152).unwrap();
    let fact = common::source_exports::synthetic_fact(&token);
    *served.retention.lock().unwrap() = Some(serde_json::from_slice::<Value>(&fact.canonical_bytes().unwrap()).unwrap()["retention_inspection"].clone());
    let encoded = request.clone().encode().unwrap();
    let mut tx = f.db.pool().await.begin().await.unwrap();
    sqlx::query("INSERT INTO profiled_source_exports(operation_id,project_id,request_bytes,request_digest,reserved_bytes,charged_bytes,state)
        VALUES($1,$2,$3,$4,$5,$5,'pending')")
        .bind(operation).bind(request.project_id).bind(encoded.bytes).bind(encoded.digest.as_str())
        .bind(token.reserved_bytes() as i64).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    source_exports::finalize(&f.state, &token, &fact)
        .await
        .unwrap();
    let SessionIdentity::Remote { session_id, .. } = report.binding.session else {
        unreachable!()
    };
    let manifest = aq_worker_protocol::TransferManifest {
        transfer_id: operation,
        role: aq_worker_protocol::SourceRole::Base,
        checkpoint: source.base.clone(),
        attempt: aq_worker_protocol::AttemptRef {
            attempt_id: report.binding.attempt_id,
            session_id,
            generation: report.binding.assignment_generation,
        },
        resolved_spec_digest: report.binding.execution_spec_digest.as_str().into(),
        source: source.clone(),
        artifact_id: operation,
        manifest_digest: fact.manifest_digest().as_str().into(),
        bundle_digest: Some(fact.bundle_digest().as_str().into()),
        manifest_bytes: fact.manifest_bytes().len() as u64,
        bundle_bytes: fact.bundle_bytes(),
    };
    let mut tx = f.db.pool().await.begin().await.unwrap();
    assert!(
        request
            .bind_base_locked(&mut tx, f.node.node_id, &manifest)
            .await
            .unwrap()
    );
    tx.commit().await.unwrap();
    operation
}

#[tokio::test]
async fn blocked_fresh_checkout_can_prove_custody_without_publication_or_retry() {
    let (f, report, served) = Box::pin(blocked(BLOCKED)).await;
    Box::pin(check_custody(f, report, served)).await;
}

pub(super) const COPY_BOUND: &str =
    "Changes: none; Runner failure: Git source exceeds the sandbox copy bound";

// Like seed_native_offer_clock, complete the synthetic native offer in
// this test database before exercising the real settlement path.
async fn seed_workspace(pool: &sqlx::PgPool, attempt: Uuid, required: bool) {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("ALTER TABLE profiled_launches DISABLE TRIGGER profiled_launch_guard")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_launches SET graph_task_observation=jsonb_set(
        graph_task_observation,'{native_offer,workspace_required}',to_jsonb($2::bool)) WHERE attempt_id=$1")
        .bind(attempt).bind(required).execute(&mut *tx).await.unwrap();
    sqlx::query("ALTER TABLE profiled_launches ENABLE TRIGGER profiled_launch_guard")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

pub(super) async fn hosted(f: &Fixture, report: &ResultReport) {
    let pool = f.db.pool().await;
    let attempt = report.binding.attempt_id;
    let scope = json!({"read_only_git":true,"sources":[],"services":[],
        "task_needs":[{"service":"postgres"}],"available_services":["postgres"]});
    let evidence = json!({"workspace_required":true,"backend":"docker_local",
        "services":[{"service":"postgres","status":"unavailable",
            "reason":"required_service_unavailable","detail":"required PostgreSQL service was unavailable"}]});
    seed_workspace(&pool, attempt, true).await;
    sqlx::query(
        "INSERT INTO task_workspace_offer_fences(attempt_id,scope) VALUES($1,$2)
        ON CONFLICT (attempt_id) DO UPDATE SET scope=excluded.scope",
    )
    .bind(attempt)
    .bind(scope)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO attempt_service_provisioning(attempt_id,report,evidence,recorded_at_ms)
        VALUES($1,'started',$2,$3) ON CONFLICT (attempt_id,report) DO UPDATE SET evidence=excluded.evidence")
        .bind(attempt).bind(evidence).bind(NOW as i64).execute(&pool).await.unwrap();
}

#[tokio::test]
async fn git_pack_refusal_obeys_the_same_fresh_checkout_and_custody_checks() {
    let (f, report, served) = Box::pin(blocked(COPY_BOUND)).await;
    hosted(&f, &report).await;
    Box::pin(check_custody(f, report, served)).await;
}

async fn check_custody(f: Fixture, report: ResultReport, served: TaskRef) {
    let id = report.report_id;
    let task = f.selection.lineage.task_id;
    let pool = f.db.pool().await;
    let check = async || {
        settlement::record_replacement_facts(&f.state, id)
            .await
            .unwrap()
    };
    let first = check().await;
    assert!(!first.source_retained && first.effects_quiescent);
    let assessment = async || admission::assess_task(&f.state, task, NOW).await.unwrap();
    assert_eq!(
        assessment().await,
        admission::Assessment::Blocked("replacement_source_retention_unknown")
    );
    let operation = link_base(&f, &report, &served).await;
    let before: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(report.binding.attempt_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!check().await.source_retained);
    *served.at.lock().unwrap() = Some("4".repeat(40));
    assert!(!check().await.source_retained);
    *served.at.lock().unwrap() = Some(f.profiled.source.base.hex.clone());
    for assignment in ["lease=base", "lease=NULL,update_from_main=true"] {
        sqlx::query(&format!(
            "UPDATE delivery_git_grants SET {assignment} WHERE attempt_id=$1"
        ))
        .bind(report.binding.attempt_id)
        .execute(&pool)
        .await
        .unwrap();
        assert!(!check().await.source_retained);
    }
    sqlx::query("UPDATE delivery_git_grants SET update_from_main=false WHERE attempt_id=$1")
        .bind(report.binding.attempt_id)
        .execute(&pool)
        .await
        .unwrap();
    served.retention.lock().unwrap().as_mut().unwrap()["state"] = json!("released");
    assert!(!check().await.source_retained);
    served.retention.lock().unwrap().as_mut().unwrap()["state"] = json!("active");
    settlement::recover_held_for_retry(&f.state, task)
        .await
        .unwrap();
    assert_eq!(*served.calls.lock().unwrap(), 3);
    let repaired = check().await;
    assert!(repaired.source_retained && repaired.changed && repaired.effects_quiescent);
    assert!(!check().await.changed);
    assert_eq!(*served.calls.lock().unwrap(), 4);
    assert_eq!(
        assessment().await,
        admission::Assessment::Blocked("delivery_policy_held")
    );
    let mut after: Value = sqlx::query_scalar(
        "SELECT h.state FROM profiled_authority_hot h JOIN execution_attempts a USING(attempt_id)
         JOIN profiled_result_heads r USING(attempt_id)
         JOIN delivery_decisions d ON d.result_id=r.report_id
         WHERE a.task_id=$1 AND a.holds_task AND r.report_id=$2 AND d.decision='held' AND d.reason='policy'
         AND NOT EXISTS(SELECT FROM delivery_pushed_results WHERE report_id=$2)
         AND NOT EXISTS(SELECT FROM profiled_auto_settlements WHERE report_id=$2)
         AND NOT EXISTS(SELECT FROM task_limit_overrides WHERE task_id=$1)")
        .bind(task).bind(id).fetch_one(&pool).await.unwrap();
    assert_eq!(
        after["retention"]["receipt"]["id"],
        format!("aq.source-export/{operation}")
    );
    after["retention"] = before["retention"].clone();
    assert_eq!(before, after);
}

#[tokio::test]
async fn git_pack_refusal_requires_the_original_launch_scope_and_started_evidence() {
    let (f, report, served) = Box::pin(blocked(COPY_BOUND)).await;
    let pool = f.db.pool().await;
    let attempt = report.binding.attempt_id;
    link_base(&f, &report, &served).await;
    *served.at.lock().unwrap() = Some(f.profiled.source.base.hex.clone());
    let check = async || {
        settlement::record_replacement_facts(&f.state, report.report_id)
            .await
            .unwrap()
    };
    assert!(!check().await.source_retained);
    hosted(&f, &report).await;
    seed_workspace(&pool, attempt, false).await;
    assert!(!check().await.source_retained);
    for change in [
        "UPDATE task_workspace_offer_fences SET scope=jsonb_set(scope,'{read_only_git}','false')
          WHERE attempt_id=$1",
        "UPDATE attempt_service_provisioning SET evidence=jsonb_set(evidence,'{services,0,status}',
          '\"provided\"') WHERE attempt_id=$1",
        "DELETE FROM attempt_service_provisioning WHERE attempt_id=$1",
    ] {
        hosted(&f, &report).await;
        sqlx::query(change)
            .bind(attempt)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!check().await.source_retained);
    }
    assert_eq!(*served.calls.lock().unwrap(), 0);
}

#[tokio::test]
async fn other_runner_errors_and_changed_results_cannot_use_the_git_pack_proof() {
    for message in [
        "Changes: none; Runner failure: could not copy back",
        "Changes: unknown; Runner failure: Git source exceeds the sandbox copy bound",
        "Changes: none; Runner failure: Git source exceeds the sandbox copy bound; changed",
        "Changes: src/lib.rs; Runner failure: Git source exceeds the sandbox copy bound",
    ] {
        let (f, report, served) = Box::pin(blocked(message)).await;
        hosted(&f, &report).await;
        link_base(&f, &report, &served).await;
        *served.at.lock().unwrap() = Some(f.profiled.source.base.hex.clone());
        let facts = settlement::record_replacement_facts(&f.state, report.report_id)
            .await
            .unwrap();
        assert!(!facts.source_retained);
        assert_eq!(*served.calls.lock().unwrap(), 0);
    }
}

#[tokio::test]
async fn refused_copy_is_not_unchanged_even_at_original_base() {
    let (f, report, served) =
        Box::pin(blocked("Changes: none (copy-back refused); Codex exit 0")).await;
    link_base(&f, &report, &served).await;
    *served.at.lock().unwrap() = Some(f.profiled.source.base.hex.clone());
    let facts = settlement::record_replacement_facts(&f.state, report.report_id)
        .await
        .unwrap();
    assert!(!facts.source_retained);
    assert_eq!(*served.calls.lock().unwrap(), 0);
}

#[tokio::test]
async fn recording_custody_preserves_the_owner_budget_gate() {
    let (f, report, served) = Box::pin(blocked(BLOCKED)).await;
    let task = f.selection.lineage.task_id;
    let pool = f.db.pool().await;
    let comment = Uuid::new_v4();
    sqlx::query("INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at)
                 VALUES($1,$2,1,$3,'lineage_cost_budget_exhausted',$4,'held for the owner',now())")
        .bind(comment).bind(task).bind(f.selection.lineage.project_id).bind(report.binding.attempt_id)
        .execute(&pool).await.unwrap();
    let budget = async || {
        sqlx::query_scalar::<_, Value>("SELECT to_jsonb(h) FROM task_holds h WHERE h.comment_id=$1")
            .bind(comment)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let original = budget().await;
    link_base(&f, &report, &served).await;
    *served.at.lock().unwrap() = Some(f.profiled.source.base.hex.clone());
    let facts = settlement::record_replacement_facts(&f.state, report.report_id)
        .await
        .unwrap();
    assert!(facts.source_retained);
    assert_eq!(budget().await, original);
    // task_owner_hold_reason returns the alphabetically first owner gate.
    assert_eq!(
        admission::assess_task(&f.state, task, NOW).await.unwrap(),
        admission::Assessment::Blocked("delivery_policy_held")
    );
    let preserved: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_holds h JOIN execution_attempts a USING(attempt_id)
            WHERE h.comment_id=$1 AND h.cleared_at IS NULL AND a.holds_task
              AND NOT EXISTS(SELECT FROM task_limit_overrides WHERE task_id=$2))",
    )
    .bind(comment)
    .bind(task)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(preserved);
}

#[tokio::test]
async fn a_missing_source_handoff_reaches_a_supervisor_once_without_expiring_the_claim() {
    use aq_server::profiled_execution::{
        disposition::SOURCE_RECONCILE_MS, expiry::check_attempt_recovery,
    };
    use std::sync::atomic::Ordering;
    let (f, report, _peer) =
        Box::pin(blocked("Changes: none (copy-back refused); Codex exit 0")).await;
    let pool = f.db.pool().await;
    let attempt = report.binding.attempt_id;
    let task = f.selection.lineage.task_id;
    let project = f.selection.lineage.project_id;
    let now = NOW as i64;
    sqlx::query("INSERT INTO task_attempt_recovery(project_id,project_revision,task_id,attempt_id,blocker,owner,action,next_check_at_ms)
        VALUES($1,1,$2,$3,'replacement_source_retention_unknown','aq_worker','verify_retained_source',$4)")
        .bind(project).bind(task).bind(attempt).bind(now).execute(&pool).await.unwrap();
    let read = async || {
        sqlx::query_as::<_, (String, String, Value, bool, i64, i64)>(
            "SELECT owner,action,evidence_checked,a.holds_task,r.next_check_at_ms,
            (SELECT count(*) FROM mailbox_operations)
         FROM task_attempt_recovery r JOIN execution_attempts a USING(attempt_id)
         WHERE r.attempt_id=$1 AND r.project_revision=1",
        )
        .bind(attempt)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    check_attempt_recovery(&f.state).await.unwrap();
    let initial = read().await;
    assert_eq!(initial.0, "aq_worker");
    assert!(initial.2.get("source_handoff").is_none());
    f.time
        .store(now + SOURCE_RECONCILE_MS + 1, Ordering::SeqCst);
    check_attempt_recovery(&f.state).await.unwrap();
    let escalated = read().await;
    assert_eq!(escalated.0, "project_supervisor", "{escalated:?}");
    assert_eq!(escalated.1, "inspect_source_handoff");
    assert_eq!(escalated.2["source_handoff"], "no_matching_request");
    assert!(escalated.2["source_disposition"].is_null());
    assert!(escalated.3);
    assert!(escalated.5 > initial.5);
    let inspect = async || {
        aq_human_work::recovery::read(
            &pool,
            project,
            task,
            now,
            &serde_json::json!({"state":"held"}),
        )
        .await
        .unwrap()
        .unwrap()
    };
    let before = inspect().await;
    assert_eq!(before["source_handoff"], "no_matching_request", "{before}");
    assert_eq!(before["action"], "inspect_source_handoff");
    f.time.store(escalated.4, Ordering::SeqCst);
    check_attempt_recovery(&f.state.clone()).await.unwrap();
    let next = read().await;
    assert!(next.3 && next.4 > escalated.4);
    assert_eq!(next.5, escalated.5);
    assert_eq!(next.2, escalated.2);
    let after = inspect().await;
    assert_eq!(after["last_progress_at"], before["last_progress_at"]);
    assert_ne!(after["last_checked_at"], before["last_checked_at"]);
    sqlx::query("UPDATE task_attempt_recovery SET evidence_checked=evidence_checked||'{\"report_revision\":\"stale\"}'::jsonb WHERE attempt_id=$1").bind(attempt).execute(&pool).await.unwrap();
    assert!(inspect().await.get("source_handoff").is_none());
}
