use super::*;
use aq_admission::{
    control::{ControlReply, decode_reply},
    transport::Feature,
};
use aq_server::{build_admin_router, stall::followthrough};
use aq_stall_ladder::followthrough::{Ledger, Outcome, TaskState};
use axum::{Router, http::StatusCode, routing::get};
use std::time::{Duration, Instant};

const OVERDUE: u64 = NOW + 60 * 60_000;

async fn authorize(held: &Held) -> sqlx::PgPool {
    let f = &held.env.f;
    let pool = f.db.pool().await;
    f.time.store(OVERDUE as i64, Ordering::SeqCst);
    common::supervisor::session_token(&pool, Some(f.selection.lineage.project_id), OVERDUE - 1)
        .await;
    pool
}

pub(super) async fn sweep(held: &Held) {
    let state = &held.env.f.state;
    followthrough::sweep(state, &build_admin_router(state.clone()))
        .await
        .unwrap();
}

pub(super) async fn ledger(pool: &sqlx::PgPool) -> Ledger {
    let sqlx::types::Json(ledger) =
        sqlx::query_scalar("SELECT ledger FROM supervisor_followthrough WHERE singleton")
            .fetch_one(pool)
            .await
            .unwrap();
    ledger
}

async fn held_for(held: &Held, pool: &sqlx::PgPool, reason: &str) {
    sweep(held).await;
    let ledger = ledger(pool).await;
    assert!(
        ledger
            .findings
            .values()
            .any(|f| f.evidence.iter().any(|e| e.contains(reason))),
        "{reason}: {ledger:?}"
    );
    assert_eq!(held.receipts().await, 0);
    assert_eq!(held.env.writes.load(Ordering::SeqCst), 0);
    assert!(held.env.holds_task().await);
}

async fn attest(held: &Held, pool: &sqlx::PgPool, head: &str, exit: i32) {
    use aq_delivery::local_integration as ci;
    let evidence = json!({
        "kind":"owner_or_project_supervisor_ci_attestation",
        "head":head,"commands":[{"command":"protected CI fixture","exit_code":exit}],
    });
    sqlx::query("INSERT INTO profiled_check_evidence(attempt_id,check_id,source_operation_id,checkpoint,validator_digest,verdict,evidence,recorded_at_ms)
                 VALUES($1,$2,$3,$4,$5,$6,$7,$8)")
        .bind(held.env.report.binding.attempt_id)
        .bind(ci::CHECK)
        .bind(Uuid::new_v4())
        .bind(head)
        .bind(ci::required_check().validator.digest.as_str())
        .bind(if exit == 0 { "passed" } else { "failed" })
        .bind(evidence)
        .bind((held.env.f.state.clock)().timestamp_millis())
        .execute(pool)
        .await
        .unwrap();
}

/// Task 25a7152b (#557) landed before later edits to its original paths.
#[tokio::test]
async fn task_25a7152b_releases_the_changed_head_hold_after_protected_main_ci() {
    use aq_delivery::commands::PR_HEAD_HOLD;

    let held = Box::pin(granted()).await;
    path_proof::history(
        &held,
        path_proof::LaterPath::Edited,
        path_proof::Evidence::Complete,
    );
    held.refused(
        held.receipt(Uuid::new_v4(), 0),
        "an original path changed on published main",
    )
    .await;
    let env = &held.env;
    let pool = authorize(&held).await;
    let task = env.f.selection.lineage.task_id;
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms)
         VALUES($1,$2,'held',$3,$4)",
    )
    .bind(env.report.report_id)
    .bind(task)
    .bind(PR_HEAD_HOLD)
    .bind(NOW as i64)
    .execute(&pool)
    .await
    .unwrap();

    held.git.contains.store(false, Ordering::SeqCst);
    sweep(&held).await;
    assert_eq!(held.decision().await.as_deref(), Some("held"));
    assert_eq!(held.receipts().await, 0);
    assert!(env.holds_task().await);

    held.git.contains.store(true, Ordering::SeqCst);
    attest(&held, &pool, MAIN, 1).await;
    sweep(&held).await;
    assert_eq!(held.receipts().await, 0);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    assert!(env.holds_task().await);

    env.f.time.fetch_add(1, Ordering::SeqCst);
    attest(&held, &pool, MAIN, 0).await;
    sweep(&held).await;
    let evidence: Value =
        sqlx::query_scalar("SELECT evidence FROM delivery_ancestry_receipts WHERE report_id=$1")
            .bind(env.report.report_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(evidence["original_head"], held.head);
    assert_eq!(evidence["published_head"], MAIN);
    assert_eq!(evidence["ancestry_basis"], PR_HEAD_HOLD);
    assert!(evidence["patches"].is_null());
    assert_eq!(held.decision().await.as_deref(), Some("completed"));
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert!(!env.holds_task().await);
    let attempts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(attempts, 1);
}

