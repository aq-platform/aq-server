//! SQL/HTTP owner-seam qualification. Git replies and worker reports are
//! synthetic here; aq-delivery's local_integration tests use an actual bare repo.
use super::*;
use aq_delivery::local_integration::{Plan, required_check};
use aq_server::profiled_execution::{human_results, replacement};
use base64::Engine;
use tower::ServiceExt;

async fn unpublished() -> (
    AutoEnv,
    Value,
    replacement::Replacement,
    aq_machine_control::fresh::FreshStart,
) {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../../protocol/agent-access/v1/fixtures/mutation-delivery.json"
    ))
    .unwrap();
    let mut profile = fixture["proposal_profiles"][0]["profile"].clone();
    profile["capabilities"] = json!(["read.get", "read.context"]);
    let original = Box::pin(auto_env_source(
        "required",
        axum::http::StatusCode::OK,
        ReportSetup {
            keep_checks: false,
            graph_profile: Some(profile.clone()),
            ..ReportSetup::default()
        },
    ))
    .await;
    super::replacement::seed_agent_binding(&original, &profile).await;
    super::replacement::seed_native_offer_clock(
        &original.f.db.pool().await,
        original.report.binding.attempt_id,
    )
    .await;
    original.delivery("unpublished").await;
    let s = original.settle().await;
    assert_eq!(s.reason.as_deref(), Some("delivery_unpublished"));
    let state = &original.f.state;
    let task = original.f.selection.lineage.task_id;
    let replacement::Assessment::Replace(release) =
        replacement::fresh_predecessor(state, task, NOW)
            .await
            .unwrap()
    else {
        panic!("stopped unpublished work must be recoverable");
    };
    let fresh = aq_machine_control::fresh::FreshStart {
        operation_id: Uuid::new_v4(),
        hold_code: aq_machine_control::fresh::UNPUBLISHED_HOLD.into(),
        reason: "integrate retained result on current main".into(),
        actor: "owner@localhost".into(),
        recorded_at_ms: NOW as i64,
        project_revision: 1,
    };
    (original, profile, *release, fresh)
}

#[tokio::test]
async fn fresh_retry_preserves_a_recorded_result_with_a_missing_head() {
    let (original, _, release, fresh) = Box::pin(unpublished()).await;
    let pool = original.f.db.pool().await;
    // Simulate an inconsistent head index while retaining the immutable report.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(
        sqlx::query("DELETE FROM profiled_result_heads WHERE attempt_id=$1")
            .bind(release.predecessor)
            .execute(&mut *tx)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    tx.commit().await.unwrap();

    let result = replacement::release_as(
        &original.f.state,
        original.f.selection.lineage.task_id,
        &release,
        Some(&fresh),
        None,
    )
    .await;
    assert!(matches!(
        result,
        Err(aq_server::error::AppError::Conflict(ref reason))
            if reason == "retained local integration input changed or unavailable"
    ));
    let held: bool =
        sqlx::query_scalar("SELECT holds_task FROM execution_attempts WHERE attempt_id=$1")
            .bind(release.predecessor)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(held);
}

