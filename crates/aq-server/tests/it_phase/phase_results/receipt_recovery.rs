/// The supervised `receipt_recovery_v1` acknowledgment against the real phase wire: the
/// worker replays its lost Stopped and result through the unchanged endpoints, and the
/// server keeps its success only when the recorded stop, report, delivery facts and
/// compute release back it. Dispatch, scope and capability are covered in it_server.
#[tokio::test]
async fn receipt_recovery_ack_requires_replayed_terminal_evidence() {
    let f = Box::pin(terminal::prepared_terminal()).await;
    let issued = on_heap(|| terminal::issue(&f)).await;
    let start = terminal::started_request(&f, &issued);
    let stop = terminal::stop_request(&start);
    let binding = &start.original.binding;
    let SessionIdentity::Remote {
        node_id, boot_id, ..
    } = binding.session
    else {
        panic!()
    };
    let env = &f.c.env.env;
    let pool = &env.pool;
    let state = env.state.clone();
    let phase = aq_server::profiled_execution::phase_terminal::routes::routes(state.clone())
        .with_state(state.clone());
    let worker = aq_server::build_worker_router(state);
    let attempt = binding.attempt_id;
    let task: Uuid =
        sqlx::query_scalar("SELECT task_id FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(pool)
            .await
            .unwrap();
    // The worker's Started was acknowledged; its Stopped and result receipts were lost.
    post(&phase, &env.credential, "/v1/worker/profiled-v2/started", &start).await;
    let id = Uuid::new_v4();
    let target = json!({"machine_id":"fixture","node_id":node_id,"boot_id":boot_id,"slot":1,
        "expected_attempt_id":attempt,"expected_generation":binding.assignment_generation});
    sqlx::query("INSERT INTO worker_receipt_recoveries(operation_id,actor_id,project_id,node_id,target,reason,receiver_boot_id,requested_at_ms,expires_at_ms,dispatched_at_ms) VALUES($1,$2,$3,$4,$5,'Fixture dispatch',$6,1,60001,2)")
        .bind(id).bind(Uuid::new_v4()).bind(f.c.env.lineage.project_id).bind(node_id).bind(target).bind(boot_id).execute(pool).await.unwrap();
    let report = ResultReport {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        identity: WorkerIdentity { node_id, boot_id },
        binding: binding.clone(),
        report_id: Uuid::new_v4(),
        supersedes: None,
        outcome: ProcessOutcome::Success,
        stop: stop.original.evidence.clone(),
        source_receipt_ids: vec![],
        pending_effect_ids: vec![],
        conclusion: Label::new("Recovery fixture result").unwrap(),
    };
    let ack = json!({"operation_id":id,"report":{"ok":true,"phase":"receipt_recovery","details":{"status":"recovered","refusal":null,
        "replayed":{"stopped":true,"result":true,"outbox_kinds":["stopped","result"]},"release":{"state":"released","at_ms":null},
        "handoff":{"state":"delivered","report_id":report.report_id},"inventory_contract":"receipt-inventory-v2"}}});
    let send = |features: &'static str, body: &Value| {
        worker.clone().oneshot(
            Request::post("/v1/worker/diagnostics")
                .header("authorization", format!("Bearer {}", env.credential))
                .header("content-type", "application/json")
                .header("x-aq-receiver-version", "2")
                .header("x-aq-receiver-features", features)
                .body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
        )
    };
    let recovery = "held_slot_diagnosis_v1,receipt_recovery_v1";
    let status = |r: Result<axum::response::Response, _>| r.unwrap().status();
    // A success claim before the replay has no central stop or result behind it.
    assert_eq!(status(send(recovery, &ack).await), StatusCode::CONFLICT);
    // The lost Stopped is replayed with its original bytes; a duplicate replay is a no-op.
    post(&phase, &env.credential, "/v1/worker/profiled-v2/stopped", &stop).await;
    post(&phase, &env.credential, "/v1/worker/profiled-v2/stopped", &stop).await;
    let stops: i64 =
        sqlx::query_scalar("SELECT count(*) FROM profiled_stopped_receipts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(stops, 1);
    assert_eq!(status(send(recovery, &ack).await), StatusCode::CONFLICT);
    sqlx::query("INSERT INTO delivery_git_grants(attempt_id,repository_id,base,task_ref) VALUES($1,$2,$3,$4)")
        .bind(attempt).bind(Uuid::new_v4()).bind("1".repeat(40)).bind(format!("refs/heads/aq/{task}")).execute(pool).await.unwrap();
    let auth = terminal::auth(&f).await;
    on_heap(|| results::record(&env.state, &auth, &report))
        .await
        .unwrap();
    // A receiver that does not name the job cannot acknowledge it.
    assert_eq!(
        status(send("held_slot_diagnosis_v1", &ack).await),
        StatusCode::CONFLICT
    );
    // A delivered handoff must name the current central report.
    let mut wrong = ack.clone();
    wrong["report"]["details"]["handoff"]["report_id"] = json!(Uuid::new_v4());
    assert_eq!(status(send(recovery, &wrong).await), StatusCode::CONFLICT);
    // A success that skips the release or the handoff is inconsistent on its face.
    let mut pending = ack.clone();
    pending["report"]["details"]["handoff"] = json!({"state":"pending","report_id":null});
    assert_eq!(status(send(recovery, &pending).await), StatusCode::BAD_REQUEST);
    assert_eq!(status(send(recovery, &ack).await), StatusCode::OK);
    assert_eq!(status(send(recovery, &ack).await), StatusCode::OK);
    let mut changed = ack.clone();
    changed["report"]["details"]["replayed"] =
        json!({"stopped":false,"result":true,"outbox_kinds":["result"]});
    assert_eq!(status(send(recovery, &changed).await), StatusCode::CONFLICT);
    let saved: Value =
        sqlx::query_scalar("SELECT result FROM worker_receipt_recoveries WHERE operation_id=$1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(saved, ack["report"]);
}