#[tokio::test]
async fn supervisor_refreshes_no_grant_main_and_recovers_with_exact_ci() {
    let case = Box::pin(retained::NamedMain::new()).await;
    let held = &case.held;
    let env = &held.env;
    let pool = authorize(held).await;
    env.assert_not_completed(
        &env.settle().await,
        AutoDisposition::Held,
        "required_check_evidence_missing",
    )
    .await;
    let old = case.latest().await;
    attest(held, &pool, &old.head, 0).await;
    let head = case.remote.write("unrelated", "second main\n").commit();

    case.available(false);
    held_for(held, &pool, "cannot refresh published main").await;
    assert_eq!(case.latest().await, old);
    case.available(true);
    held_for(
        held,
        &pool,
        "no onboarded protected default branch for synced main",
    )
    .await;
    assert_eq!(case.latest().await.head, head);
    assert!(retained::landings(held).await.is_empty());

    attest(held, &pool, &head, 1).await;
    held_for(held, &pool, &format!("{} at {head}", observed::CI_FAILED)).await;
    env.f.time.fetch_add(1, Ordering::SeqCst);
    attest(held, &pool, &head, 0).await;
    sweep(held).await;

    let landings = retained::landings(held).await;
    assert_eq!(landings.len(), 1);
    assert_eq!(landings[0]["main_sync"]["head"], head);
    assert_eq!(landings[0]["published_head"], head);
    assert_eq!(landings[0]["commands"][0]["exit_code"], 0);
    assert_eq!(
        settlement_row(&env.f, env.report.report_id).await.0,
        "confirmed"
    );
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert!(!env.holds_task().await);
    assert!(evidence_rows(env).await.is_empty());
}

