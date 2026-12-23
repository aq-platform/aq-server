use super::*;

#[tokio::test]
async fn gap_only_uploads_keep_the_stall_sample_fresh_until_output_stops() {
    use aq_server::stall::{
        engine::{Ports, Target},
        ladder::{self, Episode, Intent},
        policy::ExecutionPolicy,
        ports::DbPorts,
    };
    use aq_session_protocol::{OutputGap, SessionIdentity};
    use common::native_started;
    use std::sync::atomic::Ordering;

    let (mut f, start) = native_started::setup(true).await;
    native_started::activate_observation_transport(&f).await;
    let auth = native_started::context(&f).await;
    let receipt = aq_server::profiled_execution::started::record(&f.state, &auth, &start)
        .await
        .unwrap();
    let (_dir, r) = relay_fixture(&mut f, receipt.authority_revision_at_record).await;
    register(&f, &r).await;
    let node = authenticated(&f).await;
    let pool = f.db.pool().await;
    let SessionIdentity::Remote {
        session_id,
        assignment_generation,
        ..
    } = r.terminal.session
    else {
        unreachable!()
    };
    let target = Target {
        attempt_id: start.binding.attempt_id,
        session_id,
        task_id: f.selection.lineage.task_id,
        project_id: f.selection.lineage.project_id,
        workspace_id: f.selection.lineage.workspace_id,
        generation: assignment_generation,
    };
    let ports = DbPorts {
        state: f.state.clone(),
    };
    let policy = ExecutionPolicy::v1();
    let heartbeat = async |now: u64| {
        f.time.store(now as i64, Ordering::SeqCst);
        f.state
            .store
            .record_heartbeat(f.node.node_id, "fixture-worker", 2, (f.state.clock)())
            .await
            .unwrap();
    };
    let read_output = async || {
        sqlx::query_as::<_, (i64, i64)>("SELECT last_output_at_ms,last_output_sequence FROM terminal_sessions WHERE terminal_id=$1")
            .bind(r.terminal.terminal_id).fetch_one(&pool).await.unwrap()
    };

    let mut startup = empty_upload(&r, 0);
    startup.frames = vec![output_frame(&r, b"startup")];
    aq_server::terminal::peer::upload(&f.state, &node, &startup)
        .await
        .unwrap();
    assert_eq!(read_output().await, (NOW as i64, 1));

    // The worker still reads bytes after renderer inconsistency, but ships
    // advancing gap ranges with no replayable frames or snapshots.
    let mut last_upload = NOW;
    let mut through = 1;
    for _ in 0..128 {
        last_upload += 60_000;
        heartbeat(last_upload).await;
        let mut upload = empty_upload(&r, 0);
        upload.gaps = vec![OutputGap {
            terminal: r.terminal.clone(),
            first_missing: through + 1,
            last_missing: through + 3,
        }];
        through += 3;
        let ack = aq_server::terminal::peer::upload(&f.state, &node, &upload)
            .await
            .unwrap();
        assert_eq!(ack.exchange_id, upload.exchange_id);
        assert_eq!(read_output().await, (last_upload as i64, through as i64));
        let evidence = ports.evidence(&target, &policy, last_upload).await.unwrap();
        assert_eq!(evidence.silence_since_ms, Some(last_upload));
    }
    assert!(last_upload - NOW > policy.silence_bound_ms);

    // A newer watermark can arrive after a backwards clock adjustment.
    f.time.store(last_upload as i64 - 1, Ordering::SeqCst);
    let mut upload = empty_upload(&r, 0);
    through += 1;
    upload.gaps = vec![OutputGap {
        terminal: r.terminal.clone(),
        first_missing: through,
        last_missing: through,
    }];
    aq_server::terminal::peer::upload(&f.state, &node, &upload)
        .await
        .unwrap();
    assert_eq!(read_output().await, (last_upload as i64, through as i64));

    let silent = last_upload + policy.silence_bound_ms;
    heartbeat(silent).await;
    // A retry and a metadata-only acknowledgment carry no new output.
    aq_server::terminal::peer::upload(&f.state, &node, &upload)
        .await
        .unwrap();
    aq_server::terminal::peer::control_upload(&f.state, &node, &empty_upload(&r, 0))
        .await
        .unwrap();
    assert_eq!(read_output().await, (last_upload as i64, through as i64));
    let evidence = ports.evidence(&target, &policy, silent).await.unwrap();
    assert_eq!(evidence.silence_since_ms, Some(last_upload));
    let episode = Episode::open(target.attempt_id, target.task_id, &policy, NOW);
    let (_, intent) = ladder::step(&episode, &evidence, &policy, silent);
    assert!(matches!(intent, Some(Intent::SilenceStop { .. })));
}

