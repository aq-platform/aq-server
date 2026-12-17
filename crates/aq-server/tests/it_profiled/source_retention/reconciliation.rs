use super::{harness::source_state, pending::*, *};
use tokio::net::UnixListener;

fn transfer_path(h: &Harness, project: Uuid) -> String {
    format!(
        "/api/projects/{project}/source-transfers/{}",
        h.manifest.transfer_id
    )
}

async fn attempt_state(h: &Harness) -> (Value, bool) {
    sqlx::query_as("SELECT state,holds_task FROM execution_attempts WHERE attempt_id=$1")
        .bind(h.offer.attempt.attempt_id)
        .fetch_one(&h.pool)
        .await
        .unwrap()
}

async fn unconfirmed(h: &Harness) {
    let row: (String, bool, bool, Option<Value>, Option<Value>) = sqlx::query_as(
        "SELECT state,dispatch_intent,staging_released,receipt,central_receipt FROM source_transfers WHERE transfer_id=$1",
    )
    .bind(h.manifest.transfer_id)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(row, ("import_pending".into(), true, false, None, None));
}

async fn pending_import(h: &Harness) -> (UnixListener, Value) {
    h.upload_manifest().await;
    let listener = UnixListener::bind(h.dir.path().join("git.sock")).unwrap();
    let finalize = h.finalize();
    let (client, import) = accept(&listener, "artifact.import").await;
    drop(client);
    assert_eq!(
        finalize.await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let native: CanonicalManifest = serde_json::from_slice(&h.bytes).unwrap();
    let m = &h.manifest;
    let raw = json!({
        "receiver_installation_id":Uuid::new_v4(),"repository_id":m.source.repository_id,
        "binding_generation":m.source.binding_generation,"transfer_id":m.artifact_id,
        "source":m.checkpoint,"retention_handle":m.artifact_id,
        "manifest_digest":hash(&serde_json::to_vec(&native).unwrap()),"retention_state":"active","historical":false
    });
    (listener, journal(&import, raw))
}

#[tokio::test]
async fn reconciliation_refuses_missing_indeterminate_mismatched_and_stale_git_evidence() {
    let h = Harness::new().await;
    let (listener, journal) = pending_import(&h).await;
    let path = transfer_path(&h, h.offer.spec.project_id) + "/reconcile";
    let attempt = attempt_state(&h).await;
    let pass = || h.json(&path, json!({}));

    let observe_missing = async {
        let (mut client, show) = accept(&listener, "operation.show").await;
        let error = json!({"protocol_version":1,"request_id":show["request_id"],"ok":false,"error":{"code":"operation_not_found"}});
        client
            .get_mut()
            .write_all(format!("{error}\n").as_bytes())
            .await
            .unwrap();
    };
    let ((code, body), ()) = tokio::join!(pass(), observe_missing);
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.to_string().contains("operation is missing"), "{body}");

    let mut indeterminate = journal.clone();
    indeterminate["status"] = json!("pending");
    indeterminate["phase"] = json!("indeterminate");
    let mut mismatched = journal.clone();
    mismatched["result"]["source"]["hex"] = json!("e".repeat(40));
    let mut wrong_operation = journal.clone();
    wrong_operation["id"] = json!(Uuid::new_v4());
    let mut wrong_manifest = journal.clone();
    wrong_manifest["metadata"]["manifest_digest"] = json!("f".repeat(64));
    for (value, message) in [
        (indeterminate, "no determinate completed import"),
        (mismatched, "unverified import receipt"),
        (
            wrong_operation,
            "does not match the recorded import dispatch",
        ),
        (wrong_manifest, "does not match the staged manifest"),
    ] {
        let peer = async {
            let (mut client, show) = accept(&listener, "operation.show").await;
            reply(&mut client, &show, value).await;
        };
        let ((code, body), ()) = tokio::join!(pass(), peer);
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(body.to_string().contains(message), "{body}");
    }

    let peer = async {
        let (mut client, show) = accept(&listener, "operation.show").await;
        reply(&mut client, &show, journal.clone()).await;
        let (mut client, inspect) = accept(&listener, "retention.inspect").await;
        assert_eq!(
            inspect["expected_binding_generation"],
            h.manifest.source.binding_generation
        );
        let error = json!({"protocol_version":1,"request_id":inspect["request_id"],"ok":false,"error":{"code":"binding_conflict"}});
        client
            .get_mut()
            .write_all(format!("{error}\n").as_bytes())
            .await
            .unwrap();
    };
    let ((code, body), ()) = tokio::join!(pass(), peer);
    assert_eq!(code, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("repository binding changed"));

    let peer = async {
        let (mut client, show) = accept(&listener, "operation.show").await;
        reply(&mut client, &show, journal).await;
        let (mut client, inspect) = accept(&listener, "retention.inspect").await;
        let mut retired = active_retention(&h.manifest);
        retired["state"] = json!("released");
        retired["release_operation"] = json!(Uuid::new_v4());
        reply(&mut client, &inspect, retired).await;
    };
    let ((code, body), ()) = tokio::join!(pass(), peer);
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.to_string().contains("retention is not active"));
    unconfirmed(&h).await;
    assert_eq!(attempt_state(&h).await, attempt);
}

