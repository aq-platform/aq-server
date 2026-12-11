use super::{StatusCode, Uuid, Value, build_worker_router, call, common, json, receiver_poll};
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
    assert!(
        receiver_poll(
            &worker,
            &f.credential,
            "local_diagnosis",
            "held_slot_diagnosis_v1",
            json!({})
        )
        .await
        .1["operation_id"]
            .is_null()
    );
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
        receiver_poll(
            &worker,
            &f.credential,
            "local_diagnosis",
            "held_slot_diagnosis_v1",
            ack.clone()
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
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
    recovery::cleared_hold(&worker, &f.credential, &supervisor, &target, &pool, &report).await;
    recovery::reused_slot(&worker, &supervisor, &target, &pool, project).await;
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
    let hosted = |body| {
        receiver_poll(
            &worker,
            &f.credential,
            "hosted",
            "held_slot_diagnosis_v1,sandbox_startup_v1,receiver_update_v1,service_restart_v1",
            body,
        )
    };
    assert_eq!(
        queue(&global, json!({"operation_id":missing_id,"target":target}))
            .await
            .1["status"],
        "queued"
    );
    assert_eq!(hosted(json!({})).await.1["operation_id"], json!(missing_id));
    let mut missing = diagnosis.clone();
    missing["journal_attempt"] = Value::Null;
    missing["missing_evidence"] = json!("journal_missing");
    let missing_ack = json!({"operation_id":missing_id,"report":{
        "phase":"held_slot_diagnosis","ok":false,"details":{"status":"unavailable","diagnosis":missing}
    }});
    assert_eq!(receipt(missing_ack.clone()).await.0, StatusCode::NOT_FOUND);
    assert_eq!(hosted(missing_ack).await.0, StatusCode::OK);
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
    assert_eq!(receipt(old_boot_ack).await.0, StatusCode::CONFLICT);
    let stale_boot = read(&supervisor, show).await.1;
    assert_eq!(stale_boot["reason"], "stale_boot");
    assert!(stale_boot["result"].is_null());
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
        "worker.slot.release",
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

#[tokio::test]
async fn global_supervisor_releases_a_slot_the_worker_reports_held() {
    let (f, _, _source_dir) = common::source_exports::setup().await;
    let pool = f.db.pool().await;
    let node = f.node.node_id;
    let boot = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO delegated_node_boots(node_id,boot_id,registration) VALUES($1,$2,'{}')",
    )
    .bind(node)
    .bind(boot)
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
    // The server knows no attempt for this slot: only the worker's report counts.
    report.slot_availability = Some(aq_dashboard_contract::SlotAvailabilityReport {
        node_id: node,
        boot_id: boot,
        observed_at_ms: now,
        unavailable: vec![aq_dashboard_contract::UnavailableSlot {
            slot: 3,
            code: "recovery_exhausted".into(),
            since_ms: now - 5_000,
        }],
    });
    aq_swarm::machine::record(&pool, node, &report, now)
        .await
        .unwrap();

    // The bridge runs the owner's command for a supervisor.
    let worker = aq_server::build_worker_router_with_owner_app(
        f.state.clone(),
        aq_server::build_admin_router(f.state.clone()),
    );
    let project = supervisor_token(&f.state, &pool, Some(f.selection.lineage.project_id)).await;
    let global = supervisor_token(&f.state, &pool, None).await;
    let id = Uuid::new_v4();
    let order =
        |slot| json!({"operation_id":id,"node_id":node,"kind":"slot_release_v1","slot":slot});
    let release = |token, body| supervised(&worker, token, "worker.slot.release", body);
    // Workers serve every project: a project supervisor escalates to the global one.
    assert_ne!(release(&project, order(3)).await.0, StatusCode::OK);
    assert_eq!(release(&global, order(2)).await.0, StatusCode::CONFLICT);
    assert_eq!(release(&global, order(3)).await.0, StatusCode::OK);
    assert_eq!(release(&global, order(3)).await.0, StatusCode::OK);

    // A receiver that does not name the job is never handed it.
    assert_eq!(
        compatible_poll(&worker, &f.credential).await["operation_id"],
        Value::Null
    );
    let poll = worker
        .clone()
        .oneshot(
            Request::post(POLL)
                .header("authorization", format!("Bearer {}", f.credential))
                .header("content-type", "application/json")
                .header("X-AQ-Receiver-Features", "slot_release_v1")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    let job: Value =
        serde_json::from_slice(&poll.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        (&job["operation_id"], &job["kind"], &job["slot"]),
        (&json!(id), &json!("slot_release_v1"), &json!(3))
    );
    let done = json!({"ok":true,"phase":"slot_release","details":{"slot":3,"hold_code":"recovery_exhausted"}});
    let receipt = json!({"operation_id":id,"report":done});
    assert_eq!(
        call(&worker, POLL, Some(receipt), Some(&f.credential), false)
            .await
            .0,
        StatusCode::OK
    );
    let (job, features): (Value, Value) = sqlx::query_as(
        "SELECT to_jsonb(j),r.features FROM worker_diagnostic_jobs j
         JOIN worker_diagnostic_receivers r USING(node_id,receiver_id) WHERE j.id=$1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (&job["status"], &job["result"]),
        (&json!("completed"), &done)
    );
    assert_eq!(features, json!(["slot_release_v1"]));
}
