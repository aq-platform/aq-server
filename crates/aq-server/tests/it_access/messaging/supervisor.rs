use super::*;
fn recipient(conversation: Uuid) -> Value {
    json!({"kind":"global_supervisor","conversation_id":conversation})
}
fn addressed(conversation: Uuid) -> Value {
    let mut m = message(recipient(conversation));
    m["thread_id"] = json!(conversation);
    m
}
pub(super) async fn send_to_current(e: &Env) -> (Uuid, Uuid) {
    let current: Uuid = sqlx::query_scalar(
        "SELECT conversation_id FROM global_supervisor_conversation WHERE singleton",
    )
    .fetch_one(&e.pool)
    .await
    .unwrap();
    let path = "/v1/agent/messages/send";
    let other = Uuid::new_v4();
    let (status, body) = send(&e.app, path, Some(&e.token), Some(addressed(other))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = send(
        &e.app,
        path,
        Some(&e.token),
        Some(message(recipient(current))),
    )
    .await;
    assert_eq!(body["code"], "invalid_request", "{status} {body}");
    let request = addressed(current);
    let (status, receipt) = send(&e.app, path, Some(&e.token), Some(request.clone())).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["recipient"], recipient(current));
    assert_eq!(
        (receipt["thread_id"].clone(), receipt["disposition"].clone()),
        (json!(current), json!("queued"))
    );
    assert_eq!(
        send(&e.app, path, Some(&e.token), Some(request.clone()))
            .await
            .1,
        receipt
    );
    let message_id: Uuid = request["message_id"].as_str().unwrap().parse().unwrap();
    (current, message_id)
}
pub(super) async fn verify_record(e: &Env, message_id: Uuid) {
    // Agent mail goes to the supervisor's inbox, apart from the conversation
    // the owner reads.
    let (sender, recipient, thread, inbox): (Value, Value, Uuid, Uuid) = sqlx::query_as("SELECT m.sender,m.recipient,m.thread_id,i.inbox_id FROM mailbox_messages m, global_supervisor_conversation g JOIN supervisor_conversation_ids i USING(conversation_id) WHERE m.message_id=$1 AND g.singleton")
        .bind(message_id).fetch_one(&e.pool).await.unwrap();
    assert_eq!(sender, json!({"kind":"session","binding":e.binding}));
    assert_eq!(thread, inbox, "agent mail lands in the supervisor's inbox");
    assert_eq!(
        recipient,
        json!({"kind":"supervisor_inbox","inbox_id":inbox})
    );
    let retained: i64 = sqlx::query_scalar(
        "SELECT retained_operations FROM global_supervisor_conversation WHERE singleton",
    )
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(retained, 1);
}
pub(super) async fn verify_mailbox_access(e: &Env, current: Uuid) {
    // Owners use the conversation API; neither inbox can read the supervisor mailbox.
    assert_eq!(
        send(
            &e.admin,
            "/api/messages/send",
            None,
            Some(addressed(current))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        list(e, recipient(current), "0").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &e.admin,
            "/api/messages/inbox",
            None,
            Some(json!({"recipient":recipient(current),"after":"0","limit":1}))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

/// Supervisor mail to `task` from the global supervisor, from the project
/// supervisor of the task's project and from a sender stored before
/// `conversation_id` was recorded, as a worker node polls it: every sender is
/// stored with the session lease's generation 0 and the batch still matches
/// the published aq-agent-api `MessageNodeBatch` schema.
pub(super) async fn node_batch_matches_the_agent_api(e: &Env, task: &Value) {
    let project: Uuid = e.binding["project_id"].as_str().unwrap().parse().unwrap();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}') ON CONFLICT DO NOTHING")
        .bind(project).bind(json!({"name":"Mail"})).execute(&e.pool).await.unwrap();
    let mut sent = Vec::new();
    for scope in [None, Some(project), None] {
        let token = crate::common::supervisor::supervisor_token(&e.state, &e.pool, scope).await;
        let request = message(task.clone());
        let (status, receipt) = send(
            &e.app,
            "/v1/supervisor/messages/send",
            Some(&token),
            Some(request.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        let conversation: Uuid = sqlx::query_scalar(
            "SELECT conversation_id FROM supervisor_conversation_ids WHERE project_id IS NOT DISTINCT FROM $1",
        )
        .bind(scope)
        .fetch_one(&e.pool)
        .await
        .unwrap();
        sent.push((request["message_id"].clone(), conversation));
    }
    // A sender stored before supervisor mail recorded its conversation.
    sqlx::query("UPDATE mailbox_messages SET sender=sender-'conversation_id' WHERE message_id=$1")
        .bind(sent[2].0.as_str().unwrap().parse::<Uuid>().unwrap())
        .execute(&e.pool)
        .await
        .unwrap();
    let stored: Vec<Value> = sqlx::query_scalar(
        "SELECT sender FROM mailbox_messages WHERE sender->>'kind'='central_supervisor' ORDER BY cursor",
    )
    .fetch_all(&e.pool)
    .await
    .unwrap();
    assert_eq!(stored.len(), 3);
    assert!(stored.iter().all(|s| s["generation"] == 0), "{stored:?}");

    let mut poll = node_request(e);
    poll["limit"] = json!(16);
    let (status, batch) = send(
        &e.app,
        "/v2/worker/messages/poll",
        Some(&e.node_token),
        Some(poll),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{batch}");
    let deliveries = batch["deliveries"].as_array().unwrap();
    assert_eq!(deliveries.len(), 3, "{batch}");
    for (message_id, conversation) in &sent {
        let delivery = deliveries
            .iter()
            .find(|d| &d["message_id"] == message_id)
            .unwrap();
        let sender = &delivery["sender"];
        assert_eq!(sender["kind"], "central_supervisor", "{sender}");
        assert_eq!(sender["generation"], 1, "{sender}");
        assert_eq!(sender["conversation_id"], json!(conversation), "{sender}");
        assert!(
            aq_agent_api::valid("MessageNodeDelivery", delivery),
            "{delivery}"
        );
    }
    assert!(aq_agent_api::valid("MessageNodeBatch", &batch), "{batch}");
}