async fn recovered(human: bool) -> (AutoEnv, AutoEnv, Plan) {
    // Run the original attempt on its own poll stack, as it runs before the recovery attempt.
    let runtime = tokio::runtime::Handle::current();
    let (original, profile, release, fresh) =
        tokio::task::spawn_blocking(move || runtime.block_on(unpublished()))
            .await
            .unwrap();
    let state = &original.f.state;
    let task = original.f.selection.lineage.task_id;
    // The original fixture uses immutable source; inject only the newly
    // introduced retained-input seam, after the real fresh-release owner.
    replacement::release_as(state, task, &release, Some(&fresh), None)
        .await
        .unwrap();
    let pool = original.f.db.pool().await;
    let mut tx = pool.begin().await.unwrap();
    let r = results::load_locked(state, &mut tx, original.report.report_id)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    let bytes = b"retained binary patch fixture";
    let plan = Plan {
        operation: fresh.operation_id,
        predecessor: release.predecessor,
        report: r.report.report_id,
        revision: r.receipt.report_digest.as_str().into(),
        project: r.spec.source.project_id,
        repository: r.spec.source.repository_id,
        generation: r.spec.source.repository_binding_generation,
        task: r.spec.task,
        source_operation: original.source,
        source_base: r.spec.source.resolved_object.hex,
        source_head: original.checkpoint.clone(),
        original_content: json!({"title":"original task"}),
        original_criteria: json!(r.outcome.acceptance_criteria),
        original_checks: vec![],
        original_conclusion: r.report.conclusion.as_str().into(),
        patch_sha256: Digest::of(bytes).as_str().into(),
        patch_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
    };
    assert!(plan.validate());
    let mut body = json!(plan);
    body.sort_all_objects();
    sqlx::query("INSERT INTO retained_local_integrations(operation_id,predecessor,report_id,task_id,plan,plan_digest) VALUES($1,$2,$3,$4,$5,$6)")
        .bind(plan.operation).bind(plan.predecessor).bind(plan.report).bind(task).bind(&body)
        .bind(Digest::of(&serde_json::to_vec(&body).unwrap()).as_str()).execute(&pool).await.unwrap();
    let mut f = Box::pin(common::profiled::fixture_on(
        original.f.db.clone(),
        Some((original.f.actor, original.f.selection.lineage.clone())),
    ))
    .await;
    f.state.config = original.f.state.config.clone();
    f.profiled.source = original.f.profiled.source.clone();
    f.profiled.offer.binding.assignment_generation = 2;
    f.profiled.offer.manifest.bindings.assignment_generation = 2;
    for session in [
        &mut f.profiled.offer.binding.session,
        &mut f.profiled.offer.manifest.bindings.session,
    ] {
        if let aq_session_protocol::SessionIdentity::Remote {
            assignment_generation,
            ..
        } = session
        {
            *assignment_generation = 2;
        }
    }
    let (f, _, report) = Box::pin(prepare_on_checks(
        f,
        true,
        true,
        Some(profile.clone()),
        false,
        Some(if human {
            settlement_owner39::policy()
        } else {
            default_policy("required")
        }),
        true,
        Some((vec![required_check()], human)),
    ))
    .await;
    let integrated = if human {
        human_env(f, report).await
    } else {
        Box::pin(finish_auto_env(
            f,
            report,
            axum::http::StatusCode::OK,
            ReportSource::Legacy { changed: true },
        ))
        .await
    };
    super::replacement::seed_agent_binding(&integrated, &profile).await;
    super::replacement::seed_native_offer_clock(&pool, integrated.report.binding.attempt_id).await;
    sqlx::query(
        "INSERT INTO retained_local_integration_attempts(operation_id,attempt_id) VALUES($1,$2)",
    )
    .bind(plan.operation)
    .bind(integrated.report.binding.attempt_id)
    .execute(&pool)
    .await
    .unwrap();
    (original, integrated, plan)
}

