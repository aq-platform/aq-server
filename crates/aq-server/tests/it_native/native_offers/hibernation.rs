//! H5 retained parking -> compute release -> durable native successor handoff.
//! The predecessor is published, accepted and granted through the native
//! routes, asks a question and is suspended with the registered `wait.suspend`
//! command. It parks through the lifecycle packet route with central receipts
//! from the artifact retention routes, and its stopped-writer proof is the
//! actual Started/Stopped owner's. The owner answers with the registered
//! `question.answer` command; the next native poll hands the task claim to one
//! successor, which is accepted and granted through the routes and receives
//! the continuation. aq-git, the host and the retained/quiescent hot facts are
//! the synthetic native peers of the other native-offer tests.
use super::handoff::{retain_checkpoint, sole_offer};
use crate::common::{
    native_offer::{self, Case},
    native_started,
};
use aq_admission::{
    Label,
    control::{ControlReply, InitialGrantDelivery, decode_reply},
    startup::NativeOffer,
    transport::{Feature, ProcessOutcome, ResultReport},
};
use aq_lifecycle_api::{
    server::{ContinuationIdentity, ContinuationLookup, ContinuationRequest, Directives},
    worker_lifecycle as lc,
};
use aq_server::{
    agent_access::{questions, waits},
    execution::{
        authority::hot::HotState,
        profiled::{Effects, Retention},
    },
    hibernation,
    profiled_execution::{
        registration,
        replacement::{self, Assessment},
        results, started, stopped,
    },
    worker_api::{self, AuthenticatedNode},
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};
use tower::ServiceExt;
use uuid::Uuid;

#[path = "hibernation/acknowledgment.rs"]
mod acknowledgment;

async fn auth(c: &Case) -> AuthenticatedNode {
    let mut headers = axum::http::HeaderMap::new();
    let bearer = format!("Bearer {}", c.env.env.credential);
    headers.insert("authorization", bearer.parse().unwrap());
    worker_api::authenticate_context(&c.env.env.state, &headers)
        .await
        .unwrap()
}

