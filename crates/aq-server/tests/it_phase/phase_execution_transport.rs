//! Production Prepare transport over actual owners; Graph/Git/private inputs are
//! synthetic in these fixtures. The cross-process physical probe is separate.
use crate::common_phase_terminal as terminal;
use aq_admission::preparation_v2::{self as wire, Document};
use aq_server::profiled_execution::{phase_execution::transport, policies};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use std::sync::{Arc, atomic::Ordering};
use tower::ServiceExt;
use uuid::Uuid;
const PATH: &str = "/v1/worker/profiled-v2/prepare";
fn request(f: &terminal::Prepared, nonce: Uuid) -> Request<Body> {
    prepare_request(&f.c.env.env.credential, &f.prepared, nonce)
}
fn prepare_request(credential: &str, q: &wire::PrepareRequest, nonce: Uuid) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(PATH)
        .header("authorization", format!("Bearer {credential}"))
        .header("content-type", "application/json")
        .header("aq-delivery-nonce", nonce.to_string())
        .body(Body::from(
            serde_json::to_vec(&Document::Prepare(Box::new(q.clone()))).unwrap(),
        ))
        .unwrap()
}
async fn call(app: &Router, q: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = app.clone().oneshot(q).await.unwrap();
    let status = response.status();
    if status != StatusCode::NOT_FOUND {
        assert_eq!(response.headers()["cache-control"], "no-store")
    };
    let bytes = to_bytes(response.into_body(), wire::MAX_BYTES)
        .await
        .unwrap();
    (status, bytes.to_vec())
}
async fn unissued(f: &terminal::Prepared) {
    let (grants,installs):(i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM profiled_phase_execution_grants),(SELECT count(*) FROM admission_material_receipts)").fetch_one(&f.c.env.env.pool).await.unwrap();
    assert_eq!((grants, installs), (0, 0));
}

#[tokio::test]
async fn phase_prepare_uses_scoped_inspection_while_bulk_source_capacity_is_occupied() {
    let f = Box::pin(terminal::prepared_terminal_over_http()).await;
    let state = &f.c.env.env.state;
    let app = aq_server::build_worker_router(state.clone());
    let _bulk = aq_server::test_support::hold_source_bulk(state);
    unissued(&f).await;

    let nonces = [Uuid::new_v4(), Uuid::new_v4()];
    let replies = [
        call(&app, request(&f, nonces[0])).await,
        call(&app, request(&f, nonces[1])).await,
    ];
    let statuses = [replies[0].0, replies[1].0];
    if statuses == [StatusCode::SERVICE_UNAVAILABLE; 2] {
        unissued(&f).await;
    }
    assert_eq!(statuses, [StatusCode::OK; 2]);
    for ((_, body), nonce) in replies.into_iter().zip(nonces) {
        let Document::ExecutionDelivery(delivery) = wire::decode(&body).unwrap() else {
            panic!("expected a grant for the original preparation");
        };
        delivery
            .validate_for(&f.prepared, &f.a, &f.q, &f.p, nonce)
            .unwrap();
    }
}

