use super::*;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use common::supervisor::{supervised, supervisor_token};

async fn diagnostics(worker: &Router, credential: &str, body: Value) -> (StatusCode, Value) {
    let response = worker
        .clone()
        .oneshot(
            Request::post("/v1/worker/diagnostics")
                .header("authorization", format!("Bearer {credential}"))
                .header("content-type", "application/json")
                .header("X-AQ-Receiver-Version", "2")
                .header(
                    "X-AQ-Receiver-Features",
                    "held_slot_diagnosis_v1,receipt_recovery_v1",
                )
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn available_diagnosis_releases_only_the_exact_stopped_claim_after_both_gates() {
    let mut c = setup().await;
    let node = c.env.env.node;
    let boot = c.request.identity.boot_id;
    let slot = 8;
    set_max_agents(&c, 8).await;
    register(&c, 8, None).await;
    c.mode.store(7, Ordering::SeqCst);
    let offer = offered(&c, slot).await;
    let start = super::super::lost::running_started(&mut c, &offer).await;
    let attempt = start.binding.attempt_id;
    let generation = start.binding.assignment_generation;
    let sibling = offered(&c, 4).await;
    let sibling = super::super::lost::running(&mut c, &sibling).await;
    let sibling_before = authority_state(&c, sibling).await;
    let state = &c.env.env.state;
    let pool = &c.env.env.pool;
    aq_server::profiled_execution::cancellation::cancel(
        state,
        attempt,
        Uuid::new_v4(),
        "Cancel the running fixture",
    )
    .await
    .unwrap();
    sqlx::query("UPDATE nodes SET machine_key='diagnosis-laptop',slot=1 WHERE id=$1")
        .bind(node)
        .execute(pool)
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let report = machine_report(node, boot, now, [1, 5]);
    aq_swarm::machine::record(pool, node, &report, now)
        .await
        .unwrap();

    let worker = aq_server::build_worker_router(state.clone());
    let token = supervisor_token(state, pool, None).await;
    let credential = &c.env.env.credential;
    let target = json!({"machine_id":"diagnosis-laptop","node_id":node,"boot_id":boot,"slot":slot,
        "expected_attempt_id":attempt,"expected_generation":generation});
    let queue = async |id, target| {
        let (status, body) = supervised(
            &worker,
            &token,
            "worker.hold_diagnosis.request",
            json!({"operation_id":id,"target":target}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    };
    let show = async |id| {
        let (status, body) = supervised(
            &worker,
            &token,
            "worker.hold_diagnosis.show",
            json!({"operation_id":id}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    };
    let post = async |body| diagnostics(&worker, credential, body).await;
    let dispatch = async |id| {
        let job = queue(id, target.clone()).await;
        assert_eq!(job["status"], "queued", "{job}");
        assert_eq!(
            post(json!({})).await.1,
            json!({
                "operation_id":id,"kind":"held_slot_diagnosis_v1","node_id":node,"boot_id":boot,
                "slot":slot,"expected_attempt_id":attempt,"expected_generation":generation
            })
        );
    };
    let set_received = async |at: u64| {
        sqlx::query("UPDATE node_machine_reports SET received_at_ms=$2 WHERE node_id=$1")
            .bind(node)
            .bind(at as i64)
            .execute(pool)
            .await
            .unwrap();
    };
    let plan_slot = async || {
        let node_auth = auth(&c).await;
        let (mut tx, free) = aq_server::test_support::slot_poll_open(state, &node_auth, slot)
            .await
            .unwrap();
        let reusable: bool = sqlx::query_scalar("SELECT native_compute_reuse_proven($1,$2)")
            .bind(attempt)
            .bind(node)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        (free, reusable)
    };

    assert!(post(json!({})).await.1["operation_id"].is_null());
    let mut wrong = target.clone();
    wrong["expected_generation"] = json!(generation + 1);
    assert_eq!(
        queue(Uuid::new_v4(), wrong).await["reason"],
        "assignment_mismatch"
    );
    set_received(now - aq_machine_control::slot_availability::FRESH_MS).await;
    assert_eq!(
        queue(Uuid::new_v4(), target.clone()).await["reason"],
        "fresh_slot_report_missing"
    );
    set_received(now).await;

    let absent = Uuid::new_v4();
    dispatch(absent).await;
    assert_eq!(
        post(
            json!({"operation_id":absent,"report":{"phase":"held_slot_diagnosis",
        "ok":false,"details":{"status":"unavailable"}}})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(show(absent).await["status"], "unavailable");
    assert_eq!(plan_slot().await, (false, false));

    let id = Uuid::new_v4();
    dispatch(id).await;
    let diagnosis = json!({
        "schema_version":1,"node_id":node,"slot":slot,"observed_at_ms":now,
        "expected_attempt_id":attempt,"expected_generation":generation,
        "journal_attempt":null,"missing_evidence":null,"recovery_owner":"enrolled_worker_owner",
        "available_slot":{"state":"stopped","reason":null,"launched":true,"boot_id":boot,
            "generation":generation,"journal_revision":22,"stop_proof_digest":"c".repeat(64),
            "reused_by_attempt_id":sibling,"inventory_stale":null}
    });
    let ack = |id, diagnosis| {
        json!({"operation_id":id,"report":{
            "phase":"held_slot_diagnosis","ok":true,"details":{"status":"observed","diagnosis":diagnosis}
        }})
    };
    let mut forged = diagnosis.clone();
    forged["expected_attempt_id"] = json!(sibling);
    assert_eq!(post(ack(id, forged)).await.0, StatusCode::CONFLICT);
    for (key, value) in [
        ("generation", json!(generation + 1)),
        ("boot_id", json!(Uuid::new_v4())),
    ] {
        let mut forged = diagnosis.clone();
        forged["available_slot"][key] = value;
        assert_eq!(post(ack(id, forged)).await.0, StatusCode::CONFLICT);
    }

    // A boot-mismatched report and an expired report each refuse a positive receipt.
    sqlx::query("UPDATE node_machine_reports SET report=jsonb_set(report,'{slot_availability,boot_id}',to_jsonb($2::text)) WHERE node_id=$1")
        .bind(node).bind(Uuid::new_v4().to_string()).execute(pool).await.unwrap();
    assert_eq!(
        post(ack(id, diagnosis.clone())).await.0,
        StatusCode::CONFLICT
    );
    aq_swarm::machine::record(pool, node, &report, now)
        .await
        .unwrap();
    set_received(now - aq_machine_control::slot_availability::FRESH_MS).await;
    assert_eq!(
        post(ack(id, diagnosis.clone())).await.0,
        StatusCode::CONFLICT
    );
    set_received(now).await;

    let mut unknown = diagnosis.clone();
    unknown["missing_evidence"] = json!("journal_attempt_missing");
    unknown["available_slot"] = json!({"state":"unknown","reason":"journal_attempt_missing",
        "reused_by_attempt_id":sibling});
    assert_eq!(post(ack(id, unknown)).await.0, StatusCode::OK);
    let gap = show(id).await;
    assert_eq!(
        gap["result"]["diagnosis"]["available_slot"]["state"],
        "unknown"
    );
    assert!(gap["result"]["compute_settlement"].is_null());
    assert_eq!(plan_slot().await, (false, false));

    // A restarted worker must inspect the original sealed journal, while
    // the live inventory and receiver still have to match each other.
    let new_boot = Uuid::new_v4();
    register(&c, 8, Some(new_boot)).await;
    let now = chrono::Utc::now().timestamp_millis() as u64;
    aq_swarm::machine::record(pool, node, &machine_report(node, new_boot, now, []), now)
        .await
        .unwrap();
    let auto = post(json!({})).await.1;
    let stop_id: Uuid = serde_json::from_value(auto["operation_id"].clone()).unwrap();
    assert_eq!(auto["boot_id"], json!(boot));
    assert_eq!(auto["expected_attempt_id"], json!(attempt));
    assert_eq!(auto["slot"], json!(slot));
    assert_eq!(post(json!({})).await.1, auto);
    let mut wrong_target = target.clone();
    wrong_target["boot_id"] = json!(new_boot);
    assert_eq!(
        queue(Uuid::new_v4(), wrong_target).await["reason"],
        "assignment_mismatch"
    );

    let mut wrong_journal = diagnosis.clone();
    wrong_journal["available_slot"]["boot_id"] = json!(new_boot);
    assert_eq!(
        post(ack(stop_id, wrong_journal)).await.0,
        StatusCode::CONFLICT
    );
    let stopped = ack(stop_id, diagnosis);
    let (status, body) = post(stopped.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let observed = show(stop_id).await;
    let evidence = &observed["result"]["diagnosis"]["available_slot"];
    assert_eq!(evidence["state"], "stopped");
    let (status, replay) = post(json!({})).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["kind"], "receipt_recovery_v1");
    for key in [
        "boot_id",
        "node_id",
        "slot",
        "expected_attempt_id",
        "expected_generation",
    ] {
        assert_eq!(replay[key], auto[key]);
    }
    assert_eq!(post(json!({})).await.1, replay);
    let refused = json!({"operation_id":replay["operation_id"],"report":{"ok":false,"phase":"receipt_recovery",
        "details":{"status":"release_held","refusal":null,
        "replayed":{"stopped":false,"result":false,"outbox_kinds":[]},"release":{"state":"none","at_ms":null},
        "handoff":{"state":"none","report_id":null},"inventory_contract":"receipt-inventory-v2"}}});
    let (status, response) = post(refused).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert!(post(json!({})).await.1["operation_id"].is_null());
    assert_eq!(evidence["slot_reused"], true);
    assert!(evidence.get("reused_by_attempt_id").is_none());
    assert_eq!(
        observed["result"]["compute_settlement"],
        json!({"released":false,"blockers":["effects_unknown","source_not_retained"]})
    );
    assert_eq!(plan_slot().await, (false, false));

    // Simulate the existing source and effect owners publishing their resolved facts.
    use aq_server::execution::profiled::{Effects, Retention};
    let retained = Retention::Retained {
        receipt: common::profiled::artifact("fixture-source", b"source"),
    };
    let quiescent = Effects::Quiescent {
        receipt: common::profiled::artifact("fixture-effects", b"effects"),
    };
    let set_gate = async |name: &str, value: Value| {
        sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(state,ARRAY[$2],$3) WHERE attempt_id=$1")
            .bind(attempt).bind(name).bind(value).execute(pool).await.unwrap();
    };
    set_gate("retention", json!(retained)).await;
    assert_eq!(
        show(stop_id).await["result"]["compute_settlement"],
        json!({"released":false,"blockers":["effects_unknown"]})
    );
    assert_eq!(plan_slot().await, (false, false));
    set_gate("retention", json!(Retention::Pending)).await;
    set_gate("effects", json!(quiescent)).await;
    assert_eq!(
        show(stop_id).await["result"]["compute_settlement"],
        json!({"released":false,"blockers":["source_not_retained"]})
    );
    assert_eq!(plan_slot().await, (false, false));
    set_gate("retention", json!(retained)).await;
    assert_eq!(
        show(stop_id).await["result"]["compute_settlement"],
        json!({"released":true,"blockers":[]})
    );
    assert_eq!(post(stopped).await.0, StatusCode::OK);
    assert_eq!(plan_slot().await, (true, true));
    assert_eq!(
        authority_state(&c, attempt).await["stop"]["kind"],
        "running"
    );
    let native_stop = common::native_started::stop_request(&start);
    aq_server::profiled_execution::stopped::record(state, &auth(&c).await, &native_stop)
        .await
        .unwrap();
    assert_eq!(plan_slot().await, (true, true));
    assert_eq!(authority_state(&c, sibling).await, sibling_before);
    assert_stored_release(&c).await;
}

#[tokio::test]
async fn missing_journal_discloses_only_the_original_guardian_and_requires_fresh_proof() {
    let mut c = setup().await;
    let node = c.env.env.node;
    let boot = c.request.identity.boot_id;
    set_max_agents(&c, 8).await;
    register(&c, 8, None).await;
    c.mode.store(7, Ordering::SeqCst);
    let offer = offered(&c, 8).await;
    let start = super::super::lost::running_started(&mut c, &offer).await;
    let attempt = start.binding.attempt_id;
    let generation = start.binding.assignment_generation;
    let state = &c.env.env.state;
    let pool = &c.env.env.pool;
    aq_server::profiled_execution::cancellation::cancel(
        state,
        attempt,
        Uuid::new_v4(),
        "Cancelled before restart",
    )
    .await
    .unwrap();
    sqlx::query("UPDATE nodes SET machine_key='diagnosis-laptop',slot=1 WHERE id=$1")
        .bind(node)
        .execute(pool)
        .await
        .unwrap();
    let current = Uuid::new_v4();
    register(&c, 8, Some(current)).await;
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let report = machine_report(node, current, now, []);
    aq_swarm::machine::record(pool, node, &report, now)
        .await
        .unwrap();
    let worker = aq_server::build_worker_router(state.clone());
    let credential = &c.env.env.credential;
    let fetch = async |boot: Uuid, submit: bool| {
        let uri = format!("/v1/worker/lost-attempts?boot_id={boot}");
        let req = if submit {
            Request::post(uri)
        } else {
            Request::get(uri)
        };
        let body = if submit {
            Body::from(serde_json::to_vec(&super::super::lost::crash_request(attempt)).unwrap())
        } else {
            Body::empty()
        };
        let response = worker
            .clone()
            .oneshot(
                req.header("authorization", format!("Bearer {credential}"))
                    .header("content-type", "application/json")
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    };
    let empty = (StatusCode::OK, json!({"schema_version":1,"candidate":null}));
    assert_eq!(fetch(current, false).await, empty);
    let auto = diagnostics(&worker, credential, json!({})).await.1;
    assert_eq!(auto["expected_attempt_id"], json!(attempt));
    let diagnosis = json!({
        "schema_version":1,"node_id":node,"slot":8,"observed_at_ms":now,
        "expected_attempt_id":attempt,"expected_generation":generation,
        "journal_attempt":null,"missing_evidence":"journal_missing","recovery_owner":"aq_owner",
        "available_slot":{"state":"unknown","reason":"journal_missing"}
    });
    let result = diagnostics(&worker,credential,json!({"operation_id":auto["operation_id"],"report":{
        "phase":"held_slot_diagnosis","ok":true,"details":{"status":"observed","diagnosis":diagnosis}
    }})).await;
    assert_eq!(result.0, StatusCode::OK, "{result:?}");
    assert_eq!(fetch(boot, false).await, empty);
    assert_eq!(
        fetch(current, false).await,
        (
            StatusCode::OK,
            json!({"schema_version":1,"candidate":{
                "attempt_id":attempt,"boot_id":boot,"slot":8,"assignment_generation":generation,
                "guardian":start.observation.guardian
            }})
        )
    );
    assert_eq!(fetch(boot, true).await.0, StatusCode::CONFLICT);
    // A hold arriving between discovery and POST invalidates the candidate.
    aq_swarm::machine::record(
        pool,
        node,
        &machine_report(node, current, now + 1, [8]),
        now + 1,
    )
    .await
    .unwrap();
    assert_eq!(fetch(current, false).await, empty);
    assert_eq!(fetch(current, true).await.0, StatusCode::CONFLICT);
    assert_eq!(
        authority_state(&c, attempt).await["stop"]["kind"],
        "running"
    );
    let later = chrono::Utc::now().timestamp_millis() as u64;
    aq_swarm::machine::record(pool, node, &machine_report(node, current, later, []), later)
        .await
        .unwrap();
    let release = fetch(current, true).await;
    assert_eq!(release.0, StatusCode::OK, "{release:?}");
    assert_eq!(release.1["attempt_id"], json!(attempt));
    assert_eq!(fetch(current, false).await, empty);
    assert_eq!(fetch(current, true).await, release);
    assert_stored_release(&c).await;
}
