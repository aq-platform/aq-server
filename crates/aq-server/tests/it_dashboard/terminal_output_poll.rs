//! Actual protected relay owners over synthetic running execution metadata.
//! No input injection, native process or physical terminal qualification.
use crate::common;
use aq_server::{
    execution::profiled::{Status, Stop},
    terminal::{
        self,
        config::Loaded,
        protection::{KeyFile, Keyring, ProtectionConfig},
        service,
    },
};
use aq_session_protocol::{Capability, ControllerLease, ProfiledGrant, TerminalIdentity, Text};
use aq_terminal_relay::{
    api::MutationReply,
    draft::{
        CAPABILITY, Effect, Envelope, FenceAck, InputMode, Peer, PeerUpload, Register, RelayPoll,
    },
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use common::profiled::{Fixture, NOW, fixture, insert};
use http_body_util::BodyExt;
use serde_json::Value;
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, atomic::Ordering},
};
use tower::ServiceExt;
use uuid::Uuid;

fn loaded(dir: &tempfile::TempDir) -> Arc<Loaded> {
    Arc::new(Loaded {
        keyring: Keyring::load(&ProtectionConfig {
            active_key_id: "output-poll".into(),
            keys: vec![KeyFile {
                id: "output-poll".into(),
                file: dir.path().join("key"),
            }],
        })
        .unwrap(),
        epoch_input: false,
        runtime_id: Uuid::new_v4(),
        runtime: Default::default(),
    })
}
async fn setup() -> (Fixture, tempfile::TempDir, Register) {
    let mut f = fixture().await;
    f.profiled.status = Status::Granted;
    f.profiled.execution_deadline_ms = Some(NOW + 60_000);
    f.profiled.grant = Some(ProfiledGrant {
        binding: f.profiled.offer.binding.clone(),
        grant_id: Uuid::new_v4(),
        expires_at_ms: NOW + 5000,
    });
    f.profiled.stop = Stop::Running;
    insert(&f).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("key"), [31u8; 32]).unwrap();
    std::fs::set_permissions(
        dir.path().join("key"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let mut config = (*f.state.config).clone();
    config.terminals = Some(loaded(&dir));
    f.state.config = Arc::new(config);
    terminal::persistence::install(&f.state).await.unwrap();
    let r = Register {
        version: 1,
        capability: Text::new(CAPABILITY).unwrap(),
        operation_id: Uuid::new_v4(),
        peer: Peer::Remote {
            node_id: f.node.node_id,
            boot_id: f.node.boot_id,
        },
        terminal: TerminalIdentity {
            session: f.profiled.offer.binding.session.clone(),
            terminal_id: Uuid::new_v4(),
            epoch: 1,
        },
        expected_authority_revision: 1,
        input_mode: InputMode::FiniteV1,
        advertised_capabilities: vec![Capability {
            id: Text::new(CAPABILITY).unwrap(),
            version: 1,
        }],
    };
    service::register(&f.state, &auth(&f).await, &r)
        .await
        .unwrap();
    (f, dir, r)
}
async fn auth(f: &Fixture) -> terminal::peer::AuthenticatedNode {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "authorization",
        format!("Bearer {}", f.credential).parse().unwrap(),
    );
    terminal::peer::authenticate(&f.state, &headers)
        .await
        .unwrap()
}
fn request(r: &Register) -> RelayPoll {
    RelayPoll {
        version: 1,
        capability: r.capability.clone(),
        peer: r.peer.clone(),
        cursor: 0,
        hold_ms: 0,
        active_subscriptions: 0,
        active_controllers: 0,
        advertised_capabilities: r.advertised_capabilities.clone(),
    }
}
async fn http(f: &Fixture, q: &RelayPoll) -> (StatusCode, Value) {
    let response = aq_server::build_worker_router(f.state.clone())
        .oneshot(
            Request::post("/v1/terminal-relay/output-poll")
                .header("authorization", format!("Bearer {}", f.credential))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(q).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}
async fn watch(f: &Fixture, r: &Register, ttl: u64) -> Uuid {
    let operation = Uuid::new_v4();
    service::mutate(
        &f.state,
        f.actor,
        &service::Mutation::Watch(aq_session_api::WatchRequest {
            terminal: r.terminal.clone(),
            operation_id: operation,
            expected_session_revision: 1,
            expires_at_ms: NOW + ttl,
            after_sequence: None,
        }),
    )
    .await
    .unwrap();
    operation
}
async fn queue_snapshot(f: &Fixture) -> Value {
    sqlx::query_scalar("SELECT jsonb_build_object('inputs',(SELECT jsonb_agg(to_jsonb(i) ORDER BY operation_id) FROM terminal_input_receipts i),'outbox',(SELECT jsonb_agg(to_jsonb(o) ORDER BY outbox_id) FROM terminal_outbox o),'sessions',(SELECT jsonb_agg(to_jsonb(s) ORDER BY terminal_id) FROM terminal_sessions s))").fetch_one(&f.db.pool().await).await.unwrap()
}

async fn acquire_and_acknowledge_control(
    f: &Fixture,
    r: &Register,
    node: &terminal::peer::AuthenticatedNode,
) -> ControllerLease {
    let MutationReply::Control { status, .. } = service::mutate(
        &f.state,
        f.actor,
        &service::Mutation::Control(aq_session_api::AcquireControlRequest {
            terminal: r.terminal.clone(),
            operation_id: Uuid::new_v4(),
            expected_session_revision: 1,
            expected_controller_generation: 0,
            expires_at_ms: NOW + 4000,
        }),
    )
    .await
    .unwrap() else {
        panic!()
    };
    let lease = status.lease.unwrap();
    let first = terminal::peer::poll(&f.state, node, &request(r))
        .await
        .unwrap();
    let fence = first
        .effects
        .iter()
        .find_map(|e| {
            if let Effect::Fence(f) = e {
                Some(f)
            } else {
                None
            }
        })
        .unwrap();
    terminal::peer::upload(
        &f.state,
        node,
        &PeerUpload {
            version: 1,
            capability: r.capability.clone(),
            peer: r.peer.clone(),
            exchange_id: Uuid::new_v4(),
            cursor: first.cursor,
            receipts: vec![],
            epoch_receipts: vec![],
            resize_receipts: vec![],
            fence_acks: vec![FenceAck {
                terminal: r.terminal.clone(),
                fence_id: fence.fence_id,
                generation: fence.generation,
            }],
            frames: vec![],
            snapshots: vec![],
            gaps: vec![],
        },
    )
    .await
    .unwrap();
    lease
}

async fn assert_input_deadline_errors(f: &Fixture, r: &Register, lease: &ControllerLease) {
    // The human boundary must preserve the specific deadline rule rather than
    // replacing it with the dashboard's generic invalid-request envelope.
    let before = queue_snapshot(f).await;
    for expires_at_ms in [NOW, NOW + 2001] {
        let invalid = service::Mutation::Input(aq_session_api::InputRequest {
            terminal: r.terminal.clone(),
            operation_id: Uuid::new_v4(),
            lease_id: lease.lease_id,
            expected_controller_generation: lease.generation,
            expected_session_revision: 1,
            expires_at_ms,
            bytes: b"PRIVATE_INPUT_SENTINEL".to_vec(),
            escape_key: false,
        });
        let response = aq_server::build_admin_router(f.state.clone())
            .oneshot(
                Request::post(format!(
                    "/api/v1/terminals/{}/mutations",
                    r.terminal.terminal_id
                ))
                .header("X-AQ-Request", "1")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&invalid).unwrap()))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            response.headers()["aq-terminal-server-time-ms"],
            NOW.to_string()
        );
        let body: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body["code"], "input_deadline", "{body}");
        assert!(body["message"].as_str().unwrap().contains("2000"));
        assert!(!body.to_string().contains("PRIVATE_INPUT_SENTINEL"));
        assert_eq!(before, queue_snapshot(f).await);
    }
}