#[tokio::test]
async fn exhausted_general_pool_does_not_consume_terminal_authorization_connections() {
    let (mut f, _dir, r) = running().await;
    register(&f, &r).await;
    let general = f.db.pool().await; // explicit two-connection caller-owned general pool
    f.state.store = aq_server::store::Store::from_pool(general.clone())
        .await
        .unwrap();
    let first = general.acquire().await.unwrap();
    let second = general.acquire().await.unwrap();
    assert!(general.try_acquire().is_none());
    let info = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        service::inspect(&f.state, f.actor, r.terminal.terminal_id),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(info.terminal, r.terminal);
    drop((first, second));
}

#[tokio::test]
async fn lower_sealed_input_pending_frame_replay_policy_is_binding_in_sql_and_output() {
    use aq_session_protocol::{Digest, TerminalHost, TerminalPolicy};
    let policy = TerminalPolicy {
        host: TerminalHost::Tmux,
        input_enabled: true,
        max_input_bytes: 2,
        max_pending_input_bytes: 3,
        max_frame_bytes: 2,
        replay_bytes: 64,
    };
    let (f, _dir, r) = running_with_policy(Some(policy.clone())).await;
    register(&f, &r).await;
    assert_eq!(
        service::inspect(&f.state, f.actor, r.terminal.terminal_id)
            .await
            .unwrap()
            .terminal_policy,
        policy
    );
    let node = authenticated(&f).await;
    let lease = acquire_control(&f, &r, f.actor).await.lease.unwrap();
    let (_, fence) = pending_fence(&f, &r, &node).await;
    let mut upload = fence_upload(&r, 0, &fence);
    aq_server::terminal::peer::upload(&f.state, &node, &upload)
        .await
        .unwrap();
    upload.fence_acks.clear();
    assert_pending_input_limit(&f, &r, &lease).await;
    let subscription = watch(&f, &r, f.actor, 10_000).await;
    let snapshot = retained_snapshot(&r);
    upload.snapshots = vec![snapshot.clone()];
    aq_server::terminal::peer::upload(&f.state, &node, &upload)
        .await
        .unwrap();
    upload.snapshots.clear();
    upload.frames = vec![output_frame(&r, &[1; 3])];
    assert!(
        aq_server::terminal::peer::upload(&f.state, &node, &upload)
            .await
            .is_err()
    );
    upload.frames = vec![output_frame(&r, &[1; 2])];
    aq_server::terminal::peer::upload(&f.state, &node, &upload)
        .await
        .unwrap();
    upload.frames.clear();
    let mut oversized = snapshot.clone();
    oversized.snapshot_id = Uuid::new_v4();
    oversized.state = vec![1; 65];
    oversized.digest = Digest::of(&oversized.state);
    upload.snapshots = vec![oversized];
    assert!(
        aq_server::terminal::peer::upload(&f.state, &node, &upload)
            .await
            .is_err()
    );
    assert_retained_output(&f, &r, subscription, snapshot.snapshot_id).await;
}

