use super::*;

/// P4: a stop before the agent's first turn ("execution permit expired" at zero
/// turns) is a launch failure: no delivery, no budget, and the task is ready again.
#[tokio::test]
async fn zero_turn_permit_expiry_is_a_launch_failure_and_spends_no_budget() {
    use aq_admission::transport::{ProcessOutcome, StopReason};
    use aq_playbook_domain::delivery_store::{DeliveryPort, PgDelivery};

    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../../../protocol/agent-access/v1/fixtures/mutation-delivery.json"
    ))
    .unwrap();
    let profile = fixture["proposal_profiles"][0]["profile"].clone();
    let (f, start, mut report) = Box::pin(prepare_with_policy_checks(
        true,
        false,
        Some(profile.clone()),
        false,
        Some(default_policy("required")),
        true,
    ))
    .await;
    let mut stopped = super::super::super::native_started::stop_request(&start);
    stopped.evidence.reason = StopReason::ExecutionExpiry;
    stopped.agent_turns = Some(0);
    let auth = context(&f).await;
    aq_server::profiled_execution::stopped::record(&f.state, &auth, &stopped)
        .await
        .unwrap();
    report.stop = stopped.evidence;
    report.outcome = ProcessOutcome::Failed;
    report.agent_turns = Some(0);
    report.conclusion = Label::new("Host stop: execution permit expired").unwrap();
    let e = Box::pin(finish_auto_env(
        f,
        report,
        axum::http::StatusCode::OK,
        ReportSource::Pushed { changed: false },
    ))
    .await;
    super::super::replacement::seed_agent_binding(&e, &profile).await;
    let pool = e.f.db.pool().await;
    let task = e.f.selection.lineage.task_id;
    let result = e.report.report_id;
    let attempt = e.report.binding.attempt_id;
    super::super::replacement::seed_native_offer_clock(&pool, attempt).await;
    // No aq.work.result_ready: delivery never sees it, and it cannot complete the task.
    let port = PgDelivery(pool.clone());
    assert!(port.pending(None, 10).await.unwrap().is_empty());
    assert_eq!(complete(&e).await, Settled::Stale);
    let mut db = pool.acquire().await.unwrap();
    assert!(
        aq_machine_control::launch_failure::report_failed(&mut db, result)
            .await
            .unwrap()
    );
    drop(db);
    for _ in 0..2 {
        aq_server::profiled_execution::settlement::record_replacement_facts(&e.f.state, result)
            .await
            .unwrap();
    }
    let mut correction = e.report.clone();
    correction.report_id = Uuid::new_v4();
    correction.operation_id = Uuid::new_v4();
    correction.supersedes = Some(result);
    correction.outcome = ProcessOutcome::Success;
    let auth = context(&e.f).await;
    assert!(matches!(
        results::record(&e.f.state, &auth, &correction).await,
        Err(aq_server::error::AppError::Conflict(_))
    ));
    // No delivery decision and nothing added to the task's returns.
    let (decisions, returns): (i64, Option<i32>) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM delivery_decisions WHERE task_id=$1),\
         (SELECT returns FROM delivery_tasks WHERE task_id=$1)",
    )
    .bind(task)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(decisions, 0);
    assert!(returns.unwrap_or(0) == 0, "{returns:?}");
    let (disposition, reason): (String, String) = sqlx::query_as(
        "SELECT disposition,reason FROM profiled_auto_settlements WHERE report_id=$1",
    )
    .bind(result)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (disposition.as_str(), reason.as_str()),
        (
            "rework_required",
            aq_machine_control::launch_failure::REASON
        )
    );
    let (task_ref, head): (String, String) =
        sqlx::query_as("SELECT task_ref,head FROM delivery_pushed_results WHERE report_id=$1")
            .bind(result)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(task_ref, e._task_ref.unwrap().task_ref);
    assert_eq!(head, e.f.profiled.source.base.hex);
    assert_eq!(e.writes.load(Ordering::SeqCst), 0);
    let mut db = pool.acquire().await.unwrap();
    let priors = aq_profiled_state::replacement_sql::load(&mut db, task)
        .await
        .unwrap();
    let limits = aq_profiled_state::replacement::Limits {
        max_attempts: 1,
        max_uncharged_continuations: 0,
    };
    assert_eq!(
        aq_profiled_state::replacement::charged(&priors, &limits).0,
        0
    );
    assert_eq!(priors[0].attempt_id, attempt);
    assert!(priors[0].holds_task);
    // attempt.show and task.work name it, with the worker's stop text.
    let shown = aq_profiled_state::replacement_sql::early_closure(&mut db, (None, Some(task)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(shown["reason"], aq_machine_control::launch_failure::REASON);
    assert_eq!(shown["detail"], "Host stop: execution permit expired");
    let assessment = aq_profiled_state::replacement::assess(&priors, &limits, NOW + 1);
    let scheduled = assessment.replacement().expect("verified continuation");
    assert_eq!(
        scheduled.retained_source_receipt.id.as_str(),
        format!("aq.git-task-ref/{result}")
    );
    assert!(
        aq_profiled_state::result_reads::reworked_without_facts(&pool, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_recorded_result_waits_with_its_facts_and_no_verdict() {
    let env = auto_env("required", axum::http::StatusCode::OK).await;
    // The duplicate record, now that the source is retained, replaces the facts.
    let auth = context(&env.f).await;
    results::record(&env.f.state, &auth, &env.report)
        .await
        .unwrap();
    let facts = result_facts(&env.f, env.report.report_id)
        .await
        .expect("facts recorded");
    assert_eq!(facts["source"]["operation_id"], json!(env.source));
    assert_eq!(facts["source"]["checkpoint"], json!(env.checkpoint));
    assert_eq!(facts["source"]["changed"], json!(true));
    assert_eq!(facts["outcome"], json!(env.report.outcome));
    assert_eq!(
        facts["accepted"],
        json!({"current_report_head": true, "stopped": true, "cancelled": false, "revoked": false, "holds_task": true})
    );
    assert_eq!(facts["delivery"]["state"], json!("missing"));
    assert!(facts.get("policy_actor").is_none() && facts.get("verdict").is_none());
    // No verdict, publication or completion.
    assert_eq!(settlement_rows(&env.f, env.report.report_id).await, 0);
    assert!(evidence_rows(&env).await.is_empty(), "nothing published");
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    assert!(env.holds_task().await);
    // The release guard still refuses a claim release without a receipt.
    let released =
        sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
            .bind(env.report.binding.attempt_id)
            .execute(&env.f.db.pool().await)
            .await;
    assert!(released.is_err(), "the claim stays until a Graph receipt");
    record_merge(&env).await;
    // The playbook decides it after the merge.
    assert_eq!(complete(&env).await, Settled::Completed);
    assert!(!env.holds_task().await);
}

/// The reasons of the task's work read (`GET .../tasks/{task}/work`),
/// checked against the human-graph-1 schema.
pub(crate) async fn work_reasons(env: &AutoEnv) -> Vec<Value> {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let lineage = &env.f.selection.lineage;
    let app = aq_server::agent_access::human::routes(&env.f.state).with_state(env.f.state.clone());
    let uri = format!(
        "/api/human/projects/{}/tasks/{}/work",
        lineage.project_id, lineage.task_id
    );
    let request = axum::http::Request::get(uri)
        .header("x-aq-dev-email", "owner@localhost")
        .body(axum::body::Body::empty())
        .unwrap();
    let res = app.oneshot(request).await.unwrap();
    let status = res.status();
    let body: Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(status, 200, "{body}");
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../../../../protocol/human-graph/v1/schema.json"
    ))
    .unwrap();
    assert!(
        aq_agent_api::check(&schema, &schema, &body),
        "schema: {body}"
    );
    assert_eq!(body["data"]["readiness"]["state"], "held", "{body}");
    body["data"]["readiness"]["reasons"]
        .as_array()
        .unwrap()
        .clone()
}

/// Spec 0016 section 7 and acceptance 6: with no delivery playbook active
/// the result waits, and the task read says "result ready, no delivery
/// policy"; a decided result is no longer listed as waiting.
#[tokio::test]
async fn the_task_read_says_a_result_waits_without_a_delivery_policy() {
    let (f, _, report) = Box::pin(prepare_with_policy_checks(
        true,
        true,
        Some(read_only_profile()),
        false,
        Some(default_policy("required")),
        true,
    ))
    .await;
    let env = finish_auto_env(
        f,
        report,
        axum::http::StatusCode::OK,
        ReportSource::Pushed { changed: true },
    )
    .await;
    let reasons = work_reasons(&env).await;
    let waiting = (reasons.iter())
        .find(|r| r["code"] == "result_ready_no_delivery_policy")
        .unwrap_or_else(|| panic!("{reasons:?}"));
    assert_eq!(waiting["result_id"], json!(env.report.report_id));
    assert_eq!(waiting["attempt_id"], json!(env.report.binding.attempt_id));
    assert_eq!(waiting["blocker_owner"], "delivery_policy_owner");
    assert_eq!(waiting["wake_condition"], "delivery_policy_activated");
    let message = waiting["message"].as_str().unwrap();
    assert!(message.starts_with("Result ready, no delivery policy"));
    // A playbook's decision ends the wait (here it sends the result back).
    assert_eq!(send_back(&env, "checks_failed").await, Settled::Returned);
    let reasons = work_reasons(&env).await;
    assert!(
        reasons
            .iter()
            .all(|r| r["code"] != "result_ready_no_delivery_policy"),
        "{reasons:?}"
    );
    let replacement = reasons
        .iter()
        .find(|r| r["code"] == "replacement_facts_pending")
        .unwrap_or_else(|| panic!("{reasons:?}"));
    assert_eq!(replacement["result_id"], json!(env.report.report_id));
    assert_eq!(replacement["blocker_owner"], "aq_settlement");
    assert_eq!(
        replacement["wake_condition"],
        "replacement_evidence_reconciliation"
    );
    assert_eq!(
        replacement["missing_evidence"],
        json!(["retained_source", "quiescent_effects"])
    );
}

#[tokio::test]
async fn a_return_with_both_replacement_facts_names_the_scheduler_and_its_wake() {
    let env = Box::pin(super::owner_retry::held_retry_env(
        aq_admission::transport::ProcessOutcome::Failed,
    ))
    .await;
    assert_eq!(send_back(&env, "checks_failed").await, Settled::Returned);
    let reasons = work_reasons(&env).await;
    let replacement = reasons
        .iter()
        .find(|r| r["code"] == "replacement_facts_ready")
        .unwrap_or_else(|| panic!("{reasons:?}"));
    assert_eq!(
        replacement["attempt_id"],
        json!(env.report.binding.attempt_id)
    );
    assert_eq!(replacement["result_id"], json!(env.report.report_id));
    assert_eq!(replacement["blocker_owner"], "aq_scheduler");
    assert_eq!(replacement["wake_condition"], "worker_poll");
    assert_eq!(replacement["missing_evidence"], json!([]));
}

/// The conclusion-text heuristics are gone: a failed report whose agent
/// said it was blocked, or a success that claims changes that did not
/// land, waits like any other result instead of being reworked.
#[tokio::test]
async fn conclusion_text_never_reworks_a_result() {
    use aq_admission::transport::ProcessOutcome;
    for (outcome, changed, conclusion) in [
        (
            ProcessOutcome::Failed,
            false,
            "Outcome: blocked; Changes: none; Copied: none; Claude exit 0; Result: no access to the repo",
        ),
        (
            ProcessOutcome::Success,
            false,
            "Changes: src/lib.rs; Checks: cargo test",
        ),
    ] {
        let (f, _, mut report) = Box::pin(prepare_with_policy_checks(
            true,
            true,
            None,
            false,
            Some(default_policy("not_required")),
            false,
        ))
        .await;
        report.outcome = outcome;
        report.conclusion = Label::new(conclusion).unwrap();
        let env = finish_auto_env(
            f,
            report,
            axum::http::StatusCode::OK,
            ReportSource::Pushed { changed },
        )
        .await;
        let auth = context(&env.f).await;
        results::record(&env.f.state, &auth, &env.report)
            .await
            .unwrap();
        assert_eq!(settlement_rows(&env.f, env.report.report_id).await, 0);
        let facts = result_facts(&env.f, env.report.report_id).await.unwrap();
        assert_eq!(facts["outcome"], json!(outcome));
        if matches!(outcome, ProcessOutcome::Failed) {
            assert!(facts["source"].is_null());
        } else {
            assert_eq!(facts["source"]["changed"], json!(false));
        }
        assert_eq!(env.writes.load(Ordering::SeqCst), 0);
        assert!(env.holds_task().await);
    }
}

#[tokio::test]
async fn replay_of_a_no_changes_report_does_not_bind_a_checkpoint_as_a_delivery_head() {
    let (f, _, mut report) = Box::pin(prepare_with_policy_checks(
        true,
        true,
        None,
        false,
        Some(default_policy("not_required")),
        false,
    ))
    .await;
    report.conclusion = Label::new("Changes: none").unwrap();
    let receipt = Uuid::new_v4();
    let env = finish_auto_env(
        f,
        report,
        axum::http::StatusCode::OK,
        ReportSource::UnverifiedReceipt(receipt),
    )
    .await;
    retained_checkpoint_at(&env.f, &env.report, receipt, &"4".repeat(40)).await;
    results::record(&env.f.state, &context(&env.f).await, &env.report)
        .await
        .unwrap();
    let facts = result_facts(&env.f, env.report.report_id).await.unwrap();
    assert!(facts["source"].is_null());
}

/// Reproduce the worker/server boundary: a stopped handoff names copied dirty
/// files, but no commit or import receipt ever arrives. The report clock, not
/// recovery-loop retries or a new server instance, bounds the custody wait.
async fn interrupted_dirty_handoff(cancelled: bool, retained: bool, missing_ledger: bool) {
    use aq_admission::transport::{ProcessOutcome, StopReason};
    use aq_server::profiled_execution::{cancellation, disposition, replacement, stopped};
    use std::sync::atomic::Ordering;

    let (mut f, start, mut report) = Box::pin(prepare_with_policy_checks(
        true,
        false,
        missing_ledger.then(read_only_profile),
        false,
        Some(default_policy("required")),
        false,
    ))
    .await;
    let attempt = start.binding.attempt_id;
    let task = f.selection.lineage.task_id;
    if cancelled {
        cancellation::cancel(&f.state, attempt, Uuid::new_v4(), "owner stop")
            .await
            .unwrap();
    }
    let mut stop = super::super::super::native_started::stop_request(&start);
    stop.evidence.reason = if cancelled {
        StopReason::Cancellation
    } else {
        StopReason::GuardianFailure
    };
    let auth = context(&f).await;
    if !cancelled {
        // Restart while the old slot still runs. Retain its registration so
        // the recovered stop/report can prove their historical boot afterwards.
        let pool = f.db.pool().await;
        sqlx::query("INSERT INTO execution_attempt_slots(attempt_id,node_id,slot) VALUES($1,$2,1)")
            .bind(attempt)
            .bind(f.node.node_id)
            .execute(&pool)
            .await
            .unwrap();
        let current: Value =
            sqlx::query_scalar("SELECT state FROM execution_nodes WHERE node_id=$1")
                .bind(f.node.node_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let mut registration: aq_admission::transport::Register =
            serde_json::from_value(current["native"]["request"].clone()).unwrap();
        registration.operation_id = Uuid::new_v4();
        aq_server::profiled_execution::registration::register_slots(
            &f.state,
            &auth,
            &registration,
            Some(1),
        )
        .await
        .unwrap();
        registration.operation_id = Uuid::new_v4();
        registration.identity.boot_id = Uuid::new_v4();
        aq_server::profiled_execution::registration::register_slots(
            &f.state,
            &auth,
            &registration,
            Some(1),
        )
        .await
        .unwrap();
        let boot: String = sqlx::query_scalar(
            "SELECT state#>>'{identity,boot_id}' FROM execution_nodes WHERE node_id=$1",
        )
        .bind(f.node.node_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(boot, registration.identity.boot_id.to_string());
        assert_ne!(boot, report.identity.boot_id.to_string());
    }
    stopped::record(&f.state, &auth, &stop).await.unwrap();
    report.stop = stop.evidence;
    report.outcome = ProcessOutcome::Failed;
    report.source_receipt_ids.clear();
    let source = Uuid::new_v4();
    report.conclusion = Label::new("Handoff: work so far was copied back; Changed: src/lib.rs; no source receipt or pushed commit.").unwrap();
    // task_ref clears source IDs; record_unpushed adds the claimed receipt
    // afterwards, before the immutable report is recorded.
    let _peer = record_unpushed(&mut f, &mut report, &auth, retained.then_some(source)).await;
    assert_eq!(
        report.source_receipt_ids,
        Vec::from_iter(retained.then_some(source))
    );
    let receipt = results::record(&f.state, &auth, &report).await.unwrap();
    let pool = f.db.pool().await;
    if retained {
        retained_checkpoint_at(&f, &report, source, &"4".repeat(40)).await;
    }
    // Use a fresh AppState handle after the report, like server recovery after
    // the node stopped. The historical report remains bound to the old boot.
    let state = f.state.clone();
    let limits = aq_role_settings::delivery::DeliveryLimits::default();
    let deadline = receipt.recorded_at_ms + limits.source_reconcile_ms;
    f.time.store((deadline - 1) as i64, Ordering::SeqCst);
    assert!(
        disposition::expire_unavailable(&state, f.actor)
            .await
            .unwrap()
            .is_empty()
    );
    f.time.store(deadline as i64, Ordering::SeqCst);
    if retained || missing_ledger {
        assert!(
            disposition::expire_unavailable(&state, f.actor)
                .await
                .unwrap()
                .is_empty()
        );
        let (held, retention): (bool, Value) = sqlx::query_as(
            "SELECT a.holds_task,h.state->'retention' FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) WHERE attempt_id=$1",
        ).bind(attempt).fetch_one(&pool).await.unwrap();
        assert!(held);
        // A node-interrupted result is an ordinary failed result now: its
        // retention follows delivery, so only a cancellation's is checked here.
        if cancelled {
            assert_eq!(retention["kind"] == "retained", retained);
            if retained {
                assert_eq!(
                    retention["receipt"]["id"],
                    json!(format!("aq.git-import-receipt/{source}"))
                );
            }
        }
        let terminal: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM profiled_stopped_dispositions WHERE attempt_id=$1",
        )
        .bind(attempt)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(terminal, 0);
        if missing_ledger {
            sqlx::query("INSERT INTO task_attempt_recovery(project_id,project_revision,task_id,attempt_id,blocker,owner,action,next_check_at_ms) VALUES($1,1,$2,$3,'replacement_effects_unreconciled','aq_worker','reconcile_worker_effects',$4)")
                .bind(f.selection.lineage.project_id).bind(task).bind(attempt).bind(deadline as i64)
                .execute(&pool).await.unwrap();
            aq_server::profiled_execution::expiry::check_attempt_recovery(&state)
                .await
                .unwrap();
            let (owner, action, evidence): (String, String, Value) = sqlx::query_as(
                "SELECT owner,action,evidence_checked FROM task_attempt_recovery WHERE attempt_id=$1",
            ).bind(attempt).fetch_one(&pool).await.unwrap();
            assert_eq!(owner, "project_supervisor");
            assert_eq!(action, "inspect_unavailable_source");
            assert_eq!(evidence["source_disposition"], "source_unavailable");
        }
        return;
    }
    // The Setting at 0 switches the deadline off: nothing is given up.
    for (source_reconcile_ms, released) in [(0, vec![]), (limits.source_reconcile_ms, vec![task])] {
        let revision = aq_role_settings::delivery_limits(&pool).await.unwrap().1;
        let writer = aq_role_settings::Writer::new(&pool, f.actor, deadline as i64);
        let limits = aq_role_settings::delivery::DeliveryLimits {
            source_reconcile_ms,
            ..limits
        };
        aq_role_settings::save_delivery_limits(writer.edit(revision, Uuid::new_v4()), &limits)
            .await
            .unwrap();
        assert_eq!(
            disposition::expire_unavailable(&state, f.actor)
                .await
                .unwrap(),
            released
        );
    }
    let (held, terminal, hot): (bool, Value, Value) = sqlx::query_as(
        "SELECT a.holds_task,d.receipt,h.state FROM execution_attempts a
         JOIN profiled_stopped_dispositions d USING(attempt_id)
         JOIN profiled_authority_hot h USING(attempt_id) WHERE a.attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!held);
    assert_eq!(terminal["reason"], "source_unavailable");
    let evidence: Value =
        sqlx::query_scalar("SELECT evidence FROM profiled_auto_settlements WHERE report_id=$1")
            .bind(report.report_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(evidence["source_disposition"], "source_unavailable");
    assert_eq!(evidence["stopped"], json!(receipt.stopped_receipt));
    assert_eq!(evidence["source_deadline_ms"], json!(deadline));
    assert_eq!(
        evidence["report"]["id"],
        json!(format!("aq.result-record/{}", report.report_id))
    );
    assert_ne!(
        hot["retention"]["kind"], "retained",
        "source loss must never fabricate a checkpoint"
    );
    assert_eq!(
        replacement::assess_task(&state, task, deadline)
            .await
            .unwrap(),
        replacement::Assessment::Fresh
    );
    assert!(
        disposition::expire_unavailable(&state, f.actor)
            .await
            .unwrap()
            .is_empty(),
        "replay is terminal"
    );
}

#[tokio::test]
async fn cancelled_dirty_handoff_records_terminal_source_unavailable_at_deadline() {
    interrupted_dirty_handoff(true, false, false).await;
}

#[tokio::test]
async fn node_restart_dirty_handoff_records_terminal_source_unavailable_at_deadline() {
    interrupted_dirty_handoff(false, false, false).await;
}

#[tokio::test]
async fn cancelled_handoff_keeps_a_late_confirmed_source_receipt() {
    interrupted_dirty_handoff(true, true, false).await;
}

#[tokio::test]
async fn node_restart_handoff_keeps_a_late_confirmed_source_receipt() {
    interrupted_dirty_handoff(false, true, false).await;
}

#[tokio::test]
async fn source_deadline_never_claims_unobserved_effects_are_quiescent() {
    interrupted_dirty_handoff(true, false, true).await;
}

/// A worker-reported stop with `agent_turns: Some(0)` and the given change.
async fn zero_turn_stop(conclusion: &str, changed: bool) -> AutoEnv {
    stopped_with(conclusion, changed, |_, _| {}).await
}

/// The same stop after `edit` changed the worker's stopped request and result report.
async fn stopped_with(
    conclusion: &str,
    changed: bool,
    edit: impl FnOnce(&mut aq_admission::stopped::Request, &mut ResultReport),
) -> AutoEnv {
    use aq_admission::transport::{ProcessOutcome, StopReason};
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../../../protocol/agent-access/v1/fixtures/mutation-delivery.json"
    ))
    .unwrap();
    let profile = fixture["proposal_profiles"][0]["profile"].clone();
    let (f, start, mut report) = Box::pin(prepare_with_policy_checks(
        true,
        false,
        Some(profile.clone()),
        false,
        Some(default_policy("required")),
        true,
    ))
    .await;
    let mut stopped = super::super::super::native_started::stop_request(&start);
    stopped.evidence.reason = StopReason::Failed;
    stopped.agent_turns = Some(0);
    report.agent_turns = Some(0);
    edit(&mut stopped, &mut report);
    aq_server::profiled_execution::stopped::record(&f.state, &context(&f).await, &stopped)
        .await
        .unwrap();
    report.stop = stopped.evidence;
    report.outcome = ProcessOutcome::Failed;
    report.conclusion = Label::new(conclusion).unwrap();
    let e = Box::pin(finish_auto_env(
        f,
        report,
        axum::http::StatusCode::OK,
        ReportSource::Pushed { changed },
    ))
    .await;
    super::super::replacement::seed_agent_binding(&e, &profile).await;
    let pool = e.f.db.pool().await;
    super::super::replacement::seed_native_offer_clock(&pool, e.report.binding.attempt_id).await;
    e
}

/// P4: a runner that fails before the agent's first turn is a launch failure.
#[tokio::test]
async fn zero_turn_runner_failure_is_a_launch_failure() {
    use aq_playbook_domain::delivery_store::{DeliveryPort, PgDelivery};
    let e = zero_turn_stop("Runner failed: claude exited with status 1", false).await;
    let pool = e.f.db.pool().await;
    let (task, result) = (e.f.selection.lineage.task_id, e.report.report_id);
    // The fixture seeds the agent binding after the report; replay the facts.
    aq_server::profiled_execution::settlement::record_replacement_facts(&e.f.state, result)
        .await
        .unwrap();
    assert!(
        PgDelivery(pool.clone())
            .pending(None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let (disposition, reason): (String, String) = sqlx::query_as(
        "SELECT disposition,reason FROM profiled_auto_settlements WHERE report_id=$1",
    )
    .bind(result)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (disposition.as_str(), reason.as_str()),
        (
            "rework_required",
            aq_machine_control::launch_failure::REASON
        )
    );
    let decisions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM delivery_decisions WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(decisions, 0);
    let mut db = pool.acquire().await.unwrap();
    let priors = aq_profiled_state::replacement_sql::load(&mut db, task)
        .await
        .unwrap();
    let limits = aq_profiled_state::replacement::Limits {
        max_attempts: 1,
        max_uncharged_continuations: 0,
    };
    assert_eq!(
        aq_profiled_state::replacement::charged(&priors, &limits).0,
        0
    );
    assert!(
        aq_profiled_state::replacement::assess(&priors, &limits, NOW + 1)
            .replacement()
            .is_some()
    );
    let shown =
        aq_profiled_state::replacement_sql::inspect(&mut db, e.report.binding.attempt_id, NOW)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(
        shown["closure"]["reason"],
        aq_machine_control::launch_failure::REASON
    );
    assert_eq!(
        shown["closure"]["detail"],
        "Runner failed: claude exited with status 1"
    );
}

/// P4: a zero-turn stop that changed a file stays an ordinary failed result.
#[tokio::test]
async fn zero_turn_stop_with_a_change_is_an_ordinary_failed_result() {
    use aq_playbook_domain::delivery_store::{DeliveryPort, PgDelivery};
    let e = zero_turn_stop("Runner failed after writing a file", true).await;
    let pool = e.f.db.pool().await;
    let result = e.report.report_id;
    let mut db = pool.acquire().await.unwrap();
    assert!(
        !aq_machine_control::launch_failure::report_failed(&mut db, result)
            .await
            .unwrap()
    );
    let pending = PgDelivery(pool.clone()).pending(None, 10).await.unwrap();
    assert!(pending.iter().any(|p| p.result_id == result));
    assert!(
        aq_profiled_state::replacement_sql::early_closure(
            &mut db,
            (None, Some(e.f.selection.lineage.task_id))
        )
        .await
        .unwrap()
        .is_none()
    );
}

/// Self-repair R12: the zero-turn test compares the pushed head with the head the agent
/// started from, after the worker's own merge of main. The push of that merge alone is no
/// change by the agent, so the stop is still a launch failure.
#[tokio::test]
async fn a_zero_turn_stop_that_pushed_only_the_workers_own_merge_is_a_launch_failure() {
    use aq_playbook_domain::delivery_store::{DeliveryPort, PgDelivery};
    // The fixture's changed push is at 4444…; the worker says the agent started there.
    let e = stopped_with(
        "Runner failed: claude exited with status 1",
        true,
        |_, r| {
            r.started_head = Some("4".repeat(40));
        },
    )
    .await;
    let pool = e.f.db.pool().await;
    let mut db = pool.acquire().await.unwrap();
    assert!(
        aq_machine_control::launch_failure::report_failed(&mut db, e.report.report_id)
            .await
            .unwrap()
    );
    let pending = PgDelivery(pool.clone()).pending(None, 10).await.unwrap();
    assert!(pending.is_empty(), "never announced to delivery");
}

/// What a provider-limited result leaves: no charge, no delivery, no streak, and its
/// provider account unavailable until `until` (`reset_reported`: the provider named it).
async fn assert_provider_limited(e: &AutoEnv, until: Option<i64>, reset_reported: bool) {
    use aq_machine_control::launch_failure::PROVIDER_LIMITED;
    use aq_playbook_domain::delivery_store::{DeliveryPort, PgDelivery};
    let pool = e.f.db.pool().await;
    let (task, result) = (e.f.selection.lineage.task_id, e.report.report_id);
    let attempt = e.report.binding.attempt_id;
    // The fixture seeds the agent binding after the report; replay the facts.
    aq_server::profiled_execution::settlement::record_replacement_facts(&e.f.state, result)
        .await
        .unwrap();
    assert!(
        PgDelivery(pool.clone())
            .pending(None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let (disposition, reason): (String, String) = sqlx::query_as(
        "SELECT disposition,reason FROM profiled_auto_settlements WHERE report_id=$1",
    )
    .bind(result)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (disposition.as_str(), reason.as_str()),
        ("rework_required", PROVIDER_LIMITED)
    );
    // The attempt is uncharged and its task is ready for another one.
    let mut db = pool.acquire().await.unwrap();
    let priors = aq_profiled_state::replacement_sql::load(&mut db, task)
        .await
        .unwrap();
    let limits = aq_profiled_state::replacement::Limits {
        max_attempts: 1,
        max_uncharged_continuations: 0,
    };
    assert_eq!(
        aq_profiled_state::replacement::charged(&priors, &limits).0,
        0
    );
    assert!(
        aq_profiled_state::replacement::assess(&priors, &limits, NOW + 1)
            .replacement()
            .is_some()
    );
    let shown = aq_profiled_state::replacement_sql::early_closure(&mut db, (Some(attempt), None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(shown["reason"], PROVIDER_LIMITED);
    // Nothing is added to the node and harness streak, and the task does not count it
    // toward its launch failure bound.
    let streaks: i64 = sqlx::query_scalar("SELECT count(*) FROM node_harness_launch_health")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(streaks, 0);
    let counts = aq_machine_control::attempts::counts(&mut db, task, 8)
        .await
        .unwrap();
    assert_eq!(counts.launch_failures, 0);
    // The limit is on the provider account the attempt ran on.
    let account: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT selection#>>'{choice,provider}',selection#>>'{choice,account_reference}'
           FROM intelligence_attempt_selections WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&pool)
    .await
    .unwrap();
    let limit: Option<(String, String, i64, i64, bool)> = sqlx::query_as(
        "SELECT provider,account_reference,unavailable_until_ms,reported_at_ms,reset_reported
           FROM provider_account_limits WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(&pool)
    .await
    .unwrap();
    let (provider, reference, until_ms, reported_at_ms, named) =
        limit.expect("the account limit is recorded");
    assert_eq!(account, (Some(provider), Some(reference)));
    assert_eq!(named, reset_reported);
    // Without a reset the Setting `provider_limit_recheck_ms` (15 minutes) decides.
    assert_eq!(until_ms, until.unwrap_or(reported_at_ms + 900_000));
}

fn provider_limit(
    turns: u32,
    reset_at_ms: Option<u64>,
) -> impl FnOnce(&mut aq_admission::stopped::Request, &mut ResultReport) {
    move |stopped, report| {
        (stopped.agent_turns, report.agent_turns) = (Some(turns), Some(turns));
        report.provider_limit = Some(aq_admission::transport::ProviderLimit { reset_at_ms });
    }
}

/// Self-repair R11: a provider limit before the agent's first turn makes the provider
/// account unavailable until the reset the provider named; the task is not retried on a
/// charge and the node's launch health is untouched.
#[tokio::test]
async fn a_provider_limit_without_a_turn_is_recorded_on_its_account_until_the_reset() {
    let reset = NOW + 3_600_000;
    let e = stopped_with("Result: rate_limit", false, provider_limit(0, Some(reset))).await;
    assert_provider_limited(&e, Some(reset as i64), true).await;
}

/// Self-repair R11: the same after the agent took turns and pushed work. The attempt is
/// still uncharged and never announced to delivery; its pushed head stays the source the
/// next attempt continues from. The provider named no reset, so the Setting decides.
#[tokio::test]
async fn a_provider_limit_after_turns_is_uncharged_and_keeps_the_pushed_work() {
    let e = stopped_with("Result: rate_limit", true, provider_limit(3, None)).await;
    assert_provider_limited(&e, None, false).await;
    let pool = e.f.db.pool().await;
    let mut db = pool.acquire().await.unwrap();
    let priors = aq_profiled_state::replacement_sql::load(&mut db, e.f.selection.lineage.task_id)
        .await
        .unwrap();
    let limits = aq_profiled_state::replacement::Limits {
        max_attempts: 1,
        max_uncharged_continuations: 0,
    };
    let assessment = aq_profiled_state::replacement::assess(&priors, &limits, NOW + 1);
    assert_eq!(
        assessment
            .replacement()
            .expect("verified continuation")
            .retained_source_receipt
            .id
            .as_str(),
        format!("aq.git-task-ref/{}", e.report.report_id)
    );
}
