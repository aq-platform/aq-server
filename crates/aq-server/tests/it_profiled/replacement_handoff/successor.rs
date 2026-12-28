use super::*;

#[tokio::test]
async fn missing_delivery_holds_the_handoff_instead_of_using_the_original_base() {
    let mut h = handed(Some("owner_stop")).await;
    let pool = h.env.f.db.pool().await;
    let predecessor = h.env.report.binding.attempt_id;
    let task = h.env.f.selection.lineage.task_id;
    h.env.f.state.source_retention = None;
    assert!(matches!(
        handoff::successor_base(&h.env.f.state, task, &replacement_of(predecessor)).await,
        Err(aq_server::error::AppError::Conflict(reason))
            if reason.starts_with("offer_refused handoff_candidate_not_ready")
    ));
    let refusal: Value =
        sqlx::query_scalar("SELECT refusal FROM task_offer_refusals WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(refusal["reason"], "candidate_service_unavailable");
    let shown = serde_json::from_value::<aq_role_settings::refusals::OfferRefusal>(refusal)
        .unwrap()
        .shown(1);
    assert_eq!(shown["blocker_owner"], "aq_git");
    assert_eq!(shown["wake_condition"], "candidate_service_restored");
}

// The successor's base from a legacy predecessor's bundle receipt.
#[tokio::test]
async fn handoff_successor_starts_from_saved_commit() {
    let h = handed(Some("owner_stop")).await;
    let pool = h.env.f.db.pool().await;
    let predecessor = h.env.report.binding.attempt_id;
    let task = h.env.f.selection.lineage.task_id;
    let base = admitted(&h.env).await.resolved_object.hex;
    let candidate = "c".repeat(40);
    let peer = git_peer(
        pool.clone(),
        h.socket.clone(),
        vec![ready_candidate(&candidate)],
    )
    .await;
    let found = handoff::successor_base(&h.env.f.state, task, &replacement_of(predecessor))
        .await
        .unwrap()
        .expect("a handed-off predecessor gives a saved base");
    let sent = peer.await.unwrap();
    // The successor's base is the candidate of the saved checkpoint on the
    // predecessor's admitted base, retained by the candidate handle.
    assert_eq!(found.oid, candidate);
    assert_ne!(found.oid, base);
    assert_eq!(found.predecessor, predecessor);
    assert_eq!(
        found.retention_handle,
        handoff::candidate_operation(predecessor)
    );
    assert_eq!(sent[0]["operation"], "candidate.create");
    assert_eq!(sent[0]["operation_id"], json!(found.retention_handle));
    assert_eq!(sent[0]["params"]["base"]["hex"], json!(base));
    assert_eq!(
        sent[0]["params"]["sources"][0]["oid"]["hex"],
        json!(h.env.checkpoint)
    );
    let row = sqlx::query("SELECT candidate_oid,candidate_operation_id,note_comment_id FROM attempt_handoffs WHERE attempt_id=$1")
        .bind(predecessor).fetch_one(&pool).await.unwrap();
    assert_eq!(
        row.get::<Option<String>, _>("candidate_oid"),
        Some(candidate.clone())
    );
    assert_eq!(
        row.get::<Option<Uuid>, _>("candidate_operation_id"),
        Some(found.retention_handle)
    );
    check_handoff_note(&h, &sent[0], &row).await;
    check_export_fence(&pool, &found, &base).await;
}

#[tokio::test]
async fn plain_failure_successor_keeps_predecessor_export() {
    let h = handed(None).await;
    let pool = h.env.f.db.pool().await;
    let predecessor = h.env.report.binding.attempt_id;
    let calls = silent_git(&h.socket);
    let task = h.env.f.selection.lineage.task_id;
    assert!(
        handoff::successor_base(&h.env.f.state, task, &replacement_of(predecessor))
            .await
            .unwrap()
            .is_none(),
        "no handoff row: the successor shares the predecessor's export"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no aq-git I/O"
    );
    assert!(comments(&h).await.is_empty());
    let mut conn = pool.acquire().await.unwrap();
    let request = export_request(&"c".repeat(40), handoff::candidate_operation(predecessor));
    assert!(
        !handoff::export_is_handoff(&mut conn, predecessor, &request)
            .await
            .unwrap()
    );
}

// The successor's base from a legacy predecessor's bundle receipt.
#[tokio::test]
async fn handoff_poll_retry_replays_candidate_and_single_comment() {
    let h = handed(Some("service_stop")).await;
    let pool = h.env.f.db.pool().await;
    let predecessor = h.env.report.binding.attempt_id;
    let task = h.env.f.selection.lineage.task_id;
    let candidate = "d".repeat(40);
    let peer = git_peer(
        pool.clone(),
        h.socket.clone(),
        vec![ready_candidate(&candidate)],
    )
    .await;
    let first = handoff::successor_base(&h.env.f.state, task, &replacement_of(predecessor))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(peer.await.unwrap().len(), 1);
    // The retry replays the stored candidate receipt: no socket listens now.
    std::fs::remove_file(&h.socket).unwrap();
    let again = handoff::successor_base(&h.env.f.state, task, &replacement_of(predecessor))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (again.oid, again.retention_handle),
        (first.oid, first.retention_handle)
    );
    let intents: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM delivery_intents WHERE operation='candidate.create'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(intents, 1, "one candidate operation");
    assert_eq!(comments(&h).await.len(), 1, "one handoff note");
}