#[tokio::test]
async fn phase_prepare_reports_source_failure_and_recovers_the_exact_operation() {
    let f = Box::pin(terminal::prepared_terminal_over_http()).await;
    let state = &f.c.env.env.state;
    let app = aq_server::build_worker_router(state.clone());
    let attempt = f.prepared.original.binding.attempt_id;
    let project = f.c.env.lineage.project_id;
    let args = json!({"attempt_id":attempt});
    let pool = &f.c.env.env.pool;
    let supervisor = crate::common::supervisor::supervisor_token(state, pool, Some(project)).await;
    #[cfg(feature = "supervisor_full_access")]
    let machine = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state.clone()),
    );
    #[cfg(not(feature = "supervisor_full_access"))]
    let machine = app.clone();

    f.c.mode.store(17, Ordering::SeqCst);
    for _ in 0..2 {
        let (status, body) = call(&app, request(&f, Uuid::new_v4())).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!String::from_utf8_lossy(&body).contains("private peer reply detail"));
    }
    unissued(&f).await;
    let (status, view) =
        crate::common::supervisor::supervised(&machine, &supervisor, "attempt.show", args.clone())
            .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["status"], "preparing");
    assert_eq!(
        view["last_phase_prepare_failure"]["stage"],
        "source_retention"
    );
    assert_eq!(
        view["last_phase_prepare_failure"]["cause"],
        "inspection_unavailable"
    );
    assert!(!view.to_string().contains("private peer reply detail"));

    // A new temporary failure on the first read needs no external reset. The
    // same HTTP operation retries the scoped read and brings back the grant.
    f.c.mode.store(18, Ordering::SeqCst);
    let nonces = [Uuid::new_v4(), Uuid::new_v4()];
    let (first, concurrent) = tokio::join!(
        call(&app, request(&f, nonces[0])),
        call(&app, request(&f, nonces[1])),
    );
    let mut issued = None;
    for ((status, body), nonce) in [first, concurrent].into_iter().zip(nonces) {
        if status == StatusCode::SERVICE_UNAVAILABLE {
            continue;
        }
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let Document::ExecutionDelivery(reply) = wire::decode(&body).unwrap() else {
            panic!("expected an execution delivery");
        };
        reply
            .validate_for(&f.prepared, &f.a, &f.q, &f.p, nonce)
            .unwrap();
        let digest = reply.receipt.digest().unwrap();
        assert_eq!(issued.get_or_insert(digest.clone()), &digest);
    }
    let nonce = Uuid::new_v4();
    let (status, body) = call(&app, request(&f, nonce)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let Document::ExecutionDelivery(reply) = wire::decode(&body).unwrap() else {
        panic!("expected replay of the recovered execution delivery");
    };
    reply
        .validate_for(&f.prepared, &f.a, &f.q, &f.p, nonce)
        .unwrap();
    assert_eq!(Some(reply.receipt.digest().unwrap()), issued);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM profiled_phase_execution_grants")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    let (status, recovered) =
        crate::common::supervisor::supervised(&machine, &supervisor, "attempt.show", args).await;
    assert_eq!(status, StatusCode::OK, "{recovered}");
    assert_eq!(recovered["status"], "granted");
    assert_eq!(
        recovered["last_phase_prepare_failure"],
        view["last_phase_prepare_failure"]
    );
}

