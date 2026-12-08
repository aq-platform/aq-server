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