#[tokio::test]
async fn saturated_data_connections_do_not_block_metadata_control_ack_and_input_receipts() {
    use aq_session_protocol::{InputDisposition, InputReceipt, canonical_digest};
    use aq_terminal_relay::draft::PeerUpload;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let (f, _dir, r) = running().await;
    register(&f, &r).await;
    let node = authenticated(&f).await;
    let lease = acquire_control(&f, &r, f.actor).await.lease.unwrap();
    let (_, fence) = pending_fence(&f, &r, &node).await;
    let held = exhaust_data_pool(&f).await;
    let app = aq_server::build_worker_router(f.state.clone());
    let post = |upload: &PeerUpload| {
        Request::post("/v1/terminal-relay/control-upload")
            .header("authorization", format!("Bearer {}", f.credential))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(upload).unwrap()))
            .unwrap()
    };
    let mut upload = fence_upload(&r, 0, &fence);
    assert_control_upload(&app, post(&upload)).await;
    let (request, command) = claim_input(&f, &r, &node, &lease).await;
    upload.fence_acks.clear();
    upload.exchange_id = Uuid::new_v4();
    upload.receipts = vec![InputReceipt {
        terminal: r.terminal.clone(),
        operation_id: request.operation_id,
        command_digest: canonical_digest(&command).unwrap(),
        disposition: InputDisposition::Applied,
    }];
    assert_control_upload(&app, post(&upload)).await;
    let pool = f.db.pool().await;
    assert_eq!(sqlx::query_scalar::<_,String>("SELECT disposition FROM terminal_input_receipts WHERE terminal_id=$1 AND operation_id=$2").bind(r.terminal.terminal_id).bind(request.operation_id).fetch_one(&pool).await.unwrap(),"applied");
    upload.frames = vec![output_frame(&r, &[1])];
    assert_eq!(
        app.oneshot(post(&upload)).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT last_output_at_ms FROM terminal_sessions WHERE terminal_id=$1"
        )
        .bind(r.terminal.terminal_id)
        .fetch_one(&pool)
        .await
        .unwrap(),
        0
    );
    drop(held);
    assert_eq!(
        service::receipt(
            &f.state,
            f.actor,
            r.terminal.terminal_id,
            request.operation_id
        )
        .await
        .unwrap()
        .disposition,
        InputDisposition::Applied
    );
}

#[tokio::test]
async fn observed_held_poll_releases_all_sql_and_common_locks_then_rechecks_revocation_on_wake() {
    let (f, _dir, r) = running().await;
    register(&f, &r).await;
    let node = authenticated(&f).await;
    watch(&f, &r, f.actor, 10_000).await;
    let first = aq_server::terminal::peer::poll(&f.state, &node, &polling(&r, 0))
        .await
        .unwrap();
    let mut request = polling(&r, first.cursor);
    request.hold_ms = 20000;
    request.active_subscriptions = 1;
    request.active_controllers = 0;
    let state = f.state.clone();
    let peer = node.clone();
    let held =
        tokio::spawn(async move { aq_server::terminal::peer::poll(&state, &peer, &request).await });
    let config = f.state.config.terminals.as_ref().unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while !config.runtime.poll_waiting_for_testing(node.id()) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "poll never entered actual wait"
        );
        tokio::task::yield_now().await;
    }
    let connections = acquire_all_control_connections(&f).await;
    assert!(!held.is_finished());
    drop(connections);
    let raw = f.db.pool().await;
    let mut tx = raw.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout='1s'")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SELECT value FROM meta WHERE key='terminal_relay_owner' FOR UPDATE")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR UPDATE")
        .bind(node.id())
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let aq_session_protocol::SessionIdentity::Remote { attempt_id, .. } = r.terminal.session else {
        panic!()
    };
    sqlx::query("SELECT attempt_id FROM execution_attempts WHERE attempt_id=$1 FOR UPDATE")
        .bind(attempt_id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert!(!held.is_finished());
    sqlx::query("UPDATE nodes SET revoked_at=now() WHERE id=$1")
        .bind(node.id())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    config.runtime.wake(node.id());
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), held)
            .await
            .unwrap()
            .unwrap(),
        Err(aq_server::error::AppError::CredentialRevoked)
    ));
}

fn output_frame(r: &Register, bytes: &[u8]) -> aq_session_protocol::OutputFrame {
    aq_session_protocol::OutputFrame {
        terminal: r.terminal.clone(),
        sequence: 1,
        bytes: bytes.to_vec(),
        byte_length: bytes.len() as u32,
        digest: aq_session_protocol::Digest::of(bytes),
    }
}

async fn assert_pending_input_limit(
    f: &Fixture,
    r: &Register,
    lease: &aq_session_protocol::ControllerLease,
) {
    let mut input = aq_session_api::InputRequest {
        terminal: r.terminal.clone(),
        operation_id: Uuid::new_v4(),
        lease_id: lease.lease_id,
        expected_controller_generation: lease.generation,
        expected_session_revision: 1,
        expires_at_ms: NOW + 2000,
        bytes: vec![1; 3],
        escape_key: false,
    };
    assert!(
        service::mutate(&f.state, f.actor, &service::Mutation::Input(input.clone()))
            .await
            .is_err()
    );
    input.bytes = vec![1; 2];
    service::mutate(&f.state, f.actor, &service::Mutation::Input(input.clone()))
        .await
        .unwrap();
    input.operation_id = Uuid::new_v4();
    assert!(
        service::mutate(&f.state, f.actor, &service::Mutation::Input(input))
            .await
            .is_err()
    );
}