#[tokio::test]
async fn output_poll_returns_watch_only_without_claiming_input_or_control_and_full_poll_is_unchanged()
 {
    let (f, _dir, r) = Box::pin(setup()).await;
    let node = auth(&f).await;
    let lease = acquire_and_acknowledge_control(&f, &r, &node).await;
    assert_input_deadline_errors(&f, &r, &lease).await;
    service::mutate(
        &f.state,
        f.actor,
        &service::Mutation::Input(aq_session_api::InputRequest {
            terminal: r.terminal.clone(),
            operation_id: Uuid::new_v4(),
            lease_id: lease.lease_id,
            expected_controller_generation: lease.generation,
            expected_session_revision: 1,
            expires_at_ms: NOW + 2000,
            bytes: b"unexecuted fixture input".to_vec(),
            escape_key: false,
        }),
    )
    .await
    .unwrap();
    let subscription = watch(&f, &r, 15000).await;
    let watch_cursor: i64 = sqlx::query_scalar(
        "SELECT outbox_id FROM terminal_outbox WHERE operation_id=$1 AND kind='watch'",
    )
    .bind(subscription)
    .fetch_one(&f.db.pool().await)
    .await
    .unwrap();
    let before = queue_snapshot(&f).await;
    assert_eq!(before, queue_snapshot(&f).await);
    let (code, body) = http(&f, &request(&r)).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let envelope: Envelope = serde_json::from_value(body).unwrap();
    assert_eq!(envelope.cursor, watch_cursor as u64);
    assert_eq!(envelope.effects.len(), 1);
    assert!(matches!(&envelope.effects[0],Effect::Watch(w) if w.subscription_id==subscription));
    assert_eq!(
        before,
        queue_snapshot(&f).await,
        "output delivery cannot mutate input,control or acknowledgement state"
    );
    let full = terminal::peer::poll(&f.state, &node, &request(&r))
        .await
        .unwrap();
    assert_eq!(
        full.effects
            .iter()
            .filter(|e| matches!(e, Effect::Input(_)))
            .count(),
        1,
        "full poll still dispatches with unchanged zero-controller activity hint"
    );
    assert!(!full.effects.iter().any(|e| matches!(e, Effect::Resize(_))));
}

