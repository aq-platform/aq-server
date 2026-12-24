//! Approved gap B policy through the authenticated supported command.
use super::*;
use crate::common::supervisor::{supervised, supervisor_token};
use axum::{Router, http::StatusCode};
use serde_json::json;

async fn target(c: &Case) -> String {
    let key: Option<String> = sqlx::query_scalar("SELECT machine_key FROM nodes WHERE id=$1")
        .bind(c.env.env.node)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
    key.unwrap_or_else(|| format!("node:{}", c.env.env.node))
}
async fn machine(c: &Case) -> Router {
    let owner = aq_server::build_admin_router(c.env.env.state.clone());
    aq_server::build_worker_router_with_owner_app(c.env.env.state.clone(), owner)
}
async fn heartbeat(c: &Case, seconds: i64) {
    let at = (c.env.env.state.clock)() - chrono::Duration::seconds(seconds);
    sqlx::query("UPDATE nodes SET last_seen_at=$2 WHERE id=$1")
        .bind(c.env.env.node)
        .bind(at)
        .execute(&c.env.env.pool)
        .await
        .unwrap();
}
async fn command(c: &Case, app: &Router, token: &str, op: Uuid) -> (StatusCode, Value) {
    supervised(
        app,
        token,
        "worker.revoke",
        json!({"machine":target(c).await,"operation_id":op}),
    )
    .await
}
async fn assert_held(c: &Case, attempt: Uuid) {
    let (held, revoked): (bool, bool) = sqlx::query_as(
        "SELECT a.holds_task,n.revoked_at IS NOT NULL FROM execution_attempts a JOIN nodes n ON n.id=a.node_id WHERE attempt_id=$1",
    ).bind(attempt).fetch_one(&c.env.env.pool).await.unwrap();
    assert_eq!((held, revoked), (true, false));
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM dead_node_release_receipts")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(receipts, 0);
}

#[tokio::test]
async fn global_release_records_evidence_and_repeats_without_another_release() {
    let (mut c, offer) = native_offer::published().await;
    let attempt = running(&mut c, &offer).await;
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    aq_machine_control::claim_key(&mut conn, c.env.env.node, "recovery-worker")
        .await
        .unwrap();
    drop(conn);
    let app = machine(&c).await;
    let token = supervisor_token(&c.env.env.state, &c.env.env.pool, None).await;
    heartbeat(&c, 301).await;
    let operation = Uuid::new_v4();
    let (status, body) = command(&c, &app, &token, operation).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("confirmed"), "{body}");
    assert_released(&c, attempt).await;
    let (actor, evidence, released): (Uuid, Value, Vec<Uuid>) = sqlx::query_as(
        "SELECT actor_id,evidence,released_attempts FROM dead_node_release_receipts WHERE operation_id=$1",
    ).bind(operation).fetch_one(&c.env.env.pool).await.unwrap();
    let expected_actor: Uuid = sqlx::query_scalar(
        "SELECT c.actor_id FROM supervisor_controls c JOIN supervisor_conversation_ids i USING(conversation_id) WHERE i.project_id IS NULL",
    ).fetch_one(&c.env.env.pool).await.unwrap();
    assert_eq!(actor, expected_actor);
    assert_eq!(released, [attempt]);
    assert_eq!(evidence["heartbeat_age_seconds_gt"], 300);
    assert_eq!(evidence["nodes"][0]["node_id"], c.env.env.node.to_string());
    assert!(evidence["nodes"][0]["heartbeat_at"].is_string());
    assert!(evidence["nodes"][0]["revoked_at"].is_string());
    let repeat = Uuid::new_v4();
    for op in [operation, repeat] {
        let (status, body) = command(&c, &app, &token, op).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.to_string().contains("confirmed"), "{body}");
    }
    let repeated: Vec<Uuid> = sqlx::query_scalar(
        "SELECT released_attempts FROM dead_node_release_receipts WHERE operation_id=$1",
    )
    .bind(repeat)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert!(repeated.is_empty());
    assert_eq!(release_count(&c).await, 1);
    assert_released(&c, attempt).await;
    let response = native_offer::poll(&c).await;
    assert_eq!(response.0, StatusCode::UNAUTHORIZED, "{:?}", response.1);
    successor(&mut c, attempt).await;
    let immutable = sqlx::query("DELETE FROM dead_node_release_receipts WHERE operation_id=$1")
        .bind(operation)
        .execute(&c.env.env.pool)
        .await;
    assert!(immutable.is_err());
}