fn retained_snapshot(r: &Register) -> aq_session_protocol::Snapshot {
    use aq_session_protocol::{ArtifactRef, Digest, Snapshot};
    Snapshot {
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
        state: b"ok".to_vec(),
        digest: Digest::of(b"ok"),
    }
}

async fn exhaust_data_pool(f: &Fixture) -> Vec<sqlx::pool::PoolConnection<sqlx::Postgres>> {
    let data = f.state.store.terminal_data_pool_for_testing();
    let mut held = Vec::new();
    for _ in 0..data.options().get_max_connections() {
        held.push(data.acquire().await.unwrap());
    }
    assert!(data.try_acquire().is_none());
    held
}

async fn claim_input(
    f: &Fixture,
    r: &Register,
    node: &aq_server::terminal::peer::AuthenticatedNode,
    lease: &aq_session_protocol::ControllerLease,
) -> (
    aq_session_api::InputRequest,
    aq_session_protocol::InputCommand,
) {
    use aq_terminal_relay::draft::Effect;
    let request = aq_session_api::InputRequest {
        terminal: r.terminal.clone(),
        operation_id: Uuid::new_v4(),
        lease_id: lease.lease_id,
        expected_controller_generation: lease.generation,
        expected_session_revision: 1,
        expires_at_ms: NOW + 2000,
        bytes: b"literal".to_vec(),
        escape_key: false,
    };
    service::mutate(
        &f.state,
        f.actor,
        &service::Mutation::Input(request.clone()),
    )
    .await
    .unwrap();
    let poll = aq_server::terminal::peer::poll(&f.state, node, &polling(r, 0))
        .await
        .unwrap();
    let command = poll
        .effects
        .into_iter()
        .find_map(|e| {
            if let Effect::Input(c) = e {
                Some(c)
            } else {
                None
            }
        })
        .unwrap();
    (request, command)
}

async fn acquire_all_control_connections(
    f: &Fixture,
) -> Vec<sqlx::pool::PoolConnection<sqlx::Postgres>> {
    let pool = f.state.store.terminal_control_pool_for_testing();
    let mut connections = vec![];
    for _ in 0..4 {
        connections.push(
            tokio::time::timeout(std::time::Duration::from_secs(1), pool.acquire())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    connections
}

async fn assert_retained_output(
    f: &Fixture,
    r: &Register,
    subscription: Uuid,
    expected_snapshot: Uuid,
) {
    use aq_terminal_relay::api::{OutputReply, ViewQuery};
    let OutputReply::Ready {
        snapshot: retained,
        frames,
        ..
    } = service::output(
        &f.state,
        f.actor,
        r.terminal.terminal_id,
        &ViewQuery {
            subscription_id: subscription,
            after_sequence: 0,
        },
    )
    .await
    .unwrap()
    else {
        panic!()
    };
    assert_eq!(retained.snapshot_id, expected_snapshot);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].bytes.len(), 2);
}

