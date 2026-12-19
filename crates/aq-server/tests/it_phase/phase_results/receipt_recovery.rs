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
    post(
        &phase,
        &env.credential,
        "/v1/worker/profiled-v2/started",
        &start,
    )
    .await;
    let id = Uuid::new_v4();
    let target = json!({"machine_id":"fixture","node_id":node_id,"boot_id":boot_id,"slot":1,
        "expected_attempt_id":attempt,"expected_generation":binding.assignment_generation});
    sqlx::query("INSERT INTO worker_receipt_recoveries(operation_id,actor_id,project_id,node_id,target,reason,receiver_boot_id,requested_at_ms,expires_at_ms,dispatched_at_ms) VALUES($1,$2,$3,$4,$5,'Fixture dispatch',$6,1,60001,2)")
        .bind(id).bind(Uuid::new_v4()).bind(f.c.env.lineage.project_id).bind(node_id).bind(target).bind(boot_id).execute(pool).await.unwrap();
    let report = ResultReport {
        agent_turns: None,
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
    post(
        &phase,
        &env.credential,
        "/v1/worker/profiled-v2/stopped",
        &stop,
    )
    .await;
    post(
        &phase,
        &env.credential,
        "/v1/worker/profiled-v2/stopped",
        &stop,
    )
    .await;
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
    assert_eq!(
        status(send(recovery, &pending).await),
        StatusCode::BAD_REQUEST
    );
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

#[tokio::test]
async fn interrupted_receipt_recovery_continues_once_on_a_capable_new_receiver() {
    let (f, result) = Box::pin(ready()).await;
    let env = &f.c.env.env;
    let pool = &env.pool;
    let attempt = result.binding.attempt_id;
    let node = result.identity.node_id;
    let boot = result.identity.boot_id;
    let auth = terminal::auth(&f).await;
    let current = super::super::compute::replacement(&f).await;
    aq_server::profiled_execution::registration::register(&env.state, &auth, &current)
        .await
        .unwrap();

    // Reconstruct the precise pre-upgrade interruption around a real paired
    // terminal receipt. Compute must remain fenced by the independent proof.
    sqlx::query("UPDATE nodes SET machine_key='continuation',slot=1 WHERE id=$1")
        .bind(node)
        .execute(pool)
        .await
        .unwrap();
    let (slot, time): (i32, i64) = sqlx::query_as(
        "SELECT slot,(convert_from(receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint
         FROM execution_attempt_slots JOIN profiled_stopped_receipts USING(attempt_id,node_id)
         WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(pool)
    .await
    .unwrap();
    let previous = Uuid::new_v4();
    let target = json!({"machine_id":"continuation","node_id":node,"boot_id":boot,"slot":slot,
        "expected_attempt_id":attempt,"expected_generation":result.binding.assignment_generation});
    let project = f.c.env.lineage.project_id;
    let proof = Uuid::new_v4();
    aq_server::profiled_execution::cancellation::cancel(
        &env.state,
        attempt,
        Uuid::new_v4(),
        "Cancel interrupted recovery fixture",
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO held_slot_diagnostics(
        operation_id,actor_id,project_id,node_id,target,receiver_boot_id,requested_at_ms,
        expires_at_ms,dispatched_at_ms,received_at_ms,result)
        VALUES($1,$2,$3,$2,$4,$5,$6::bigint-700,$6::bigint+1000,$6::bigint-600,
               $6::bigint-500,$7)",
    )
    .bind(proof)
    .bind(node)
    .bind(project)
    .bind(&target)
    .bind(previous)
    .bind(time)
    .bind(json!({"diagnosis":{"available_slot":{"state":"stopped"}}}))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO held_slot_stop_proofs VALUES($1,$2)")
        .bind(attempt)
        .bind(proof)
        .execute(pool)
        .await
        .unwrap();
    let conflict = json!({"ok":false,"phase":"receipt_recovery","details":{
        "status":"conflict","refusal":null,"inventory_contract":"receipt-inventory-v2",
        "replayed":{"stopped":false,"result":false,"outbox_kinds":[]},
        "release":{"state":"none","at_ms":null},"handoff":{"state":"none","report_id":null}}});
    let interrupted = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO worker_receipt_recoveries(
        operation_id,actor_id,project_id,node_id,target,reason,receiver_boot_id,
        requested_at_ms,expires_at_ms,dispatched_at_ms,received_at_ms,result)
        VALUES($1,$2,$3,$2,$4,'Interrupted',$5,$6::bigint-400,$6::bigint+1000,
            $6::bigint-300,$6::bigint+100,$7)",
    )
    .bind(interrupted)
    .bind(node)
    .bind(project)
    .bind(&target)
    .bind(previous)
    .bind(time)
    .bind(&conflict)
    .execute(pool)
    .await
    .unwrap();
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let mut report: aq_swarm::machine::MachineReport = serde_json::from_str(include_str!(
        "../../../../../protocol/worker-machine/v1/fixtures/report-linux.json"
    ))
    .unwrap();
    report.observed_at_ms = now;
    report.sandbox_admission = None;
    report.slot_availability = Some(aq_dashboard_contract::SlotAvailabilityReport {
        node_id: node,
        boot_id: current.identity.boot_id,
        observed_at_ms: now,
        unavailable: vec![],
    });
    aq_swarm::machine::record(pool, node, &report, now)
        .await
        .unwrap();
    let worker = aq_server::build_worker_router(env.state.clone());
    let send = async |features: &'static str, body: Value| {
        let response = worker
            .clone()
            .oneshot(
                Request::post("/v1/worker/diagnostics")
                    .header("authorization", format!("Bearer {}", env.credential))
                    .header("content-type", "application/json")
                    .header("x-aq-receiver-version", "2")
                    .header("x-aq-receiver-features", features)
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_slice::<Value>(&to_bytes(response.into_body(), 16384).await.unwrap())
            .unwrap()
    };
    let old = "receipt_recovery_v1,receipt_recovery_cached_v1";
    let capable = "receipt_recovery_v1,receipt_recovery_cached_v1,receipt_recovery_ack_v1";
    assert!(send(old, json!({})).await["operation_id"].is_null());
    // A conflict outside the stop write, or a typed mismatch, is conclusive.
    let change = async |received: i64, result: Value| {
        sqlx::query("UPDATE worker_receipt_recoveries SET received_at_ms=$2,result=$3 WHERE operation_id=$1")
            .bind(interrupted).bind(received).bind(result).execute(pool).await.unwrap();
    };
    change(time - 1, conflict.clone()).await;
    assert!(send(capable, json!({})).await["operation_id"].is_null());
    let mut mismatch = conflict.clone();
    mismatch["details"]["refusal"] = json!("digest_mismatch");
    change(time + 100, mismatch).await;
    assert!(send(capable, json!({})).await["operation_id"].is_null());
    change(time + 100, conflict.clone()).await;

    let resumed = send(capable, json!({})).await;
    assert_eq!(resumed["kind"], "receipt_recovery_v1", "{resumed}");
    assert_eq!(resumed["boot_id"], json!(boot));
    assert_eq!(resumed["expected_attempt_id"], json!(attempt));
    assert_ne!(resumed["operation_id"], json!(interrupted));
    assert!(send(old, json!({})).await["operation_id"].is_null());
    assert_eq!(send(capable, json!({})).await, resumed);
    let refused = json!({"operation_id":resumed["operation_id"],"report":conflict});
    send(capable, refused.clone()).await;
    send(capable, refused).await;
    assert!(send(capable, json!({})).await["operation_id"].is_null());
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT a.holds_task AND NOT c.released AND NOT EXISTS(
            SELECT FROM profiled_result_reports WHERE attempt_id=$1)
         FROM execution_attempts a JOIN execution_attempt_compute c USING(attempt_id)
         WHERE a.attempt_id=$1"
        )
        .bind(attempt)
        .fetch_one(pool)
        .await
        .unwrap()
    );
}
