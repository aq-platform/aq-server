//! SQL/HTTP owner-seam qualification. Git replies and worker reports are
//! synthetic here; aq-delivery's local_integration tests use an actual bare repo.
use super::*;
use aq_delivery::local_integration::{Plan, required_check};
use aq_server::profiled_execution::{
    human_results,
    integration_receipts::{self, Caller, Submission},
    replacement,
};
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
    let (original, env, plan, _) = Box::pin(recovered_with(human, None)).await;
    (original, env, plan)
}

/// [`recovered`], where the integration attempt may first submit its own
/// receipt (`early`: head and exit code) while it runs, before its result.
async fn recovered_with(
    human: bool,
    early: Option<(String, i32)>,
) -> (AutoEnv, AutoEnv, Plan, Option<Value>) {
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
    let early = match early {
        None => None,
        Some((head, exit)) => {
            bind_integration(&pool, plan.operation, report.binding.attempt_id).await;
            let caller = attempt_caller(&f, &report);
            let answer = integration_receipts::submit(&f.state, caller, submission(&head, exit))
                .await
                .unwrap();
            assert_eq!(answer["result_recorded"], false, "{answer}");
            assert!(answer["settlement"].is_null());
            Some(answer)
        }
    };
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
    bind_integration(&pool, plan.operation, integrated.report.binding.attempt_id).await;
    (original, integrated, plan, early)
}