async fn assert_control_upload(app: &axum::Router, request: axum::http::Request<axum::body::Body>) {
    use axum::http::StatusCode;
    use tower::ServiceExt;
    assert_eq!(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            app.clone().oneshot(request)
        )
        .await
        .unwrap()
        .unwrap()
        .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn node_signed_uploads_and_registration_skip_the_node_row_and_append_each_frame_once() {
    use aq_terminal_relay::api::{OutputReply, ViewQuery};
    let (mut f, _dir, r) = running().await;
    let node = authenticated(&f).await;
    // The node's heartbeat holds its row the whole time (UPDATE nodes SET last_seen_at).
    let mut heartbeat = f.db.pool().await.begin().await.unwrap();
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR NO KEY UPDATE")
        .bind(node.id())
        .execute(&mut *heartbeat)
        .await
        .unwrap();
    register(&f, &r).await;
    let sibling = super::dispatch::sibling_terminal(&mut f, &r).await;
    let mut uploads = vec![];
    for terminal in [&r, &sibling] {
        let subscription = watch(&f, terminal, f.actor, 10_000).await;
        let mut upload = empty_upload(terminal, 0);
        upload.snapshots = vec![retained_snapshot(terminal)];
        upload.frames = vec![output_frame(terminal, &[1])];
        uploads.push((terminal, subscription, upload));
    }
    let sent = uploads
        .iter()
        .map(|(_, _, u)| aq_server::terminal::peer::upload(&f.state, &node, u));
    for result in futures_util::future::join_all(sent).await {
        result.unwrap();
    }
    // The same terminal again: a replayed upload, then the next frame.
    let (_, subscription, mut upload) = uploads.remove(0);
    aq_server::terminal::peer::upload(&f.state, &node, &upload)
        .await
        .unwrap();
    upload.snapshots.clear();
    upload.frames = vec![aq_session_protocol::OutputFrame {
        sequence: 2,
        ..output_frame(&r, &[2])
    }];
    aq_server::terminal::peer::upload(&f.state, &node, &upload)
        .await
        .unwrap();
    heartbeat.rollback().await.unwrap();
    let query = ViewQuery {
        subscription_id: subscription,
        after_sequence: 0,
    };
    let reply = service::output(&f.state, f.actor, r.terminal.terminal_id, &query);
    let OutputReply::Ready { frames, .. } = reply.await.unwrap() else {
        panic!()
    };
    let appended: Vec<_> = frames
        .iter()
        .map(|x| (x.sequence, x.bytes.clone()))
        .collect();
    assert_eq!(appended, [(1, vec![1]), (2, vec![2])]);
    // A node revoked after it authenticated is refused.
    sqlx::query("UPDATE nodes SET revoked_at=now() WHERE id=$1")
        .bind(node.id())
        .execute(&f.db.pool().await)
        .await
        .unwrap();
    assert!(matches!(
        aq_server::terminal::peer::upload(&f.state, &node, &upload).await,
        Err(aq_server::error::AppError::CredentialRevoked)
    ));
}

/// Fleet load (task e7a3c915): eight running attempts on one node. A node's
/// observation batch row-locks every attempt it carries (as
/// `observations::unbound_attempts` does), then waits for the node's
/// `observation_nodes` row behind another batch or retention. Each relay
/// uploads output meanwhile, and again once the batch has committed. Before
/// the fix the upload pool's 100 ms lock timeout turned that ordinary wait
/// into HTTP 503 (`AppError::Busy`), and the telemetry was refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eight_attempts_upload_while_an_observation_batch_holds_their_rows() {
    use aq_server::execution::authority::{self, Policy};
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    const ATTEMPTS: usize = 8;
    let (mut f, _dir, r) = running().await;
    register(&f, &r).await;
    let mut terminals = vec![r.clone()];
    while terminals.len() < ATTEMPTS {
        terminals.push(super::dispatch::sibling_terminal(&mut f, &r).await);
    }
    let pool = f.db.pool().await;
    sqlx::query("INSERT INTO observation_nodes(node_id) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(f.node.node_id)
        .execute(&pool)
        .await
        .unwrap();
    // Another batch (or retention) of the node holds its observation row.
    let mut node_holder = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM observation_nodes WHERE node_id=$1 FOR UPDATE")
        .bind(f.node.node_id)
        .execute(&mut *node_holder)
        .await
        .unwrap();
    let (locked, attempts_locked) = tokio::sync::oneshot::channel();
    let batch = {
        let state = f.state.clone();
        let pool = pool.clone();
        let node = f.node.node_id;
        let mut sessions: Vec<_> = terminals
            .iter()
            .map(|t| t.terminal.session.clone())
            .collect();
        sessions.sort_by_key(|s| match s {
            aq_session_protocol::SessionIdentity::Remote { attempt_id, .. } => *attempt_id,
            _ => unreachable!(),
        });
        tokio::spawn(async move {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SET LOCAL lock_timeout='2s'")
                .execute(&mut *tx)
                .await
                .unwrap();
            for session in &sessions {
                authority::load_locked(&state, &mut tx, session, Policy::TerminalHistorical)
                    .await
                    .unwrap();
            }
            locked.send(()).unwrap();
            sqlx::query("SELECT 1 FROM observation_nodes WHERE node_id=$1 FOR UPDATE")
                .bind(node)
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        })
    };
    attempts_locked.await.unwrap();
    let app = aq_server::build_worker_router(f.state.clone());
    let batch_terminals = terminals.clone();
    let relays = terminals.into_iter().map(|terminal| {
        let app = app.clone();
        let credential = f.credential.clone();
        tokio::spawn(async move {
            let mut refused = Vec::new();
            for sequence in 1..=2u64 {
                let mut upload = empty_upload(&terminal, 0);
                upload.snapshots = vec![retained_snapshot(&terminal)];
                upload.frames = vec![aq_session_protocol::OutputFrame {
                    sequence,
                    ..output_frame(&terminal, &[sequence as u8; 64])
                }];
                let request = Request::post("/v1/terminal-relay/upload")
                    .header("authorization", format!("Bearer {credential}"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&upload).unwrap()))
                    .unwrap();
                let response = app.clone().oneshot(request).await.unwrap();
                if response.status() != StatusCode::OK {
                    let status = response.status();
                    let body = http_body_util::BodyExt::collect(response.into_body());
                    let body = body.await.unwrap().to_bytes();
                    let body = String::from_utf8_lossy(&body).into_owned();
                    refused.push((sequence, status, body));
                }
            }
            refused
        })
    });
    let relays = tokio::spawn(futures_util::future::join_all(relays));
    // The other holder commits after an ordinary half second; the batch follows.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    node_holder.commit().await.unwrap();
    batch.await.unwrap();
    let mut refused = Vec::new();
    for relay in relays.await.unwrap() {
        refused.extend(relay.unwrap());
    }
    let admission = f.state.store.admission_for_testing();
    assert!(
        refused.is_empty(),
        "uploads refused: {refused:?}; reasons {:?}",
        admission.terminal_upload_refusals()
    );
    assert!(admission.terminal_upload_refusals().is_empty());

    // A fleet batch also drains with only one spare upload connection. Mixed
    // terminal order must not alter any attempt's output clock or sequence.
    let upload_pool = f.state.store.terminal_upload_pool_for_testing();
    let mut occupied = Vec::new();
    for _ in 1..upload_pool.options().get_max_connections() {
        occupied.push(upload_pool.acquire().await.unwrap());
    }
    let mut batch = empty_upload(&r, 0);
    batch.frames = batch_terminals
        .iter()
        .rev()
        .map(|terminal| aq_session_protocol::OutputFrame {
            sequence: 3,
            ..output_frame(terminal, &[3; 64])
        })
        .collect();
    let response = app
        .clone()
        .oneshot(
            Request::post("/v1/terminal-relay/upload")
                .header("authorization", format!("Bearer {}", f.credential))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&batch).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(occupied);
    for terminal in &batch_terminals {
        let last: i64 = sqlx::query_scalar(
            "SELECT last_output_sequence FROM terminal_sessions WHERE terminal_id=$1",
        )
        .bind(terminal.terminal.terminal_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(last, 3);
    }

    // A row held past the upload's lock budget still sheds the upload: typed
    // reason, Retry-After, and the same upload is delivered when retried.
    let aq_session_protocol::SessionIdentity::Remote { attempt_id, .. } = &r.terminal.session
    else {
        unreachable!()
    };
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM execution_attempts WHERE attempt_id=$1 FOR UPDATE")
        .bind(*attempt_id)
        .execute(&mut *holder)
        .await
        .unwrap();
    let mut upload = empty_upload(&r, 0);
    upload.frames = vec![aq_session_protocol::OutputFrame {
        sequence: 4,
        ..output_frame(&r, &[4; 64])
    }];
    let send = || {
        Request::post("/v1/terminal-relay/upload")
            .header("authorization", format!("Bearer {}", f.credential))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&upload).unwrap()))
            .unwrap()
    };
    let shed = app.clone().oneshot(send()).await.unwrap();
    assert_eq!(shed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(shed.headers()["retry-after"], "5");
    assert_eq!(
        admission.terminal_upload_refusals(),
        [("database_busy", 1)].into()
    );
    holder.rollback().await.unwrap();
    assert_eq!(app.oneshot(send()).await.unwrap().status(), StatusCode::OK);
    let last: i64 = sqlx::query_scalar(
        "SELECT last_output_sequence FROM terminal_sessions WHERE terminal_id=$1",
    )
    .bind(r.terminal.terminal_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(last, 4);
}