fn resize(
    r: &Register,
    lease: &aq_session_protocol::ControllerLease,
    dimensions: (u16, u16),
) -> service::Mutation {
    service::Mutation::Resize(aq_session_api::ResizeRequest {
        terminal: r.terminal.clone(),
        operation_id: Uuid::new_v4(),
        lease_id: lease.lease_id,
        expected_controller_generation: lease.generation,
        expected_session_revision: 1,
        expires_at_ms: NOW + 2000,
        sequence: 1,
        columns: dimensions.0,
        rows: dimensions.1,
    })
}
#[tokio::test]
async fn resize_is_accepted_only_from_the_current_controller_within_bounds() {
    let (f, _dir, r) = Box::pin(setup()).await;
    let node = auth(&f).await;
    let lease = acquire_and_acknowledge_control(&f, &r, &node).await;
    // Out-of-range geometry and a caller with no scope on the terminal change nothing.
    let before = queue_snapshot(&f).await;
    for (columns, rows) in [(0, 24), (80, 0), (1001, 24), (80, 1001)] {
        service::mutate(&f.state, f.actor, &resize(&r, &lease, (columns, rows)))
            .await
            .unwrap_err();
    }
    service::mutate(&f.state, Uuid::new_v4(), &resize(&r, &lease, (80, 24)))
        .await
        .unwrap_err();
    let mut stale = lease.clone();
    stale.generation += 1;
    service::mutate(&f.state, f.actor, &resize(&r, &stale, (80, 24)))
        .await
        .unwrap_err();
    assert_eq!(before, queue_snapshot(&f).await);
    // The current controller's resize is accepted and queued for the worker.
    let reply = service::mutate(&f.state, f.actor, &resize(&r, &lease, (1000, 1000)))
        .await
        .unwrap();
    assert!(matches!(reply, MutationReply::Resize { sequence: 1, .. }));
    let polled = terminal::peer::poll(&f.state, &node, &request(&r))
        .await
        .unwrap();
    let sent: Vec<_> = polled
        .effects
        .iter()
        .filter_map(|e| {
            if let Effect::Resize(v) = e {
                Some(v)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        (sent[0].columns, sent[0].rows, sent[0].sequence),
        (1000, 1000, 1)
    );
    assert_eq!(sent[0].lease.lease_id, lease.lease_id);
    assert_eq!(sent[0].lease.generation, lease.generation);
    // A replayed sequence is stale.
    service::mutate(&f.state, f.actor, &resize(&r, &lease, (80, 24)))
        .await
        .unwrap_err();
}
#[tokio::test]
async fn output_polls_of_one_node_run_together_beside_control_and_node_row_locks() {
    let (f, _dir, r) = Box::pin(setup()).await;
    let subscription = watch(&f, &r, 15000).await;
    let runtime = &f.state.config.terminals.as_ref().unwrap().runtime;
    // Own the exact permit held by a sleeping control poll, without a real sleep.
    let control = runtime.poll(f.node.node_id).unwrap();
    // A heartbeat or offer holding the node row exclusively does not delay output.
    let mut held = f.db.pool().await.begin().await.unwrap();
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR UPDATE")
        .bind(f.node.node_id)
        .execute(&mut *held)
        .await
        .unwrap();
    // Every agent of the node polls with the node credential at once: no 409/503.
    let q = request(&r);
    let polls = (0..4).map(|_| http(&f, &q));
    for (status, body) in futures_util::future::join_all(polls).await {
        assert_eq!(status, StatusCode::OK, "{body}");
        let envelope: Envelope = serde_json::from_value(body).unwrap();
        assert!(
            matches!(&envelope.effects[..], [Effect::Watch(w)] if w.subscription_id == subscription)
        );
    }
    held.rollback().await.unwrap();
    drop(control);
    // A node revoked after it authenticated is still refused.
    let node = auth(&f).await;
    sqlx::query("UPDATE nodes SET revoked_at=now() WHERE id=$1")
        .bind(f.node.node_id)
        .execute(&f.db.pool().await)
        .await
        .unwrap();
    assert!(matches!(
        terminal::peer::output_poll(&f.state, &node, &request(&r)).await,
        Err(aq_server::error::AppError::CredentialRevoked)
    ));
}

#[tokio::test]
async fn output_poll_filters_revoked_and_expired_watches_without_repair() {
    let (f, _dir, r) = Box::pin(setup()).await;
    watch(&f, &r, 1000).await;
    assert_eq!(
        terminal::peer::output_poll(&f.state, &auth(&f).await, &request(&r))
            .await
            .unwrap()
            .effects
            .len(),
        1
    );
    let pool = f.db.pool().await;
    sqlx::query("UPDATE users SET role='viewer' WHERE id=$1")
        .bind(f.actor)
        .execute(&pool)
        .await
        .unwrap();
    let before = queue_snapshot(&f).await;
    assert!(
        terminal::peer::output_poll(&f.state, &auth(&f).await, &request(&r))
            .await
            .unwrap()
            .effects
            .is_empty()
    );
    assert_eq!(before, queue_snapshot(&f).await);
    sqlx::query("UPDATE users SET role='owner' WHERE id=$1")
        .bind(f.actor)
        .execute(&pool)
        .await
        .unwrap();
    f.time.store((NOW + 1001) as i64, Ordering::SeqCst);
    let before = queue_snapshot(&f).await;
    assert!(
        terminal::peer::output_poll(&f.state, &auth(&f).await, &request(&r))
            .await
            .unwrap()
            .effects
            .is_empty()
    );
    assert_eq!(before, queue_snapshot(&f).await);
}

#[tokio::test]
async fn output_poll_refuses_non_output_modes_stale_credentials_boot_and_runtime_without_control_recovery()
 {
    let (mut f, dir, r) = Box::pin(setup()).await;
    watch(&f, &r, 15000).await;
    let mut q = request(&r);
    q.active_subscriptions = 1;
    q.hold_ms = 1;
    assert_eq!(http(&f, &q).await.0, StatusCode::BAD_REQUEST);
    q = request(&r);
    q.active_controllers = 1;
    assert_eq!(http(&f, &q).await.0, StatusCode::BAD_REQUEST);
    q = request(&r);
    let Peer::Remote { boot_id, .. } = &mut q.peer else {
        panic!()
    };
    *boot_id = Uuid::new_v4();
    assert_eq!(http(&f, &q).await.0, StatusCode::CONFLICT);
    let mut config = (*f.state.config).clone();
    config.terminals = Some(loaded(&dir));
    f.state.config = Arc::new(config);
    // Publish the new owner so current_peer succeeds. The terminal itself still
    // belongs to the old runtime; this reaches the output-only recovery refusal.
    terminal::persistence::install(&f.state).await.unwrap();
    let before = queue_snapshot(&f).await;
    assert!(
        terminal::peer::output_poll(&f.state, &auth(&f).await, &request(&r))
            .await
            .is_err()
    );
    assert_eq!(
        before,
        queue_snapshot(&f).await,
        "output poll must not run control recovery after runtime replacement"
    );
    let node = auth(&f).await;
    sqlx::query("UPDATE nodes SET credential_hash=$2 WHERE id=$1")
        .bind(f.node.node_id)
        .bind(aq_server::tokens::verifier("aqn_rotated-fixture-key"))
        .execute(&f.db.pool().await)
        .await
        .unwrap();
    assert!(matches!(
        terminal::peer::output_poll(&f.state, &node, &request(&r)).await,
        Err(aq_server::error::AppError::CredentialRevoked)
    ));
}

fn unwatched_upload(r: &Register) -> PeerUpload {
    use aq_session_protocol::{ArtifactRef, Digest, OutputFrame, Snapshot};
    let bytes = b"unwatched output".to_vec();
    PeerUpload {
        version: 1,
        capability: r.capability.clone(),
        peer: r.peer.clone(),
        exchange_id: Uuid::new_v4(),
        cursor: 0,
        receipts: vec![],
        epoch_receipts: vec![],
        resize_receipts: vec![],
        fence_acks: vec![],
        frames: vec![OutputFrame {
            terminal: r.terminal.clone(),
            sequence: 1,
            byte_length: bytes.len() as u32,
            digest: Digest::of(&bytes),
            bytes: bytes.clone(),
        }],
        snapshots: vec![Snapshot {
            terminal: r.terminal.clone(),
            snapshot_id: Uuid::new_v4(),
            capture_request_id: Uuid::new_v4(),
            through_sequence: 0,
            columns: 80,
            rows: 24,
            renderer: ArtifactRef {
                id: Text::new("synthetic").unwrap(),
                version: Text::new("1").unwrap(),
                digest: Digest::of(b"renderer"),
            },
            state: bytes.clone(),
            digest: Digest::of(&bytes),
        }],
        gaps: vec![],
    }
}

#[tokio::test]
async fn worker_control_and_upload_survive_report_saturation_and_upload_remains_visible() {
    let (f, dir, r) = Box::pin(setup()).await;
    sqlx::query("UPDATE nodes SET machine_key='relay-fixture',slot=1 WHERE id=$1")
        .bind(f.node.node_id)
        .execute(&f.db.pool().await)
        .await
        .unwrap();
    let request = || {
        Request::post("/v1/terminal-relay/upload")
            .header("authorization", format!("Bearer {}", f.credential))
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&unwatched_upload(&r)).unwrap(),
            ))
            .unwrap()
    };
    let admin = aq_server::build_admin_router(f.state.clone());
    let read = |path: String| {
        admin.clone().oneshot(
            Request::get(path)
                .header("x-aq-dev-email", "owner@localhost")
                .body(Body::empty())
                .unwrap(),
        )
    };
    let project = f.selection.lineage.project_id;
    let path = format!("/api/projects/{project}/attempt-activity");
    let admission = f.state.store.admission_for_testing();
    let general = admission.hold_general_for_testing();
    assert_eq!(
        read(path.clone()).await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let data_pool = f.state.store.terminal_data_pool_for_testing();
    let mut held = Vec::new();
    for _ in 0..data_pool.options().get_max_connections() {
        held.push(data_pool.acquire().await.unwrap());
    }
    let general_pool = f.db.pool().await;
    let mut worker_state = f.state.clone();
    worker_state.store = worker_state
        .store
        .with_pool_for_testing(general_pool.clone());
    let worker = aq_server::build_worker_router(worker_state);
    let mut general_connections = Vec::new();
    for _ in 0..general_pool.options().get_max_connections() {
        general_connections.push(general_pool.acquire().await.unwrap());
    }
    let reports = f.state.store.hold_report_connections_for_testing().await;
    let worker_post = |path, body: &'static str| {
        worker.clone().oneshot(
            Request::post(path)
                .header("authorization", format!("Bearer {}", f.credential))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
    };
    let control = worker_post("/v1/worker/control", r#"{"schema_version":1}"#);
    #[cfg(feature = "project_environments")]
    let ready = worker_post("/v1/worker/environments/ready", r#"{"ready":[]}"#);
    assert_eq!(control.await.unwrap().status(), StatusCode::OK);
    #[cfg(feature = "project_environments")]
    assert_eq!(ready.await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        worker.clone().oneshot(request()).await.unwrap().status(),
        StatusCode::OK
    );
    drop(reports);
    drop(general_connections);
    drop(held);
    drop(general);

    let activity = async || {
        let response = read(path.clone()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&body).unwrap();
        body["attempts"][0]["activity"].clone()
    };
    assert_eq!(activity().await["last_output_at_ms"], NOW);
    assert_eq!(activity().await["telemetry"], "missing");

    // Retrying an already observed output sequence does not refresh its clock.
    f.time
        .store((NOW + 1) as i64, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        worker.oneshot(request()).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(activity().await["last_output_at_ms"], NOW);

    // Another runtime that does not own the persisted terminal returns 503.
    let mut unavailable = f.state.clone();
    Arc::make_mut(&mut unavailable.config).terminals = Some(loaded(&dir));
    let refused = aq_server::build_worker_router(unavailable)
        .oneshot(request())
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.headers()["retry-after"], "5");
    let degraded = activity().await;
    assert_eq!(degraded["telemetry"], "degraded");
    assert_eq!(degraded["reason"], "telemetry_ingress_refused");
    assert_eq!(degraded["last_output_at_ms"], NOW);
    assert_eq!(
        degraded["telemetry_ingress_refusal"]["reason"],
        "runtime_owner_changed"
    );
    assert_eq!(degraded["telemetry_ingress_refusal"]["status"], 503);
    assert_eq!(
        degraded["telemetry_ingress_refusal"]["route"],
        "/v1/terminal-relay/upload"
    );
    let response = read("/api/platform/diagnostics".into()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let diagnostics: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        diagnostics["terminal_upload_refused_total"]["runtime_owner_changed"],
        1
    );
    // The same refusal, labelled by the uploading node, kind and reason (task f7c06f8f).
    let refusals = &diagnostics["upload_refusals"];
    assert_eq!(
        refusals["labels"],
        serde_json::json!(["node_id", "kind", "reason"])
    );
    let labelled = serde_json::json!({"node_id": f.node.node_id, "kind": "terminal_telemetry",
        "reason": "runtime_owner_changed", "count": 1});
    assert!(refusals["total"].as_array().unwrap().contains(&labelled));
    let events = refusals["events"].as_array().unwrap();
    assert!(events.iter().any(|e| e["reason"] == "runtime_owner_changed"
        && e["kind"] == "terminal_telemetry"
        && e["status"] == 503
        && e["at_ms"].as_i64().unwrap() > 0));
}

#[tokio::test]
async fn upload_without_watcher_discards_output_and_keeps_peer_checks() {
    use aq_session_protocol::OutputGap;
    let (f, _dir, r) = Box::pin(setup()).await;
    let upload = unwatched_upload(&r);
    let router = aq_server::build_worker_router(f.state.clone());
    let send = |body: &PeerUpload| {
        Request::post("/v1/terminal-relay/upload")
            .header("authorization", format!("Bearer {}", f.credential))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap()
    };
    for _ in 0..2 {
        assert_eq!(
            router
                .clone()
                .oneshot(send(&upload))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    let mut stale = upload.clone();
    stale.peer = Peer::Remote {
        node_id: f.node.node_id,
        boot_id: Uuid::new_v4(),
    };
    assert!(
        router
            .clone()
            .oneshot(send(&stale))
            .await
            .unwrap()
            .status()
            .is_client_error()
    );
    // A trailing upload after the last watch expires is equally disposable.
    watch(&f, &r, 1000).await;
    let runtime = &f.state.config.terminals.as_ref().unwrap().runtime;
    runtime
        .gap(
            &r.peer,
            &OutputGap {
                terminal: r.terminal.clone(),
                first_missing: 1,
                last_missing: 1,
            },
            NOW + 1001,
        )
        .unwrap();
    runtime
        .frame(&r.peer, upload.frames[0].clone(), NOW + 1001)
        .unwrap();
    runtime
        .snapshot(&r.peer, upload.snapshots[0].clone(), NOW + 1001)
        .unwrap();
    assert_eq!(
        router.oneshot(send(&upload)).await.unwrap().status(),
        StatusCode::OK
    );
}

/// WS2: after a worker restart the re-adopted host relays as its launch boot.
/// That peer is current only while the node's current boot re-adopted the attempt.
#[tokio::test]
async fn a_readopted_host_uploads_as_its_launch_boot_until_a_later_boot_drops_it() {
    let (f, _dir, r) = Box::pin(setup()).await;
    let upload = unwatched_upload(&r);
    let router = aq_server::build_worker_router(f.state.clone());
    let send = |body: &PeerUpload| {
        let request = Request::post("/v1/terminal-relay/upload")
            .header("authorization", format!("Bearer {}", f.credential))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap();
        let router = router.clone();
        async move { router.oneshot(request).await.unwrap().status() }
    };
    let pool = f.db.pool().await;
    let restart = |boot: Uuid| {
        sqlx::query(
            "UPDATE execution_nodes SET state=jsonb_set(state,'{identity,boot_id}',to_jsonb($2::text)) \
             WHERE node_id=$1",
        )
        .bind(f.node.node_id)
        .bind(boot)
        .execute(&pool)
    };
    let subscription = watch(&f, &r, 15000).await;
    let restarted = Uuid::new_v4();
    restart(restarted).await.unwrap();
    // Not re-adopted: the launch boot is stale.
    assert!(send(&upload).await.is_client_error());
    assert_eq!(http(&f, &request(&r)).await.0, StatusCode::CONFLICT);
    sqlx::query("INSERT INTO slot_readoptions(attempt_id,node_id,boot_id,readopted_at_ms) VALUES($1,$2,$3,1)")
        .bind(f.profiled.offer.binding.attempt_id)
        .bind(f.node.node_id)
        .bind(restarted)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(send(&upload).await, StatusCode::OK);
    // Its watchers reach the re-adopted host.
    let (code, body) = http(&f, &request(&r)).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let envelope: Envelope = serde_json::from_value(body).unwrap();
    assert!(
        matches!(&envelope.effects[..], [Effect::Watch(w)] if w.subscription_id == subscription),
        "{envelope:?}"
    );
    // The relay speaks for its terminal's boot, never the current one.
    let mut current = upload.clone();
    current.peer = Peer::Remote {
        node_id: f.node.node_id,
        boot_id: restarted,
    };
    assert!(send(&current).await.is_client_error());
    // A later boot that did not re-adopt the attempt drops it.
    restart(Uuid::new_v4()).await.unwrap();
    assert!(send(&upload).await.is_client_error());
    assert_eq!(http(&f, &request(&r)).await.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn relay_internal_failures_have_safe_named_http_errors() {
    let (f, _dir, r) = Box::pin(setup()).await;
    // An actual failed persistence read, without sleeps or a real network peer.
    sqlx::query("ALTER TABLE terminal_sessions RENAME TO unavailable_terminal_sessions")
        .execute(&f.db.pool().await)
        .await
        .unwrap();
    let router = aq_server::build_worker_router(f.state.clone());
    let poll = serde_json::to_value(request(&r)).unwrap();
    let upload = serde_json::json!({
        "version":1,"capability":r.capability,"peer":r.peer,"exchange_id":Uuid::new_v4(),"cursor":0,
        "receipts":[],"epoch_receipts":[],"resize_receipts":[],"fence_acks":[],"frames":[],"snapshots":[],
        "gaps":[{"terminal":r.terminal,"first_missing":1,"last_missing":1}]
    });
    for (path, body, code) in [
        ("poll", poll.clone(), "terminal_poll_failed"),
        ("output-poll", poll, "terminal_output_poll_failed"),
        ("upload", upload, "terminal_upload_failed"),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::post(format!("/v1/terminal-relay/{path}"))
                    .header("authorization", format!("Bearer {}", f.credential))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], code);
        assert!(!String::from_utf8_lossy(&bytes).contains("unavailable_terminal_sessions"));
    }
}

#[tokio::test]
async fn upload_pool_pressure_is_bounded_and_the_same_upload_recovers() {
    let (f, _dir, r) = Box::pin(setup()).await;
    let pool = f.state.store.terminal_upload_pool_for_testing();
    let worker = aq_server::build_worker_router(f.state.clone());
    let mut held = Vec::new();
    for _ in 0..pool.options().get_max_connections() {
        held.push(pool.acquire().await.unwrap());
    }
    let request = || {
        Request::post("/v1/terminal-relay/upload")
            .header("authorization", format!("Bearer {}", f.credential))
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&unwatched_upload(&r)).unwrap(),
            ))
            .unwrap()
    };
    let started = std::time::Instant::now();
    let response = worker.clone().oneshot(request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(started.elapsed() < std::time::Duration::from_millis(3750));
    assert_eq!(response.headers()["retry-after"], "5");
    assert_eq!(
        f.state
            .store
            .admission_for_testing()
            .terminal_upload_refusals()["database_busy"],
        1
    );
    drop(held);
    assert_eq!(
        worker.oneshot(request()).await.unwrap().status(),
        StatusCode::OK
    );
}