#[tokio::test]
async fn phase_prepare_cannot_recover_revoked_authority_and_keeps_the_old_acceptance() {
    let f = Box::pin(terminal::prepared_terminal_over_http()).await;
    let state = &f.c.env.env.state;
    let app = aq_server::build_worker_router(state.clone());
    let attempt = f.prepared.original.binding.attempt_id;
    let snapshot = || async {
        sqlx::query_scalar::<_, Value>(
            "SELECT to_jsonb(v) FROM profiled_v2_accepts v WHERE attempt_id=$1",
        )
        .bind(attempt)
        .fetch_one(&f.c.env.env.pool)
        .await
        .unwrap()
    };
    let before = snapshot().await;
    f.c.mode.store(17, Ordering::SeqCst);
    assert_eq!(
        call(&app, request(&f, Uuid::new_v4())).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let (status, receipt) = crate::common::native_cancellation::cancel(
        state,
        attempt,
        Uuid::new_v4(),
        "cancel the accepted attempt",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["disposition"], "never_granted");
    f.c.mode.store(0, Ordering::SeqCst);
    assert!(
        call(&app, request(&f, Uuid::new_v4()))
            .await
            .0
            .is_client_error()
    );
    unissued(&f).await;
    assert_eq!(snapshot().await, before);

    let (status, body) = crate::common::native_offer::poll_offered(&f.c).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut page = decode_poll(&body);
    assert_eq!(page.len(), 1);
    let successor = page.remove(0);
    assert_eq!(
        successor.offered.lifecycle_binding.task_id,
        f.c.env.lineage.task_id
    );
    assert!(
        successor.offered.offer.binding.assignment_generation
            > f.prepared.original.binding.assignment_generation
    );
    let q = Box::pin(terminal::prepare_offer_over_http(&f.c, &successor)).await;
    let (status, body) = call(
        &app,
        prepare_request(&f.c.env.env.credential, &q, Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(snapshot().await, before);
}

fn decode_poll(body: &Value) -> Vec<aq_admission::startup::NativeOffer> {
    use aq_admission::control::{ControlReply, decode_reply};
    let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(body).unwrap()).unwrap() else {
        panic!("expected a native poll reply");
    };
    page.offers
}

#[tokio::test]
async fn phase_prepare_failure_keeps_a_sibling_task_eligible_for_execution() {
    // Native control deliberately redacts internal errors on the wire. Retain
    // the server's warning diagnostics when this regression fails in CI.
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_test_writer()
        .finish();
    let _diagnostics = tracing::subscriber::set_default(subscriber);
    let f = Box::pin(terminal::prepared_terminal_over_http()).await;
    let state = &f.c.env.env.state;
    let pool = &f.c.env.env.pool;
    let node = f.c.env.env.node;
    let app = aq_server::build_worker_router(state.clone());
    f.c.mode.store(17, Ordering::SeqCst);
    assert_eq!(
        call(&app, request(&f, Uuid::new_v4())).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    f.c.mode.store(7, Ordering::SeqCst);

    sqlx::query("UPDATE worker_settings SET max_agents=2 WHERE kind='node' AND id=$1")
        .bind(node.to_string())
        .execute(pool)
        .await
        .unwrap();
    let registered: Value = sqlx::query_scalar(
        "SELECT state#>'{native,request}' FROM execution_nodes WHERE node_id=$1",
    )
    .bind(node)
    .fetch_one(pool)
    .await
    .unwrap();
    let mut registration: aq_admission::transport::Register =
        serde_json::from_value(registered).unwrap();
    registration.operation_id = Uuid::new_v4();
    aq_server::profiled_execution::registration::register_slots(
        state,
        &terminal::auth(&f).await,
        &registration,
        Some(2),
    )
    .await
    .unwrap();

    let poll = || async {
        let mut poll = f.c.request.clone();
        poll.operation_id = Uuid::new_v4();
        let request = Request::post("/v1/worker/profiled/poll")
            .header(
                "authorization",
                format!("Bearer {}", f.c.env.env.credential),
            )
            .header("content-type", "application/json")
            .header(aq_admission::node_slots::SLOT_HEADER, "2")
            .body(Body::from(serde_json::to_vec(&poll).unwrap()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 262144).await.unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        decode_poll(&serde_json::from_slice(&bytes).unwrap())
    };
    let sibling = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if let Some(offer) = poll().await.into_iter().next() {
                return offer;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("slot 2 received no offer");
    assert_eq!(sibling.offered.lifecycle_binding.task_id, f.c.second_task);
    let q = Box::pin(terminal::prepare_offer_over_http(&f.c, &sibling)).await;
    let (status, body) = call(
        &app,
        prepare_request(&f.c.env.env.credential, &q, Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let grants: Vec<Uuid> =
        sqlx::query_scalar("SELECT attempt_id FROM profiled_phase_execution_grants")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(grants, [q.original.binding.attempt_id]);
    let first: (bool, String) = sqlx::query_as("SELECT a.holds_task,h.state->>'status' FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) WHERE a.attempt_id=$1")
        .bind(f.prepared.original.binding.attempt_id).fetch_one(pool).await.unwrap();
    assert_eq!(first, (true, "preparing".into()));

    // Issuing the sibling's grant must leave the original preparation retryable.
    // Its source inspection is available again, so the exact request can recover.
    let (status, body) = call(&app, request(&f, Uuid::new_v4())).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let grants: Vec<Uuid> = sqlx::query_scalar(
        "SELECT attempt_id FROM profiled_phase_execution_grants ORDER BY attempt_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut expected = vec![
        f.prepared.original.binding.attempt_id,
        q.original.binding.attempt_id,
    ];
    expected.sort();
    assert_eq!(grants, expected);
}
#[tokio::test]
async fn actual_production_prepare_issues_once_and_replay_keeps_independent_execution_deadline() {
    let f = Box::pin(terminal::prepared_terminal()).await;
    let state = f.c.env.env.state.clone();
    let app = transport::routes(state.clone()).with_state(state);
    let nonce = Uuid::new_v4();
    let (status, bytes) = call(&app, request(&f, nonce)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let Document::ExecutionDelivery(first) = wire::decode(&bytes).unwrap() else {
        panic!("expected actual phase execution delivery")
    };
    first
        .validate_for(&f.prepared, &f.a, &f.q, &f.p, nonce)
        .unwrap();
    let second_nonce = Uuid::new_v4();
    let (status, bytes) = call(&app, request(&f, second_nonce)).await;
    assert_eq!(status, StatusCode::OK);
    let Document::ExecutionDelivery(second) = wire::decode(&bytes).unwrap() else {
        panic!("expected retained phase receipt")
    };
    second
        .validate_for(&f.prepared, &f.a, &f.q, &f.p, second_nonce)
        .unwrap();
    assert_eq!(
        first.receipt.digest().unwrap(),
        second.receipt.digest().unwrap()
    );
    assert_eq!(
        first.receipt.grant.expires_at_ms,
        second.receipt.grant.expires_at_ms
    );
    assert_eq!(
        first.receipt.execution_deadline_ms,
        second.receipt.execution_deadline_ms
    );
    let counts:(i64,i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM profiled_phase_execution_grants),(SELECT count(*) FROM profiled_phase_terminal_capacity),(SELECT count(*) FROM profiled_execution_receipts WHERE kind='prepare')").fetch_one(&f.c.env.env.pool).await.unwrap();
    assert_eq!(counts, (1, 1, 0));
}
#[tokio::test]
async fn auth_exact_nonce_type_negotiation_and_body_bounds_refuse_before_issuance() {
    let f = Box::pin(terminal::prepared_terminal()).await;
    let state = f.c.env.env.state.clone();
    let app = transport::routes(state.clone()).with_state(state);
    let mut missing = request(&f, Uuid::new_v4());
    missing.headers_mut().remove("authorization");
    assert_eq!(call(&app, missing).await.0, StatusCode::UNAUTHORIZED);
    for value in ["invalid", "00000000-0000-0000-0000-000000000000"] {
        let mut q = request(&f, Uuid::new_v4());
        q.headers_mut()
            .insert("aq-delivery-nonce", value.parse().unwrap());
        assert_eq!(call(&app, q).await.0, StatusCode::BAD_REQUEST);
    }
    let mut duplicate = request(&f, Uuid::new_v4());
    duplicate.headers_mut().append(
        "aq-delivery-nonce",
        Uuid::new_v4().to_string().parse().unwrap(),
    );
    assert_eq!(call(&app, duplicate).await.0, StatusCode::BAD_REQUEST);
    let mut wrong = request(&f, Uuid::new_v4());
    wrong
        .headers_mut()
        .insert("content-type", "text/plain".parse().unwrap());
    assert_eq!(call(&app, wrong).await.0, StatusCode::BAD_REQUEST);
    let mut unsupported = f.prepared.clone();
    unsupported.negotiation.features.clear();
    let mut q = request(&f, Uuid::new_v4());
    *q.body_mut() =
        Body::from(serde_json::to_vec(&Document::Prepare(Box::new(unsupported))).unwrap());
    assert_eq!(call(&app, q).await.0, StatusCode::BAD_REQUEST);
    let mut huge = request(&f, Uuid::new_v4());
    *huge.body_mut() = Body::from(vec![b' '; wire::MAX_BYTES + 1]);
    assert_eq!(call(&app, huge).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    unissued(&f).await;
}
#[tokio::test]
async fn absent_qualified_cleanup_keeps_transport_inactive_without_legacy_fallback() {
    let mut f = Box::pin(terminal::prepared_terminal()).await;
    let mut config = (*f.c.env.env.state.config).clone();
    let mut p = (**config.profiled_execution.as_ref().unwrap()).clone();
    p.revision += 1;
    p.definition_bodies.retain(|d| {
        !d.artifact()
            .id
            .as_str()
            .starts_with("aq.phase-terminal-qualification/")
    });
    config.profiled_execution = Some(Arc::new(p));
    f.c.env.env.state.config = Arc::new(config);
    policies::install(&f.c.env.env.state).await.unwrap();
    let state = f.c.env.env.state.clone();
    let app = transport::routes(state.clone()).with_state(state);
    assert_eq!(
        call(&app, request(&f, Uuid::new_v4())).await.0,
        StatusCode::NOT_FOUND
    );
    unissued(&f).await;
}
#[tokio::test]
async fn genuine_old_schema_cannot_issue_production_grant_without_reserved_cleanup_capacity() {
    let f =
        aq_server::test_support::with_state32_store(Box::pin(terminal::prepared_terminal())).await;
    let state = f.c.env.env.state.clone();
    let app = transport::routes(state.clone()).with_state(state);
    assert_eq!(
        call(&app, request(&f, Uuid::new_v4())).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    unissued(&f).await;
}
