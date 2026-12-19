//! Supervisor-triggered `receipt_recovery_v1`: scope, receiver capability, dispatch shape,
//! idempotency, typed blockers and the cached redelivery after the hold clears.
use super::*;

const QUEUE: &str = "worker.receipt_recovery.request";
const READ: &str = "worker.receipt_recovery.show";
const FEATURES: &str = "held_slot_diagnosis_v1,receipt_recovery_v1";

async fn poll(app: &Router, token: &str, features: &str, body: &Value) -> (StatusCode, Value) {
    let r = app
        .clone()
        .oneshot(
            Request::post(POLL)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .header("X-AQ-Receiver-Version", "2")
                .header("X-AQ-Receiver-Features", features)
                .body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let s = r.status();
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    (s, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn refused_ack(id: Uuid, status: &str) -> Value {
    json!({"operation_id":id,"report":{"ok":false,"phase":"receipt_recovery","details":{"status":status,"refusal":null,
        "replayed":{"stopped":false,"result":false,"outbox_kinds":[]},"release":{"state":"none","at_ms":null},
        "handoff":{"state":"none","report_id":null},"inventory_contract":"receipt-inventory-v2"}}})
}

/// Runs while the worker reports the target's slot held, after its diagnosis settled.
pub(super) async fn exercise(
    app: &Router,
    token: &str,
    owner: &str,
    outside: &str,
    target: &Value,
) {
    let id = Uuid::new_v4();
    let req = json!({"operation_id":id,"reason":"Replay the sealed result for this held attempt","target":target});
    assert_eq!(
        supervised(app, outside, QUEUE, req.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    let mut wrong_generation = req.clone();
    wrong_generation["operation_id"] = json!(Uuid::new_v4());
    wrong_generation["target"]["expected_generation"] =
        json!(target["expected_generation"].as_u64().unwrap() + 1);
    assert_eq!(
        supervised(app, owner, QUEUE, wrong_generation).await.0,
        StatusCode::FORBIDDEN
    );
    let mut no_reason = req.clone();
    no_reason["reason"] = json!(" ");
    assert_eq!(
        supervised(app, owner, QUEUE, no_reason).await.0,
        StatusCode::BAD_REQUEST
    );
    // The receiver so far named only held-slot diagnosis.
    let mut unsupported = req.clone();
    unsupported["operation_id"] = json!(Uuid::new_v4());
    let (s, value) = supervised(app, owner, QUEUE, unsupported).await;
    assert_eq!(s, StatusCode::OK, "{value}");
    assert_eq!(
        (&value["status"], &value["blocker"]),
        (&json!("unavailable"), &json!("receiver_unsupported"))
    );
    // The installed desktop receiver advertises recovery after probing its pinned worker.
    assert!(
        receiver_poll(app, token, "local_diagnosis", FEATURES, json!({}))
            .await
            .1["operation_id"]
            .is_null()
    );
    let (s, queued) = supervised(app, owner, QUEUE, req.clone()).await;
    assert_eq!(s, StatusCode::OK, "{queued}");
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["reason"], req["reason"]);
    assert_eq!(supervised(app, owner, QUEUE, req.clone()).await.1, queued);
    let mut changed = req.clone();
    changed["reason"] = json!("different request");
    assert_eq!(
        supervised(app, owner, QUEUE, changed).await.0,
        StatusCode::CONFLICT
    );
    let mut second = req.clone();
    second["operation_id"] = json!(Uuid::new_v4());
    assert_eq!(
        supervised(app, owner, QUEUE, second).await.0,
        StatusCode::CONFLICT
    );
    // A receiver that does not name the job is never handed it.
    assert!(compatible_poll(app, token).await["operation_id"].is_null());
    let empty = (StatusCode::OK, json!({"operation_id":null}));
    assert_eq!(
        receiver_poll(
            app,
            token,
            "local_diagnosis",
            "held_slot_diagnosis_v1",
            json!({})
        )
        .await,
        empty
    );
    let (status, job) = receiver_poll(app, token, "hosted", FEATURES, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{job}");
    let mut expected = target.clone();
    expected.as_object_mut().unwrap().remove("machine_id");
    expected["operation_id"] = json!(id);
    expected["kind"] = json!("receipt_recovery_v1");
    // Same shape as the held-slot job: no machine_id and no reason on the wire.
    assert_eq!(job, expected);
    assert_eq!(
        receiver_poll(app, token, "local_diagnosis", FEATURES, json!({}))
            .await
            .1,
        job
    );
    assert_eq!(poll(app, token, FEATURES, &json!({})).await.1, job);
    let read = json!({"operation_id":id});
    assert_eq!(
        supervised(app, owner, READ, read.clone()).await.1["status"],
        "running"
    );
    let ack = refused_ack(id, "started_unverified");
    // A success claim names a report the server never recorded.
    let mut forged = ack.clone();
    let r = &mut forged["report"];
    r["ok"] = json!(true);
    r["details"]["status"] = json!("already_complete");
    r["details"]["release"]["state"] = json!("released");
    r["details"]["handoff"] = json!({"state":"delivered","report_id":Uuid::new_v4()});
    assert_eq!(
        poll(app, token, FEATURES, &forged).await.0,
        StatusCode::CONFLICT
    );
    let mut unknown = ack.clone();
    unknown["report"]["details"]["refusal"] = json!("a_local_path");
    assert_eq!(
        poll(app, token, FEATURES, &unknown).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        poll(app, token, "held_slot_diagnosis_v1", &ack).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(poll(app, token, FEATURES, &ack).await.0, StatusCode::OK);
    assert_eq!(poll(app, token, FEATURES, &ack).await.0, StatusCode::OK);
    assert_eq!(
        supervised(app, outside, READ, read.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    let shown = supervised(app, owner, READ, read).await.1;
    assert_eq!(shown["status"], "refused");
    assert_eq!(shown["result"], ack["report"]);
    let current = &shown["current_attempt"];
    assert_eq!(
        current["attempt_id"], target["expected_attempt_id"],
        "{shown}"
    );
    assert_eq!(current["holds_task"], true);
    assert_eq!(current["receipts_reconciled"], false);
    assert!(current["git_head"].is_null());
    assert_eq!(current["slot_reassigned"], false);
    assert!(poll(app, token, FEATURES, &json!({})).await.1["operation_id"].is_null());
}

/// Once the worker clears the hold after a dispatch, only its saved report may be asked for.
pub(super) async fn cleared_hold(
    app: &Router,
    token: &str,
    owner: &str,
    target: &Value,
    pool: &sqlx::PgPool,
    report: &aq_swarm::machine::MachineReport,
) {
    let node: Uuid = serde_json::from_value(target["node_id"].clone()).unwrap();
    let cached = "held_slot_diagnosis_v1,receipt_recovery_v1,receipt_recovery_cached_v1";
    let id = Uuid::new_v4();
    let request = json!({"operation_id":id,"reason":"Finish the held attempt","target":target});
    let (status, body) = supervised(app, owner, QUEUE, request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "queued", "{body}");
    let (_, job) = poll(app, token, cached, &json!({})).await;
    assert_eq!(
        (&job["operation_id"], &job["kind"]),
        (&json!(id), &json!("receipt_recovery_v1"))
    );
    let record = |held: bool| {
        let mut fresh = report.clone();
        let at = chrono::Utc::now().timestamp_millis() as u64;
        fresh.observed_at_ms = at;
        let inventory = fresh.slot_availability.as_mut().unwrap();
        inventory.observed_at_ms = at;
        if !held {
            inventory.unavailable.clear();
        }
        async move {
            aq_swarm::machine::record(pool, node, &fresh, at)
                .await
                .unwrap()
        }
    };
    record(false).await;
    let (_, again) = receiver_poll(app, token, "local_diagnosis", cached, json!({})).await;
    let mut expected = job.clone();
    expected["kind"] = json!("receipt_recovery_cached_v1");
    assert_eq!(again, expected);
    // A receiver without the cache cannot run the job any more: the blocker is recorded.
    assert!(poll(app, token, FEATURES, &json!({})).await.1["operation_id"].is_null());
    let read = json!({"operation_id":id});
    let blocked = supervised(app, owner, READ, read.clone()).await.1;
    assert_eq!(blocked["status"], "unavailable");
    assert_eq!(blocked["blocker"], "stale_boot");
    // A late acknowledgment of the dispatched job is still kept.
    let ack = refused_ack(id, "release_held");
    assert_eq!(poll(app, token, FEATURES, &ack).await.0, StatusCode::OK);
    let shown = supervised(app, owner, READ, read).await.1;
    assert_eq!(
        (&shown["status"], &shown["blocker"]),
        (&json!("refused"), &Value::Null)
    );
    record(true).await;
}

/// Another occupant of the slot blocks the request with a typed reason. The slot guard
/// forbids that state for an unreleased attempt, so the fixture bypasses its triggers.
pub(super) async fn reused_slot(
    app: &Router,
    owner: &str,
    target: &Value,
    pool: &sqlx::PgPool,
    project: Uuid,
) {
    let node: Uuid = serde_json::from_value(target["node_id"].clone()).unwrap();
    let slot = target["slot"].as_i64().unwrap() as i32;
    let occupant = Uuid::new_v4();
    let occupy = |occupied: bool| async move {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        if occupied {
            sqlx::query("INSERT INTO manual_agent_sessions(id,actor_id,node_id,project_id,spec,status,stage,created_at_ms,updated_at_ms) SELECT $1,id,$2,$3,'{}','running','Running',1,1 FROM users ORDER BY id LIMIT 1")
                .bind(occupant).bind(node).bind(project).execute(&mut *tx).await.unwrap();
            sqlx::query("INSERT INTO manual_agent_slots(session_id,node_id,slot) VALUES($1,$2,$3)")
                .bind(occupant)
                .bind(node)
                .bind(slot)
                .execute(&mut *tx)
                .await
                .unwrap();
        } else {
            sqlx::query("DELETE FROM manual_agent_slots WHERE session_id=$1")
                .bind(occupant)
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query("DELETE FROM manual_agent_sessions WHERE id=$1")
                .bind(occupant)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
    };
    occupy(true).await;
    let request =
        json!({"operation_id":Uuid::new_v4(),"reason":"Recover after reuse","target":target});
    let (status, body) = supervised(app, owner, QUEUE, request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (&body["status"], &body["blocker"]),
        (&json!("unavailable"), &json!("slot_reassigned"))
    );
    occupy(false).await;
}