#[tokio::test]
async fn global_release_requires_a_heartbeat_older_than_five_minutes() {
    let (mut c, offer) = native_offer::published().await;
    let attempt = granted(&mut c, &offer).await;
    let app = machine(&c).await;
    let token = supervisor_token(&c.env.env.state, &c.env.env.pool, None).await;
    // The older endpoint cannot bypass supervised command evidence gates.
    use tower::ServiceExt;
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::post(format!(
                "/v1/supervisor/owner/api/workers/{}/revoke",
                c.env.env.node
            ))
            .header("authorization", format!("Bearer {token}"))
            .body(axum::body::Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_held(&c, attempt).await;
    for age in [0, 299, 300] {
        heartbeat(&c, age).await;
        let (_, body) = command(&c, &app, &token, Uuid::new_v4()).await;
        assert!(body.to_string().contains("node_still_live"), "{body}");
        assert_held(&c, attempt).await;
    }
    sqlx::query("UPDATE nodes SET last_seen_at=NULL WHERE id=$1")
        .bind(c.env.env.node)
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    let (_, body) = command(&c, &app, &token, Uuid::new_v4()).await;
    assert!(body.to_string().contains("heartbeat_missing"), "{body}");
    assert_held(&c, attempt).await;
}

#[tokio::test]
async fn project_supervisor_and_viewer_cannot_release_dead_nodes() {
    let (mut c, offer) = native_offer::published().await;
    let attempt = granted(&mut c, &offer).await;
    heartbeat(&c, 301).await;
    let project: Uuid =
        sqlx::query_scalar("SELECT project_id FROM project_execution_bindings LIMIT 1")
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    let token = supervisor_token(&c.env.env.state, &c.env.env.pool, Some(project)).await;
    let (status, body) = command(&c, &machine(&c).await, &token, Uuid::new_v4()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("supervisor_refused"), "{body}");
    assert_held(&c, attempt).await;
    let owner = aq_server::build_admin_router(c.env.env.state.clone());
    let operation = Uuid::new_v4();
    let machine_id = target(&c).await;
    let action = json!({"operation_id":operation,"kind":"worker.revoke",
        "subject":{"type":"machine","id":machine_id},"expected_versions":{},
        "payload":{"operation_id":operation,"machine":machine_id}});
    let (status, body) = command(
        &c,
        &machine(&c).await,
        &c.env.env.credential,
        Uuid::new_v4(),
    )
    .await;
    assert!(
        matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
        "{body}"
    );
    // A viewer uses the owner action endpoint but has no revoke permission.
    use tower::ServiceExt;
    let response = owner
        .oneshot(
            axum::http::Request::post("/api/v1/actions")
                .header("x-aq-dev-email", "viewer@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&action).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_held(&c, attempt).await;
}

#[tokio::test]
async fn global_release_refuses_effects_and_missing_retained_source() {
    let (mut c, offer) = native_offer::published().await;
    let attempt = granted(&mut c, &offer).await;
    heartbeat(&c, 301).await;
    let app = machine(&c).await;
    let token = supervisor_token(&c.env.env.state, &c.env.env.pool, None).await;
    // The original export is retained; removing the launch link models a
    // missing recovery input without inventing a replacement export.
    // Fault injection: a missing immutable link cannot be made through the API.
    let mut tx = c.env.env.pool.begin().await.unwrap();
    sqlx::query("ALTER TABLE profiled_launch_source_exports DISABLE TRIGGER profiled_source_export_link_guard")
        .execute(&mut *tx).await.unwrap();
    sqlx::query("DELETE FROM profiled_launch_source_exports WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE profiled_launch_source_exports ENABLE TRIGGER profiled_source_export_link_guard")
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let (_, body) = command(&c, &app, &token, Uuid::new_v4()).await;
    assert!(body.to_string().contains("source_not_retained"), "{body}");
    assert_held(&c, attempt).await;
    sqlx::query("INSERT INTO agent_graph_operations(operation_id,attempt_id,node_id,request,payload_digest,mapped,policy,status,phase,created_at_ms,retained_bytes) SELECT gen_random_uuid(),$1,node_id,'{}','x','{}','{}','{}','queued',1,2 FROM execution_attempts WHERE attempt_id=$1")
        .bind(attempt).execute(&c.env.env.pool).await.unwrap();
    let (_, body) = command(&c, &app, &token, Uuid::new_v4()).await;
    assert!(body.to_string().contains("unreconciled_effects"), "{body}");
    assert_held(&c, attempt).await;
}

async fn successor(c: &mut Case, predecessor: Uuid) {
    use aq_admission::transport::{Register, TransportDocument};
    use aq_server::{store::NewNode, tokens};
    let raw: Value = sqlx::query_scalar(
        "SELECT state#>'{native,request}' FROM execution_nodes WHERE node_id=$1",
    )
    .bind(c.env.env.node)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    let mut registration: Register = serde_json::from_value(raw).unwrap();
    let state = &c.env.env.state;
    let now = (state.clock)();
    let owner: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE role='owner' LIMIT 1")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
    let enrollment = Uuid::new_v4().to_string();
    state
        .store
        .create_enrollment(&enrollment, owner, now, now + chrono::Duration::minutes(1))
        .await
        .unwrap();
    let credential = tokens::new_node_credential();
    let node = state
        .store
        .redeem_enrollment(
            &enrollment,
            NewNode {
                name: "recovery-successor".into(),
                credential_hash: tokens::verifier(&credential),
                worker_version: "0.1.0".into(),
                protocol_version: 1,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
    registration.operation_id = Uuid::new_v4();
    registration.identity.node_id = node.id;
    registration.identity.boot_id = Uuid::new_v4();
    let response = native_offer::post(
        state,
        &credential,
        "/v1/worker/profiled/register",
        serde_json::to_vec(&TransportDocument::Register(registration.clone())).unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    // Synthetic worker inventory, matching the original native-offer fixture.
    let mut snapshot = c.env.input.node.clone();
    snapshot.target = aq_selection::ExecutionTarget::Worker {
        node_id: node.id,
        boot_id: registration.identity.boot_id,
    };
    sqlx::query("INSERT INTO intelligence_node_snapshots(node_id,boot_id,sequence,revision,snapshot) VALUES($1,$2,1,1,$3)")
        .bind(node.id).bind(registration.identity.boot_id).bind(json!(snapshot))
        .execute(&c.env.env.pool).await.unwrap();
    state
        .store
        .record_heartbeat(node.id, "0.1.0", 1, now)
        .await
        .unwrap();
    // Enroll the replacement in this fixture's engineering placement and
    // synthetic credential policy, just as the original worker was enrolled.
    let old_node = c.env.env.node;
    let mut config = (*c.env.env.state.config).clone();
    config
        .projects
        .worker_groups
        .get_mut("engineering")
        .unwrap()
        .push(node.id);
    let mut intelligence = config.intelligence.as_ref().unwrap().config.clone();
    intelligence.revision += 1;
    for credential in &mut intelligence.credentials {
        if credential.allowed_node_ids.contains(&old_node) {
            credential.allowed_node_ids.push(node.id);
        }
    }
    crate::common::selection::replace_startup_registry(&mut config, intelligence.load().unwrap());
    c.env.env.state.config = std::sync::Arc::new(config);
    let owner_app = aq_server::build_admin_router(c.env.env.state.clone());
    let registered = crate::common::selection::call(
        &owner_app,
        "/api/intelligence/register",
        Some(json!({})),
        "owner@localhost",
    )
    .await;
    assert_eq!(registered.0, StatusCode::OK, "{:?}", registered.1);
    c.env.env.node = node.id;
    c.env.env.credential = credential;
    c.request.identity = registration.identity;
    let mut reply = native_offer::poll(c).await;
    for _ in 0..3 {
        native_offer::assembled(c).await;
        if reply.0 != StatusCode::OK || !offers(&reply.1).is_empty() {
            break;
        }
        reply = native_offer::poll(c).await;
    }
    let (status, body) = reply;
    assert_eq!(status, StatusCode::OK, "{body}");
    let next = offers(&body);
    assert_eq!(next.len(), 1, "{body}");
    assert_eq!(
        next[0].offered.offer.manifest.bindings.task_id,
        c.env.lineage.task_id
    );
    assert_ne!(next[0].offered.offer.binding.attempt_id, predecessor);
    let (_, body) = native_offer::poll(c).await;
    assert!(offers(&body).iter().all(|o| o.offered.offer.binding.attempt_id == next[0].offered.offer.binding.attempt_id));
    let claims: (i64, i64) = sqlx::query_as("SELECT count(*),count(*) FILTER(WHERE holds_task) FROM execution_attempts WHERE task_id=$1")
        .bind(c.env.lineage.task_id).fetch_one(&c.env.env.pool).await.unwrap();
    assert_eq!(claims, (2, 1), "exactly one successor holds the task");
}

#[tokio::test]
async fn global_release_rolls_back_when_the_existing_release_path_cannot_release() {
    let (c, offer) = native_offer::published().await;
    let attempt = offer.offered.offer.binding.attempt_id;
    heartbeat(&c, 301).await;
    let token = supervisor_token(&c.env.env.state, &c.env.env.pool, None).await;
    let (_, body) = command(&c, &machine(&c).await, &token, Uuid::new_v4()).await;
    assert!(
        body.to_string().contains("attempt_not_releasable"),
        "{body}"
    );
    assert_held(&c, attempt).await;
    assert_eq!(release_count(&c).await, 0);
}