#[tokio::test]
async fn supervisor_keeps_publication_human_patch_and_ci_gates() {
    let held = Box::pin(granted()).await;
    held.history(intact());
    let env = &held.env;
    let pool = authorize(&held).await;
    let report = env.report.report_id;
    let task = env.f.selection.lineage.task_id;

    let (namespace, publish) = (Uuid::new_v4(), Uuid::new_v4());
    let lineage = &env.f.selection.lineage;
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest) VALUES($1,1,'ancestry',$2,$3,$4,repeat('a',64),repeat('b',64))")
        .bind(namespace).bind(lineage.workspace_id).bind(lineage.project_id).bind(env.f.actor)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,created_at_ms) VALUES($1,$2,1,$3,'branch.publish',$4,0,$5,'running',$6)")
        .bind(publish).bind(namespace).bind(publish.to_string()).bind(task.to_string())
        .bind(json!({"result_ready":{"result_id":report,"attempt_id":env.report.binding.attempt_id,
            "task_id":task,"project_id":lineage.project_id},"result_head":held.head}))
        .bind(NOW as i64).execute(&pool).await.unwrap();
    held_for(&held, &pool, observed::PUBLICATION_IN_FLIGHT).await;
    assert!(held.git.operations().is_empty());
    sqlx::query("UPDATE playbook_host_operations SET status='refused',output='{\"reason\":\"unreachable\"}',completed_at_ms=$2,
                 request=request || '{\"answer_note\":\"publication_not_dispatched\"}'::jsonb WHERE operation_id=$1")
        .bind(publish).bind(OVERDUE as i64)
        .execute(&pool)
        .await
        .unwrap();
    attest(&held, &pool, &"6".repeat(40), 0).await;
    held_for(&held, &pool, "no onboarded protected default branch").await;
    let (id, target, _) = queue_first(&held).await;
    record_external(&held, &id, &target).await;
    attest(&held, &pool, MAIN, 1).await;
    held_for(&held, &pool, observed::CI_FAILED).await;

    held.history(reverted_then_edited());
    held_for(&held, &pool, observed::UNVERIFIABLE).await;
    held.history(intact());
    env.f.time.store(OVERDUE as i64 + 1, Ordering::SeqCst);
    attest(&held, &pool, MAIN, 0).await;
    // A real pending decision is scoped to this result's review subject.
    let subject = "d".repeat(64);
    sqlx::query("INSERT INTO review_subjects(subject_digest,report_id,project_id,workspace_id,task_id,sealed_version,key_id,nonce,ciphertext)
                 VALUES($1,$2,$3,$4,$5,1,'fixture',decode(repeat('00',12),'hex'),decode(repeat('00',16),'hex'))")
        .bind(&subject).bind(report).bind(env.f.selection.lineage.project_id)
        .bind(env.f.selection.lineage.workspace_id).bind(task).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO human_decision_requests(decision_id,requester_id,operation_id,request_digest,subject_digest,decision_revision,state,expires_at_ms,sealed_version,key_id,nonce,ciphertext)
                 VALUES($1,$2,$3,repeat('a',64),$4,1,'pending',$5,1,'fixture',decode(repeat('00',12),'hex'),decode(repeat('00',16),'hex'))")
        .bind(Uuid::new_v4()).bind(env.f.actor).bind(Uuid::new_v4()).bind(subject)
        .bind(OVERDUE as i64 + 60_000).execute(&pool).await.unwrap();
    held_for(&held, &pool, "an explicit human decision is required").await;
}

#[tokio::test]
async fn supervisor_reuses_exact_attestation_and_recovers_a_lost_graph_answer() {
    let held = Box::pin(granted()).await;
    held.history(intact());
    let env = &held.env;
    let pool = authorize(&held).await;
    let (id, target, retry) = queue_first(&held).await;
    let merge = record_external(&held, &id, &target).await;
    attest(&held, &pool, MAIN, 0).await;
    env.recovery.write_status.store(503, Ordering::SeqCst);
    sweep(&held).await;
    assert!(env.holds_task().await);
    assert_eq!(held.receipts().await, 1);
    let evidence: Value =
        sqlx::query_scalar("SELECT evidence FROM delivery_ancestry_receipts WHERE report_id=$1")
            .bind(id.report_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        evidence["superseded_first_publication"],
        json!({"request_id":retry,"verified_merge_id":merge})
    );
    let (next_check, payload): (i64, Vec<u8>) = sqlx::query_as(
        "SELECT next_graph_check_at_ms,payload_bytes FROM profiled_auto_settlements
         WHERE report_id=$1 AND disposition='possible'",
    )
    .bind(env.report.report_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let reads = held.git.operations();
    let mut node = env.recovery.active.lock().unwrap().clone();
    node["task_state"] = json!("completed");
    *env.recovery.active.lock().unwrap() = node;
    env.recovery.has_receipt.store(true, Ordering::SeqCst);
    env.f.time.store(next_check + 1, Ordering::SeqCst);
    sweep(&held).await;
    assert_eq!(held.decision().await.as_deref(), Some("completed"));
    assert_eq!(held.receipts().await, 1);
    assert!(!env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(held.git.operations(), reads);
    let written: Value = serde_json::from_slice(&payload).unwrap();
    let lookups = env.recovery.lookups.lock().unwrap();
    assert_eq!(lookups.len(), 1);
    assert_eq!(lookups[0]["idempotency_key"], written["idempotency_key"]);
}

pub(super) struct Forge {
    pub(super) head: Arc<Mutex<String>>,
    pub(super) status_head: Arc<Mutex<String>>,
    pub(super) pause_status: Arc<Mutex<Option<Arc<GitPause>>>>,
    pub(super) check_reads: Arc<AtomicUsize>,
}

pub(super) async fn forge(held: &mut Held, pool: &sqlx::PgPool) -> Forge {
    use aq_delivery::github::{DeliveryConfig, GitHubAppConfig, Installation};
    use rsa::{pkcs1::EncodeRsaPrivateKey, pkcs8::LineEnding};
    let source = admitted(&held.env).await;
    let f = &mut held.env.f;
    let onboarding = json!({"binding_generation":source.repository_binding_generation,
        "request":{"github":{"owner":"aq","name":"fixture"}},"default_branch":"main"});
    sqlx::query("INSERT INTO repository_onboardings(operation_id,actor_id,request_digest,project_id,repository_id,step,state,created_at_ms,updated_at_ms) VALUES($1,$2,repeat('b',64),$3,$4,'bound',$5,$6,$6)")
        .bind(Uuid::new_v4()).bind(f.actor).bind(source.project_id).bind(source.repository_id)
        .bind(onboarding).bind(NOW as i64).execute(pool).await.unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let head = Arc::new(Mutex::new("6".repeat(40)));
    let branch = head.clone();
    let check_head = head.clone();
    let status_head = Arc::new(Mutex::new("6".repeat(40)));
    let status_commit = status_head.clone();
    let pause_status = Arc::new(Mutex::new(None::<Arc<GitPause>>));
    let status_pause = pause_status.clone();
    let check_reads = Arc::new(AtomicUsize::new(0));
    let reads = check_reads.clone();
    let app = Router::new()
        .route(
            "/app/installations/42/access_tokens",
            post(|| async {
                (
                    StatusCode::CREATED,
                    Json(json!({"token":Uuid::new_v4().to_string(),
                "expires_at":(chrono::Utc::now()+chrono::Duration::hours(1)).to_rfc3339()})),
                )
            }),
        )
        .route(
            "/repos/aq/fixture/rules/branches/main",
            get(|| async {
                Json(
                    json!([{"type":"merge_queue"},{"type":"required_status_checks",
                "parameters":{"required_status_checks":[{"context":"tests","integration_id":7}]}}]),
                )
            }),
        )
        .route(
            "/repos/aq/fixture/branches/main",
            get(move || {
                let head = branch.lock().unwrap().clone();
                async move { Json(json!({"protected":true,"commit":{"sha":head}})) }
            }),
        )
        .route(
            "/repos/aq/fixture/commits/{head}/check-runs",
            get(
                move |axum::extract::Path(head): axum::extract::Path<String>| {
                    reads.fetch_add(1, Ordering::SeqCst);
                    let expected = check_head.lock().unwrap().clone();
                    async move {
                        assert_eq!(head, expected);
                        Json(
                            json!({"check_runs":[{"name":"tests","head_sha":head,"app":{"id":7},
                    "status":"completed","conclusion":"success"}]}),
                        )
                    }
                },
            ),
        )
        .route(
            "/repos/aq/fixture/commits/{head}/status",
            get(move || {
                let sha = status_commit.lock().unwrap().clone();
                let pause = status_pause.lock().unwrap().take();
                async move {
                    if let Some(pause) = pause {
                        pause.entered.notify_one();
                        pause.resume.notified().await;
                    }
                    Json(json!({"sha":sha,"statuses":[]}))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let key = held._dir.path().join("fixture-app.pem");
    let private = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    std::fs::write(
        &key,
        private.to_pkcs1_pem(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();
    let mut config = (*f.state.config).clone();
    config.delivery = Some(DeliveryConfig {
        github: Some(GitHubAppConfig {
            app_id: 7,
            private_key_file: key,
            installations: vec![Installation {
                owner: "aq".into(),
                installation_id: 42,
            }],
            api_base: format!("http://{addr}"),
            request_timeout_secs: 3,
        }),
        ..Default::default()
    });
    f.state.config = Arc::new(config);
    Forge {
        head,
        status_head,
        pause_status,
        check_reads,
    }
}

#[test]
fn supervisor_collects_ci_and_completes_without_an_owner_command() {
    common::on_large_stack(replay_supervisor_recovery);
}

pub(super) async fn setup_supervisor_worker() -> (common::native_offer::Case, Held) {
    let mut worker = Box::pin(common::native_offer::setup()).await;
    let next = worker.env.lineage.clone();
    let parent = aq_selection::TaskLineage {
        workspace_id: next.workspace_id,
        project_id: Uuid::new_v4(),
        task_id: Uuid::new_v4(),
    };
    let mut fixture =
        common::profiled::fixture_on(worker.env.env._db.clone(), Some((worker.env.actor, parent)))
            .await;
    // Both fixture nodes use the same configuration owner and runtime catalogue.
    let started: aq_admission::started::Request = serde_json::from_str(include_str!(
        "../../../../../../aq-admission/artifacts/started.fixture.json"
    ))
    .unwrap();
    let config = Arc::make_mut(&mut worker.env.env.state.config);
    let profiled = Arc::make_mut(config.profiled_execution.as_mut().unwrap());
    profiled.revision += 1;
    profiled
        .qualified_runtimes
        .push(aq_server::profiled_execution::config::QualifiedRuntime {
            backend_kind: None,
            runtime: started.runtime,
            qualification: started.qualification,
            capabilities: Vec::new(),
            features: vec![Feature::DurableHostJournalV1, Feature::HostStopEvidenceV1],
            material_delivery: None,
        });
    profiled.definition_bodies.push(default_policy("required"));
    Arc::make_mut(&mut fixture.state.config).profiled_execution = config.profiled_execution.clone();
    let held = Box::pin(granted_on(fixture, transport::ProcessOutcome::Success)).await;
    (worker, held)
}

async fn replay_supervisor_recovery() {
    let (mut worker, mut held) = Box::pin(setup_supervisor_worker()).await;
    let next = worker.env.lineage.clone();
    let mut scheduling_reasons =
        aq_server::test_support::scheduling_reasons(&mut worker.env.env.state);
    held.history(intact());
    let pool = held.env.f.db.pool().await;
    // Leave space for an offer alongside the fixture's retained source.
    common::set_source_limits(&pool, 4 * 1024 * 1024, 1024 * 1024).await;
    held.env.f.time.store(OVERDUE as i64, Ordering::SeqCst);
    // Both projects share a workspace, requiring installation-wide approval.
    common::supervisor::session_token(&pool, None, OVERDUE - 1).await;
    let report = held.env.report.report_id;
    let task = held.env.f.selection.lineage.task_id;
    let forge = forge(&mut held, &pool).await;
    let (id, target, retry) = queue_first(&held).await;
    let merge = record_external(&held, &id, &target).await;
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms)
                 VALUES($1,$2,'held','publication_stuck',$3)",
    )
    .bind(report)
    .bind(task)
    .bind(NOW as i64)
    .execute(&pool)
    .await
    .unwrap();
    held_for(&held, &pool, "forge branch head has superseded synced main").await;
    assert_eq!(forge.check_reads.load(Ordering::SeqCst), 0);

    let env = &held.env;
    *forge.head.lock().unwrap() = MAIN.into();
    env.f.time.store(OVERDUE as i64 + 60_001, Ordering::SeqCst);
    // The forge answered for a different commit even though its branch now
    // agrees with the retained main. Neither a receipt nor a claim release is safe.
    held_for(
        &held,
        &pool,
        "protected CI evidence is unavailable from GitHub",
    )
    .await;
    assert_eq!(forge.check_reads.load(Ordering::SeqCst), 1);
    sweep(&held).await;
    assert_eq!(forge.check_reads.load(Ordering::SeqCst), 1);

    let mut node = env.recovery.active.lock().unwrap().clone();
    node["id"] = json!(next.task_id);
    node["metadata"] = json!({"aq:project_id":next.project_id});
    env.recovery.downstream.lock().unwrap().push(node);
    *worker.metadata.lock().unwrap() = json!({"aq:project_id":next.project_id});
    worker.mode.store(3, Ordering::SeqCst);
    let (status, before) = common::native_offer::poll(&worker).await;
    assert_eq!(status, StatusCode::OK, "{before}");
    assert_eq!(before["body"]["offers"], json!([]));
    common::native_offer::assembled(&worker).await;

    *forge.status_head.lock().unwrap() = MAIN.into();
    env.f.time.store(OVERDUE as i64 + 120_002, Ordering::SeqCst);
    env.recovery.cas.store(true, Ordering::SeqCst);
    // Lose the local command acknowledgment after the owner route has settled.
    sqlx::raw_sql(
        "CREATE FUNCTION lose_ancestry_ack() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN IF jsonb_path_exists(NEW.ledger, '$.findings.*.actions[*].outcome ? (@.kind == \"done\")')
          THEN RAISE EXCEPTION 'fixture lost ancestry acknowledgment'; END IF;
          RETURN NEW;
         END $$;
         CREATE TRIGGER lose_ancestry_ack BEFORE UPDATE ON supervisor_followthrough
          FOR EACH ROW EXECUTE FUNCTION lose_ancestry_ack();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let state = env.f.state.clone();
    let router = build_admin_router(state.clone());
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let started = Instant::now();
    let runner = tokio::spawn(followthrough::run(state, router, receiver));
    tokio::time::timeout(Duration::from_secs(10), async {
        while held.decision().await.as_deref() != Some("completed") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("supervisor startup sweep settles the merged report");
    let settled_after = started.elapsed();
    stop.send(true).unwrap();
    runner.await.unwrap();
    assert!(!env.holds_task().await);
    assert_eq!(held.receipts().await, 1);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    let (receipt, settlement): (Value, Value) = sqlx::query_as(
        "SELECT a.evidence,s.receipt FROM delivery_ancestry_receipts a
         JOIN profiled_auto_settlements s USING(report_id,attempt_id)
         WHERE a.report_id=$1 AND s.disposition='confirmed'",
    )
    .bind(env.report.report_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(receipt["original_head"], held.head);
    assert_eq!(receipt["published_head"], MAIN);
    assert_eq!(
        receipt["superseded_first_publication"],
        json!({"request_id":retry,"verified_merge_id":merge})
    );
    assert!(held.git.operations().iter().all(|operation| matches!(
        operation.as_str(),
        "contains" | "capabilities" | "diff.patch"
    )));
    assert_eq!(settlement["task_id"], json!(task));
    assert_eq!(
        env.recovery.context.lock().unwrap()["node"]["task_state"],
        "completed"
    );

    sqlx::query("DROP TRIGGER lose_ancestry_ack ON supervisor_followthrough")
        .execute(&pool)
        .await
        .unwrap();
    sweep(&held).await;
    let saved = ledger(&pool).await;
    let finding = saved
        .findings
        .values()
        .find(|f| f.cause.subject == env.report.report_id)
        .unwrap();
    assert_eq!(
        finding.affected[&next.task_id].state,
        Some(TaskState::Ready)
    );
    assert!(
        finding
            .actions
            .iter()
            .any(|a| a.command == "result.delivery.ancestry" && a.outcome == Outcome::Done)
    );
    assert_eq!(forge.check_reads.load(Ordering::SeqCst), 2);
    let final_observations: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM supervisor_protected_ci WHERE head=$1 AND retry_at_ms IS NULL",
    )
    .bind(MAIN)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(final_observations, 1);
    // The fixture's scheduling peer now advertises the task just observed ready.
    worker.mode.store(0, Ordering::SeqCst);
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        common::native_offer::poll_offered(&worker),
    )
    .await;
    let (status, after) = result.unwrap_or_else(|error| {
        let mut reasons = scheduling_reasons();
        reasons.sort();
        reasons.dedup();
        panic!("worker did not receive a new offer ({error}): {reasons:?}");
    });
    assert_eq!(status, StatusCode::OK, "{after}");
    let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(&after).unwrap()).unwrap()
    else {
        panic!("{after}");
    };
    page.validate_for(&worker.request).unwrap();
    let [offer] = page.offers.as_slice() else {
        panic!("one new offer expected");
    };
    let binding = &offer.offered.lifecycle_binding;
    assert_eq!(binding.task_id, next.task_id);
    assert_ne!(binding.attempt_id, env.report.binding.attempt_id);
    let claimed: bool = sqlx::query_scalar(
        "SELECT holds_task FROM execution_attempts WHERE attempt_id=$1 AND task_id=$2",
    )
    .bind(binding.attempt_id)
    .bind(next.task_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(claimed);
    eprintln!(
        "disposable supervisor: completion and release {settled_after:?}, next worker offer {:?}, report {}, ancestry operation {}, Graph receipt {}, new attempt {}",
        started.elapsed(),
        env.report.report_id,
        receipt["operation_id"],
        settlement["change_set_id"],
        binding.attempt_id
    );
}

/// Regression for the December 7 worker-thread stack overflows (task
/// 53ef2c08): installer receipts, source and offer polls, admission capacity
/// commands, supervisor recovery sweeps and diagnostics and swarm reads run
/// concurrently on both listeners, as tasks on worker threads with exactly the
/// production default stack. An overflow aborts the test process.
#[test]
fn supervisor_relief_rechecks_last_pins_before_a_new_start() {
    // Only the fixture setup, which runs in `block_on` on this thread, needs
    // extra stack in debug builds. Every server request, offer assembly and
    // recovery sweep is a spawned task on a default-sized worker stack.
    let peaks = Arc::<std::sync::Mutex<Vec<u64>>>::default();
    let recorded = peaks.clone();
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            common::stack::default_runtime(2, recorded).block_on(admission_relief());
        })
        .unwrap()
        .join()
        .unwrap();
    let peak = peaks.lock().unwrap().iter().copied().max();
    eprintln!(
        "peak resident worker stack: {peak:?} of {} bytes",
        common::stack::DEFAULT
    );
}

struct AdmissionListeners {
    http: reqwest::Client,
    admin: String,
    worker: String,
    stop: tokio::sync::watch::Sender<bool>,
    servers: Vec<tokio::task::JoinHandle<std::io::Result<()>>>,
}

impl AdmissionListeners {
    async fn start(admin: Router, worker: Router) -> Self {
        let (stop, rx) = tokio::sync::watch::channel(false);
        let mut servers = Vec::new();
        let mut urls = Vec::new();
        for app in [admin, worker] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            urls.push(format!("http://{}", listener.local_addr().unwrap()));
            let mut rx = rx.clone();
            servers.push(tokio::spawn(async move {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    let _ = rx.wait_for(|stopped| *stopped).await;
                })
                .await
            }));
        }
        let [admin, worker] = urls.try_into().unwrap();
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap(),
            admin,
            worker,
            stop,
            servers,
        }
    }

    async fn read(&self, path: &str) -> Value {
        json_response(self.http.get(format!("{}{path}", self.admin))).await
    }

    async fn diagnostics(&self) {
        let (diagnostics, swarm) = tokio::join!(
            self.read("/api/worker-diagnostics"),
            self.read("/api/v1/swarm"),
        );
        assert!(diagnostics["jobs"].is_array());
        assert!(swarm["data"]["machines"].is_array());
    }

    async fn poll(&self, worker: &common::native_offer::Case) -> Value {
        json_response(
            self.http
                .post(format!("{}/v1/worker/profiled/poll", self.worker))
                .bearer_auth(&worker.env.env.credential)
                .json(&worker.request),
        )
        .await
    }

    async fn worker_diagnostic(&self, credential: &str, body: Value) -> Value {
        json_response(
            self.http
                .post(format!("{}/v1/worker/diagnostics", self.worker))
                .bearer_auth(credential)
                .header("x-aq-receiver-id", "hosted")
                .header("x-aq-receiver-version", "2")
                .header("x-aq-receiver-features", "receiver_update_v1")
                .json(&body),
        )
        .await
    }

    async fn sweep(&self, held: &Held, admin: &Router) {
        let state = held.env.f.state.clone();
        let admin = admin.clone();
        let (result, ()) = tokio::join!(
            tokio::spawn(async move { followthrough::sweep(&state, &admin).await }),
            self.diagnostics(),
        );
        result.unwrap().unwrap();
    }

    async fn stop(self) {
        self.stop.send(true).unwrap();
        for server in self.servers {
            server.await.unwrap().unwrap();
        }
    }
}

async fn json_response(request: reqwest::RequestBuilder) -> Value {
    let response = request.send().await.unwrap();
    let (status, path) = (response.status(), response.url().path().to_owned());
    let bytes = response.bytes().await.unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{path}: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

async fn admission_relief() {
    let (mut worker, mut held) = Box::pin(setup_supervisor_worker()).await;
    held.history(intact());
    let project = held.env.f.selection.lineage.project_id;
    *worker.metadata.lock().unwrap() = json!({"aq:project_id":worker.env.lineage.project_id});
    let config = Arc::make_mut(&mut held.env.f.state.config);
    let profiled = Arc::make_mut(config.profiled_execution.as_mut().unwrap());
    let mut policy = profiled.projects[0].clone();
    policy.project_id = project;
    profiled.projects.push(policy);

    let env = &held.env;
    let pool = env.f.db.pool().await;
    let attempt = env.report.binding.attempt_id;
    common::set_source_limits(&pool, 4 * 1024 * 1024, 1024 * 1024).await;
    common::supervisor::session_token(&pool, None, NOW - 1).await;
    attest(&held, &pool, MAIN, 0).await;
    env.recovery.active.lock().unwrap()["metadata"] = json!({"aq:project_id":project});
    let mut tx = common::sealed::replica(&pool).await;
    let sibling = common::sealed::attempt(&mut tx, true, Some("finished")).await;
    for _ in 0..11 {
        let id = common::sealed::artifact(&mut tx, project, NOW as i64 - 700_000).await;
        common::sealed::link_artifact(&mut tx, attempt, id).await;
    }
    sqlx::query(
        "INSERT INTO profiled_launch_artifacts(attempt_id,artifact_id)
                 SELECT $2,artifact_id FROM profiled_launch_artifacts WHERE attempt_id=$1",
    )
    .bind(attempt)
    .bind(sibling)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Pressure is global so the next offer is blocked in the second project.
    // Spread recent artifacts across projects within their per-project limit.
    let now = (worker.env.env.state.clock)()
        .timestamp_millis()
        .max(NOW as i64);
    fill_admission_capacity(&pool, project, now, 4043).await;

    let admin = build_admin_router(env.f.state.clone());
    let machine =
        aq_server::build_worker_router_with_owner_app(worker.env.env.state.clone(), admin.clone());
    let listeners = AdmissionListeners::start(admin.clone(), machine).await;
    let update = Uuid::new_v4();
    let job = json!({"operation_id":update,"kind":"receiver_update_v1","installer_sha256":"b".repeat(64)});
    let url = format!(
        "{}/api/worker-diagnostics/{}",
        listeners.admin, worker.env.env.node
    );
    assert_eq!(
        json_response(
            listeners
                .http
                .post(url)
                .header("x-aq-request", "1")
                .json(&job)
        )
        .await["operation_id"],
        json!(update)
    );
    let credential = &worker.env.env.credential;
    assert_eq!(
        listeners.worker_diagnostic(credential, json!({})).await["operation_id"],
        json!(update)
    );
    let receipt = json!({"operation_id":update,"report":{"ok":true,"phase":"installed"}});
    let (reply, _, receipt_result) = tokio::join!(
        listeners.poll(&worker),
        listeners.diagnostics(),
        listeners.worker_diagnostic(credential, receipt.clone()),
    );
    assert_eq!(receipt_result["operation_id"], Value::Null);
    assert_eq!(reply["body"]["offers"], json!([]));
    common::native_offer::assembled(&worker).await;

    // The command is authenticated by the worker listener's own clock.
    let token =
        common::supervisor::supervisor_token(&worker.env.env.state, &pool, Some(project)).await;
    let command = |id| {
        listeners
            .http
            .post(format!(
                "{}/api/v1/commands/project.admission.capacity",
                listeners.worker
            ))
            .bearer_auth(&token)
            .json(&json!({"params":{"project_id":id}}))
    };
    let capacity = json_response(command(project)).await;
    assert_eq!(capacity["project_id"], json!(project));
    assert_eq!(capacity["server"]["artifacts_needed"], 11);
    assert!(capacity["candidates"].as_array().unwrap().iter().any(|c| {
        c["attempt_id"] == json!(attempt) && c["stopped"] == true && c["releasable_artifacts"] == 0
    }));
    let status = command(worker.env.lineage.project_id)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, StatusCode::FORBIDDEN);

    for _ in 0..2 {
        let ((), reply, cap) = tokio::join!(
            listeners.sweep(&held, &admin),
            listeners.poll(&worker),
            json_response(command(project)),
        );
        assert_eq!(reply["body"]["offers"], json!([]));
        assert_eq!(cap["server"]["artifacts_needed"], 11);
        common::native_offer::assembled(&worker).await;
        assert!(ledger(&pool).await.outbox.is_empty());
    }
    assert_eq!(held.receipts().await, 0);
    assert!(
        held.git.operations().is_empty(),
        "no delivery work for zero yield"
    );
    assert!(env.holds_task().await);

    // A sibling's normal release keeps the shared bytes charged, but removes
    // the remaining obstacle to freeing them by settling the delivered result.
    let mut tx = common::sealed::replica(&pool).await;
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(sibling)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let cap = aq_swarm::admission::read(&mut pool.acquire().await.unwrap(), &[project], now, true)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(cap.server.artifacts_needed, 11);
    assert!(cap.candidates[0].stopped);
    assert!(cap.candidates[0].releasable_artifacts >= 11);
    assert_eq!(
        cap.candidates[0].retained_result_head.as_ref(),
        Some(&held.head)
    );

    env.recovery.write_status.store(503, Ordering::SeqCst);
    listeners.sweep(&held, &admin).await;
    assert!(env.holds_task().await);
    let cap = aq_swarm::admission::read(&mut pool.acquire().await.unwrap(), &[project], now, true)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let proof = cap.candidates[0].protected_delivery.as_ref().unwrap();
    assert_eq!(proof.result_head.as_ref(), Some(&held.head));
    assert_eq!(proof.protected_head.as_deref(), Some(MAIN));
    let next_check: i64 = sqlx::query_scalar(
        "SELECT next_graph_check_at_ms FROM profiled_auto_settlements WHERE report_id=$1 AND disposition='possible'",
    ).bind(env.report.report_id).fetch_one(&pool).await.unwrap();
    env.recovery.active.lock().unwrap()["task_state"] = json!("completed");
    env.recovery.has_receipt.store(true, Ordering::SeqCst);
    env.f.time.store(next_check + 1, Ordering::SeqCst);
    listeners.sweep(&held, &admin).await;
    assert!(!env.holds_task().await);
    assert_eq!(held.decision().await.as_deref(), Some("completed"));
    assert_eq!(held.receipts().await, 1);
    let cleared =
        aq_swarm::admission::read(&mut pool.acquire().await.unwrap(), &[project], now, true)
            .await
            .unwrap()
            .pop()
            .unwrap();
    assert_eq!(cleared.project.artifacts_needed, 0);
    assert_eq!(cleared.server.artifacts_needed, 0);
    assert!(cleared.candidates.is_empty());
    let saved = ledger(&pool).await;
    let actions: Vec<_> = saved.findings.values().flat_map(|f| &f.actions).collect();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].outcome, Outcome::Done);

    let body = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (body, ()) = tokio::join!(listeners.poll(&worker), listeners.diagnostics());
            if body["body"]["offers"]
                .as_array()
                .is_some_and(|offers| !offers.is_empty())
            {
                break body;
            }
        }
    })
    .await
    .expect("the worker should receive an offer after the cap clears");
    let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}");
    };
    let [offer] = page.offers.as_slice() else {
        panic!("{body}");
    };
    assert_eq!(
        offer.offered.lifecycle_binding.task_id,
        worker.env.lineage.task_id
    );
    let new_attempt = offer.offered.lifecycle_binding.attempt_id;
    for _ in 0..3 {
        let source = listeners
            .http
            .get(format!(
                "{}/v1/worker/profiled/source/{new_attempt}",
                listeners.worker
            ))
            .bearer_auth(credential)
            .header(
                aq_server::profiled_execution::source_api::VERSION_HEADER,
                "1",
            );
        let (redelivery, source, (), receipt_result) = tokio::join!(
            listeners.poll(&worker),
            json_response(source),
            listeners.diagnostics(),
            listeners.worker_diagnostic(credential, receipt.clone()),
        );
        assert_eq!(redelivery["body"]["offers"], body["body"]["offers"]);
        assert_eq!(source["attempt"]["attempt_id"], json!(new_attempt));
        assert_eq!(receipt_result["operation_id"], Value::Null);
    }
    let diagnostics = listeners.read("/api/worker-diagnostics").await;
    assert!(diagnostics["jobs"].as_array().unwrap().iter().any(|job| {
        job["id"] == json!(update) && job["status"] == "completed" && job["result"]["ok"] == true
    }));
    let started_attempt = start_new_offer(&mut worker, offer).await;
    assert_ne!(attempt, started_attempt);
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM profiled_started_receipts WHERE attempt_id=$1)"
        )
        .bind(started_attempt)
        .fetch_one(&pool)
        .await
        .unwrap()
    );
    listeners.stop().await;
}