/// X7b: a conflicted handoff candidate holds the task with its reason, the
/// responsible service, the next action and the last change. The successor gets
/// no base (never the original one) and no candidate is recorded; a replay of
/// the stored receipt keeps the same hold without another aq-git call.
#[tokio::test]
async fn conflicted_handoff_candidate_holds_the_task_instead_of_the_original_base() {
    let h = handed(Some("owner_stop")).await;
    let pool = h.env.f.db.pool().await;
    let predecessor = h.env.report.binding.attempt_id;
    let task = h.env.f.selection.lineage.task_id;
    let conflicted = json!({"ok":true,"result":{"candidate_id":"OP","state":"conflicted","candidate":null,
        "clean_prefix":{"algorithm":"sha1","hex":"d".repeat(40)},"retention_handle":"OP","conflict_step":0,
        "conflicting_paths":[{"encoding":"hex","value":"7372632f6c69622e7273"}],
        "conflict_path_count":1,"conflict_paths_truncated":false}});
    let peer = git_peer(pool.clone(), h.socket.clone(), vec![conflicted]).await;
    let held = |found: Result<Option<handoff::HandoffBase>, aq_server::error::AppError>| match found
    {
        Err(aq_server::error::AppError::Conflict(reason)) => reason,
        Err(error) => panic!("{error:?}"),
        Ok(_) => panic!("a conflicted candidate is no successor base"),
    };
    let reason =
        held(handoff::successor_base(&h.env.f.state, task, &replacement_of(predecessor)).await);
    assert!(
        reason.starts_with("offer_refused handoff_candidate_not_ready"),
        "{reason}"
    );
    assert_eq!(peer.await.unwrap().len(), 1);
    let recorded = || async {
        sqlx::query_as::<_, (Value, i64)>(
            "SELECT refusal,recorded_at_ms FROM task_offer_refusals WHERE task_id=$1",
        )
        .bind(task)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let (refusal, changed) = recorded().await;
    assert_eq!(refusal["code"], "handoff_candidate_not_ready", "{refusal}");
    assert_eq!(refusal["predecessor"], json!(predecessor), "{refusal}");
    assert_eq!(refusal["reason"], "candidate_conflicted", "{refusal}");
    assert_eq!(refusal["service"], "project owner", "{refusal}");
    assert!(
        refusal["action"].as_str().unwrap().contains("at step 0"),
        "{refusal}"
    );
    assert!(changed > 0);
    let row = sqlx::query(
        "SELECT candidate_oid,note_comment_id FROM attempt_handoffs WHERE attempt_id=$1",
    )
    .bind(predecessor)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.get::<Option<String>, _>("candidate_oid"), None);
    assert_eq!(row.get::<Option<Uuid>, _>("note_comment_id"), None);
    assert!(comments(&h).await.is_empty());
    // The retry replays the stored receipt: no socket listens now.
    std::fs::remove_file(&h.socket).unwrap();
    held(handoff::successor_base(&h.env.f.state, task, &replacement_of(predecessor)).await);
    assert_eq!(
        recorded().await,
        (refusal, changed),
        "the last change stays"
    );
    let intents: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM delivery_intents WHERE operation='candidate.create'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(intents, 1, "one candidate operation");
}

