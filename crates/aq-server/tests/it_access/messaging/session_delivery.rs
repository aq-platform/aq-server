//! Session mail records its delivery intent when accepted, and that same
//! delivery reaches the harness and ends with the agent's receipt.
use super::*;

async fn delivery_rows(e: &Env, message: &Value) -> Vec<(Uuid, String)> {
    sqlx::query_as("SELECT delivery_id,disposition FROM mailbox_deliveries WHERE message_id=$1::text::uuid AND attempt_id=$2::text::uuid")
        .bind(message.as_str().unwrap())
        .bind(e.binding["attempt_id"].as_str().unwrap())
        .fetch_all(&e.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn owner_mail_to_running_session_is_delivered_and_acknowledged() {
    let e = setup().await;
    let session = mailbox(&e, true);
    let m = message(session.clone());
    let (status, accepted) = send(&e.admin, "/api/messages/send", None, Some(m.clone())).await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    assert_eq!(accepted["disposition"], "queued");

    // Acceptance records the pending delivery to the exact recipient attempt.
    let rows = delivery_rows(&e, &m["message_id"]).await;
    assert_eq!(rows.len(), 1, "accepted session mail has a delivery record");
    let (delivery, disposition) = rows[0].clone();
    assert_eq!(disposition, "pending");

    // The worker's claim hands out that same delivery, with the message body.
    let mut poll = node_request(&e);
    poll["limit"] = json!(16);
    let (status, batch) = send(
        &e.app,
        "/v2/worker/messages/poll",
        Some(&e.node_token),
        Some(poll.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{batch}");
    let deliveries = batch["deliveries"].as_array().unwrap();
    assert_eq!(deliveries.len(), 1, "{batch}");
    assert_eq!(deliveries[0]["delivery_id"], json!(delivery));
    assert_eq!(deliveries[0]["message_id"], m["message_id"]);
    assert_eq!(deliveries[0]["body"], m["body"]);
    for disposition in ["received_by_node", "handed_to_harness"] {
        let mut ack = node_request(&e);
        ack["operation_id"] = json!(Uuid::new_v4());
        ack["delivery_id"] = json!(delivery);
        ack["disposition"] = json!(disposition);
        let (status, a) = send(
            &e.app,
            "/v2/worker/messages/ack",
            Some(&e.node_token),
            Some(ack),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{a}");
    }
    assert_eq!(
        delivery_rows(&e, &m["message_id"]).await,
        [(delivery, "handed_to_harness".to_string())]
    );
    let (_, inbox) = list(&e, session.clone(), "0").await;
    assert_eq!(
        inbox["messages"][0]["delivery"]["disposition"],
        "handed_to_harness"
    );
    // Handed off once: a later claim does not inject it again.
    let (_, again) = send(
        &e.app,
        "/v2/worker/messages/poll",
        Some(&e.node_token),
        Some(poll),
    )
    .await;
    assert!(
        again["deliveries"].as_array().unwrap().is_empty(),
        "{again}"
    );

    // The agent's own receipt completes delivery.
    let ack = json!({"operation_id":Uuid::new_v4(),"recipient":session,"message_id":m["message_id"],"disposition":"read"});
    let (status, a) = send(&e.app, "/v1/agent/messages/ack", Some(&e.token), Some(ack)).await;
    assert_eq!(status, StatusCode::OK, "{a}");
    let receipt: String = sqlx::query_scalar(
        "SELECT disposition FROM mailbox_receipts WHERE message_id=$1::text::uuid",
    )
    .bind(m["message_id"].as_str().unwrap())
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(receipt, "read");
}

/// Production native launches hold `message.read` as a sealed grant, not as a
/// frozen profile capability. The worker's claim must accept the grant, as the
/// agent's own inbox read does.
#[tokio::test]
async fn worker_claim_accepts_the_sealed_message_read_grant() {
    let e = setup_with(Some(json!([
        {"operation":"message.read","scope":"task:subtree"}
    ])))
    .await;
    sqlx::query(
        "UPDATE agent_launch_bindings SET profile=jsonb_set(profile,'{capabilities}','[\"read.get\"]')",
    )
    .execute(&e.pool)
    .await
    .unwrap();
    let session = mailbox(&e, true);
    let m = message(session);
    assert_eq!(
        send(&e.admin, "/api/messages/send", None, Some(m.clone()))
            .await
            .0,
        StatusCode::OK
    );
    let mut poll = node_request(&e);
    poll["limit"] = json!(16);
    let (status, batch) = send(
        &e.app,
        "/v2/worker/messages/poll",
        Some(&e.node_token),
        Some(poll),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{batch}");
    assert_eq!(batch["deliveries"][0]["message_id"], m["message_id"]);
}