pub(super) async fn fill_admission_capacity(
    pool: &sqlx::PgPool,
    project: Uuid,
    now: i64,
    charged_rows: i64,
) {
    let base = common::sealed::usage(pool, "admission_artifacts", Some(project), now, None)
        .await
        .0;
    let mut tx = common::sealed::replica(pool).await;
    sqlx::query("WITH owners AS MATERIALIZED (
                     SELECT gen_random_uuid()::text AS owner FROM generate_series(1,10)
                 )
                 INSERT INTO admission_artifacts(artifact_id,descriptor,content_digest,byte_length,owner_kind,owner_key,body,created_at_ms,retain_until_ms)
                 SELECT id,'{}',encode(sha256(uuid_send(id)),'hex'),1,'graph_snapshot',owner,decode('78','hex'),$1,$1+86400000
                 FROM (SELECT gen_random_uuid() AS id, owner FROM owners CROSS JOIN generate_series(1,410) LIMIT $2) fresh")
        .bind(now).bind(charged_rows - base).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

pub(super) async fn start_new_offer(
    worker: &mut common::native_offer::Case,
    offer: &aq_admission::startup::NativeOffer,
) -> Uuid {
    use aq_server::{
        profiled_execution::{initial_grant, started},
        worker_api,
    };
    let (_, _, prepare, _) = common::native_offer::prepare_request(worker, offer).await;
    let state = &worker.env.env.state;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "authorization",
        format!("Bearer {}", worker.env.env.credential)
            .parse()
            .unwrap(),
    );
    let node = worker_api::authenticate_context(state, &headers)
        .await
        .unwrap();
    let grant = initial_grant::prepare(state, &node, &prepare, Uuid::new_v4())
        .await
        .unwrap()
        .original;
    let runtime = &state
        .config
        .profiled_execution
        .as_ref()
        .unwrap()
        .qualified_runtimes[0];
    let mut request: aq_admission::started::Request = serde_json::from_str(include_str!(
        "../../../../../../aq-admission/artifacts/started.fixture.json"
    ))
    .unwrap();
    request.operation_id = Uuid::new_v4();
    request.binding = grant.grant.binding;
    request.grant_id = grant.grant.grant_id;
    request.guardian_id = grant.guardian_id;
    request.launch_id = grant.launch_id;
    request.reservation_id = grant.reservation_id;
    request.runtime = runtime.runtime.clone();
    request.qualification = runtime.qualification.clone();
    request.journal_revision = 3;
    let intent = &mut request.observation.guardian.intent;
    intent.launch_id = request.launch_id;
    intent.session = request.binding.session.clone();
    intent.manifest_digest = request.binding.launch_manifest_digest.clone();
    request.observation_digest = request.observation.digest().unwrap();
    started::record(state, &node, &request).await.unwrap();
    request.binding.attempt_id
}