/// The successor's admission observes the saved commit through the candidate
/// handle, never the configured source, and the stored body validates.
#[tokio::test]
async fn handoff_observation_is_the_saved_commit() {
    let (f, request, dir) = setup().await;
    let pool = f.db.pool().await;
    let row = sqlx::query("SELECT revision,binding,binding_observation FROM project_execution_bindings WHERE project_id=$1").bind(request.project_id).fetch_one(&pool).await.unwrap();
    let project = FrozenProjectBinding {
        project: serde_json::from_value(json!({"revision":row.get::<i64,_>("revision"),"binding":row.get::<Value,_>("binding"),"validated_at_ms":NOW,"validation":row.get::<Value,_>("binding_observation")})).unwrap(),
        snapshot_digest: "synthetic".into(), worker_membership_digest: "synthetic".into(),
        binding_observation: serde_json::from_value(row.get("binding_observation")).unwrap(), node_id: f.node.node_id,
        environment: "synthetic".into(), role: "synthetic".into(), intelligence_profile: "synthetic".into(), execution_profile: "synthetic".into(),
    };
    let policy = f
        .state
        .config
        .profiled_execution
        .as_ref()
        .unwrap()
        .project_policy_record(request.project_id)
        .unwrap();
    let base = handoff::HandoffBase {
        oid: "e".repeat(40),
        retention_handle: Uuid::new_v4(),
        predecessor: Uuid::new_v4(),
        checkpoint_operation: None,
    };
    let socket = &f.state.source_retention.as_ref().unwrap().config.git_socket;
    assert!(socket.starts_with(dir.path()));
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    let (oid, handle, repository) = (
        base.oid.clone(),
        base.retention_handle,
        request.repository_id,
    );
    let generation = request.binding_generation;
    let peer = tokio::spawn(async move {
        for operation in ["inspect", "retention.inspect"] {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let q: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(q["operation"], operation, "no ref resolution or export");
            let result = if operation == "inspect" {
                assert_eq!(q["params"]["oid"]["hex"], oid);
                json!({"oid":{"algorithm":"sha1","hex":oid},"tree":{"algorithm":"sha1","hex":"b".repeat(40)}})
            } else {
                assert_eq!(q["params"]["handle_id"], handle.to_string());
                json!({"version":1,"id":handle,"repository_id":repository,"binding_generation":generation,"generation":1,"state":"active","refs":[{"name":format!("refs/aq-git/candidates/{handle}/prefix/0"),"oid":oid}],"release_operation":null,"release_reason":null})
            };
            let mut reply = serde_json::to_vec(&json!({"protocol_version":1,"request_id":q["request_id"],"ok":true,"result":result})).unwrap();
            reply.push(b'\n');
            reader.get_mut().write_all(&reply).await.unwrap();
        }
    });
    let observed = source::observe_handoff(&f.state, &project, &policy, &base)
        .await
        .unwrap();
    peer.await.unwrap();
    assert_eq!(observed.admission.resolved_object.hex, base.oid);
    assert_ne!(observed.admission.resolved_object.hex, request.base.hex);
    assert_eq!(observed.retention_handle, base.retention_handle);
    let body: Value = serde_json::from_slice(&observed.bytes).unwrap();
    assert_eq!(
        body["evidence"]["handoff"]["predecessor"],
        json!(base.predecessor)
    );
    source::validate_body(&observed.bytes, request.project_id, NOW).unwrap();
}

async fn check_handoff_note(h: &Handed, request: &Value, row: &sqlx::postgres::PgRow) {
    let notes = comments(h).await;
    assert_eq!(notes.len(), 1);
    // Review minor: worker-reported text is the predecessor agent's comment.
    let author = serde_json::to_value(&notes[0].author).unwrap();
    assert_eq!(author["kind"], "agent", "{author}");
    assert_eq!(
        author["attempt_id"],
        json!(h.env.report.binding.attempt_id),
        "{author}"
    );
    assert!(
        notes[0]
            .body
            .as_deref()
            .unwrap()
            .contains("Worker-reported conclusion:"),
        "{:?}",
        notes[0].body
    );
    assert!(
        request["params"]["commit"]["message"]
            .as_str()
            .unwrap()
            .contains("\n\nworker-reported: "),
        "{}",
        request
    );
    assert!(
        notes[0]
            .body
            .as_deref()
            .unwrap()
            .contains("Handoff from attempt"),
        "{:?}",
        notes[0].body
    );
    assert!(
        notes[0].body.as_deref().unwrap().contains("owner_stop"),
        "{:?}",
        notes[0].body
    );
    assert_eq!(
        row.get::<Option<Uuid>, _>("note_comment_id"),
        Some(notes[0].comment_id)
    );
}

