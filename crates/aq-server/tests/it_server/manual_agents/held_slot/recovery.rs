use super::*;

async fn poll(app: &Router, token: &str, features: &str, body: &Value) -> (StatusCode, Value) {
    let r = app
        .clone()
        .oneshot(
            Request::post(POLL)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .header("X-AQ-Receiver-Version", "2")
                .header("X-AQ-Receiver-Id", "local_diagnosis")
                .header("X-AQ-Receiver-Features", features)
                .body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let s = r.status();
    (
        s,
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap(),
    )
}

pub(super) async fn exercise(
    app: &Router,
    token: &str,
    owner: &str,
    outside: &str,
    target: &Value,
) {
    const QUEUE: &str = "worker.receipt_recovery.request";
    const READ: &str = "worker.receipt_recovery.show";
    let id = Uuid::new_v4();
    let req = json!({"operation_id":id,"reason":"Replay the sealed result for this held attempt","target":target});
    assert_eq!(
        supervised(app, outside, QUEUE, req.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    let mut unavailable = req.clone();
    unavailable["operation_id"] = json!(Uuid::new_v4());
    let (s, value) = supervised(app, owner, QUEUE, unavailable).await;
    assert_eq!(s, StatusCode::OK, "{value}");
    assert_eq!(value["blocker"], "receiver_unsupported");
    let features = "held_slot_diagnosis_v1,receipt_recovery_v1";
    assert!(poll(app, token, features, &json!({})).await.1["operation_id"].is_null());
    let (s, queued) = supervised(app, owner, QUEUE, req.clone()).await;
    assert_eq!(s, StatusCode::OK, "{queued}");
    assert_eq!(queued["status"], "queued");
    assert_eq!(supervised(app, owner, QUEUE, req.clone()).await.1, queued);
    let mut changed = req.clone();
    changed["reason"] = json!("different request");
    assert_eq!(
        supervised(app, owner, QUEUE, changed).await.0,
        StatusCode::CONFLICT
    );
    assert!(compatible_poll(app, token).await["operation_id"].is_null());
    let job = poll(app, token, features, &json!({})).await.1;
    let mut expected = target.clone();
    expected.as_object_mut().unwrap().remove("machine_id");
    expected["operation_id"] = json!(id);
    expected["kind"] = json!("receipt_recovery_v1");
    assert_eq!(job, expected);
    assert_eq!(poll(app, token, features, &json!({})).await.1, job);
    let ack = json!({"operation_id":id,"report":{"ok":false,"phase":"receipt_recovery","details":{"status":"started_unverified","refusal":null,
        "replayed":{"stopped":false,"result":false,"outbox_kinds":[]},"release":{"state":"none","at_ms":null},
        "handoff":{"state":"none","report_id":null},"inventory_contract":"receipt-inventory-v2"}}});
    let mut forged = ack.clone();
    let r = &mut forged["report"];
    r["ok"] = json!(true);
    r["details"]["status"] = json!("already_complete");
    r["details"]["release"]["state"] = json!("released");
    r["details"]["handoff"] = json!({"state":"delivered","report_id":Uuid::new_v4()});
    assert_eq!(
        poll(app, token, features, &forged).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(poll(app, token, features, &ack).await.0, StatusCode::OK);
    assert_eq!(poll(app, token, features, &ack).await.0, StatusCode::OK);
    let read = json!({"operation_id":id});
    assert_eq!(
        supervised(app, outside, READ, read.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        supervised(app, owner, READ, read).await.1["result"],
        ack["report"]
    );
}

pub(super) async fn after_release(
    app: &Router,
    token: &str,
    owner: &str,
    target: &Value,
    pool: &sqlx::PgPool,
    report: &mut aq_swarm::machine::MachineReport,
) {
    let features = "receipt_recovery_v1,receipt_recovery_cached_v1";
    let node = serde_json::from_value(target["node_id"].clone()).unwrap();
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let slot = target["slot"].as_u64().unwrap() as u32;
    report.observed_at_ms = now;
    let inventory = report.slot_availability.as_mut().unwrap();
    inventory.observed_at_ms = now;
    inventory
        .unavailable
        .push(aq_dashboard_contract::UnavailableSlot {
            slot,
            code: "local_recovery".into(),
            since_ms: now - 100,
        });
    aq_swarm::machine::record(pool, node, report, now)
        .await
        .unwrap();
    poll(app, token, features, &json!({})).await;
    let id = Uuid::new_v4();
    let request = json!({"operation_id":id,"reason":"Finish the held attempt","target":target});
    let (status, body) = supervised(app, owner, "worker.receipt_recovery.request", request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, job) = poll(app, token, features, &json!({})).await;
    assert_eq!(job["operation_id"], json!(id));
    assert_eq!(job["kind"], "receipt_recovery_v1");
    let fresh = now + 1;
    report.observed_at_ms = fresh;
    let inventory = report.slot_availability.as_mut().unwrap();
    inventory.observed_at_ms = fresh;
    inventory.unavailable.clear();
    aq_swarm::machine::record(pool, node, report, fresh)
        .await
        .unwrap();
    let (_, cached) = poll(app, token, features, &json!({})).await;
    let mut expected = job;
    expected["kind"] = json!("receipt_recovery_cached_v1");
    assert_eq!(cached, expected);
}

pub(super) async fn archived(
    app: &Router,
    token: &str,
    supervisor: &str,
    target: &Value,
    pool: &sqlx::PgPool,
) {
    let attempt: Uuid = serde_json::from_value(target["expected_attempt_id"].clone()).unwrap();
    let node: Uuid = serde_json::from_value(target["node_id"].clone()).unwrap();
    // Seed only the stopped and released boundary left by the prior assignment.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_stopped_receipts(attempt_id,node_id,operation_id,request_bytes,request_digest,proof_bytes,proof_digest,receipt_bytes,before_record_revision,before_grant_revision) VALUES($1,$2,gen_random_uuid(),'{}',encode(sha256('{}'::bytea),'hex'),'{}',encode(sha256('{}'::bytea),'hex'),'{}',1,1)")
        .bind(attempt).bind(node).execute(&mut *tx).await.unwrap();
    sqlx::query("UPDATE execution_attempt_compute SET released=true WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE worker_receipt_recoveries SET expires_at_ms=requested_at_ms+1 WHERE result IS NULL",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let features = "receipt_recovery_v1,receipt_recovery_cached_v1";
    poll(app, token, features, &json!({})).await;
    let id = Uuid::new_v4();
    let request = json!({"operation_id":id,"target":target,"reason":"Recover the stopped attempt from its archive"});
    let (status, queued) =
        supervised(app, supervisor, "worker.receipt_recovery.request", request).await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    assert_eq!(queued["status"], "queued", "{queued}");
    let (_, job) = poll(app, token, features, &json!({})).await;
    assert_eq!(job["kind"], "receipt_recovery_v1");
    assert_eq!(job["expected_attempt_id"], target["expected_attempt_id"]);
    assert_eq!(job["boot_id"], target["boot_id"]);
}