#[test]
fn supervisor_recovers_a_no_grant_result_and_reevaluates_dependents() {
    common::on_large_stack(recover_no_grant_result);
}

async fn recover_no_grant_result() {
    let mut held = Box::pin(retained::unpublished(vec![
        aq_delivery::local_integration::required_check(),
    ]))
    .await;
    held.history(intact());
    let pool = authorize(&held).await;
    let forge = forge(&mut held, &pool).await;
    let env = &held.env;
    env.assert_not_completed(
        &env.settle().await,
        AutoDisposition::Held,
        "required_check_evidence_missing",
    )
    .await;
    let dependent = Uuid::new_v4();
    let mut node = env.recovery.active.lock().unwrap().clone();
    node["id"] = json!(dependent);
    env.recovery.downstream.lock().unwrap().push(node);
    env.recovery.write_status.store(503, Ordering::SeqCst);

    held_for(&held, &pool, "forge branch head has superseded synced main").await;
    assert!(retained::landings(&held).await.is_empty());

    *forge.head.lock().unwrap() = MAIN.into();
    *forge.status_head.lock().unwrap() = MAIN.into();
    env.f.time.store(OVERDUE as i64 + 60_001, Ordering::SeqCst);
    sweep(&held).await;
    assert_eq!(retained::landings(&held).await.len(), 1);
    assert_eq!(forge.check_reads.load(Ordering::SeqCst), 1);
    assert!(env.holds_task().await);
    let next_check: i64 = sqlx::query_scalar(
        "SELECT next_graph_check_at_ms FROM profiled_auto_settlements
         WHERE report_id=$1 AND disposition='possible'",
    )
    .bind(env.report.report_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let saved = ledger(&pool).await;
    let finding = saved
        .findings
        .values()
        .find(|f| f.cause.subject == env.report.report_id)
        .unwrap();
    assert_eq!(finding.affected[&dependent].state, Some(TaskState::Waiting));
    assert!(
        finding
            .actions
            .iter()
            .any(|a| a.command == "result.delivery.ancestry" && a.outcome == Outcome::Pending)
    );

    // Graph wrote the task update even though its answer was lost.
    env.recovery.active.lock().unwrap()["task_state"] = json!("completed");
    env.recovery.has_receipt.store(true, Ordering::SeqCst);
    env.f.time.store(next_check + 1, Ordering::SeqCst);
    sweep(&held).await;
    assert_eq!(env.recovery.lookups.lock().unwrap().len(), 1);
    assert_eq!(
        settlement_row(&env.f, env.report.report_id).await.0,
        "confirmed"
    );
    assert!(!env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    sweep(&held).await;
    let source = admitted(env).await;
    let git = aq_delivery::commands::GitTarget {
        repository_id: source.repository_id,
        binding_generation: source.repository_binding_generation,
    };
    let required = main_sync::OfferAncestry::of_completed(
        &pool,
        git,
        dependent,
        vec![env.f.selection.lineage.task_id],
    )
    .await
    .unwrap();
    let socket = &env
        .f
        .state
        .source_retention
        .as_ref()
        .unwrap()
        .config
        .git_socket;
    let follower = main_sync::MainFollower::new(&pool, socket, || OVERDUE + 60_001);
    held.git
        .ancestry
        .lock()
        .unwrap()
        .insert((held.head.clone(), held.base.clone()), false);
    assert!(
        required
            .verify_or_refresh(&follower, &held.base, None)
            .await
            .is_err()
    );
    assert!(
        required
            .verify_or_refresh(&follower, MAIN, None)
            .await
            .is_ok()
    );
    let saved = ledger(&pool).await;
    let finding = saved
        .findings
        .values()
        .find(|f| f.cause.subject == env.report.report_id)
        .unwrap();
    assert_eq!(finding.affected[&dependent].state, Some(TaskState::Ready));
    assert!(
        finding
            .actions
            .iter()
            .any(|a| a.command == "result.delivery.ancestry" && a.outcome == Outcome::Done)
    );
}

#[path = "followthrough/merge_queue.rs"]
mod merge_queue;