async fn bind_integration(pool: &sqlx::PgPool, operation: Uuid, attempt: Uuid) {
    sqlx::query(
        "INSERT INTO retained_local_integration_attempts(operation_id,attempt_id) VALUES($1,$2) ON CONFLICT DO NOTHING",
    )
    .bind(operation)
    .bind(attempt)
    .execute(pool)
    .await
    .unwrap();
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

/// The integration attempt as its credential binds it (assignment generation 2).
fn attempt_caller(f: &Fixture, report: &ResultReport) -> Caller {
    Caller {
        attempt_id: report.binding.attempt_id,
        task_id: f.selection.lineage.task_id,
        project_id: f.selection.lineage.project_id,
        assignment_generation: report.binding.assignment_generation,
    }
}

fn submission(head: &str, exit: i32) -> Submission {
    serde_json::from_value(json!({"assignment_generation":2,"head":head,
        "commands":[{"command":"cargo nextest run --workspace","exit_code":0},{"command":"cargo clippy --workspace","exit_code":exit}]}))
    .unwrap()
}

async fn refusal(env: &AutoEnv, caller: Caller, q: Submission) -> String {
    match integration_receipts::submit(&env.f.state, caller, q).await {
        Err(aq_server::error::AppError::Conflict(reason)) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Publishes the settled head on fast-forward main as the owner path does.
async fn publish_and_confirm(env: &AutoEnv, plan: &Plan) {
    let pool = env.f.db.pool().await;
    sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{publication}',$2) WHERE project_id=$1")
        .bind(plan.project).bind(json!({"mode":"fast_forward","target":"refs/heads/main"})).execute(&pool).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("git.sock");
    let delivery = aq_delivery::DeliveryService::new(pool.clone(), &socket);
    let base = admitted(env).await.resolved_object.hex;
    let candidate = "8".repeat(40);
    let peer = git_peer(pool.clone(), socket, vec![ready_candidate(&candidate), json!({"ok":true,"result":{"outcome":"applied","target":"refs/heads/main","old":{"algorithm":"sha1","hex":base},"new":{"algorithm":"sha1","hex":candidate},"acknowledged_at":"2026-12-05T00:00:00Z"}})]).await;
    let settled =
        settlement::publication::deliver_then_settle(&env.f.state, &delivery, env.report.report_id)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(
        settled.disposition,
        AutoDisposition::Confirmed,
        "{settled:?}"
    );
    let requests = peer.await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["operation"] == "publish")
            .count(),
        1
    );
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
}

/// Task 7fd5e680: the integration attempt records its own exact-head CI
/// receipt while it runs; its result then settles with no supervisor relay.
#[tokio::test]
async fn integration_attempt_receipt_before_its_result_settles_without_a_supervisor() {
    let head = "4".repeat(40);
    let (original, env, plan, early) =
        Box::pin(recovered_with(false, Some((head.clone(), 0)))).await;
    let early = early.unwrap();
    assert_eq!(early["verdict"], "passed");
    assert_eq!(early["receipt"]["head"], head);
    assert_eq!(env.checkpoint, head);
    let s = env.settle().await;
    assert_eq!(
        s.reason.as_deref(),
        Some("delivery_evidence_missing"),
        "{s:?}"
    );
    // The evidence names the attempt's receipt; no owner attestation exists.
    let owner: i64 =
        sqlx::query_scalar("SELECT count(*) FROM profiled_check_evidence WHERE attempt_id=$1")
            .bind(env.report.binding.attempt_id)
            .fetch_one(&env.f.db.pool().await)
            .await
            .unwrap();
    assert_eq!(owner, 0);
    publish_and_confirm(&env, &plan).await;
    assert_eq!(
        original.settle().await.reason.as_deref(),
        Some("delivery_unpublished")
    );
}

/// After its result is recorded the receipt must name the retained head and
/// the current generation, settles at once, and is immutable per head.
#[tokio::test]
async fn integration_attempt_receipt_after_its_result_binds_head_and_generation() {
    let (_original, env, plan) = Box::pin(recovered(false)).await;
    assert_eq!(
        env.settle().await.reason.as_deref(),
        Some("required_check_evidence_missing")
    );
    let caller = attempt_caller(&env.f, &env.report);
    let other = refusal(&env, caller, submission(&"f".repeat(40), 0)).await;
    assert!(
        other.contains("is not the result's retained head"),
        "{other}"
    );
    let mut stale = submission(&env.checkpoint, 0);
    stale.assignment_generation = 1;
    let reason = refusal(&env, caller, stale).await;
    assert!(reason.contains("stale assignment generation 1"), "{reason}");
    let old = Caller {
        assignment_generation: 1,
        ..caller
    };
    let mut old_submission = submission(&env.checkpoint, 0);
    old_submission.assignment_generation = 1;
    let reason = refusal(&env, old, old_submission).await;
    assert!(reason.contains("another assignment"), "{reason}");
    for _ in 0..2 {
        let answer =
            integration_receipts::submit(&env.f.state, caller, submission(&env.checkpoint, 0))
                .await
                .unwrap();
        assert_eq!(answer["verdict"], "passed");
        assert_eq!(answer["result_recorded"], true);
        assert_eq!(
            answer["settlement"]["reason"], "delivery_evidence_missing",
            "{answer}"
        );
    }
    let changed = refusal(&env, caller, submission(&env.checkpoint, 1)).await;
    assert!(changed.contains("a different receipt"), "{changed}");
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    publish_and_confirm(&env, &plan).await;
}

/// Evidence for another head, a stale generation, another task's or a
/// non-integration attempt is refused or never applied.
#[tokio::test]
async fn integration_attempt_receipts_refuse_other_heads_generations_and_attempts() {
    let (original, env, plan, _) = Box::pin(recovered_with(false, Some(("f".repeat(40), 0)))).await;
    // Recorded while the attempt ran, but for a head it did not hand in.
    assert_eq!(
        env.settle().await.reason.as_deref(),
        Some("required_check_evidence_missing")
    );
    // A receipt of an earlier assignment generation is never applied.
    let pool = env.f.db.pool().await;
    sqlx::query("INSERT INTO retained_integration_attempt_receipts(attempt_id,head,assignment_generation,integration_operation,operation_id,verdict,commands,recorded_at_ms) VALUES($1,$2,1,$3,$4,'passed',$5,$6)")
        .bind(env.report.binding.attempt_id).bind(&env.checkpoint).bind(plan.operation).bind(Uuid::new_v4())
        .bind(json!([{"command":"repository CI","exit_code":0}])).bind(NOW as i64)
        .execute(&pool).await.unwrap();
    assert_eq!(
        env.settle().await.reason.as_deref(),
        Some("required_check_evidence_missing")
    );
    // The predecessor is not an integration attempt; another task has none.
    let predecessor = Caller {
        attempt_id: original.report.binding.attempt_id,
        assignment_generation: original.report.binding.assignment_generation,
        ..attempt_caller(&env.f, &env.report)
    };
    let mut q = submission(&original.checkpoint, 0);
    q.assignment_generation = predecessor.assignment_generation;
    let reason = refusal(&env, predecessor, q).await;
    assert!(
        reason.contains("not the current retained integration attempt"),
        "{reason}"
    );
    let foreign = Caller {
        task_id: Uuid::new_v4(),
        ..attempt_caller(&env.f, &env.report)
    };
    let reason = refusal(&env, foreign, submission(&env.checkpoint, 0)).await;
    assert!(reason.contains("does not belong to this task"), "{reason}");
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retained_integration_attempt_receipts WHERE attempt_id=$1",
    )
    .bind(original.report.binding.attempt_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 0);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    assert!(env.holds_task().await);
    assert_eq!(
        original.settle().await.reason.as_deref(),
        Some("delivery_unpublished")
    );
}

#[tokio::test]
async fn red_integration_attempt_receipt_stays_scoped_to_that_attempt() {
    let (original, env, _plan, early) =
        Box::pin(recovered_with(false, Some(("4".repeat(40), 1)))).await;
    assert_eq!(early.unwrap()["verdict"], "failed");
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
    assert_eq!(
        original.settle().await.reason.as_deref(),
        Some("delivery_unpublished")
    );
}

#[tokio::test]
async fn integration_attempt_receipt_never_approves_a_pending_human_phase() {
    let (_original, env, _plan) = Box::pin(recovered(true)).await;
    let caller = attempt_caller(&env.f, &env.report);
    let answer = integration_receipts::submit(&env.f.state, caller, submission(&env.checkpoint, 0))
        .await
        .unwrap();
    assert_eq!(answer["verdict"], "passed");
    assert!(answer["settlement"].is_null(), "{answer}");
    assert!(env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    assert_eq!(settlement_rows(&env.f, env.report.report_id).await, 0);
}
