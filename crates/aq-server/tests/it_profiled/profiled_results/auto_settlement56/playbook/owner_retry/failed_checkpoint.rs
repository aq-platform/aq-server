//! Task 3b869a7f: a stopped worker reported failure after pushing a partial checkpoint to its
//! task ref. The report names no source receipt, and no delivery decision, settlement or
//! completion ever reached it, so its attempt keeps the claim with its effects unknown and its
//! retention pending. The owner's approved retry recovers it through the head AQ Git confirmed
//! and the complete effect ledger, or names the exact missing proof while the hold stays intact.
use super::*;
use aq_machine_control::failed_checkpoint::Gap;
use http_body_util::BodyExt;
use tower::ServiceExt;

impl RetryHistory {
    async fn retry(&self, operation: Uuid) -> (axum::http::StatusCode, Value) {
        let env = &self.env;
        let project = env.f.selection.lineage.project_id;
        let version = env.expected_version.to_string();
        let action = json!({"operation_id":operation,"kind":"task.retry",
            "subject":{"type":"task","id":self.task,"revision":version},"expected_versions":{"task":version},
            "payload":{"operation_id":operation,"project_id":project,"expected_version":version}});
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
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn hot(&self) -> (String, String) {
        sqlx::query_as(
            "SELECT state#>>'{retention,kind}',state#>>'{effects,kind}'
             FROM profiled_authority_hot WHERE attempt_id=$1",
        )
        .bind(self.attempt)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn wait_reason(&self, operation: Uuid) -> Option<String> {
        sqlx::query_scalar("SELECT wait_reason FROM owner_task_retry_intents WHERE operation_id=$1")
            .bind(operation)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// Restart: the durable original approval is checked again by the sweep, not resubmitted.
    async fn recheck(&self, operation: Uuid, until: &str) {
        sqlx::query(
            "UPDATE owner_task_retry_intents SET next_check_at=to_timestamp(1) WHERE operation_id=$1",
        )
        .bind(operation)
        .execute(&self.pool)
        .await
        .unwrap();
        let reached = tokio::time::timeout(std::time::Duration::from_secs(12), async {
            loop {
                let (reason, disposition, settled): (Option<String>, String, bool) = sqlx::query_as(
                    "SELECT i.wait_reason,d.disposition,EXISTS(SELECT 1 FROM profiled_auto_settlements s
                       WHERE s.report_id=$2 AND s.reason='failed_checkpoint_retained')
                     FROM owner_task_retry_intents i JOIN dashboard_operations d USING(operation_id)
                     WHERE i.operation_id=$1",
                )
                .bind(operation)
                .bind(self.result)
                .fetch_one(&self.pool)
                .await
                .unwrap();
                if reason.as_deref() == Some(until)
                    || disposition == until
                    || (settled && until == "failed_checkpoint_retained")
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await;
        assert!(reached.is_ok(), "the original retry did not reach {until}");
    }

    /// The claim, the partial work and the unsettled result stay as they were, and the
    /// supervisor sees the missing proof, who must act and the next step.
    async fn assert_held(&self, operation: Uuid, gap: Gap) {
        assert_eq!(
            self.wait_reason(operation).await.as_deref(),
            Some(gap.code())
        );
        assert!(self.env.holds_task().await, "{gap:?} keeps the claim");
        assert_eq!(
            self.hot().await,
            ("pending".into(), "unknown".into()),
            "{gap:?} records no replacement fact"
        );
        assert_eq!(settlement_rows(&self.env.f, self.result).await, 0);
        assert_eq!(self.env.writes.load(Ordering::SeqCst), 0, "never completed");
        let (owner, wake, message) = gap.explain();
        let reasons = work_reasons(&self.env).await;
        assert!(
            reasons.iter().any(|r| r["code"] == "owner_retry_pending"
                && r["operation_id"] == json!(operation)
                && r["hold_reason"] == gap.code()
                && r["blocker_owner"] == owner
                && r["wake_condition"] == wake
                && r["message"] == message),
            "{gap:?}: {reasons:?}"
        );
    }

    fn shown_head(&self, head: Option<String>) {
        let task_ref = self.env._task_ref.as_ref().expect("pushed fixture");
        *task_ref.at.lock().unwrap() = head;
    }

    async fn recorded_checkpoint(&self, head: &str) {
        sqlx::query(
            "UPDATE delivery_result_facts SET facts=jsonb_set(facts,'{source,checkpoint}',to_jsonb($2::text))
             WHERE report_id=$1",
        )
        .bind(self.result)
        .bind(head)
        .execute(&self.pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn revoked_or_cancelled_results_are_not_reannounced_at_later_delivery_ticks() {
    use aq_playbook_domain::{
        delivery_store::{self, DeliveryPort},
        host10::DELIVERY_BINDING,
    };
    use aq_server::{playbooks::host_adapters::ServerDelivery, profiled_execution::cancellation};

    for cancelled in [false, true] {
        let h = RetryHistory::of(
            Box::pin(held_retry_env(
                aq_admission::transport::ProcessOutcome::Failed,
            ))
            .await,
        )
        .await;
        let (port, _, _) = h.notification();
        assert_eq!(port.pending(None, 10).await.unwrap().len(), 1);
        sqlx::query("INSERT INTO playbook_engine_bindings VALUES($1,1,$2,'fixture',$3)")
            .bind(h.namespace)
            .bind(DELIVERY_BINDING)
            .bind(NOW as i64)
            .execute(&h.pool)
            .await
            .unwrap();
        let operations = ServerDelivery::new(h.env.f.state.clone());
        let limits = aq_role_settings::delivery::DeliveryLimits::default();
        let mut conn = h.pool.acquire().await.unwrap();
        let planned = delivery_store::plan(
            &mut conn,
            (h.namespace, 1),
            (&port, &operations),
            Some(h.env.f.selection.lineage.project_id),
            10,
            NOW as i64,
            &limits,
        )
        .await
        .unwrap();
        assert!(planned.failed.is_empty());
        assert_eq!(planned.due.len(), 1);
        assert!(
            port.lock_announcement(&mut conn, &planned.due[0].pending)
                .await
                .unwrap()
        );
        delivery_store::sent(&mut conn, &planned.due[0], NOW as i64, Uuid::new_v4())
            .await
            .unwrap();
        drop(conn);
        if cancelled {
            cancellation::cancel(&h.env.f.state, h.attempt, Uuid::new_v4(), "harness_silence")
                .await
                .unwrap();
        } else {
            sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(state,'{revoked}','true') WHERE attempt_id=$1")
                .bind(h.attempt).execute(&h.pool).await.unwrap();
        }
        let mut conn = h.pool.acquire().await.unwrap();
        // A result planned before authority ended must also be refused at enqueue.
        assert!(
            !port
                .lock_announcement(&mut conn, &planned.due[0].pending)
                .await
                .unwrap()
        );
        for elapsed in [0, 120_000, 240_000, 3_600_000] {
            let planned = delivery_store::plan(
                &mut conn,
                (h.namespace, 1),
                (&port, &operations),
                Some(h.env.f.selection.lineage.project_id),
                10,
                NOW as i64 + elapsed,
                &limits,
            )
            .await
            .unwrap();
            assert!(
                planned.due.is_empty(),
                "cancelled={cancelled}, elapsed={elapsed}"
            );
            assert!(planned.failed.is_empty());
        }
        // Held-result recovery is another entry into the announcement planner.
        sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','publish_conflict',$3)")
            .bind(h.result).bind(h.task).bind(NOW as i64).execute(&mut *conn).await.unwrap();
        let planned = delivery_store::plan(
            &mut conn,
            (h.namespace, 1),
            (&port, &operations),
            Some(h.env.f.selection.lineage.project_id),
            10,
            NOW as i64 + 3_600_000,
            &limits,
        )
        .await
        .unwrap();
        assert!(planned.due.is_empty());
        assert!(planned.failed.is_empty());
    }
}

#[tokio::test]
async fn approved_retry_hands_a_failed_partial_checkpoint_to_one_successor_after_restart() {
    use aq_playbook_domain::delivery_store::DeliveryPort;
    use aq_server::profiled_execution::replacement;

    let h = RetryHistory::of(
        Box::pin(held_retry_env(
            aq_admission::transport::ProcessOutcome::Failed,
        ))
        .await,
    )
    .await;
    let env = &h.env;
    let (task, report, attempt) = (h.task, h.result, h.attempt);
    let head = "4".repeat(40);
    super::super::super::replacement::seed_native_offer_clock(&h.pool, attempt).await;
    h.seed_pinned_export(env.f.selection.lineage.project_id)
        .await;

    // The observed incident: a failed current head holding the task, its checkpoint confirmed on
    // the task ref, no source receipt, and nothing that decided, settled or delivered it.
    assert!(env.report.source_receipt_ids.is_empty());
    let observed: (Option<String>, Option<String>, bool, bool, bool) = sqlx::query_as(
        "SELECT (SELECT facts#>>'{source,checkpoint}' FROM delivery_result_facts WHERE report_id=$1),
           (SELECT head FROM delivery_pushed_results WHERE report_id=$1),
           EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$1),
           EXISTS(SELECT 1 FROM profiled_auto_settlements WHERE report_id=$1),
           EXISTS(SELECT 1 FROM delivery_tasks WHERE task_id=$2)",
    )
    .bind(report)
    .bind(task)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(
        observed,
        (Some(head.clone()), Some(head.clone()), false, false, false)
    );
    assert_eq!(h.hot().await, ("pending".into(), "unknown".into()));

    // Outstanding operation: the approval is admitted and waits on the effect ledger.
    let running = h.record("judgment.request", "running", report).await;
    let operation = Uuid::new_v4();
    let (status, body) = h.retry(operation).await;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["disposition"], "pending", "{body}");
    h.assert_held(operation, Gap::EffectsOutstanding).await;
    sqlx::query("UPDATE playbook_host_operations SET status='assessed',output='{}',completed_at_ms=$2 WHERE operation_id=$1")
        .bind(running).bind(NOW as i64).execute(&h.pool).await.unwrap();

    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let sweep = tokio::spawn(aq_server::profiled_execution::expiry::run(
        env.f.state.clone(),
        shutdown,
    ));
    // Mismatched head: the recorded checkpoint is not the head AQ Git confirmed.
    h.recorded_checkpoint(&"5".repeat(40)).await;
    h.recheck(operation, Gap::HeadMismatch.code()).await;
    h.assert_held(operation, Gap::HeadMismatch).await;
    h.recorded_checkpoint(&head).await;
    // Superseded head: AQ Git's task ref moved past the confirmed checkpoint.
    h.shown_head(Some("6".repeat(40)));
    h.recheck(operation, Gap::HeadSuperseded.code()).await;
    h.assert_held(operation, Gap::HeadSuperseded).await;
    // Missing source: AQ Git no longer has the task ref at all.
    h.shown_head(None);
    h.recheck(operation, Gap::SourceMissing.code()).await;
    h.assert_held(operation, Gap::SourceMissing).await;
    h.shown_head(Some(head.clone()));

    // Every proof holds. The release is interrupted, as by a restart, after the facts and the
    // owner's rework are durable: nothing else may release or deliver the result meanwhile.
    sqlx::raw_sql(
        "CREATE FUNCTION delay_checkpoint_release() RETURNS trigger LANGUAGE plpgsql AS $$
      BEGIN RAISE EXCEPTION 'fixture interrupted owner release'; END $$;
      CREATE TRIGGER delay_checkpoint_release BEFORE INSERT ON profiled_replacement_releases
      FOR EACH ROW EXECUTE FUNCTION delay_checkpoint_release();",
    )
    .execute(&h.pool)
    .await
    .unwrap();
    h.recheck(operation, aq_machine_control::failed_checkpoint::REASON)
        .await;
    assert_eq!(h.hot().await, ("retained".into(), "quiescent".into()));
    let retained: Option<String> = sqlx::query_scalar(
        "SELECT state#>>'{retention,receipt,id}' FROM profiled_authority_hot WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(retained, Some(format!("aq.git-task-ref/{report}")));
    let (port, origin, _) = h.notification();
    let mut tx = h.pool.begin().await.unwrap();
    assert!(
        !port.lock_current(&mut tx, &origin).await.unwrap(),
        "no delivery of the failed result starts before the release"
    );
    tx.rollback().await.unwrap();
    let assessment = replacement::assess_task(&env.f.state, task, NOW + 1)
        .await
        .unwrap();
    let successor = assessment
        .replacement()
        .expect("the proofs allow a release");
    assert!(
        matches!(
            replacement::release(&env.f.state, task, successor).await,
            Err(aq_server::error::AppError::Conflict(_))
        ),
        "only the approving owner's retry releases the claim"
    );
    assert!(env.holds_task().await);
    sqlx::query("DROP TRIGGER delay_checkpoint_release ON profiled_replacement_releases")
        .execute(&h.pool)
        .await
        .unwrap();
    h.recheck(operation, "confirmed").await;
    stop.send(true).unwrap();
    sweep.await.unwrap();

    assert!(!env.holds_task().await);
    let (reason, evidence): (String, Value) = sqlx::query_as(
        "SELECT reason,evidence FROM profiled_auto_settlements WHERE report_id=$1 AND disposition='rework_required'",
    )
    .bind(report)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(reason, aq_machine_control::failed_checkpoint::REASON);
    assert_eq!(evidence["decided_by"], "owner_failed_checkpoint_retry");
    assert_eq!(evidence["owner_operation_id"], json!(operation));
    assert_eq!(evidence["head"], json!(head));
    // The same approval again is idempotent: one release, so at most one successor is offered
    // the retained checkpoint, which stays on the task ref; nothing was published or completed.
    let (_, again) = h.retry(operation).await;
    assert_eq!(again["data"]["disposition"], "confirmed", "{again}");
    let releases: i64 =
        sqlx::query_scalar("SELECT count(*) FROM profiled_replacement_releases WHERE task_id=$1")
            .bind(task)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(releases, 1);
    let delivered: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$1)
           OR EXISTS(SELECT 1 FROM playbook_host_operations WHERE command_name='branch.publish'
             AND request#>>'{result_ready,result_id}'=$1::text)",
    )
    .bind(report)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert!(!delivered);
    assert_eq!(
        env._task_ref.as_ref().unwrap().at.lock().unwrap().clone(),
        Some(head)
    );
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
}

#[test]
fn every_missing_proof_is_admitted_by_the_human_work_contract() {
    let root: Value = serde_json::from_str(include_str!(
        "../../../../../../../../protocol/human-graph/v1/schema.json"
    ))
    .unwrap();
    let schema = &root["components"]["schemas"]["HumanOwnerRetryWait"];
    for gap in Gap::ALL {
        let (owner, wake, message) = gap.explain();
        let reason = json!({"code":"owner_retry_pending","operation_id":Uuid::nil(),
            "attempt_id":Uuid::nil(),"hold_reason":gap.code(),"message":message,
            "blocker_owner":owner,"wake_condition":wake,"next_check_at_ms":1});
        assert!(aq_agent_api::check(&root, schema, &reason), "{gap:?}");
    }
}

/// A published report followed by a cancelled failed correction has no pushed
/// row for its current head. The owner must still be able to finish the retry.
#[tokio::test]
async fn owner_retry_reconciles_cancelled_failed_head_after_published_report() {
    use aq_server::profiled_execution::{cancellation, replacement};
    // A policy retry needs the original task snapshot pinned at launch.
    let (f, _, report) = Box::pin(prepare_with_policy_checks(
        true,
        true,
        None,
        true,
        Some(default_policy("not_required")),
        false,
    ))
    .await;
    let env = Box::pin(finish_auto_env(
        f,
        report,
        axum::http::StatusCode::OK,
        ReportSource::Pushed { changed: true },
    ))
    .await;
    let mut h = RetryHistory::of(env).await;
    observe_binding(&h).await;
    let earlier = h.result;
    h.record("branch.publish", "published", earlier).await;
    sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,checks_failed,updated_at_ms) VALUES($1,228,'https://example.test/pr/228','open','mergeable','passed','[]',$2)")
        .bind(h.task).bind(NOW as i64).execute(&h.pool).await.unwrap();
    cancellation::cancel(
        &h.env.f.state,
        h.attempt,
        Uuid::new_v4(),
        "owner stopped attempt",
    )
    .await
    .unwrap();
    let mut failed = h.env.report.clone();
    failed.report_id = Uuid::new_v4();
    failed.operation_id = Uuid::new_v4();
    failed.supersedes = Some(earlier);
    failed.outcome = aq_admission::transport::ProcessOutcome::Failed;
    // Source was retained centrally, but this failed report never published.
    failed.source_receipt_ids = vec![h.env.source];
    let auth = context(&h.env.f).await;
    results::record_pushed(
        &h.env.f.state,
        &auth,
        &failed,
        &axum::http::HeaderMap::new(),
    )
    .await
    .unwrap();
    h.result = failed.report_id;
    h.env.report = failed;
    super::super::super::replacement::seed_native_offer_clock(&h.pool, h.attempt).await;
    h.seed_pinned_export(h.env.f.selection.lineage.project_id)
        .await;
    assert_eq!(send_back(&h.env, "policy").await, Settled::Stale);
    // The host adapter records this owner-gated decision on a refused return.
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','policy',$3)")
        .bind(h.result).bind(h.task).bind(NOW as i64).execute(&h.pool).await.unwrap();
    assert_eq!(
        aq_delivery::git_grant::cancelled_retry_report(&h.pool, h.task)
            .await
            .unwrap(),
        None
    );
    assert_eq!(h.hot().await, ("pending".into(), "unknown".into()));
    assert_eq!(
        replacement::assess_task(&h.env.f.state, h.task, NOW + 1)
            .await
            .unwrap(),
        replacement::Assessment::Blocked("replacement_effects_unreconciled")
    );
    // The failed head has a retained source receipt. Serve its exact patch
    // through the same Git interface the owner retry uses in production.
    let directory = h.env._directory.path();
    let socket = directory.join("diff.sock");
    let requests = pushed_ref::diff_patch_peer(
        socket.clone(),
        false,
        b"diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-x\n+y\n",
    );
    h.env.f.state.source_retention = Some(pushed_ref::runtime_at(directory, socket));
    let operation = Uuid::new_v4();
    let (_, answer) = h.retry(operation).await;
    assert_eq!(answer["data"]["disposition"], "confirmed", "{answer}");
    {
        let seen = requests.lock().unwrap();
        let patch = seen
            .iter()
            .find(|r| r["operation"] == "diff.patch")
            .unwrap();
        assert_eq!(
            patch["params"]["base"]["hex"],
            h.env.f.profiled.source.base.hex
        );
        assert_eq!(patch["params"]["target"]["hex"], h.env.checkpoint);
    }
    assert_eq!(h.hot().await, ("retained".into(), "quiescent".into()));
    assert!(!h.env.holds_task().await);
    assert!(
        replacement::assess_task(&h.env.f.state, h.task, NOW + 1)
            .await
            .unwrap()
            .replacement()
            .is_some(),
        "the task is runnable"
    );
    let (_, replay) = h.retry(operation).await;
    assert_eq!(replay["data"]["disposition"], "confirmed", "{replay}");
    assert_eq!(
        h.env.writes.load(Ordering::SeqCst),
        0,
        "retry never completes the task"
    );
}

async fn observe_binding(h: &RetryHistory) {
    // The snapshot fixture leaves the binding observation empty. The owner
    // API reads a validated binding when approving the retry's task content.
    use aq_server::project_bindings::domain::{BindingObservation, ExternalStatus};
    let observation = BindingObservation {
        repository_id: h.env.f.profiled.source.repository_id,
        graph_workspace_id: h.env.f.selection.lineage.workspace_id,
        repository_adapter_reference: "aq.git.configured".into(),
        graph_adapter_reference: "aq.graph.configured".into(),
        repository: ExternalStatus::Verified,
        graph: ExternalStatus::Verified,
        repository_generation: Some(1),
        observed_at_ms: NOW,
        expires_at_ms: NOW + 30_000,
    };
    sqlx::query("UPDATE project_execution_bindings SET binding_observation=$1 WHERE project_id=$2")
        .bind(json!(observation))
        .bind(h.env.f.selection.lineage.project_id)
        .execute(&h.pool)
        .await
        .unwrap();
}

async fn export_history(conclusion: &str) -> RetryHistory {
    checkout_history(conclusion, Checkout::Fresh).await
}

enum Checkout<'a> {
    Fresh,
    AfterExpiredOffer,
    Inherited(&'a str),
}

async fn checkout_history(conclusion: &str, checkout: Checkout<'_>) -> RetryHistory {
    use super::super::super::blocked_unchanged;
    let (mut f, report, served) = Box::pin(blocked_unchanged::with_context(conclusion, true)).await;
    blocked_unchanged::hosted(&f, &report).await;
    let source = blocked_unchanged::link_base(&f, &report, &served).await;
    let checkpoint = f.profiled.source.base.hex.clone();
    *served.at.lock().unwrap() = Some(checkpoint.clone());
    if matches!(checkout, Checkout::AfterExpiredOffer) {
        let pool = f.db.pool().await;
        let prior = Uuid::new_v4();
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        super::super::recovery_lineage::earlier_launch(
            &mut tx,
            report.binding.attempt_id,
            prior,
            1,
        )
        .await;
        tx.commit().await.unwrap();
        // An unheld offer alone is insufficient. The server must verify its closure.
        let facts = settlement::record_replacement_facts(&f.state, report.report_id)
            .await
            .unwrap();
        assert!(!facts.source_retained);
        crate::replacement_source::close_never_granted(&f, &pool, prior).await;
    }
    if let Checkout::Inherited(head) = checkout {
        let pool = f.db.pool().await;
        let attempt = report.binding.attempt_id;
        let check = async || {
            settlement::record_replacement_facts(&f.state, report.report_id)
                .await
                .unwrap()
        };
        sqlx::query("UPDATE delivery_git_grants SET lease=$2 WHERE attempt_id=$1")
            .bind(attempt)
            .bind(head)
            .execute(&pool)
            .await
            .unwrap();
        *served.at.lock().unwrap() = Some(head.into());
        assert!(!check().await.source_retained);
        // Seed historical launches before the current hold, as in recovery_lineage.
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        for i in 1..=2 {
            let prior = Uuid::new_v4();
            super::super::recovery_lineage::earlier_launch(&mut tx, attempt, prior, i).await;
            sqlx::query("UPDATE profiled_launches SET graph_task_observation=jsonb_set(
                graph_task_observation,'{native_offer,offered,clock,server_time_ms}',to_jsonb($2::bigint))
                WHERE attempt_id=$1")
                .bind(prior).bind(NOW as i64 - i).execute(&mut *tx).await.unwrap();
            sqlx::query(
                "INSERT INTO delivery_git_grants(attempt_id,repository_id,base,task_ref)
                SELECT $2,repository_id,base,task_ref FROM delivery_git_grants WHERE attempt_id=$1",
            )
            .bind(attempt)
            .bind(prior)
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO delivery_pushed_results(attempt_id,report_id,task_ref,head)
                SELECT $2,$3,task_ref,lease FROM delivery_git_grants WHERE attempt_id=$1",
            )
            .bind(attempt)
            .bind(prior)
            .bind(Uuid::new_v4())
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
        sqlx::query("INSERT INTO task_workspace_git_grants(attempt_id,home_project_id,task_id,
            target_project_id,project_revision,repository_id,binding_generation,commit_oid,access,task_ref,checkout_head)
            VALUES($1,$2,$3,$4,1,$5,1,$6,'read',$7,$6)")
            .bind(attempt).bind(f.selection.lineage.project_id).bind(f.selection.lineage.task_id)
            .bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(&checkpoint).bind(&served.task_ref)
            .execute(&pool).await.unwrap();
        *served.at.lock().unwrap() = Some(checkpoint.clone());
        assert!(!check().await.source_retained);
        *served.at.lock().unwrap() = Some(head.into());
    }
    let facts = settlement::record_replacement_facts(&f.state, report.report_id)
        .await
        .unwrap();
    assert!(facts.source_retained && facts.effects_quiescent);
    if matches!(checkout, Checkout::Inherited(_)) {
        // Supply the stopped, released authority history used by replacement.
        let mut tx = f.db.pool().await.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO profiled_authority_hot(attempt_id,state,record_revision,authority_revision,grant_revision)
            SELECT p.attempt_id,h.state,1,1,0 FROM delivery_pushed_results p
            JOIN execution_attempts a USING(attempt_id)
            JOIN profiled_authority_hot h ON h.attempt_id=$1 WHERE a.task_id=$2")
            .bind(report.binding.attempt_id).bind(f.selection.lineage.task_id)
            .execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO profiled_replacement_releases(attempt_id,task_id,reason,stop_receipt_digest,
            retained_source_receipt_digest,effect_reconciliation_receipt_digest,attempts_started,recorded_at_ms)
            SELECT a.attempt_id,a.task_id,'failed_attempt_replacement',
                h.state#>>'{stop,receipt,digest}',h.state#>>'{retention,receipt,digest}',
                h.state#>>'{effects,receipt,digest}',1,$2 FROM execution_attempts a
                JOIN profiled_authority_hot h USING(attempt_id) WHERE a.task_id=$1 AND NOT holds_task")
            .bind(f.selection.lineage.task_id).bind(NOW as i64 - 1).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    let expected_version = f.profiled.offer.manifest.bindings.task_revision;
    let graph = GraphPeer::install(&mut f, expected_version, axum::http::StatusCode::OK).await;
    let h = RetryHistory::of(AutoEnv {
        f,
        report,
        source,
        checkpoint,
        check_id: String::new(),
        validator: String::new(),
        expected_version,
        writes: graph.writes,
        bodies: graph.bodies,
        recovery: graph.recovery,
        _directory: graph.directory,
        _task_ref: Some(served),
    })
    .await;
    observe_binding(&h).await;
    h
}

async fn refused_export_retry(h: &RetryHistory) -> Uuid {
    let operation = Uuid::new_v4();
    let (_, body) = h.retry(operation).await;
    assert_eq!(body["data"]["disposition"], "rejected", "{body}");
    assert_eq!(
        body["data"]["reason"], "policy_retry_custody_missing",
        "{body}"
    );
    assert!(h.env.holds_task().await);
    let unchanged: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT FROM task_limit_overrides WHERE task_id=$1)
            AND NOT EXISTS(SELECT FROM retained_local_integrations WHERE task_id=$1)
            AND NOT EXISTS(SELECT FROM profiled_replacement_releases WHERE attempt_id=$2)
            AND NOT EXISTS(SELECT FROM owner_task_retry_intents WHERE task_id=$1 AND released_at IS NOT NULL)")
        .bind(h.task).bind(h.attempt).fetch_one(&h.pool).await.unwrap();
    assert!(unchanged);
    operation
}

#[tokio::test]
async fn export_retry_after_a_worker_addition_reuses_the_unchanged_source() {
    use super::super::super::blocked_unchanged::COPY_BOUND;
    let h = Box::pin(export_history(COPY_BOUND)).await;
    // Record the old binding, just as the settings API does.
    sqlx::query(
        "INSERT INTO project_execution_binding_history(project_id,revision,record,actor_id,created_at_ms)
         SELECT project_id,revision,jsonb_build_object('revision',revision,'binding',binding,
              'validated_at_ms',validated_at_ms,'validation',binding_observation),$2,1
         FROM project_execution_bindings WHERE project_id=$1 ON CONFLICT DO NOTHING",
    )
    .bind(h.env.f.selection.lineage.project_id)
    .bind(h.env.f.actor)
    .execute(&h.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE project_execution_bindings SET revision=revision+1,
         binding=jsonb_set(binding,'{allowed_node_ids}',binding->'allowed_node_ids'||jsonb_build_array($2::uuid))
         WHERE project_id=$1",
    )
    .bind(h.env.f.selection.lineage.project_id)
    .bind(Uuid::new_v4())
    .execute(&h.pool)
    .await
    .unwrap();
    let (_, body) = h.retry(Uuid::new_v4()).await;
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert!(!h.env.holds_task().await);
    assert_eq!(h.env.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn export_retry_rechecks_git_under_lock_and_only_a_new_owner_approval_can_release() {
    use super::super::super::blocked_unchanged::COPY_BOUND;
    let h = Box::pin(export_history(COPY_BOUND)).await;
    let served = h.env._task_ref.as_ref().unwrap();
    let base = h.env.checkpoint.clone();
    *served.at.lock().unwrap() = Some("4".repeat(40));
    let rejected = Box::pin(refused_export_retry(&h)).await;
    *served.at.lock().unwrap() = Some(base.clone());
    served.retention.lock().unwrap().as_mut().unwrap()["state"] = json!("released");
    Box::pin(refused_export_retry(&h)).await;
    served.retention.lock().unwrap().as_mut().unwrap()["state"] = json!("active");

    // The first inspection passes. The ref disappears before release.
    served.drop_after_inspect.store(true, Ordering::SeqCst);
    Box::pin(refused_export_retry(&h)).await;
    assert_eq!(*served.at.lock().unwrap(), None);
    *served.at.lock().unwrap() = Some(base.clone());
    let (_, replay) = h.retry(rejected).await;
    assert_eq!(replay["data"]["disposition"], "rejected", "{replay}");
    assert!(h.env.holds_task().await);

    let operation = Uuid::new_v4();
    let prior = *served.calls.lock().unwrap();
    let (_, body) = h.retry(operation).await;
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert_eq!(*served.calls.lock().unwrap(), prior + 2);
    assert!(!h.env.holds_task().await);
    let (_, replay) = h.retry(operation).await;
    assert_eq!(replay["data"]["disposition"], "confirmed", "{replay}");
    let plan: Value = sqlx::query_scalar(
        "SELECT p.plan FROM retained_local_integrations p JOIN owner_task_retry_intents i USING(operation_id)
         JOIN task_limit_overrides o USING(operation_id)
         WHERE p.operation_id=$1 AND p.predecessor=$2 AND p.report_id=$3 AND i.released_at IS NOT NULL
           AND NOT EXISTS(SELECT FROM owner_task_retry_intents WHERE task_id=p.task_id AND operation_id<>$1 AND released_at IS NOT NULL)
           AND NOT EXISTS(SELECT FROM delivery_pushed_results WHERE attempt_id=$2)
           AND (SELECT count(*) FROM profiled_replacement_releases WHERE task_id=p.task_id)=1")
        .bind(operation).bind(h.attempt).bind(h.result).fetch_one(&h.pool).await.unwrap();
    assert_eq!(plan["evidence"]["source_base"], base);
    assert_eq!(plan["evidence"]["source_head"], base);
    assert_eq!(
        plan["evidence"]["custody"]["unchanged_export"]["id"],
        format!("aq.source-export/{}", h.env.source)
    );
    assert_eq!(plan["patch_base64"], "");
    assert_eq!(h.env.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn export_retry_refuses_a_blocked_report_if_the_task_ref_moved() {
    let h = Box::pin(export_history(
        "Outcome: blocked; Changes: none; Copied: none; missing input",
    ))
    .await;
    h.shown_head(Some("c".repeat(40)));
    Box::pin(refused_export_retry(&h)).await;
}

#[tokio::test]
async fn unchanged_blocked_retry_after_an_expired_offer_requires_owner_approval() {
    let h = Box::pin(checkout_history(
        "Outcome: blocked; Changes: none; Copied: none; Codex exit 0; Result: missing prerequisite",
        Checkout::AfterExpiredOffer,
    ))
    .await;
    assert!(h.env.holds_task().await);
    let untouched: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM delivery_decisions WHERE result_id=$1 AND decision='held' AND reason='policy')
         AND NOT EXISTS(SELECT FROM task_limit_overrides WHERE task_id=$2)
         AND NOT EXISTS(SELECT FROM profiled_replacement_releases WHERE task_id=$2)
         AND NOT EXISTS(SELECT FROM profiled_auto_settlements WHERE report_id=$1)"
    ).bind(h.result).bind(h.task).fetch_one(&h.pool).await.unwrap();
    assert!(untouched);
    let operation = Uuid::new_v4();
    for _ in 0..2 {
        let (_, body) = h.retry(operation).await;
        assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    }
    let plan: Value = sqlx::query_scalar(
        "SELECT plan FROM retained_local_integrations WHERE operation_id=$1 AND predecessor=$2
         AND NOT EXISTS(SELECT FROM delivery_pushed_results WHERE attempt_id=$2)
         AND (SELECT count(*) FROM profiled_replacement_releases WHERE task_id=$3)=1",
    )
    .bind(operation)
    .bind(h.attempt)
    .bind(h.task)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(
        plan["evidence"]["custody"]["unchanged_export"]["id"],
        format!("aq.source-export/{}", h.env.source)
    );
    assert_eq!(plan["evidence"]["source_head"], h.env.checkpoint);
    assert_eq!(plan["patch_base64"], "");
    assert!(!h.env.holds_task().await);
    assert_eq!(h.env.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn export_retry_refuses_a_different_retention_digest_or_an_unresolved_intent() {
    use super::super::super::blocked_unchanged::COPY_BOUND;
    let h = Box::pin(export_history(COPY_BOUND)).await;
    let hot: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(h.attempt)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    let set_hot = async |value: &Value| {
        sqlx::query("UPDATE profiled_authority_hot SET state=$2 WHERE attempt_id=$1")
            .bind(h.attempt)
            .bind(value)
            .execute(&h.pool)
            .await
            .unwrap();
    };
    let mut stale = hot.clone();
    stale["retention"]["receipt"]["digest"] = json!(aq_admission::Digest::of(b"different export"));
    set_hot(&stale).await;
    let rejected = Box::pin(refused_export_retry(&h)).await;
    set_hot(&hot).await;

    // A second admitted request has an unknown result. Never ignore it as
    // though it were the terminal refusal above.
    let other = Uuid::new_v4();
    sqlx::query(
        "WITH copied AS (
           INSERT INTO dashboard_operations(operation_id,principal_id,kind,scope,request_digest,disposition,response,created_at,updated_at)
           SELECT $1,principal_id,kind,scope,request_digest,'unknown',
             (response-'reason')||jsonb_build_object('operation_id',$1::uuid,'disposition','unknown'),created_at,updated_at
           FROM dashboard_operations WHERE operation_id=$2 RETURNING operation_id)
         INSERT INTO owner_task_retry_intents(operation_id,project_id,project_revision,task_id,predecessor,request,next_check_at)
         SELECT copied.operation_id,project_id,project_revision,task_id,predecessor,
           jsonb_set(jsonb_set(request,'{operation_id}',to_jsonb($1::uuid)),'{payload,operation_id}',to_jsonb($1::uuid)),next_check_at
         FROM copied,owner_task_retry_intents i WHERE i.operation_id=$2")
        .bind(other).bind(rejected).execute(&h.pool).await.unwrap();
    Box::pin(refused_export_retry(&h)).await;
}

#[tokio::test]
async fn inherited_checkout_preserves_prior_changes_without_a_new_push() {
    use base64::Engine as _;
    let head = "b".repeat(40);
    let h = Box::pin(checkout_history(
        "Outcome: blocked; Changes: none; Copied: none; deployment evidence unavailable",
        Checkout::Inherited(&head),
    ))
    .await;
    assert!(h.env.holds_task().await);
    assert_eq!(
        aq_server::profiled_execution::replacement::assess_task(&h.env.f.state, h.task, NOW)
            .await
            .unwrap()
            .blocked(),
        Some("lineage_retry_budget_exhausted")
    );
    h.shown_head(Some("c".repeat(40)));
    Box::pin(refused_export_retry(&h)).await;
    h.shown_head(Some(head.clone()));
    let op = Uuid::new_v4();
    for _ in 0..2 {
        let (_, body) = h.retry(op).await;
        assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    }
    let plan: Value = sqlx::query_scalar(
        "SELECT plan FROM retained_local_integrations WHERE operation_id=$1
          AND NOT EXISTS(SELECT FROM delivery_pushed_results WHERE attempt_id=$2)
          AND (SELECT count(*) FROM profiled_replacement_releases WHERE task_id=$3 AND attempt_id=$2)=1",
    )
    .bind(op)
    .bind(h.attempt)
    .bind(h.task)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(plan["evidence"]["source_head"], head);
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(plan["patch_base64"].as_str().unwrap())
            .unwrap(),
        b"retained predecessor changes"
    );
    assert!(!h.env.holds_task().await);
    assert_eq!(h.env.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn inherited_checkout_cannot_release_past_a_writable_sibling() {
    let h = Box::pin(checkout_history(
        "Outcome: blocked; Changes: none; Copied: none; missing input",
        Checkout::Inherited(&"b".repeat(40)),
    ))
    .await;
    let f = &h.env.f;
    let pool = &h.pool;
    let attempt = h.attempt;
    let served = h.env._task_ref.as_ref().unwrap();
    let checkpoint = &h.env.checkpoint;
    sqlx::query("INSERT INTO task_workspace_git_grants(attempt_id,home_project_id,task_id,
            target_project_id,project_revision,repository_id,binding_generation,commit_oid,access,task_ref,checkout_head)
            VALUES($1,$2,$3,$4,1,$5,1,$6,'write',$7,$6)")
            .bind(attempt).bind(f.selection.lineage.project_id).bind(f.selection.lineage.task_id)
            .bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(checkpoint).bind(&served.task_ref)
            .execute(pool).await.unwrap();

    Box::pin(refused_export_retry(&h)).await;
}
