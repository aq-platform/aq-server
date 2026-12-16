//! Projection/replay of a native fallback settlement; the immutable obsolete
//! receipt chains themselves are covered in both aq-admission phase families.
use super::*;

#[tokio::test]
async fn obsolete_return_settlement_projects_once_and_preserves_retry_limits() {
    use aq_playbook_domain::delivery_decisions;
    use aq_profiled_state::{graph_completion, replacement};
    use aq_server::playbooks::host_adapters::ServerSettlement;

    let env = auto_env("not_required", axum::http::StatusCode::OK).await;
    let pool = env.f.db.pool().await;
    let (task, attempt, result) = (
        env.f.selection.lineage.task_id,
        env.report.binding.attempt_id,
        env.report.report_id,
    );
    super::super::replacement::seed_native_offer_clock(&pool, attempt).await;
    let mut manifest = env.f.profiled.offer.manifest.clone();
    manifest.terminal.input_enabled = true;
    manifest.harness.harness = Text::new("codex").unwrap();
    manifest.harness.cli_version = Text::new("0.166.0").unwrap();
    manifest.harness.adapter.id = Text::new("aq.codex-result-local-adapter").unwrap();
    let refusal = aq_admission::long_return_refusal(&manifest).unwrap();
    let evidence = json!({"policy_actor":"aq.settlement.default-policy@1",
        "decided_by":"playbook", "decision":"work.return", "reason":refusal.code,
        "requested_reason":"checks_failed", "return_fallback":refusal, "detail":refusal.detail()});
    // Seed the native owner's durable output, then exercise the real return
    // replay, delivery projection, custody facts and task work projections.
    let mut tx = pool.begin().await.unwrap();
    graph_completion::fence_transaction(&mut tx, "aq.settlement-owner.auto.1")
        .await
        .unwrap();
    graph_completion::record_noncompletion(
        &mut tx,
        result,
        attempt,
        (
            "aq.settlement.default-policy@1",
            "rework_required",
            refusal.code,
        ),
        &evidence,
        NOW as i64,
    )
    .await
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();
    let port = ServerSettlement(env.f.state.clone());
    let input = json!({"reason":"checks_failed", "update_from_main":true});
    for _ in 0..2 {
        let answer = delivery_decisions::settle(
            &port,
            &pool,
            || Ok(NOW as i64),
            "work.return",
            &input,
            (task, result),
        )
        .await
        .unwrap();
        assert_eq!(answer.outcome, "returned");
    }
    let decision: (String, String, String, i32) = sqlx::query_as(
        "SELECT d.decision,d.reason,d.detail,t.returns FROM delivery_decisions d JOIN delivery_tasks t USING(task_id) WHERE d.result_id=$1",
    ).bind(result).fetch_one(&pool).await.unwrap();
    assert_eq!(
        (decision.0.as_str(), decision.1.as_str(), decision.3),
        ("returned", "return_harness_ineligible", 1)
    );
    assert!(decision.2.contains("0.166.0"));
    assert!(decision.2.contains(&refusal.accepted_requirement));
    let reasons = work_reasons(&env).await;
    assert!(
        reasons
            .iter()
            .any(|r| r["return_fallback"]["version"] == "0.166.0")
    );
    let (attempts, _) =
        aq_human_work::history::attempts(&pool, env.f.selection.lineage.project_id, task)
            .await
            .unwrap();
    let shown = attempts
        .iter()
        .find(|a| a["attempt_id"] == json!(attempt))
        .unwrap();
    assert_eq!(shown["return_fallback"]["version"], "0.166.0");
    let revision = aq_admission::result_record::report_digest(&env.report).unwrap();
    let page = aq_server::profiled_execution::human_results::read_project(
        &env.f.state,
        env.f.selection.lineage.project_id,
        None,
        None,
        Some((result, revision.as_str())),
    )
    .await
    .unwrap();
    assert_eq!(
        page.items[0].return_fallback.as_ref().unwrap()["version"],
        "0.166.0"
    );
    let mut db = pool.acquire().await.unwrap();
    let history = aq_profiled_state::replacement_sql::load(&mut db, task)
        .await
        .unwrap();
    let limits = replacement::Limits {
        max_attempts: 2,
        max_uncharged_continuations: 0,
        launch_retry_backoff: Default::default(),
    };
    assert!(
        replacement::assess(&history, &limits, NOW + 1)
            .replacement()
            .is_some()
    );
    assert_eq!(
        replacement::assess(
            &history,
            &replacement::Limits {
                max_attempts: 1,
                ..limits
            },
            NOW + 1
        ),
        replacement::Assessment::Blocked("lineage_retry_budget_exhausted")
    );
    assert!(
        env.holds_task().await,
        "the replacement owner still owns claim release"
    );
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
}

#[test]
fn fallback_reason_fits_task_work_and_history_contracts() {
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../../../../protocol/human-graph/v1/schema.json"
    ))
    .unwrap();
    let reason = json!({"code":"return_harness_ineligible", "harness":"codex",
        "version":"0.166.0", "adapter":"aq.codex-result-local-adapter",
        "accepted_requirement":"interactive Codex 0.177.3 with aq.codex-result-local-adapter"});
    let waiting = json!({"code":"replacement_facts_ready", "attempt_id":Uuid::nil(),
        "result_id":Uuid::nil(), "return_fallback":reason, "message":"Replacement follows normal retry and custody rules."});
    assert!(aq_agent_api::check(
        &schema,
        &schema["components"]["schemas"]["HumanResultHoldReason"],
        &waiting
    ));
    let attempt = json!({"attempt_id":Uuid::nil(), "session_id":Uuid::nil(),
        "holds_task":true, "status":"finished", "return_fallback":reason});
    assert!(aq_agent_api::check(
        &schema,
        &schema["components"]["schemas"]["HumanHistory"]["properties"]["attempts"]["items"],
        &attempt
    ));
    let mut missing = reason;
    missing
        .as_object_mut()
        .unwrap()
        .remove("accepted_requirement");
    assert!(!aq_agent_api::check(
        &schema,
        &schema["components"]["schemas"]["HumanReturnHarnessFallback"],
        &missing
    ));
}
