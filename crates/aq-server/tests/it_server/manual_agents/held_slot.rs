use super::{StatusCode, Uuid, Value, build_worker_router, call, common, json};
use crate::common::supervisor::{supervised, supervisor_token};
use axum::{Router, body::Body, http::Request};
use http_body_util::BodyExt;
use tower::ServiceExt;

mod recovery;

const REQUEST: &str = "worker.hold_diagnosis.request";
const SHOW: &str = "worker.hold_diagnosis.show";
const POLL: &str = "/v1/worker/diagnostics";

async fn compatible_poll(worker: &Router, credential: &str) -> Value {
    let response = worker
        .clone()
        .oneshot(
            Request::post(POLL)
                .header("authorization", format!("Bearer {credential}"))
                .header("content-type", "application/json")
                .header("X-AQ-Receiver-Version", "2")
                .header("X-AQ-Receiver-Features", "held_slot_diagnosis_v1")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn supervisor_held_slot_diagnosis_uses_the_enrolled_receiver_wire() {
    let (f, _, _source_dir) = common::source_exports::setup().await;
    let pool = f.db.pool().await;
    let binding = &f.profiled.offer.binding;
    let project = f.selection.lineage.project_id;
    let node = f.node.node_id;
    let boot = f.node.boot_id;
    let current_boot = Uuid::new_v4();
    let attempt = binding.attempt_id;
    let generation = binding.assignment_generation;
    let slot = 1;

    let mut other_lineage = f.selection.lineage.clone();
    other_lineage.project_id = Uuid::new_v4();
    other_lineage.task_id = Uuid::new_v4();
    let other = common::profiled::fixture_on(f.db.clone(), Some((f.actor, other_lineage))).await;
    common::profiled::insert_project_binding(&other, &pool, common::profiled::NOW, false).await;

    for (member, machine_slot) in [(node, 1), (other.node.node_id, 2)] {
        sqlx::query("UPDATE nodes SET machine_key='fixture-laptop',slot=$2 WHERE id=$1")
            .bind(member)
            .bind(machine_slot)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE worker_settings SET max_agents=4 WHERE kind='node' AND id=$1")
        .bind(node.to_string())
        .execute(&pool)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    aq_machine_control::slots::assign(&mut conn, attempt, node, slot)
        .await
        .unwrap();
    sqlx::query("UPDATE execution_nodes SET state=jsonb_set(state,'{slots}','4') WHERE node_id=$1")
        .bind(node)
        .execute(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    // A new registered boot can report a hold from the previous attempt's journal.
    sqlx::query(
        "INSERT INTO delegated_node_boots(node_id,boot_id,registration) VALUES($1,$2,'{}')",
    )
    .bind(node)
    .bind(current_boot)
    .execute(&pool)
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
        boot_id: current_boot,
        observed_at_ms: now,
        unavailable: vec![aq_dashboard_contract::UnavailableSlot {
            slot,
            code: "local_recovery".into(),
            since_ms: now - 5_000,
        }],
    });
    aq_swarm::machine::record(&pool, node, &report, now)
        .await
        .unwrap();

    let worker = build_worker_router(f.state.clone());
    let supervisor = supervisor_token(&f.state, &pool, Some(project)).await;
    let outside = supervisor_token(&f.state, &pool, Some(other.selection.lineage.project_id)).await;
    let global = supervisor_token(&f.state, &pool, None).await;
    let target = json!({
        "machine_id":"fixture-laptop","node_id":node,"boot_id":boot,"slot":slot,
        "expected_attempt_id":attempt,"expected_generation":generation
    });
    let operation_id = Uuid::new_v4();
    let request = json!({"operation_id":operation_id,"target":target});
    let show = json!({"operation_id":operation_id});
    let queue = |token, request| supervised(&worker, token, REQUEST, request);
    let read = |token, id| supervised(&worker, token, SHOW, id);
    let receipt = |body| call(&worker, POLL, Some(body), Some(&f.credential), false);

    assert_eq!(
        queue(&outside, request.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    let mut arbitrary = request.clone();
    arbitrary["target"]["command"] = json!("fixture command");
    assert_eq!(
        call(
            &worker,
            &format!("/api/v1/commands/{REQUEST}"),
            Some(json!({"params":arbitrary})),
            Some(&supervisor),
            false
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let mut wrong_generation = request.clone();
    wrong_generation["target"]["expected_generation"] = json!(generation + 1);
    assert_eq!(
        queue(&supervisor, wrong_generation).await.0,
        StatusCode::FORBIDDEN
    );
    let mut wrong_node = request.clone();
    wrong_node["target"]["node_id"] = json!(other.node.node_id);
    assert_eq!(
        queue(&supervisor, wrong_node).await.0,
        StatusCode::FORBIDDEN
    );

    let unsupported = json!({"operation_id":Uuid::new_v4(),"target":target});
    let (status, result) = queue(&supervisor, unsupported.clone()).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["reason"], "receiver_unavailable");
    assert_eq!(result["status"], "unavailable");

    assert!(receipt(json!({})).await.1["operation_id"].is_null());
    let legacy = json!({"operation_id":Uuid::new_v4(),"target":target});
    assert_eq!(queue(&global, legacy).await.1["status"], "unsupported");
    assert!(compatible_poll(&worker, &f.credential).await["operation_id"].is_null());
    // Retry of an unavailable operation keeps the original disposition.
    assert_eq!(queue(&supervisor, unsupported).await.1, result);

    let (first, retry) = tokio::join!(
        queue(&supervisor, request.clone()),
        queue(&supervisor, request.clone())
    );
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(first.1["status"], "queued");
    assert_eq!(first, retry);
    assert_eq!(
        queue(
            &supervisor,
            json!({"operation_id":Uuid::new_v4(),"target":target})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(read(&outside, show.clone()).await.0, StatusCode::FORBIDDEN);
    assert!(receipt(json!({})).await.1["operation_id"].is_null());
    assert!(compatible_poll(&worker, &other.credential).await["operation_id"].is_null());
    let job = compatible_poll(&worker, &f.credential).await;
    assert_eq!(
        job,
        json!({
            "operation_id":operation_id,"kind":"held_slot_diagnosis_v1","node_id":node,"boot_id":boot,
            "slot":slot,"expected_attempt_id":attempt,"expected_generation":generation
        })
    );
    assert_eq!(compatible_poll(&worker, &f.credential).await, job);
    assert_eq!(read(&global, show.clone()).await.1["status"], "running");

    let diagnosis = json!({
        "schema_version":1,"node_id":node,"slot":slot,"observed_at_ms":chrono::Utc::now().timestamp_millis(),
        "expected_attempt_id":attempt,"expected_generation":generation,"hold_code":"recovery_exhausted",
        "hold_attempt_id":attempt,"missing_evidence":"physical_stop_missing","recovery_owner":"aq_owner",
        "journal_attempt":{
            "boot_id":boot,"journal_revision":17,"attempt_id":attempt,"generation":generation,
            "task_id":f.selection.lineage.task_id,"physical_stop_recorded":false,"stopped_receipt_digest":null,
            "result_scope_recorded":false,"result_receipt_recorded":false
        }
    });
    let ack = json!({"operation_id":operation_id,"report":{
        "phase":"held_slot_diagnosis","ok":true,"details":{"status":"observed","diagnosis":diagnosis}
    }});
    assert_eq!(
        call(
            &worker,
            POLL,
            Some(ack.clone()),
            Some(&other.credential),
            false
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    for (field, wrong) in [
        ("boot_id", json!(Uuid::new_v4())),
        ("attempt_id", json!(Uuid::new_v4())),
        ("generation", json!(generation + 1)),
        ("task_id", json!(other.selection.lineage.task_id)),
    ] {
        let mut forged = ack.clone();
        forged["report"]["details"]["diagnosis"]["journal_attempt"][field] = wrong;
        assert_eq!(receipt(forged).await.0, StatusCode::CONFLICT);
    }
    let mut unsafe_ack = ack.clone();
    unsafe_ack["report"]["details"]["diagnosis"]["raw_log"] = json!("fixture local log");
    assert_eq!(receipt(unsafe_ack).await.0, StatusCode::BAD_REQUEST);
    let mut unsafe_code = ack.clone();
    unsafe_code["report"]["details"]["diagnosis"]["hold_code"] = json!("a_local_path");
    assert_eq!(receipt(unsafe_code).await.0, StatusCode::BAD_REQUEST);
    let mut stale = ack.clone();
    stale["report"]["details"]["diagnosis"]["observed_at_ms"] = json!(now - 120_000);
    assert_eq!(receipt(stale).await.0, StatusCode::CONFLICT);

    let (status, value) = receipt(ack.clone()).await;
    assert_eq!(status, StatusCode::OK, "{value}");
    let verified = read(&supervisor, show.clone()).await;
    assert_eq!(verified.0, StatusCode::OK, "{}", verified.1);
    assert_eq!(verified.1["status"], "completed");
    recovery::exercise(&worker, &f.credential, &supervisor, &outside, &target).await;
    assert_eq!(verified.1["result"]["diagnosis"], diagnosis);
    assert_eq!(receipt(ack.clone()).await.0, StatusCode::OK);
    assert_eq!(read(&global, show.clone()).await, verified);
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM held_slot_diagnostics WHERE operation_id=$1")
            .bind(operation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows, 1);
    assert!(compatible_poll(&worker, &f.credential).await["operation_id"].is_null());

    let mut conn = pool.acquire().await.unwrap();
    let slots = aq_machine_control::slots::view_at(&mut conn, node, now)
        .await
        .unwrap();
    assert!(!slots.free(slot));
    for sibling in [2, 4] {
        assert!(
            aq_machine_control::slots::poll_free(&mut conn, node, sibling)
                .await
                .unwrap()
        );
    }
    drop(conn);

    let missing_id = Uuid::new_v4();
    assert_eq!(
        queue(&global, json!({"operation_id":missing_id,"target":target}))
            .await
            .1["status"],
        "queued"
    );
    assert_eq!(
        compatible_poll(&worker, &f.credential).await["operation_id"],
        json!(missing_id)
    );
    let mut missing = diagnosis.clone();
    missing["journal_attempt"] = Value::Null;
    missing["missing_evidence"] = json!("journal_missing");
    assert_eq!(receipt(json!({"operation_id":missing_id,"report":{
        "phase":"held_slot_diagnosis","ok":false,"details":{"status":"unavailable","diagnosis":missing}
    }})).await.0, StatusCode::OK);
    let gap = read(&supervisor, json!({"operation_id":missing_id}))
        .await
        .1;
    assert_eq!(gap["status"], "unavailable");
    assert_eq!(gap["result"]["diagnosis"], missing);

    let late_id = Uuid::new_v4();
    assert_eq!(
        queue(&supervisor, json!({"operation_id":late_id,"target":target}))
            .await
            .1["status"],
        "queued"
    );
    assert_eq!(
        compatible_poll(&worker, &f.credential).await["operation_id"],
        json!(late_id)
    );
    sqlx::query("UPDATE held_slot_diagnostics SET expires_at_ms=$2 WHERE operation_id=$1")
        .bind(late_id)
        .bind(now as i64 - 1)
        .execute(&pool)
        .await
        .unwrap();
    let mut late_ack = ack.clone();
    late_ack["operation_id"] = json!(late_id);
    assert_eq!(receipt(late_ack).await.0, StatusCode::CONFLICT);
    let expired = read(&supervisor, json!({"operation_id":late_id})).await.1;
    assert_eq!(expired["reason"], "diagnosis_expired");
    assert!(expired["result"].is_null());

    let reboot_id = Uuid::new_v4();
    assert_eq!(
        queue(
            &supervisor,
            json!({"operation_id":reboot_id,"target":target})
        )
        .await
        .1["status"],
        "queued"
    );
    assert_eq!(
        compatible_poll(&worker, &f.credential).await["operation_id"],
        json!(reboot_id)
    );
    sqlx::query("UPDATE delegated_node_boots SET boot_id=$2 WHERE node_id=$1")
        .bind(node)
        .bind(Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap();
    let mut old_boot_ack = ack;
    old_boot_ack["operation_id"] = json!(reboot_id);
    assert_eq!(receipt(old_boot_ack.clone()).await.0, StatusCode::CONFLICT);
    let stale_boot = read(&supervisor, show).await.1;
    assert_eq!(stale_boot["reason"], "stale_boot");
    assert!(stale_boot["result"].is_null());

    // The same-boot receiver now reports this cancelling claim's slot available.
    sqlx::query("UPDATE held_slot_diagnostics SET expires_at_ms=$1 WHERE operation_id=$2")
        .bind(now as i64 - 1)
        .bind(reboot_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE delegated_node_boots SET boot_id=$2 WHERE node_id=$1")
        .bind(node)
        .bind(boot)
        .execute(&pool)
        .await
        .unwrap();
    let fresh = chrono::Utc::now().timestamp_millis() as u64;
    report.observed_at_ms = fresh;
    let inventory = report.slot_availability.as_mut().unwrap();
    inventory.boot_id = boot;
    inventory.observed_at_ms = fresh;
    inventory.unavailable.clear();
    aq_swarm::machine::record(&pool, node, &report, fresh)
        .await
        .unwrap();
    compatible_poll(&worker, &f.credential).await;
    let denied = queue(
        &supervisor,
        json!({"operation_id":Uuid::new_v4(),"target":target}),
    )
    .await;
    assert_eq!(denied.1["reason"], "slot_not_reported_held");
    recovery::after_release(
        &worker,
        &f.credential,
        &supervisor,
        &target,
        &pool,
        &mut report,
    )
    .await;
    let hot =
        json!(aq_server::execution::authority::hot::HotState::from_compat(&f.profiled).unwrap());
    sqlx::query("INSERT INTO profiled_authority_hot(attempt_id,state,record_revision,authority_revision,grant_revision) VALUES($1,$2,1,1,0)")
        .bind(attempt).bind(hot).execute(&pool).await.unwrap();
    sqlx::query("UPDATE profiled_authority_hot SET state=state || '{\"status\":\"cancelling\",\"revoked\":true}'::jsonb WHERE attempt_id=$1")
        .bind(attempt).execute(&pool).await.unwrap();
    let available_id = Uuid::new_v4();
    let req = json!({"operation_id":available_id,"target":target});
    assert_eq!(queue(&outside, req.clone()).await.0, StatusCode::FORBIDDEN);
    let queued = queue(&supervisor, req).await.1;
    assert_eq!(queued["status"], "queued", "{queued}");
    assert_eq!(
        compatible_poll(&worker, &f.credential).await["operation_id"],
        json!(available_id)
    );
    let replacement = Uuid::new_v4();
    let mut available_ack = old_boot_ack;
    available_ack["operation_id"] = json!(available_id);
    let observed = &mut available_ack["report"]["details"]["diagnosis"];
    observed["observed_at_ms"] = json!(fresh);
    for key in [
        "hold_code",
        "hold_attempt_id",
        "journal_attempt",
        "missing_evidence",
    ] {
        observed[key] = Value::Null;
    }
    observed["available_slot"] = json!({"state":"stopped","reason":null,"launched":true,
        "boot_id":boot,"generation":generation,"journal_revision":22,"stop_proof_digest":"c".repeat(64),
        "reused_by_attempt_id":replacement,"inventory_stale":null});
    let mut forged = available_ack.clone();
    forged["report"]["details"]["diagnosis"]["available_slot"]["boot_id"] = json!(current_boot);
    assert_eq!(receipt(forged).await.0, StatusCode::CONFLICT);
    assert_eq!(receipt(available_ack).await.0, StatusCode::OK);
    let result = read(&supervisor, json!({"operation_id":available_id}))
        .await
        .1;
    let evidence = &result["result"]["diagnosis"]["available_slot"];
    assert_eq!(evidence["state"], "stopped");
    assert_eq!(evidence["slot_reused"], true);
    assert!(evidence.get("reused_by_attempt_id").is_none());
    let held: bool =
        sqlx::query_scalar("SELECT holds_task FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(held);
    recovery::archived(&worker, &f.credential, &supervisor, &target, &pool).await;
}

#[test]
fn held_slot_commands_match_the_registry_contract() {
    let published: Value = serde_json::from_str(include_str!(
        "../../../../../protocol/commands/v1/commands.json"
    ))
    .unwrap();
    let registry = aq_server::commands::document();
    for name in [
        REQUEST,
        SHOW,
        "worker.receipt_recovery.request",
        "worker.receipt_recovery.show",
    ] {
        let command = |doc: &Value| {
            doc["commands"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["name"] == name)
                .unwrap()
                .clone()
        };
        assert_eq!(command(&published), command(&registry));
    }
}