#[tokio::test]
async fn reconciliation_rereads_frozen_binding_and_revocation_after_git_io() {
    let h = Harness::new().await;
    let (listener, journal) = pending_import(&h).await;
    let path = transfer_path(&h, h.offer.spec.project_id) + "/reconcile";
    let mut changed = h.offer.clone();
    changed
        .spec
        .bindings
        .as_mut()
        .unwrap()
        .source
        .as_mut()
        .unwrap()
        .binding_generation += 1;
    changed.spec = changed.spec.seal();
    let set_offer = |offer: Offer| {
        let h = &h;
        async move {
            sqlx::query("UPDATE execution_attempts SET state=jsonb_set(state,'{offer}',$2) WHERE attempt_id=$1")
                .bind(h.offer.attempt.attempt_id)
                .bind(json!(offer))
                .execute(&h.pool)
                .await
                .unwrap();
        }
    };
    let peer = async {
        let (mut client, show) = accept(&listener, "operation.show").await;
        reply(&mut client, &show, journal.clone()).await;
        let (mut client, inspect) = accept(&listener, "retention.inspect").await;
        set_offer(changed).await;
        reply(&mut client, &inspect, active_retention(&h.manifest)).await;
    };
    let ((code, body), ()) = tokio::join!(h.json(&path, json!({})), peer);
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.to_string()
            .contains("frozen source assignment mismatch")
    );
    unconfirmed(&h).await;
    set_offer(h.offer.clone()).await;

    let peer = async {
        let (mut client, show) = accept(&listener, "operation.show").await;
        reply(&mut client, &show, journal).await;
        let (mut client, inspect) = accept(&listener, "retention.inspect").await;
        assert_eq!(
            h.json(
                &format!("/api/workers/{}/revoke", h.identity.node_id),
                json!({})
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
        reply(&mut client, &inspect, active_retention(&h.manifest)).await;
    };
    let ((code, body), ()) = tokio::join!(h.json(&path, json!({})), peer);
    assert_eq!(code, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.to_string().contains("revoked"), "{body}");
    unconfirmed(&h).await;
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn reconciliation_refuses_a_supervisor_lease_revoked_during_observation() {
    let mut h = Harness::new().await;
    let (listener, journal) = pending_import(&h).await;
    let state = source_state(h.db.store().await, h.dir.path());
    h.app = aq_server::build_worker_router_with_owner_app(state, h.admin.clone());
    let supervisor = supervisor_credential(&h).await;
    let peer = async {
        let (mut client, show) = accept(&listener, "operation.show").await;
        reply(&mut client, &show, journal).await;
        let (mut client, inspect) = accept(&listener, "retention.inspect").await;
        let conversation =
            sqlx::query_scalar("SELECT conversation_id FROM global_supervisor_conversation")
                .fetch_one(&h.pool)
                .await
                .unwrap();
        aq_supervisor_control::session::revoke(
            &h.pool,
            conversation,
            Utc::now().timestamp_millis() as u64,
        )
        .await
        .map_err(|error| error.1)
        .unwrap();
        reply(&mut client, &inspect, active_retention(&h.manifest)).await;
    };
    let ((code, body), ()) = tokio::join!(
        supervisor_command(&h, &supervisor, "source.transfer.reconcile"),
        peer,
    );
    assert_eq!(code, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.to_string().contains("revoked"), "{body}");
    unconfirmed(&h).await;
}

#[tokio::test]
async fn reconciliation_records_historical_custody_without_reopening_released_attempt() {
    let h = Harness::new().await;
    let (listener, journal) = pending_import(&h).await;
    let disposition = ResultResponse {
        report_id: Uuid::new_v4(),
        disposition: ResultDisposition::Accepted,
        retention_release: true,
    };
    sqlx::query("UPDATE execution_attempts SET state=jsonb_set(jsonb_set(state,'{status}','\"finished\"'),'{disposition}',$2),holds_task=false WHERE attempt_id=$1")
        .bind(h.offer.attempt.attempt_id).bind(json!(disposition)).execute(&h.pool).await.unwrap();
    let state = attempt_state(&h).await;
    assert!(!state.1);
    let canonical = transfer_path(&h, h.offer.spec.project_id);
    let by_receipt = format!(
        "/api/projects/{}/source-transfers/{}",
        h.offer.spec.project_id,
        journal["id"].as_str().unwrap(),
    );
    let (code, pending) = h.request(Request::get(canonical), vec![], None).await;
    assert_eq!(code, StatusCode::OK, "{pending}");
    assert_eq!(pending["state"], "import_pending");
    assert_eq!(pending["import_operation_id"], journal["id"]);
    let (code, same) = h.request(Request::get(&by_receipt), vec![], None).await;
    assert_eq!(code, StatusCode::OK, "{same}");
    assert_eq!(same, pending);
    let active = async {
        let (mut client, show) = accept(&listener, "operation.show").await;
        reply(&mut client, &show, journal).await;
        let (mut client, inspect) = accept(&listener, "retention.inspect").await;
        reply(&mut client, &inspect, active_retention(&h.manifest)).await;
    };
    let path = by_receipt + "/reconcile";
    let ((code, view), ()) = tokio::join!(h.json(&path, json!({})), active);
    assert_eq!(code, StatusCode::OK, "{view}");
    assert_eq!(view["holds_task"], false);
    assert!(view["transfer"]["receipt"].is_object());
    assert_eq!(attempt_state(&h).await, state);
}

#[tokio::test]
#[ignore = "qualification requires immutable aq-git and bookworm Git 2.56.0 binaries"]
async fn native_import_survives_server_finalize_loss_and_concurrent_reconciliation() {
    let mut h = Harness::new().await;
    let bundle = WorkerBundle::create(&mut h).await;
    let native = h.dir.path().join("native.sock");
    let git = aq_delivery::source_transport::test_peer::TestGit::start(
        &h.dir.path().join("git"),
        &native,
        200,
    )
    .await;
    let repo = h.manifest.source.repository_id;
    real_call(&native,repo,"repo.register",json!({"identity":h.manifest.source.logical_identity,"mode":"central","remote_url":bundle.seed,"allow_file_transport":true,"allowed_refs":["refs/heads/main"],"allowed_targets":["refs/heads/main"]})).await;
    bundle.upload(&h).await;
    let before = attempt_state(&h).await;
    let listener = UnixListener::bind(h.dir.path().join("git.sock")).unwrap();
    let lost = h.finalize();
    let (client, import) = accept(&listener, "artifact.import").await;
    let raw = native_reply(&native, &import).await;
    assert_eq!(raw["ok"], true, "{raw}");
    lost.abort();
    assert!(lost.await.unwrap_err().is_cancelled());
    drop(client);
    unconfirmed(&h).await;

    // Fresh routers/runtime use only the durable database and Git state.
    let restarted = source_state(h.db.store().await, h.dir.path());
    h.admin = aq_server::build_admin_router(restarted.clone());
    h.app = aq_server::build_worker_router_with_owner_app(restarted, h.admin.clone());
    #[cfg(not(feature = "supervisor_full_access"))]
    let path = transfer_path(&h, h.offer.spec.project_id);
    #[cfg(not(feature = "supervisor_full_access"))]
    let path_reconcile = path.clone() + "/reconcile";
    #[cfg(feature = "supervisor_full_access")]
    let supervisor = supervisor_credential(&h).await;
    #[cfg(feature = "supervisor_full_access")]
    let show = || supervisor_command(&h, &supervisor, "source.transfer.show");
    #[cfg(feature = "supervisor_full_access")]
    let reconcile = || supervisor_command(&h, &supervisor, "source.transfer.reconcile");
    #[cfg(not(feature = "supervisor_full_access"))]
    let show = || h.request(Request::get(&path), vec![], None);
    #[cfg(not(feature = "supervisor_full_access"))]
    let reconcile = || h.json(&path_reconcile, json!({}));
    let (code, pending) = show().await;
    assert_eq!(code, StatusCode::OK, "{pending}");
    assert_eq!(pending["state"], "import_pending");
    assert_eq!(pending["dispatch_intent"], true);
    assert_eq!(pending["import_operation_id"], import["operation_id"]);
    assert_eq!(pending["artifact_id"], import["params"]["artifact_handle"]);
    assert!(pending["transfer"]["receipt"].is_null());
    assert_eq!(
        h.request(
            Request::get(transfer_path(&h, Uuid::new_v4())),
            vec![],
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    let peer = async {
        // Both callers enter the observation path before either can commit.
        let (mut first, a) = accept(&listener, "operation.show").await;
        let (mut second, b) = accept(&listener, "operation.show").await;
        for (client, request) in [(&mut first, a), (&mut second, b)] {
            assert_eq!(
                request["params"]["target_operation_id"],
                import["operation_id"]
            );
            forward(client, &native, &request).await;
        }
        for _ in 0..2 {
            let (mut client, request) = accept(&listener, "retention.inspect").await;
            assert_eq!(
                request["params"]["handle_id"],
                import["params"]["artifact_handle"]
            );
            forward(&mut client, &native, &request).await;
        }
    };
    let ((code, owner), (worker_code, worker), ()) = tokio::join!(
        reconcile(),
        h.json("/v1/execution/sources/finalize", h.status_body()),
        peer,
    );
    assert_eq!(code, StatusCode::OK, "{owner}");
    assert_eq!(worker_code, StatusCode::OK, "{worker}");
    assert_eq!(owner["transfer"], worker);
    assert_eq!(worker["receipt"]["receipt_id"], import["operation_id"]);
    assert_eq!(
        worker["receipt"]["transfer_id"],
        h.manifest.transfer_id.to_string()
    );
    let (code, replay) = reconcile().await;
    assert_eq!(code, StatusCode::OK, "{replay}");
    assert_eq!(replay, owner);
    assert_eq!(show().await, (StatusCode::OK, owner.clone()));
    // No socket peer is running for either replay.
    let saved: (Value, Value, bool) = sqlx::query_as(
        "SELECT receipt,central_receipt,staging_released FROM source_transfers WHERE transfer_id=$1",
    ).bind(h.manifest.transfer_id).fetch_one(&h.pool).await.unwrap();
    assert_eq!(
        saved,
        (worker["receipt"].clone(), raw["result"].clone(), true)
    );
    assert_eq!(attempt_state(&h).await, before);
    assert_eq!(owner["holds_task"], true);
    git.stop().await;
}

async fn native_reply(socket: &std::path::Path, request: &Value) -> Value {
    let stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let mut reader = BufReader::new(stream);
    reader
        .get_mut()
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

async fn forward(
    client: &mut BufReader<tokio::net::UnixStream>,
    socket: &std::path::Path,
    request: &Value,
) {
    let response = native_reply(socket, request).await;
    assert_eq!(response["ok"], true, "{response}");
    client
        .get_mut()
        .write_all(format!("{response}\n").as_bytes())
        .await
        .unwrap();
}

#[cfg(feature = "supervisor_full_access")]
async fn supervisor_credential(h: &Harness) -> String {
    let conversation: Uuid =
        sqlx::query_scalar("SELECT conversation_id FROM global_supervisor_conversation")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    sqlx::query("UPDATE supervisor_controls SET enabled=true,approved_by=(SELECT id FROM users WHERE role='owner'),profile='{}' WHERE conversation_id=$1")
        .bind(conversation).execute(&h.pool).await.unwrap();
    let instance = Uuid::new_v4();
    let now = Utc::now().timestamp_millis();
    sqlx::query("INSERT INTO supervisor_sessions(conversation_id,instance_id,phase,harness,provider,model,reasoning,cli_session_id,started_at_ms,heartbeat_at_ms) VALUES($1,$2,'running','claude','anthropic','fixture','default','fixture',$3,$3)")
        .bind(conversation).bind(instance).bind(now).execute(&h.pool).await.unwrap();
    aq_supervisor_control::session::issue_credential(
        &h.pool,
        conversation,
        instance,
        60_000,
        now as u64,
    )
    .await
    .map_err(|error| error.1)
    .unwrap()
}

#[cfg(feature = "supervisor_full_access")]
async fn supervisor_command(h: &Harness, token: &str, name: &str) -> (StatusCode, Value) {
    let response = h
        .app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/commands/{name}"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"params":{
                        "project_id":h.offer.spec.project_id,"transfer_id":h.manifest.transfer_id
                    }})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}
