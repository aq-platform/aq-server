//! H5 server follow-up (crisp-ember-25): arbitrary-artifact retention that
//! returns a lifecycle `RetentionReceipt`, AQ-issued `ExecutionPermit`s and the
//! `reconcile_effects` surface.
use aq_lifecycle_api::worker_lifecycle as lc;
use aq_server::{
    AppState, build_worker_router,
    config::Config,
    identity::verifier_from_config,
    source_retention::{Runtime, SourceRetentionConfig},
    store::{NewNode, Store},
    test_support::TestDb,
    tokens::{new_node_credential, verifier},
};
use aq_session_host::MAX_PERMIT_MS;
use aq_worker_protocol::*;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use chrono::{Duration, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;
fn hash(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

#[test]
fn installed_permit_wire_matches_pinned_contract() {
    let fixtures: Value = serde_json::from_str(include_str!(
        "../../../../protocol/worker-lifecycle/v1/fixtures.json"
    ))
    .unwrap();
    let request: aq_server::execution_permits::PermitRequest =
        serde_json::from_value(fixtures["permit_request"].clone()).unwrap();
    assert_eq!(json!(request), fixtures["permit_request"]);
    let response: aq_server::execution_permits::PermitIssued =
        serde_json::from_value(fixtures["permit_issued"].clone()).unwrap();
    assert_eq!(json!(response), fixtures["permit_issued"]);
    response
        .permit
        .validate_at(
            &response.permit.session,
            &request.manifest_digest,
            request.now_boot_ms,
        )
        .unwrap();
}
async fn register(store: &Store, pool: &sqlx::PgPool) -> (String, NodeIdentity) {
    let now = Utc::now();
    let _owner = store
        .bootstrap_owner("owner@localhost", "dev", "owner@localhost", now)
        .await
        .unwrap();
    let owner: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE role='owner' LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap();
    let enrollment = Uuid::new_v4().to_string();
    store
        .create_enrollment(&enrollment, owner, now, now + Duration::minutes(5))
        .await
        .unwrap();
    let token = new_node_credential();
    let node = store
        .redeem_enrollment(
            &enrollment,
            NewNode {
                name: "artifacts".into(),
                credential_hash: verifier(&token),
                worker_version: "0.1.0".into(),
                protocol_version: 1,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
    let identity = NodeIdentity {
        node_id: node.id,
        boot_id: Uuid::new_v4(),
    };
    store
        .execution_register(&RegisterRequest {
            identity: identity.clone(),
            operation_id: Uuid::new_v4(),
            protocol_version: EXECUTION_PROTOCOL_VERSION,
            worker_version: "0.1.0".into(),
            capabilities: vec![
                FAKE_HARNESS_CAPABILITY.into(),
                GRAPH_ACCESS_CAPABILITY.into(),
            ],
        })
        .await
        .unwrap();
    (token, identity)
}
fn graph_offer(identity: &NodeIdentity) -> (GraphBinding, Offer) {
    let graph = GraphBinding {
        workspace_id: Uuid::new_v4(),
        profile_id: "profile".into(),
        profile_revision: "1".into(),
        profile_digest: "a".repeat(64),
        context_digest: "b".repeat(64),
    };
    let spec = ExecutionSpec {
        bindings: Some(ExecutionBindings {
            source: None,
            graph: Some(graph.clone()),
        }),
        project_id: Uuid::new_v4(),
        harness: FAKE_HARNESS_CAPABILITY.into(),
        resolved_spec_digest: String::new(),
        fixture_output: "artifacts".into(),
        resources: Resources {
            slots: 1,
            cpu_millis: 100,
            memory_bytes: 1024,
            disk_bytes: 1024,
        },
        required_capabilities: vec![
            FAKE_HARNESS_CAPABILITY.into(),
            GRAPH_ACCESS_CAPABILITY.into(),
        ],
    }
    .seal();
    let offer = Offer {
        offer_id: Uuid::new_v4(),
        identity: identity.clone(),
        attempt: AttemptRef {
            attempt_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            generation: 1,
        },
        spec,
        offer_expires_at_ms: 100000,
        reservation_ttl_ms: 30000,
    };
    (graph, offer)
}
fn state(store: Store, path: &std::path::Path) -> AppState {
    let settings = SourceRetentionConfig {
        keep_per_task: 2,
        max_age: 30 * 86400,
        staging_root: path.join("staging"),
        git_root: path.join("git"),
        git_socket: path.join("git.sock"),
        bulk_concurrency: 2,
        incomplete_ttl_secs: 60,
        git_deadline_ms: 30_000,
    };
    let config:Config=toml::from_str("format_version=1\nenvironment='development'\n[server]\nadmin_bind='127.0.0.1:0'\nworker_bind='127.0.0.1:0'\npublic_origin='http://127.0.0.1:8080'\n[auth]\nmode='dev'\ndev_email='owner@localhost'\n[bootstrap]\nowner_email='owner@localhost'\nenabled=true\n").unwrap();
    AppState {
        internal_work: Default::default(),
        agent_access: None,
        source_retention: Some(Arc::new(Runtime::new(settings).unwrap())),
        identity: verifier_from_config(&config.auth, reqwest::Client::new()),
        config: Arc::new(config),
        store,
        clock: Arc::new(Utc::now),
    }
}
struct Harness {
    app: Router,
    state: AppState,
    token: String,
    identity: NodeIdentity,
    task_id: Uuid,
    offer: Offer,
    graph: GraphBinding,
    _dir: tempfile::TempDir,
    _db: TestDb,
}
impl Harness {
    async fn new() -> Self {
        let db = TestDb::create().await;
        let store = db.store().await;
        let (token, identity) = register(&store, &db.pool().await).await;
        let (graph, offer) = graph_offer(&identity);
        let task_id = Uuid::new_v4();
        store.execution_offer(task_id, &offer).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        crate::common::set_source_limits(&db.pool().await, 2 * 1024 * 1024, 4096).await;
        let state = state(store, dir.path());
        Self {
            app: build_worker_router(state.clone()),
            state,
            token,
            identity,
            task_id,
            offer,
            graph,
            _dir: dir,
            _db: db,
        }
    }
    fn binding(&self) -> lc::Binding {
        lc::Binding {
            project_id: self.offer.spec.project_id,
            task_id: self.task_id,
            lineage_id: aq_admission::transport::task_lineage_id(
                self.offer.spec.project_id,
                self.graph.workspace_id,
                self.task_id,
            )
            .unwrap(),
            attempt_id: self.offer.attempt.attempt_id,
            attempt_generation: self.offer.attempt.generation,
            session: lc::SessionIdentity::Remote {
                node_id: self.identity.node_id,
                boot_id: self.identity.boot_id,
                attempt_id: self.offer.attempt.attempt_id,
                assignment_generation: self.offer.attempt.generation,
                session_id: self.offer.attempt.session_id,
            },
        }
    }
    async fn json(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let (code, bytes) = self
            .raw(
                Request::post(path),
                body.to_string().into_bytes(),
                "application/json",
            )
            .await;
        (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
    async fn raw(
        &self,
        request: axum::http::request::Builder,
        body: Vec<u8>,
        content: &str,
    ) -> (StatusCode, Vec<u8>) {
        let r = request
            .header("x-aq-request", "1")
            .header("content-type", content)
            .header("authorization", format!("Bearer {}", self.token));
        let res = self
            .app
            .clone()
            .oneshot(r.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let code = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (code, bytes.to_vec())
    }
    async fn chunk(&self, transfer: &str, offset: u64, bytes: Vec<u8>) -> (StatusCode, Value) {
        let (code, out) = self
            .raw(
                Request::put(format!(
                    "/v1/execution/artifacts/{transfer}/data?operation_id={}&offset={offset}&digest={}",
                    Uuid::new_v4(),hash(&bytes)
                )),
                bytes,
                "application/octet-stream",
            )
            .await;
        (code, serde_json::from_slice(&out).unwrap_or(Value::Null))
    }
    fn begin(&self, op: Uuid, bytes: &[u8]) -> Value {
        json!({"operation_id":op,"attempt_id":self.offer.attempt.attempt_id,
            "artifact":{"id":"checkpoint-1","version":"1","digest":hash(bytes)},
            "role":"checkpoint","bytes":bytes.len()})
    }
}

#[tokio::test]
async fn artifact_upload_commit_returns_lifecycle_receipt_and_replays() {
    let h = Harness::new().await;
    let payload: Vec<u8> = (0..700u32).map(|i| (i % 251) as u8).collect();
    let transfer = begin_and_replay(&h, &payload).await;
    upload_exact_chunks(&h, &transfer, &payload).await;
    let receipt = commit_and_replay(&h, &transfer, &payload).await;
    fetch_retained_range(&h, &receipt, &payload).await;
    fetch_cross_node(&h, &receipt, &payload).await;
    reject_digest_mismatch(&h).await;
}
async fn begin_and_replay(h: &Harness, payload: &[u8]) -> String {
    let op = Uuid::new_v4();
    let (code, begun) = h
        .json("/v1/execution/artifacts/begin", h.begin(op, payload))
        .await;
    assert_eq!(code, StatusCode::OK, "{begun}");
    assert_eq!(begun["state"], "uploading");
    let transfer = begun["transfer_id"].as_str().unwrap().to_string();
    // Same operation, same body: byte-for-byte replay. Different body: conflict.
    let (code, again) = h
        .json("/v1/execution/artifacts/begin", h.begin(op, payload))
        .await;
    assert_eq!((code, &again), (StatusCode::OK, &begun));
    let (code, _) = h
        .json("/v1/execution/artifacts/begin", h.begin(op, &payload[..10]))
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
    transfer
}
async fn upload_exact_chunks(h: &Harness, transfer: &str, payload: &[u8]) {
    // Chunks are exact-offset; a stale offset is refused and nothing is written.
    let (code, c1) = h.chunk(transfer, 0, payload[..400].to_vec()).await;
    assert_eq!(code, StatusCode::OK, "{c1}");
    assert_eq!(c1["offset"], 400);
    let (code, _) = h.chunk(transfer, 0, payload[..400].to_vec()).await;
    assert_eq!(code, StatusCode::CONFLICT);
    // Commit before completion is refused; upload completion is not retention.
    let (code, _) = h
        .json(
            &format!("/v1/execution/artifacts/{transfer}/commit"),
            json!({"operation_id":Uuid::new_v4()}),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
    let (code, c2) = h.chunk(transfer, 400, payload[400..].to_vec()).await;
    assert_eq!(code, StatusCode::OK, "{c2}");
    assert_eq!(c2["offset"], 700);
    assert_eq!(c2["state"], "uploading");
    assert!(c2["receipt"].is_null());
}
async fn commit_and_replay(h: &Harness, transfer: &str, payload: &[u8]) -> lc::RetentionReceipt {
    let commit_op = Uuid::new_v4();
    let (code, done) = h
        .json(
            &format!("/v1/execution/artifacts/{transfer}/commit"),
            json!({"operation_id":commit_op}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{done}");
    assert_eq!(done["state"], "retained");
    let receipt: lc::RetentionReceipt = serde_json::from_value(done["receipt"].clone()).unwrap();
    // The receipt is accepted unchanged by the lifecycle contract for this binding.
    lc::validate_retention(std::slice::from_ref(&receipt), &h.binding()).unwrap();
    assert_eq!(receipt.role, lc::ArtifactRole::Checkpoint);
    assert_eq!(receipt.bytes, 700);
    assert_eq!(receipt.artifact.digest.as_str(), hash(payload));
    assert!(receipt.retained_until_ms > receipt.retained_at_ms);
    let (code, replay) = h
        .json(
            &format!("/v1/execution/artifacts/{transfer}/commit"),
            json!({"operation_id":commit_op}),
        )
        .await;
    assert_eq!((code, &replay), (StatusCode::OK, &done));
    receipt
}
async fn fetch_retained_range(h: &Harness, receipt: &lc::RetentionReceipt, payload: &[u8]) {
    // Fetch returns the retained bytes to an attempt in the same lineage.
    let (code, body) = h
        .raw(
            Request::get(format!(
                "/v1/execution/artifacts/retained/{}?attempt_id={}&offset=100&limit=1000",
                receipt.receipt_id, h.offer.attempt.attempt_id
            )),
            Vec::new(),
            "application/octet-stream",
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body, payload[100..].to_vec());
    let (code, _) = h
        .raw(
            Request::get(format!(
                "/v1/execution/artifacts/retained/{}?attempt_id={}",
                Uuid::new_v4(),
                h.offer.attempt.attempt_id
            )),
            Vec::new(),
            "application/octet-stream",
        )
        .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}
async fn reject_digest_mismatch(h: &Harness) {
    // A digest mismatch rejects the transfer instead of retaining it.
    let mut wrong = h.begin(Uuid::new_v4(), b"expected");
    wrong["bytes"] = json!(5);
    let (code, b2) = h.json("/v1/execution/artifacts/begin", wrong).await;
    assert_eq!(code, StatusCode::OK, "{b2}");
    let t2 = b2["transfer_id"].as_str().unwrap().to_string();
    let (code, _) = h.chunk(&t2, 0, b"other".to_vec()).await;
    assert_eq!(code, StatusCode::OK);
    let (code, _) = h
        .json(
            &format!("/v1/execution/artifacts/{t2}/commit"),
            json!({"operation_id":Uuid::new_v4()}),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
    let (code, st) = h
        .raw(
            Request::get(format!("/v1/execution/artifacts/{t2}/status")),
            Vec::new(),
            "application/json",
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    let st: Value = serde_json::from_slice(&st).unwrap();
    assert_eq!(st["state"], "rejected");
}

#[tokio::test]
async fn execution_permit_issuance_is_sequenced_and_pinned() {
    let h = Harness::new().await;
    let digest = "c".repeat(64);
    let req = |op: Uuid, digest: &str, boot: Uuid, span: u64| {
        json!({"operation_id":op,"attempt_id":h.offer.attempt.attempt_id,"manifest_digest":digest,
            "machine_boot_id":boot,"now_boot_ms":5000,"span_ms":span})
    };
    let op = Uuid::new_v4();
    let (code, first) = h
        .json(
            "/v1/execution/permits",
            req(op, &digest, h.identity.boot_id, 30000),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{first}");
    let permit: aq_session_host::ExecutionPermit =
        serde_json::from_value(first["permit"].clone()).unwrap();
    assert_eq!(permit.sequence, 1);
    assert_eq!(permit.expires_boot_ms, 35000);
    // The permit validates locally for the attempt's frozen session identity.
    let lc::Binding { session, .. } = h.binding();
    let expected: lc::Digest = serde_json::from_value(json!(digest)).unwrap();
    permit.validate_at(&session, &expected, 6000).unwrap();
    let (code, replay) = h
        .json(
            "/v1/execution/permits",
            req(op, &digest, h.identity.boot_id, 30000),
        )
        .await;
    assert_eq!((code, &replay), (StatusCode::OK, &first));
    let (code, second) = h
        .json(
            "/v1/execution/permits",
            req(Uuid::new_v4(), &digest, h.identity.boot_id, 30000),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{second}");
    assert_eq!(second["permit"]["sequence"], 2);
    let (code, _) = h
        .json(
            "/v1/execution/permits",
            req(Uuid::new_v4(), &"d".repeat(64), h.identity.boot_id, 30000),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
    let (code, _) = h
        .json(
            "/v1/execution/permits",
            req(Uuid::new_v4(), &digest, Uuid::new_v4(), 30000),
        )
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let (code, _) = h
        .json(
            "/v1/execution/permits",
            req(
                Uuid::new_v4(),
                &digest,
                h.identity.boot_id,
                MAX_PERMIT_MS + 1,
            ),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn effects_reconcile_reports_missing_operations() {
    let h = Harness::new().await;
    let known = Uuid::new_v4();
    let unknown = Uuid::new_v4();
    let (code, _) = h
        .json("/v1/execution/permits", json!({"operation_id":known,"attempt_id":h.offer.attempt.attempt_id,
            "manifest_digest":"e".repeat(64),"machine_boot_id":h.identity.boot_id,"now_boot_ms":1,"span_ms":1000}))
        .await;
    assert_eq!(code, StatusCode::OK);
    let fence = checkpoint_fence(&h, vec![known, unknown]).await;
    let (code, pending) = h
        .json(
            "/v1/worker/lifecycle/effects",
            json!({"fence":fence,"operation_ids":[known,unknown]}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{pending}");
    let response: aq_lifecycle_api::server::EffectsResponse =
        serde_json::from_value(pending).unwrap();
    assert_eq!(response.fence, fence);
    let obs = response.observation;
    assert_eq!(
        obs,
        lc::EffectsObservation::Pending {
            operation_ids: vec![unknown]
        }
    );
    let (code, _) = h.json("/v1/execution/permits", json!({"operation_id":unknown,"attempt_id":h.offer.attempt.attempt_id,
        "manifest_digest":"e".repeat(64),"machine_boot_id":h.identity.boot_id,"now_boot_ms":1,"span_ms":1000})).await;
    assert_eq!(code, StatusCode::OK);
    let (code, done) = h
        .json(
            "/v1/worker/lifecycle/effects",
            json!({"fence":fence,"operation_ids":[known,unknown]}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{done}");
    assert!(matches!(
        serde_json::from_value::<aq_lifecycle_api::server::EffectsResponse>(done)
            .unwrap()
            .observation,
        lc::EffectsObservation::Reconciled { .. }
    ));
    let (code, _) = h
        .json(
            "/v1/worker/lifecycle/effects",
            json!({"fence":fence,"operation_ids":[known,known]}),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, _) = h
        .json(
            "/v1/worker/lifecycle/effects",
            json!({"fence":fence,"operation_ids":[known]}),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
    let mut stale = fence.clone();
    stale.checkpoint_digest = lc::Digest::of(b"stale input");
    let (code, _) = h
        .json(
            "/v1/worker/lifecycle/effects",
            json!({"fence":stale,"operation_ids":[known,unknown]}),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
}

async fn checkpoint_fence(
    h: &Harness,
    operations: Vec<Uuid>,
) -> aq_lifecycle_api::server::InputFence {
    use aq_lifecycle_api as api;
    use aq_server::agent_access::waits;
    let (scope, binding) =
        waits::caller_identity(&h.state, h.identity.node_id, h.offer.attempt.attempt_id)
            .await
            .unwrap();
    let predicate = api::Predicate::Single {
        member: api::Member {
            member_id: Uuid::new_v4(),
            // Registration accepts only owner-row conditions; a fresh mailbox
            // thread stays pending without further fixtures.
            condition: api::Condition::Message {
                thread_id: Uuid::new_v4(),
                exclusive_cursor: 0,
                sender: api::SenderConstraint::AnyAuthorized,
            },
        },
    };
    let wait_id = Uuid::new_v4();
    let request = api::Request::seal(
        Uuid::new_v4(),
        api::Command::RegisterWait(api::WaitRegistration {
            scope,
            binding: binding.clone(),
            wait_id,
            wait_generation: 1,
            continuation_generation: 1,
            policy: waits::default_policy().reference,
            predicate_digest: api::canonical_digest(&predicate).unwrap(),
            predicate,
            preference: api::WaitPreference::Hibernate,
        }),
    )
    .unwrap();
    let response = waits::register(
        &h.state,
        h.identity.node_id,
        h.offer.attempt.attempt_id,
        &request,
    )
    .await
    .unwrap();
    let api::ResponseBody::WaitRegistered(registered) = response.body else {
        panic!("registration refused: {:?}", response.body);
    };
    aq_server::hibernation::issue_suspension(&h.state, wait_id)
        .await
        .unwrap();
    let summary = lc::SummaryClaim {
        text: lc::SummaryText::new("synthetic suspension").unwrap(),
        context_references: vec![],
        pending_operation_ids: operations,
    };
    let checkpoint = lc::Checkpoint {
        binding,
        continuation: registered.continuation,
        claim: lc::CheckpointClaim::Supplied {
            summary_digest: lc::canonical_digest(&summary).unwrap(),
            summary,
        },
    };
    let packet =
        lc::Packet::seal(Uuid::new_v4(), lc::Message::Checkpoint(checkpoint.clone())).unwrap();
    let (code, receipt) = h.json("/v1/worker/lifecycle/packets", json!(packet)).await;
    assert_eq!(code, StatusCode::OK, "{receipt}");
    serde_json::from_value::<lc::Receipt>(receipt)
        .unwrap()
        .validate_against(&packet)
        .unwrap();
    api::server::InputFence {
        binding: checkpoint.binding.clone(),
        continuation: checkpoint.continuation.clone(),
        checkpoint_digest: lc::canonical_digest(&checkpoint).unwrap(),
    }
}

async fn fetch_cross_node(h: &Harness, receipt: &lc::RetentionReceipt, payload: &[u8]) {
    let (token, identity) = register(&h.state.store, &h._db.pool().await).await;
    let (_, mut offer) = graph_offer(&identity);
    offer.spec.project_id = h.offer.spec.project_id;
    offer.spec.bindings.as_mut().unwrap().graph = Some(h.graph.clone());
    offer.spec = offer.spec.seal();
    // Synthetic successor admission fixture, using actual authenticated HTTP.
    // This is not the production suspension release owner.
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(h.offer.attempt.attempt_id)
        .execute(&h._db.pool().await)
        .await
        .unwrap();
    h.state
        .store
        .execution_offer(h.task_id, &offer)
        .await
        .unwrap();
    let path = format!(
        "/v1/execution/artifacts/retained/{}?attempt_id={}",
        receipt.receipt_id, offer.attempt.attempt_id
    );
    let request = |credential: &str| {
        Request::get(&path)
            .header("authorization", format!("Bearer {credential}"))
            .header("x-aq-request", "1")
            .body(Body::empty())
            .unwrap()
    };
    let response = h.app.clone().oneshot(request(&token)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .as_ref(),
        payload
    );
    let response = h.app.clone().oneshot(request(&h.token)).await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "uploader credential does not authorize the successor"
    );
    let response = h
        .app
        .clone()
        .oneshot(Request::get(&path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