/// One worker request with the node bearer: (status, body bytes).
async fn worker(
    c: &Case,
    request: axum::http::request::Builder,
    body: Vec<u8>,
) -> (StatusCode, Vec<u8>) {
    let response = aq_server::build_worker_router(c.env.env.state.clone())
        .oneshot(
            request
                .header("authorization", format!("Bearer {}", c.env.env.credential))
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    (
        status,
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
}

/// A registered owner command through the admin router (dev owner).
async fn command(c: &Case, name: &str, body: Value) -> (StatusCode, Value) {
    let response = aq_server::build_admin_router(c.env.env.state.clone())
        .oneshot(
            Request::post(format!("/api/v1/commands/{name}"))
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Accept through the route (in `prepare_request`), then prepare and receive
/// the initial grant through `/v1/worker/profiled/prepare`.
pub(super) async fn granted(
    c: &mut Case,
    offer: &NativeOffer,
) -> (InitialGrantDelivery, Arc<AtomicI64>) {
    let (_, plan, request, clock) = native_offer::prepare_request(c, offer).await;
    let nonce = Uuid::new_v4();
    let response = aq_server::build_worker_router(c.env.env.state.clone())
        .oneshot(
            Request::post("/v1/worker/profiled/prepare")
                .header("authorization", format!("Bearer {}", c.env.env.credential))
                .header("content-type", "application/json")
                .header("aq-delivery-nonce", nonce.to_string())
                .body(Body::from(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let ControlReply::InitialGrant(delivery) = decode_reply(&bytes).unwrap() else {
        panic!("{}", String::from_utf8_lossy(&bytes))
    };
    delivery
        .validate_for(&request, &plan, offer, nonce)
        .unwrap();
    (delivery, clock)
}

/// The actual Started owner for the granted predecessor.
pub(super) async fn start(
    c: &Case,
    grant: &InitialGrantDelivery,
) -> aq_admission::started::Request {
    let state = &c.env.env.state;
    let g = &grant.original;
    let mut start: aq_admission::started::Request = serde_json::from_str(include_str!(
        "../../../../aq-admission/artifacts/started.fixture.json"
    ))
    .unwrap();
    let runtime = &state
        .config
        .profiled_execution
        .as_ref()
        .unwrap()
        .qualified_runtimes[0];
    start.operation_id = Uuid::new_v4();
    start.binding = g.grant.binding.clone();
    start.grant_id = g.grant.grant_id;
    (start.guardian_id, start.launch_id) = (g.guardian_id, g.launch_id);
    start.reservation_id = g.reservation_id;
    start.runtime = runtime.runtime.clone();
    start.qualification = runtime.qualification.clone();
    start.journal_revision = 3;
    let intent = &mut start.observation.guardian.intent;
    intent.launch_id = g.launch_id;
    intent.session = start.binding.session.clone();
    intent.manifest_digest = start.binding.launch_manifest_digest.clone();
    start.observation_digest = start.observation.digest().unwrap();
    started::record(state, &auth(c).await, &start)
        .await
        .unwrap();
    start
}

/// The synthetic host advertises stop evidence for the legacy stop and result
/// owners; the original registration is restored afterwards.
async fn with_stop_evidence<F: std::future::Future<Output = ()>>(c: &Case, body: F) {
    let pool = &c.env.env.pool;
    let node = c.request.identity.node_id;
    let native: Value =
        sqlx::query_scalar("SELECT state->'native' FROM execution_nodes WHERE node_id=$1")
            .bind(node)
            .fetch_one(pool)
            .await
            .unwrap();
    let mut capable: registration::NativeRegistration =
        serde_json::from_value(native.clone()).unwrap();
    if !capable
        .request
        .features
        .contains(&Feature::HostStopEvidenceV1)
    {
        capable.request.features.push(Feature::HostStopEvidenceV1);
    }
    capable.semantic_digest = registration::semantic_digest(&capable.request).unwrap();
    let set = |value: Value| async move {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE execution_nodes SET state=jsonb_set(state,'{native}',$2) WHERE node_id=$1",
        )
        .bind(node)
        .bind(value)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    };
    set(json!(capable)).await;
    body.await;
    set(native).await;
}

/// The predecessor after `wait.suspend`, a checkpoint and RetainedSuspended
/// parking with actual retention receipts. It is not stopped yet.
struct Parked {
    c: Case,
    clock: Arc<AtomicI64>,
    start: aq_admission::started::Request,
    predecessor: Uuid,
    decision_id: Uuid,
    wait_id: Uuid,
    intent: lc::SuspensionIntent,
    central: Vec<lc::RetentionReceipt>,
}
impl Parked {
    fn state(&self) -> &aq_server::AppState {
        &self.c.env.env.state
    }
    fn pool(&self) -> &sqlx::PgPool {
        &self.c.env.env.pool
    }
    fn node(&self) -> Uuid {
        self.c.request.identity.node_id
    }
    fn task(&self) -> Uuid {
        self.c.env.lineage.task_id
    }
    fn continuation(&self) -> Uuid {
        self.intent.continuation.continuation_id
    }
    async fn release(&self) -> hibernation::ParkingRelease {
        hibernation::parking_release(self.state(), self.continuation())
            .await
            .unwrap()
    }
    async fn holds_task(&self, attempt: Uuid) -> bool {
        sqlx::query_scalar("SELECT holds_task FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }
    async fn attempts(&self) -> Vec<Uuid> {
        sqlx::query_scalar(
            "SELECT attempt_id FROM execution_attempts WHERE task_id=$1 ORDER BY attempt_id",
        )
        .bind(self.task())
        .fetch_all(self.pool())
        .await
        .unwrap()
    }
    async fn question(&self) -> Value {
        questions::show(
            self.state(),
            self.node(),
            self.predecessor,
            self.decision_id,
        )
        .await
        .unwrap()
    }
    async fn packet(&self, message: lc::Message) -> lc::Receipt {
        let packet = lc::Packet::seal(Uuid::new_v4(), message).unwrap();
        let (status, body) = worker(
            &self.c,
            Request::post("/v1/worker/lifecycle/packets"),
            serde_json::to_vec(&packet).unwrap(),
        )
        .await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        serde_json::from_slice(&body).unwrap()
    }
    /// The actual stopped-writer proof of the predecessor's own guardian.
    async fn stop(&self) {
        let request = native_started::stop_request(&self.start);
        let (state, auth) = (self.state(), auth(&self.c).await);
        with_stop_evidence(&self.c, async {
            stopped::record(state, &auth, &request).await.unwrap();
        })
        .await;
    }
}

/// `poll_offered`, bounded: a missing successor fails instead of hanging.
async fn offered(c: &Case) -> (StatusCode, Value) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let (status, body) = native_offer::poll(c).await;
        let found = body["body"]["offers"]
            .as_array()
            .is_some_and(|o| !o.is_empty());
        if (status != 200 && status != 503) || found {
            return (status, body);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no successor offered in 30 s: {body}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Upload and commit one artifact through the retention routes.
async fn retain(c: &Case, attempt: Uuid, role: &str, bytes: &[u8]) -> lc::RetentionReceipt {
    let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(bytes));
    let begin = json!({"operation_id":Uuid::new_v4(),"attempt_id":attempt,
        "artifact":{"id":format!("parked-{role}"),"version":"1","digest":digest},
        "role":role,"bytes":bytes.len()});
    let (status, body) = worker(
        c,
        Request::post("/v1/execution/artifacts/begin"),
        begin.to_string().into_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let begun: Value = serde_json::from_slice(&body).unwrap();
    let transfer = begun["transfer_id"].as_str().unwrap().to_owned();
    let (status, body) = worker(
        c,
        Request::put(format!(
            "/v1/execution/artifacts/{transfer}/data?operation_id={}&offset=0&digest={digest}",
            Uuid::new_v4()
        )),
        bytes.to_vec(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let (status, body) = worker(
        c,
        Request::post(format!("/v1/execution/artifacts/{transfer}/commit")),
        json!({"operation_id":Uuid::new_v4()})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let done: Value = serde_json::from_slice(&body).unwrap();
    serde_json::from_value(done["receipt"].clone()).unwrap()
}

fn continuation_lookup(offer: &NativeOffer) -> ContinuationLookup {
    ContinuationLookup {
        successor: offer.offered.lifecycle_binding.clone(),
        fresh_offer_digest: aq_session_protocol::canonical_digest(&offer.offered.offer).unwrap(),
    }
}

async fn lookup(c: &Case, request: &ContinuationLookup) -> (StatusCode, Vec<u8>) {
    worker(
        c,
        Request::post("/v1/worker/lifecycle/continuation/lookup"),
        serde_json::to_vec(request).unwrap(),
    )
    .await
}

#[tokio::test]
async fn continuation_lookup_rejects_ungranted_or_unknown_attempt() {
    let (c, offer) = native_offer::published().await;
    let mut request = continuation_lookup(&offer);
    assert_eq!(lookup(&c, &request).await.0, StatusCode::CONFLICT);

    request.successor.attempt_id = Uuid::new_v4();
    assert_eq!(lookup(&c, &request).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn ordinary_native_admission_has_no_continuation() {
    let (mut c, offer) = native_offer::published().await;
    let _grant = granted(&mut c, &offer).await;
    let (status, body) = lookup(&c, &continuation_lookup(&offer)).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"continuation_id": null})
    );
}

async fn successor_directives(c: &Case, attempt: Uuid) -> Directives {
    let (status, body) = worker(
        c,
        Request::get(format!(
            "/v1/worker/lifecycle/directives?attempt_id={attempt}"
        )),
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

async fn parked() -> Parked {
    let (mut c, first) = native_offer::published().await;
    let (grant, clock) = granted(&mut c, &first).await;
    let start = start(&c, &grant).await;
    let predecessor = first.offered.offer.binding.attempt_id;
    let node = c.request.identity.node_id;
    let state = c.env.env.state.clone();

    // The agent asks; the question's wait is the one the owner suspends.
    let asked = questions::ask(
        &state,
        node,
        predecessor,
        questions::Submission::new(Uuid::new_v4(), "Which schema should the migration target?"),
    )
    .await
    .unwrap();
    let id = |k: &str| Uuid::parse_str(asked[k].as_str().unwrap()).unwrap();
    let (decision_id, wait_id) = (id("decision_id"), id("wait_id"));

    let suspend = json!({"params":{"wait_id":wait_id}});
    let (status, directive) = command(&c, "wait.suspend", suspend.clone()).await;
    assert_eq!(status, StatusCode::OK, "{directive}");
    assert_eq!(
        command(&c, "wait.suspend", suspend).await,
        (status, directive.clone())
    );
    let directive: lc::Packet = serde_json::from_value(directive).unwrap();
    let lc::Message::Suspend(intent) = directive.body.message else {
        panic!("expected Suspend");
    };
    assert_eq!(intent.binding.attempt_id, predecessor);

    let mut p = Parked {
        c,
        clock,
        start,
        predecessor,
        decision_id,
        wait_id,
        intent: intent.clone(),
        central: Vec::new(),
    };
    // Checkpoint with an empty frozen input set, reconciled by AQ's ledger.
    let summary = lc::SummaryClaim {
        text: lc::SummaryText::new("parked awaiting the owner's answer").unwrap(),
        context_references: vec![],
        pending_operation_ids: vec![],
    };
    let checkpoint = lc::Checkpoint {
        binding: intent.binding.clone(),
        continuation: intent.continuation.clone(),
        claim: lc::CheckpointClaim::Supplied {
            summary_digest: lc::canonical_digest(&summary).unwrap(),
            summary,
        },
    };
    let receipt = p.packet(lc::Message::Checkpoint(checkpoint.clone())).await;
    assert_eq!(
        receipt.disposition,
        lc::ReceiptDisposition::CheckpointRecorded
    );
    let fence = json!({"fence":{"binding":intent.binding,"continuation":intent.continuation,
        "checkpoint_digest":lc::canonical_digest(&checkpoint).unwrap()},"operation_ids":[]});
    let (status, body) = worker(
        &p.c,
        Request::post("/v1/worker/lifecycle/effects"),
        fence.to_string().into_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let effects: Value = serde_json::from_slice(&body).unwrap();
    let effects: lc::EffectsObservation =
        serde_json::from_value(effects["observation"].clone()).unwrap();
    assert!(matches!(effects, lc::EffectsObservation::Reconciled { .. }));

    // Actual central retention of the parked source and checkpoint.
    p.central = vec![
        retain(&p.c, predecessor, "source", b"parked source bundle").await,
        retain(&p.c, predecessor, "checkpoint", b"parked checkpoint").await,
    ];
    let parking = lc::ParkingReport {
        binding: intent.binding.clone(),
        continuation: intent.continuation.clone(),
        disposition: lc::SuspensionDisposition::RetainedSuspended,
        // The worker's claim; AQ's own stopped receipt is the evidence.
        stop: lc::StopObservation::ReportedStopped {
            observation_id: Uuid::new_v4(),
            guardian_instance_id: p.start.guardian_id,
            writer_set_digest: lc::Digest::of(b"writers"),
            writer_count: 0,
            observed_at_ms: intent.issued_at_ms,
            proof: crate::common::profiled::artifact("stop-proof", b"stopped"),
        },
        local_retained_bytes: 0,
        central_receipts: p.central.clone(),
        effects,
        compute_released: true,
        protected_disk_released: false,
        disk_release_directive: None,
    };
    let receipt = p.packet(lc::Message::Parking(parking)).await;
    assert_eq!(receipt.disposition, lc::ReceiptDisposition::ParkingRecorded);
    p
}

/// Criterion 2 (negative): retained parking alone is a worker claim. Without
/// AQ's recorded stopped-writer proof it frees no slot and drains nothing.
#[tokio::test]
async fn retained_parking_without_stopped_writer_proof_releases_no_compute() {
    let p = Box::pin(parked()).await;
    let release = p.release().await;
    assert_eq!(release.phase, "parked_retained");
    assert!(!release.compute_released, "{release:?}");
    assert!(!release.slot_free, "{release:?}");
    assert!(!release.drain_eligible, "{release:?}");
    assert!(release.task_claim_held);
    let stored: bool =
        sqlx::query_scalar("SELECT released FROM execution_attempt_compute WHERE attempt_id=$1")
            .bind(p.predecessor)
            .fetch_one(p.pool())
            .await
            .unwrap();
    assert!(!stored, "the stored release follows the proof");
    // The open question and the claim stay; nothing is offered for the task.
    assert_eq!(p.question().await["state"], "pending");
    let (status, body) = native_offer::poll(&p.c).await;
    assert_eq!(status, 200, "{body}");
    native_offer::assembled(&p.c).await;
    assert_eq!(p.attempts().await, vec![p.predecessor]);
}

/// Criterion 2 (negative): an actual stop without retained parking keeps the
/// claim holder's compute, as before 0230.
#[tokio::test]
async fn stopped_writer_proof_without_retained_parking_releases_no_compute() {
    let (mut c, first) = native_offer::published().await;
    let (grant, _) = granted(&mut c, &first).await;
    let start = start(&c, &grant).await;
    let predecessor = first.offered.offer.binding.attempt_id;
    let request = native_started::stop_request(&start);
    let (state, a) = (c.env.env.state.clone(), auth(&c).await);
    with_stop_evidence(&c, async {
        stopped::record(&state, &a, &request).await.unwrap();
    })
    .await;
    let (holds, released, reuse): (bool, bool, bool) = sqlx::query_as(
        "SELECT native_attempt_holds_compute(a.attempt_id,a.node_id),c.released,native_compute_reuse_proven(a.attempt_id,a.node_id) \
         FROM execution_attempts a JOIN execution_attempt_compute c USING(attempt_id) WHERE a.attempt_id=$1",
    )
    .bind(predecessor)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!((holds, released, reuse), (true, false, false));
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let capacity = aq_machine_control::management::capacity(&mut conn, c.request.identity.node_id)
        .await
        .unwrap();
    assert_eq!(capacity.machine_used, 1, "not drain eligible");
}

/// Criteria 1-4: real retained parking plus the actual stop releases compute
/// and drain while the question and claim stay; the registered answer makes
/// the outcome ready; the native poll hands the claim to exactly one
/// successor, granted through the routes, which alone receives the
/// continuation; every replay returns the same successor and identity.
#[tokio::test]
async fn retained_parking_hands_the_claim_to_one_native_successor_after_the_answer() {
    Box::pin(verify_retained_parking_handoff(false)).await;
}

#[tokio::test]
async fn pending_owner_question_blocks_a_parked_task_even_when_its_wait_is_ready() {
    Box::pin(verify_retained_parking_handoff(true)).await;
}

async fn verify_retained_parking_handoff(wait_deadline_reached: bool) {
    let mut p = Box::pin(parked()).await;
    p.stop().await;

    // Criterion 2: compute released, slot reusable, drain eligible.
    let release = p.release().await;
    assert!(release.compute_released, "{release:?}");
    assert!(release.slot_free, "{release:?}");
    assert!(release.drain_eligible, "{release:?}");
    let (holds, reuse): (bool, bool) = sqlx::query_as(
        "SELECT native_attempt_holds_compute($1,$2),native_compute_reuse_proven($1,$2)",
    )
    .bind(p.predecessor)
    .bind(p.node())
    .fetch_one(p.pool())
    .await
    .unwrap();
    assert_eq!((holds, reuse), (false, true));

    // The predecessor's original result: suspended, neither success nor failure.
    let source = retain_checkpoint(&p.c, &p.start.binding, &"5".repeat(40)).await;
    let report = ResultReport {
        agent_turns: None,
        provider_limit: None,
        started_head: None,
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        report_id: Uuid::new_v4(),
        identity: p.c.request.identity.clone(),
        binding: p.start.binding.clone(),
        supersedes: None,
        outcome: ProcessOutcome::Failed,
        stop: native_started::stop_request(&p.start).evidence,
        source_receipt_ids: vec![source],
        pending_effect_ids: vec![],
        conclusion: Label::new("Parked awaiting the owner's answer").unwrap(),
    };
    {
        let (state, auth) = (p.state().clone(), auth(&p.c).await);
        with_stop_evidence(&p.c, async {
            results::record(&state, &auth, &report).await.unwrap();
        })
        .await;
    }
    // Retained and quiescent owner facts, as in the handoff tests.
    retained_and_quiescent(&p).await;
    let before = preserved(p.pool(), report.report_id).await;
    assert!(!before["report"].is_null(), "{before}");
    // Any settlement of the parked predecessor's report is a suspended hold.
    assert!(
        before["settlement"].is_null() || before["settlement"][0]["reason"] == "suspended",
        "{before}"
    );

    if wait_deadline_reached {
        // A wait deadline readies the continuation even though the owner has not answered.
        // Advance only the wait reconciler so the worker's observations remain fresh.
        let deadline: i64 =
            sqlx::query_scalar("SELECT deadline_ms FROM agent_waits WHERE wait_id=$1")
                .bind(p.wait_id)
                .fetch_one(p.pool())
                .await
                .unwrap();
        let mut later = p.state().clone();
        later.clock = Arc::new(move || chrono::DateTime::from_timestamp_millis(deadline).unwrap());
        waits::reconcile_due(&later, 64).await.unwrap();
        assert!(p.release().await.outcome_ready);
    }

    let (status, body) = native_offer::poll(&p.c).await;
    assert_eq!(status, 200, "{body}");
    native_offer::assembled(&p.c).await;
    assert_eq!(p.attempts().await, vec![p.predecessor], "pending question");
    assert!(p.holds_task(p.predecessor).await);
    assert_eq!(p.question().await["state"], "pending");
    if wait_deadline_reached {
        verify_question_readiness(&p, p.decision_id).await;
        verify_supervisor_retry_refused(&mut p).await;
    } else {
        let now = p.clock.load(Ordering::SeqCst) as u64;
        let assessed = replacement::assess_task(p.state(), p.task(), now)
            .await
            .unwrap();
        assert!(matches!(assessed, Assessment::Blocked(_)), "{assessed:?}");
    }

    // The registered answer reaches the parked wait, not task mail.
    let operation = Uuid::new_v4();
    let answer = json!({"operation_id":operation,"params":{"operation_id":operation,
        "decision_id":p.decision_id,"expected_revision":"1","answer":"Use the disposable schema"}});
    let (status, answered) = command(&p.c, "question.answer", answer.clone()).await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    let (again, replayed) = command(&p.c, "question.answer", answer).await;
    assert_eq!((again, &replayed["data"]), (status, &answered["data"]));
    let receipt: Value =
        sqlx::query_scalar("SELECT delivery FROM question_decisions WHERE decision_id=$1")
            .bind(p.decision_id)
            .fetch_one(p.pool())
            .await
            .unwrap();
    assert_eq!(receipt, json!({"kind":"wait"}));
    assert!(p.holds_task(p.predecessor).await);
    assert_eq!(p.release().await.outcome_ready, wait_deadline_reached);
    // The wait reconciler's next check, one check interval later. Only the
    // reconciler's clock moves: the synthetic host's 30 s observations of the
    // node stay fresh for the poll below, as a live worker keeps them.
    let mut later = p.state().clone();
    let at = p.clock.load(Ordering::SeqCst) + 61_000;
    later.clock = Arc::new(move || chrono::DateTime::from_timestamp_millis(at).unwrap());
    waits::reconcile_due(&later, 64).await.unwrap();
    let outcomes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM agent_wait_outcomes WHERE wait_id=$1")
            .bind(p.wait_id)
            .fetch_one(p.pool())
            .await
            .unwrap();
    assert_eq!(outcomes, 1);
    let release = p.release().await;
    assert!(release.outcome_ready, "{release:?}");
    assert!(release.task_claim_held, "claim stays until the handoff");
    assert_eq!(release.handoff_attempt_id, None);

    if wait_deadline_reached {
        // A second task asks for signoff on the parked task's recorded result.
        // The parked task's own question has already been answered.
        let decision = seed_checkpoint_question(&p, report.report_id).await;
        let (status, body) = native_offer::poll(&p.c).await;
        assert_eq!(status, 200, "{body}");
        native_offer::assembled(&p.c).await;
        assert_eq!(
            p.attempts().await,
            vec![p.predecessor],
            "pending checkpoint question {decision}"
        );
        assert!(p.holds_task(p.predecessor).await);
        verify_question_readiness(&p, decision).await;
        let project = p.c.env.lineage.project_id;
        let pending_fingerprint =
            aq_machine_control::hold_memo::fingerprint(p.pool(), p.task(), project)
                .await
                .expect("readable hold fingerprint");

        let operation = Uuid::new_v4();
        let answer = json!({"operation_id":operation,"params":{"operation_id":operation,
            "decision_id":decision,"expected_revision":"1","answer":"Proceed with the recorded result"}});
        let (status, body) = command(&p.c, "question.answer", answer.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
        let (replay_status, replay) = command(&p.c, "question.answer", answer).await;
        assert_eq!(
            (replay_status, replay["data"].clone()),
            (status, body["data"].clone())
        );
        // Keep the poll clock fixed. The answer must clear even a memoized hold.
        let answered_fingerprint =
            aq_machine_control::hold_memo::fingerprint(p.pool(), p.task(), project)
                .await
                .expect("readable hold fingerprint");
        assert_ne!(pending_fingerprint, answered_fingerprint);
    }

    // Criterion 1: the next native poll hands the claim to one successor.
    let (status, body) = offered(&p.c).await;
    assert_eq!(status, 200, "{body}");
    let successor = sole_offer(&body);
    let next = successor.offered.offer.binding.attempt_id;
    assert_ne!(next, p.predecessor);
    assert_eq!(successor.offered.offer.manifest.bindings.task_id, p.task());
    assert!(!p.holds_task(p.predecessor).await);
    assert!(p.holds_task(next).await);
    assert_eq!(p.release().await.handoff_attempt_id, Some(next));
    // A fresh poll redelivers the same single successor.
    p.c.request.operation_id = Uuid::new_v4();
    let (status, again) = offered(&p.c).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(
        sole_offer(&again).offered.offer.binding,
        successor.offered.offer.binding
    );
    let mut attempts = vec![p.predecessor, next];
    attempts.sort();
    assert_eq!(p.attempts().await, attempts);

    let (grant, _) = granted(&mut p.c, &successor).await;
    assert_eq!(grant.original.grant.binding.attempt_id, next);
    let answer = questions::show(p.state(), p.node(), next, p.decision_id)
        .await
        .unwrap();
    assert_eq!(answer["answer"], "Use the disposable schema");
    let discovery = continuation_lookup(&successor);
    let mut foreign = discovery.clone();
    foreign.successor.task_id = Uuid::new_v4();
    assert_eq!(lookup(&p.c, &foreign).await.0, StatusCode::CONFLICT);
    let (status, body) = lookup(&p.c, &discovery).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let found: ContinuationIdentity = serde_json::from_slice(&body).unwrap();
    assert_eq!(found.continuation_id, Some(p.continuation()));
    assert_eq!(lookup(&p.c, &discovery).await, (status, body));
    assert!(
        successor_directives(&p.c, next)
            .await
            .continuation
            .is_none()
    );
    acknowledgment::before_attachment(&p.c, &successor, p.continuation()).await;
    let request = ContinuationRequest {
        continuation_id: found.continuation_id.unwrap(),
        successor: discovery.successor,
        fresh_offer_digest: discovery.fresh_offer_digest,
    };
    let attach = || async {
        worker(
            &p.c,
            Request::post("/v1/worker/lifecycle/continuation"),
            serde_json::to_vec(&request).unwrap(),
        )
        .await
    };
    let (status, body) = attach().await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let packet: lc::Packet = serde_json::from_slice(&body).unwrap();
    let lc::Message::Continuation(attachment) = &packet.body.message else {
        panic!("expected Continuation");
    };
    assert_eq!(attachment.continuation, p.intent.continuation);
    assert_eq!(attachment.predecessor, p.intent.binding);
    assert_eq!(attachment.successor.attempt_id, next);
    assert_eq!(attachment.admission_id, grant.original.grant.grant_id);
    assert_eq!(attachment.retained, p.central);
    assert_eq!(
        successor_directives(&p.c, next).await.continuation,
        Some(packet.clone())
    );
    // Criterion 3: the replayed attachment is byte-identical.
    let (status, replay) = attach().await;
    assert_eq!((status, replay), (StatusCode::OK, body));
    // Only that successor: no other attempt can take the continuation.
    let other = sqlx::query(
        "UPDATE hibernation_suspensions SET handoff_attempt_id=$2 WHERE continuation_id=$1",
    )
    .bind(p.continuation())
    .bind(p.predecessor)
    .execute(p.pool())
    .await;
    assert!(other.is_err(), "the handoff successor is immutable");
    let elsewhere = hibernation::attach_continuation(
        p.state(),
        p.continuation(),
        p.node(),
        p.predecessor,
        attachment.fresh_offer_digest.clone(),
        attachment.remaining.clone(),
    )
    .await;
    assert!(elsewhere.is_err());

    // Exactly one successor; the answer, the result and approvals unchanged.
    assert_eq!(p.attempts().await, attempts);
    let holders: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM execution_attempts WHERE task_id=$1 AND holds_task",
    )
    .bind(p.task())
    .fetch_one(p.pool())
    .await
    .unwrap();
    assert_eq!(holders, 1);
    let shown = p.question().await;
    assert_eq!(shown["state"], "answered");
    assert_eq!(shown["answer"], "Use the disposable schema");
    assert_eq!(preserved(p.pool(), report.report_id).await, before);

    // The bound successor worker reads AQ's agent acknowledgment receipt and
    // sends the exact BootstrapAck.
    acknowledgment::verify(&p, &successor, attachment).await;
}

async fn verify_question_readiness(p: &Parked, decision: Uuid) {
    let readiness = super::holds::work(&p.c, p.task()).await;
    assert_eq!(readiness["state"], "held", "{readiness}");
    let reasons = readiness["reasons"].as_array().unwrap();
    assert!(
        reasons.iter().any(|reason| {
            reason["code"] == "owner_question_pending" && reason["decision_id"] == json!(decision)
        }),
        "{readiness}"
    );
    assert!(
        reasons
            .iter()
            .all(|reason| reason["code"] != "replacement_facts_ready"),
        "{readiness}"
    );
}

/// Seed a retained checkpoint question from a separate, ended asking task.
async fn seed_checkpoint_question(p: &Parked, report: Uuid) -> Uuid {
    sqlx::query_scalar(
        "WITH asking AS (
            INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state)
            VALUES(gen_random_uuid(),$1,$2,gen_random_uuid(),gen_random_uuid(),false,'{}')
            RETURNING attempt_id,task_id,session_id
         ), question AS (
            INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,project_id,
                workspace_id,task_id,session,attempt_generation,question,question_digest,
                subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms)
            SELECT gen_random_uuid(),a.attempt_id,gen_random_uuid(),q.node_id,q.project_id,
                q.workspace_id,a.task_id,q.session,q.attempt_generation,q.question,q.question_digest,
                q.subject_revision,1,'pending',q.expires_at_ms,gen_random_uuid(),q.created_at_ms
            FROM asking a CROSS JOIN question_decisions q WHERE q.decision_id=$3
            RETURNING decision_id,attempt_id,node_id,project_id,workspace_id,task_id
         ), mailbox_binding AS (
            INSERT INTO agent_launch_bindings(attempt_id,node_id,binding,profile,context,revoked)
            SELECT q.attempt_id,q.node_id,jsonb_build_object('attempt_id',q.attempt_id,
                'task_id',q.task_id,'project_id',q.project_id,'workspace_id',q.workspace_id,
                'session_id',a.session_id,'generation',1),'{}','{}',true
            FROM question q JOIN asking a USING(attempt_id)
         )
         INSERT INTO question_checkpoints(decision_id,report_id,report_revision,signoff)
         SELECT q.decision_id,r.report_id,r.report_revision,'explicit'
         FROM question q CROSS JOIN result_revision_pins r WHERE r.report_id=$4
         RETURNING decision_id",
    )
    .bind(p.c.second_task)
    .bind(p.node())
    .bind(p.decision_id)
    .bind(report)
    .fetch_one(p.pool())
    .await
    .unwrap()
}

async fn verify_supervisor_retry_refused(p: &mut Parked) {
    super::holds::owner_actions(&mut p.c).await;
    let token = crate::common::supervisor::supervisor_token(p.state(), p.pool(), None).await;
    let state = p.state().clone();
    let app = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state),
    );
    for fresh in [false, true] {
        let body = json!({"operation_id":Uuid::new_v4(),"reason":"Retry the parked task",
            "params":{"project_id":p.c.env.lineage.project_id,"task_id":p.task(),
                "expected_version":"1","fresh":fresh}});
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/commands/task.retry")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["code"], "owner_question_pending", "{body}");
        assert_eq!(
            body["message"], "Answer the pending owner question before retrying this task.",
            "{body}"
        );
    }
    assert!(p.holds_task(p.predecessor).await);
}

/// The original result, its settlement and every approval/delivery decision.
async fn preserved(pool: &sqlx::PgPool, report: Uuid) -> Value {
    sqlx::query_scalar::<_, Value>(
        "SELECT jsonb_build_object(\
          'report',(SELECT to_jsonb(r) FROM profiled_result_reports r WHERE report_id=$1),\
          'settlement',(SELECT jsonb_agg(to_jsonb(s) ORDER BY s.report_id) FROM profiled_auto_settlements s WHERE report_id=$1),\
          'facts',(SELECT jsonb_agg(to_jsonb(f) ORDER BY f.report_id) FROM delivery_result_facts f WHERE report_id=$1),\
          'approvals',(SELECT jsonb_agg(to_jsonb(d) ORDER BY d.decision_id) FROM human_decision_requests d),\
          'decisions',(SELECT jsonb_agg(to_jsonb(d) ORDER BY d.result_id) FROM delivery_decisions d))",
    )
    .bind(report)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn retained_and_quiescent(p: &Parked) {
    let mut tx = p.pool().begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let hot: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(p.predecessor)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    let mut hot: HotState = serde_json::from_value(hot).unwrap();
    let artifact = |id: &str| crate::common::profiled::artifact(id, id.as_bytes());
    hot.retention = Retention::Retained {
        receipt: artifact("synthetic-retained"),
    };
    hot.effects = Effects::Quiescent {
        receipt: artifact("synthetic-effects"),
    };
    sqlx::query("UPDATE profiled_authority_hot SET state=$2 WHERE attempt_id=$1")
        .bind(p.predecessor)
        .bind(json!(hot))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn technical_handoff_resolves_the_wait_of_an_offered_task() {
    use aq_server::{build_admin_router, stall::followthrough};
    use aq_task_comments::{Author, Thread};
    use sha2::{Digest, Sha256};

    // The ordinary native poll offers this task with an empty prerequisite
    // set. It registers an actual wait after the launch is started.
    let (mut c, offer) = native_offer::published().await;
    let (grant, clock) = granted(&mut c, &offer).await;
    start(&c, &grant).await;
    let state = &c.env.env.state;
    let pool = &c.env.env.pool;
    let project = c.env.lineage.project_id;
    let task = c.env.lineage.task_id;
    let partner = c.second_task;
    let node = c.request.identity.node_id;
    let attempt = offer.offered.offer.binding.attempt_id;
    crate::common::supervisor::supervisor_token(state, pool, Some(project)).await;

    let comment = Uuid::new_v4();
    let evidence = r#"{"fixture_version":1,"slots":[]}"#;
    let digest = hex::encode(Sha256::digest(evidence.as_bytes()));
    let text = format!(
        "AQ technical handoff v1\n{}",
        json!({
            "transfer":{"kind":"from_partner","partner":{"project_id":project,"task_id":partner}},
            "comment_id":comment,"revision":1,
        })
    );
    let submission = questions::Submission::new(Uuid::new_v4(), &text);
    let asked = questions::ask(state, node, attempt, submission)
        .await
        .unwrap();
    assert_eq!(
        questions::ask(state, node, attempt, submission)
            .await
            .unwrap(),
        asked
    );
    let decision: Uuid = serde_json::from_value(asked["decision_id"].clone()).unwrap();
    let wait: Uuid = serde_json::from_value(asked["wait_id"].clone()).unwrap();
    let admin = build_admin_router(state.clone());
    followthrough::sweep(state, &admin).await.unwrap();
    let pending = questions::show(state, node, attempt, decision)
        .await
        .unwrap();
    assert_eq!(pending["state"], "pending");

    let publication = format!(
        "AQ technical evidence v1\n{}",
        json!({
            "recipient":{"project_id":project,"task_id":task},"evidence":evidence,"sha256":digest,
        })
    );
    aq_task_comments::add(
        pool,
        comment,
        Thread {
            project_id: project,
            task_id: partner,
        },
        &Author::Owner {
            user_id: c.env.actor,
        },
        &publication,
        (state.clock)(),
    )
    .await
    .unwrap();
    followthrough::sweep(state, &admin).await.unwrap();
    let answer = questions::show(state, node, attempt, decision)
        .await
        .unwrap();
    assert_eq!(answer["state"], "answered");
    let receipt = &answer["technical_handoff"];
    assert_eq!(receipt["task_id"], json!(task));
    assert_eq!(receipt["source_comment_id"], json!(comment));
    assert_eq!(receipt["sha256"], digest);

    let due: i64 = sqlx::query_scalar("SELECT next_due_ms FROM agent_waits WHERE wait_id=$1")
        .bind(wait)
        .fetch_one(pool)
        .await
        .unwrap();
    clock.fetch_max(due, Ordering::SeqCst);
    waits::reconcile_due(state, 64).await.unwrap();
    let outcome: String =
        sqlx::query_scalar("SELECT kind FROM agent_wait_outcomes WHERE wait_id=$1")
            .bind(wait)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(outcome, "satisfied");
    println!("Offered task {task} resumed wait {wait} with receipt {receipt}");
}