async fn receipt(
    env: &AutoEnv,
    operation: Uuid,
    head: &str,
    exit: i32,
) -> (axum::http::StatusCode, Value) {
    let pool = env.f.db.pool().await;
    let revision: String =
        sqlx::query_scalar("SELECT report_digest FROM profiled_result_reports WHERE report_id=$1")
            .bind(env.report.report_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let path = format!(
        "/api/projects/{}/results/{}/revisions/{revision}/integration/check",
        env.f.selection.lineage.project_id, env.report.report_id
    );
    let response = human_results::routes().with_state(env.f.state.clone()).oneshot(
        axum::http::Request::builder().method("POST").uri(path).header("content-type", "application/json")
            .body(axum::body::Body::from(json!({"operation_id":operation,"head":head,"commands":[{"command":"repository CI","exit_code":exit}]}).to_string())).unwrap()
    ).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn human_env(mut f: Fixture, mut report: ResultReport) -> AutoEnv {
    let source = Uuid::new_v4();
    report.source_receipt_ids.push(source);
    let auth = context(&f).await;
    results::record(&f.state, &auth, &report).await.unwrap();
    let checkpoint = retained_checkpoint(&f, &report, source, true).await;
    let version = f.profiled.offer.manifest.bindings.task_revision;
    let graph = GraphPeer::install(&mut f, version, axum::http::StatusCode::OK).await;
    AutoEnv {
        f,
        report,
        source,
        checkpoint,
        check_id: required_check().id.as_str().into(),
        validator: required_check().validator.digest.as_str().into(),
        expected_version: version,
        writes: graph.writes,
        bodies: graph.bodies,
        recovery: graph.recovery,
        _directory: graph.directory,
        _task_ref: None,
    }
}

#[tokio::test]
async fn recovered_result_requires_exact_ci_then_publishes_and_settles_once() {
    let (original, env, plan) = Box::pin(recovered(false)).await;
    let original_bytes: Vec<u8> =
        sqlx::query_scalar("SELECT report_bytes FROM profiled_result_reports WHERE report_id=$1")
            .bind(plan.report)
            .fetch_one(&env.f.db.pool().await)
            .await
            .unwrap();
    let s = env.settle().await;
    assert_eq!(s.reason.as_deref(), Some("required_check_evidence_missing"));
    let operation = Uuid::new_v4();
    assert_eq!(
        receipt(&env, operation, &"f".repeat(40), 0).await.0,
        axum::http::StatusCode::CONFLICT
    );
    for _ in 0..2 {
        let (status, body) = receipt(&env, operation, &env.checkpoint, 0).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["verdict"], "passed");
    }
    let pool = env.f.db.pool().await;
    let repository = admitted(&env).await.repository_id;
    sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{publication}',$2) WHERE project_id=$1")
        .bind(plan.project).bind(json!({"mode":"fast_forward","target":"refs/heads/main"})).execute(&pool).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("git.sock");
    let delivery = aq_delivery::DeliveryService::new(pool.clone(), &socket);
    let base = admitted(&env).await.resolved_object.hex;
    let candidate = "8".repeat(40);
    let peer = git_peer(pool.clone(), socket, vec![ready_candidate(&candidate), json!({"ok":true,"result":{"outcome":"applied","target":"refs/heads/main","old":{"algorithm":"sha1","hex":base},"new":{"algorithm":"sha1","hex":candidate},"acknowledged_at":"2026-12-05T00:00:00Z"}})]).await;
    for _ in 0..2 {
        let settled = settlement::publication::deliver_then_settle(
            &env.f.state,
            &delivery,
            env.report.report_id,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(settled.disposition, AutoDisposition::Confirmed);
    }
    let requests = peer.await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["operation"] == "publish")
            .count(),
        1
    );
    assert_eq!(requests[1]["repository_id"], repository.to_string());
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    let attempts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retained_local_integration_attempts WHERE operation_id=$1",
    )
    .bind(plan.operation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(attempts, 1);
    let unchanged: Vec<u8> =
        sqlx::query_scalar("SELECT report_bytes FROM profiled_result_reports WHERE report_id=$1")
            .bind(plan.report)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(unchanged, original_bytes);
    assert_eq!(
        original.settle().await.reason.as_deref(),
        Some("delivery_unpublished")
    );
}

#[tokio::test]
async fn red_integration_ci_stays_unpublished_and_a_second_attempt_is_refused() {
    let (_original, env, _plan) = Box::pin(recovered(false)).await;
    let (status, body) = receipt(&env, Uuid::new_v4(), &env.checkpoint, 1).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["verdict"], "failed");
    assert_eq!(
        env.settle().await.reason.as_deref(),
        Some("required_check_failed")
    );
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    assert!(evidence_rows(&env).await.is_empty());
    let assessment = replacement::assess_task(&env.f.state, env.f.selection.lineage.task_id, NOW)
        .await
        .unwrap();
    assert_eq!(
        assessment.blocked(),
        Some("retained_integration_attempt_exhausted")
    );
}

#[tokio::test]
async fn integration_ci_never_approves_a_pending_human_phase() {
    let (_original, env, _plan) = Box::pin(recovered(true)).await;
    let (status, body) = receipt(&env, Uuid::new_v4(), &env.checkpoint, 0).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["verdict"], "passed");
    assert!(body["settlement"].is_null());
    assert!(env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    assert_eq!(settlement_rows(&env.f, env.report.report_id).await, 0);
}

#[tokio::test]
async fn a_changed_task_cannot_silently_complete_after_integration_ci() {
    let (_original, env, _plan) = Box::pin(recovered(false)).await;
    env.recovery.cas.store(true, Ordering::SeqCst);
    env.recovery
        .edit_task(|task| task["body"] = json!("changed requirements"));
    let (status, body) = receipt(&env, Uuid::new_v4(), &env.checkpoint, 0).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    env.delivery("published").await;
    let s = env.settle().await;
    assert_ne!(s.disposition, AutoDisposition::Confirmed);
    assert!(env.holds_task().await);
}