async fn check_export_fence(pool: &sqlx::PgPool, found: &handoff::HandoffBase, base: &str) {
    let predecessor = found.predecessor;
    let candidate = &found.oid;
    // The publication fence accepts only the fresh export of that candidate.
    let mut conn = pool.acquire().await.unwrap();
    let fresh = export_request(candidate, found.retention_handle);
    assert!(
        handoff::export_is_handoff(&mut conn, predecessor, &fresh)
            .await
            .unwrap()
    );
    let original = export_request(base, found.retention_handle);
    assert!(
        !handoff::export_is_handoff(&mut conn, predecessor, &original)
            .await
            .unwrap()
    );
    let other = export_request(candidate, Uuid::new_v4());
    assert!(
        !handoff::export_is_handoff(&mut conn, predecessor, &other)
            .await
            .unwrap()
    );
}

/// X7c: a handoff predecessor without a recorded result is an ordinary hold that names the
/// worker's result as its clearing event. Once the predecessor has ended so that it can never
/// report one (only its launch export is retained), the hold names the project owner's retry
/// instead, and the replacement assessment's check confirms the candidate can never be ready.
#[tokio::test]
async fn a_predecessor_that_ended_without_a_result_moves_to_the_owner_retry() {
    let h = handed(Some("owner_stop")).await;
    let pool = h.env.f.db.pool().await;
    let predecessor = h.env.report.binding.attempt_id;
    let task = h.env.f.selection.lineage.task_id;
    let calls = silent_git(&h.socket);
    let synthetic = |sql: &'static str, value: Option<Value>| {
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SET LOCAL session_replication_role=replica")
                .execute(&mut *tx)
                .await
                .unwrap();
            let mut q = sqlx::query(sql).bind(predecessor);
            if let Some(value) = value {
                q = q.bind(value);
            }
            q.execute(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
        }
    };
    // The predecessor's result is not recorded (yet).
    synthetic(
        "DELETE FROM profiled_result_heads WHERE attempt_id=$1",
        None,
    )
    .await;
    let held = || async {
        match handoff::successor_base(&h.env.f.state, task, &replacement_of(predecessor)).await {
            Err(aq_server::error::AppError::Conflict(reason)) => assert!(
                reason.starts_with("offer_refused handoff_candidate_not_ready"),
                "{reason}"
            ),
            other => panic!("{:?}", other.map(|b| b.map(|b| b.oid))),
        }
        let refusal: Value =
            sqlx::query_scalar("SELECT refusal FROM task_offer_refusals WHERE task_id=$1")
                .bind(task)
                .fetch_one(&pool)
                .await
                .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let terminal = handoff::saved_work_unavailable(&mut conn, task, predecessor)
            .await
            .unwrap();
        (refusal, terminal)
    };
    let (refusal, terminal) = held().await;
    assert_eq!(refusal["reason"], "predecessor_result_missing", "{refusal}");
    let shown = serde_json::from_value::<aq_role_settings::refusals::OfferRefusal>(refusal)
        .unwrap()
        .shown(1);
    assert_eq!(shown["blocker_owner"], "aq_worker", "{shown}");
    assert_eq!(
        shown["wake_condition"], "predecessor_result_recorded",
        "{shown}"
    );
    assert!(!terminal, "a result can still arrive");

    // Only the launch export is retained: the worker can no longer report a result.
    let retention = json!({"kind":"retained","receipt":common::profiled::artifact(
        &format!("aq.source-export/{}", Uuid::new_v4()), b"launch export")});
    for sql in [
        "UPDATE execution_attempts SET state=jsonb_set(state,'{retention}',$2) WHERE attempt_id=$1",
        "UPDATE profiled_authority_hot SET state=jsonb_set(state,'{retention}',$2) WHERE attempt_id=$1",
    ] {
        synthetic(sql, Some(retention.clone())).await;
    }
    let (refusal, terminal) = held().await;
    assert_eq!(
        refusal["reason"], "predecessor_ended_without_result",
        "{refusal}"
    );
    assert_eq!(refusal["service"], "project owner", "{refusal}");
    assert!(
        refusal["action"].as_str().unwrap().contains("fresh=true"),
        "{refusal}"
    );
    let shown = serde_json::from_value::<aq_role_settings::refusals::OfferRefusal>(refusal)
        .unwrap()
        .shown(1);
    assert_eq!(shown["blocker_owner"], "project_owner", "{shown}");
    assert_eq!(shown["wake_condition"], "owner_retry_authorized", "{shown}");
    assert!(terminal, "the candidate can never be ready");
    // A checkpoint upload in flight could still bring the result: the hold reopens.
    synthetic(
        "UPDATE source_transfers SET state='import_pending' WHERE attempt_id=$1",
        None,
    )
    .await;
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        !handoff::saved_work_unavailable(&mut conn, task, predecessor)
            .await
            .unwrap()
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no aq-git I/O without a result"
    );
}
