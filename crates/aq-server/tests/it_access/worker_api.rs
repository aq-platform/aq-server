use std::sync::{Arc, Mutex};

use aq_protocol::{ApiError, CompatibilityError, EnrollResponse, HeartbeatResponse, ProbeResponse};
use aq_server::config::Config;
use aq_server::identity::verifier_from_config;
use aq_server::store::Store;
use aq_server::test_support::TestDb;
use aq_server::tokens::verifier;
use aq_server::{AppState, Clock, build_admin_router, build_worker_router};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Duration, TimeZone, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

struct Harness {
    worker: Router,
    admin: Router,
    store: Store,
    now: Arc<Mutex<DateTime<Utc>>>,
    _db: TestDb,
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
}

fn config() -> Config {
    toml::from_str(
        r#"
format_version = 1
environment = "development"
[server]
admin_bind = "127.0.0.1:0"
worker_bind = "127.0.0.1:0"
public_origin = "http://127.0.0.1:8080"
[auth]
mode = "dev"
dev_email = "owner@localhost"
[bootstrap]
owner_email = "owner@localhost"
enabled = true
"#,
    )
    .unwrap()
}

async fn harness() -> Harness {
    let db = TestDb::create().await;
    let store = db.store().await;
    let config = config();
    let now = Arc::new(Mutex::new(t0()));
    let n = now.clone();
    let clock: Clock = Arc::new(move || *n.lock().unwrap());
    let state = AppState {
        internal_work: Default::default(),
        agent_access: None,
        source_retention: None,
        identity: verifier_from_config(&config.auth, reqwest::Client::new()),
        config: Arc::new(config),
        store: store.clone(),
        clock,
    };
    Harness {
        worker: build_worker_router(state.clone()),
        admin: build_admin_router(state),
        store,
        now,
        _db: db,
    }
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    // The CSRF header lets requests to the admin router past the guard, so
    // 404 assertions prove the route is absent.
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header("x-aq-request", "1");
    if let Some(t) = bearer {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    let req = match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn new_code(h: &Harness) -> String {
    let owner = h
        .store
        .bootstrap_owner("owner@localhost", "iss", "sub", t0())
        .await
        .unwrap();
    let owner_id = match owner {
        Some(u) => u.id,
        None => h.store.list_users().await.unwrap()[0].id,
    };
    let code = aq_server::tokens::new_enrollment_code();
    let now = *h.now.lock().unwrap();
    h.store
        .create_enrollment(
            &verifier(&code),
            owner_id,
            now,
            now + Duration::seconds(600),
        )
        .await
        .unwrap();
    code
}

fn enroll_body(code: &str) -> Value {
    json!({"code": code, "name": "box", "worker_version": "0.1.0", "protocol_version": 1})
}

async fn enroll(h: &Harness) -> EnrollResponse {
    let code = new_code(h).await;
    let (s, v) = send(
        &h.worker,
        "POST",
        "/v1/worker/enroll",
        None,
        Some(enroll_body(&code)),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

fn hb() -> Value {
    json!({"worker_version": "0.1.0", "protocol_version": 1})
}

#[tokio::test]
async fn enroll_with_valid_code_returns_credential() {
    let h = harness().await;
    let r = enroll(&h).await;
    assert!(r.credential.starts_with("aqn_"));
    assert_eq!(r.heartbeat_interval_secs, 15);
    let nodes = h.store.list_nodes().await.unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].id, r.node_id);
    assert_eq!(nodes[0].name, "box");
    // Only the verifier is stored: the credential authenticates.
    let found = h
        .store
        .find_node_by_credential(&verifier(&r.credential))
        .await
        .unwrap();
    assert_eq!(found.unwrap().id, r.node_id);
}

#[tokio::test]
async fn reused_code_fails() {
    let h = harness().await;
    let code = new_code(&h).await;
    let (s, _) = send(
        &h.worker,
        "POST",
        "/v1/worker/enroll",
        None,
        Some(enroll_body(&code)),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = send(
        &h.worker,
        "POST",
        "/v1/worker/enroll",
        None,
        Some(enroll_body(&code)),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"], "enrollment_invalid");
}

#[tokio::test]
async fn expired_code_fails() {
    let h = harness().await;
    let code = new_code(&h).await;
    *h.now.lock().unwrap() = t0() + Duration::seconds(601);
    let (s, v) = send(
        &h.worker,
        "POST",
        "/v1/worker/enroll",
        None,
        Some(enroll_body(&code)),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"], "enrollment_invalid");
}

#[tokio::test]
async fn unknown_code_gives_same_response_as_used() {
    let h = harness().await;
    let code = new_code(&h).await;
    send(
        &h.worker,
        "POST",
        "/v1/worker/enroll",
        None,
        Some(enroll_body(&code)),
    )
    .await;
    let (_, used) = send(
        &h.worker,
        "POST",
        "/v1/worker/enroll",
        None,
        Some(enroll_body(&code)),
    )
    .await;
    let (_, unknown) = send(
        &h.worker,
        "POST",
        "/v1/worker/enroll",
        None,
        Some(enroll_body("aqe_nope")),
    )
    .await;
    assert_eq!(used, unknown);
}

#[tokio::test]
async fn enroll_validates_input() {
    let h = harness().await;
    let code = new_code(&h).await;
    for body in [
        json!({"code": code, "name": "   ", "worker_version": "1", "protocol_version": 1}),
        json!({"code": code, "name": "x".repeat(65), "worker_version": "1", "protocol_version": 1}),
        json!({"code": code, "name": "ok", "worker_version": "", "protocol_version": 1}),
        json!({"code": code, "name": "ok", "worker_version": "v".repeat(65), "protocol_version": 1}),
        json!({"nope": 1}),
    ] {
        let (s, v) = send(&h.worker, "POST", "/v1/worker/enroll", None, Some(body)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(v["error"], "bad_request");
    }
    // The code was never consumed by the rejected requests.
    let (s, _) = send(
        &h.worker,
        "POST",
        "/v1/worker/enroll",
        None,
        Some(enroll_body(&code)),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn heartbeat_updates_last_seen() {
    let h = harness().await;
    let r = enroll(&h).await;
    *h.now.lock().unwrap() = t0() + Duration::seconds(30);
    let (s, v) = send(
        &h.worker,
        "POST",
        "/v1/worker/heartbeat",
        Some(&r.credential),
        Some(hb()),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let resp: HeartbeatResponse = serde_json::from_value(v).unwrap();
    assert_eq!(resp.heartbeat_interval_secs, 15);
    assert_eq!(resp.server_version, env!("CARGO_PKG_VERSION"));
    let n = &h.store.list_nodes().await.unwrap()[0];
    assert_eq!(n.last_seen_at, Some(t0() + Duration::seconds(30)));
}

#[tokio::test]
async fn revoked_credential_rejected_with_reason() {
    let h = harness().await;
    let r = enroll(&h).await;
    h.store.revoke_node(r.node_id, t0()).await.unwrap();
    *h.now.lock().unwrap() = t0() + Duration::seconds(30);
    let (s, v) = send(
        &h.worker,
        "POST",
        "/v1/worker/heartbeat",
        Some(&r.credential),
        Some(hb()),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"], "credential_revoked");
    // A revoked node must not update last_seen_at.
    assert_eq!(h.store.list_nodes().await.unwrap()[0].last_seen_at, None);
    let (s, v) = send(
        &h.worker,
        "POST",
        "/v1/worker/probe",
        Some(&r.credential),
        Some(json!({"nonce": "a"})),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"], "credential_revoked");
}

#[tokio::test]
async fn unknown_credential_rejected() {
    let h = harness().await;
    for auth in [Some("aqn_unknown"), Some("nope"), None] {
        let (s, v) = send(&h.worker, "POST", "/v1/worker/heartbeat", auth, Some(hb())).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert_eq!(v["error"], "invalid_credential");
    }
    // Wrong scheme.
    let req = Request::post("/v1/worker/heartbeat")
        .header("authorization", "Basic aqn_x")
        .header("content-type", "application/json")
        .body(Body::from(hb().to_string()))
        .unwrap();
    let resp = h.worker.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn unsupported_protocol_gets_426_diagnostic() {
    let h = harness().await;
    let code = new_code(&h).await;
    let body =
        json!({"code": code, "name": "box", "worker_version": "0.1.0", "protocol_version": 99});
    let (s, v) = send(&h.worker, "POST", "/v1/worker/enroll", None, Some(body)).await;
    assert_eq!(s, StatusCode::UPGRADE_REQUIRED);
    let e: CompatibilityError = serde_json::from_value(v).unwrap();
    assert_eq!(e.error, "unsupported_protocol");
    assert_eq!(e.supported_min, 1);
    assert_eq!(e.supported_max, 1);
    assert_eq!(
        e.message,
        "worker protocol 99 is not supported; this server accepts 1\u{2013}1. Install a compatible aq-worker release."
    );
    // The incompatible worker did not consume the code.
    let (s, _) = send(
        &h.worker,
        "POST",
        "/v1/worker/enroll",
        None,
        Some(enroll_body(&code)),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn heartbeat_checks_protocol_before_credential() {
    let h = harness().await;
    let body = json!({"worker_version": "0.1.0", "protocol_version": 99});
    let (s, v) = send(
        &h.worker,
        "POST",
        "/v1/worker/heartbeat",
        Some("aqn_unknown"),
        Some(body),
    )
    .await;
    assert_eq!(s, StatusCode::UPGRADE_REQUIRED, "{v}");
    assert_eq!(v["supported_min"], 1);
}

#[tokio::test]
async fn worker_listener_has_no_admin_routes() {
    let h = harness().await;
    let (s, _) = send(&h.worker, "GET", "/api/status", None, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = send(&h.worker, "POST", "/api/enrollments", None, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn admin_listener_has_no_worker_routes() {
    let h = harness().await;
    let (s, _) = send(
        &h.admin,
        "POST",
        "/v1/worker/enroll",
        None,
        Some(enroll_body("x")),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn healthz_on_both_and_hardening_headers() {
    let h = harness().await;
    for app in [&h.worker, &h.admin] {
        let resp = app
            .clone()
            .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
        assert_eq!(resp.headers()["cache-control"], "no-store");
    }
}

#[tokio::test]
async fn probe_echoes_nonce() {
    let h = harness().await;
    let r = enroll(&h).await;
    let (s, v) = send(
        &h.worker,
        "POST",
        "/v1/worker/probe",
        Some(&r.credential),
        Some(json!({"nonce": "abc123"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let p: ProbeResponse = serde_json::from_value(v).unwrap();
    assert_eq!(p.nonce, "abc123");
    assert_eq!(p.server_time, t0());
    let (s, v) = send(
        &h.worker,
        "POST",
        "/v1/worker/probe",
        Some(&r.credential),
        Some(json!({"nonce": "x".repeat(65)})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let e: ApiError = serde_json::from_value(v).unwrap();
    assert_eq!(e.error, "bad_request");
}

#[tokio::test]
async fn oversized_body_rejected() {
    let h = harness().await;
    let big = json!({"nonce": "x".repeat(32 * 1024)});
    let r = enroll(&h).await;
    let (s, _) = send(
        &h.worker,
        "POST",
        "/v1/worker/probe",
        Some(&r.credential),
        Some(big),
    )
    .await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
}

fn machine_report(cpu: u16) -> Value {
    let mut v: Value = serde_json::from_str(include_str!(
        "../../../../protocol/worker-machine/v1/fixtures/report-windows-host.json"
    ))
    .unwrap();
    v["cpu_busy_bps"] = json!(cpu);
    v
}

async fn post_machine(h: &Harness, credential: &str, body: Value) -> (StatusCode, Value) {
    send(
        &h.worker,
        "POST",
        "/v1/worker/machine",
        Some(credential),
        Some(body),
    )
    .await
}

fn now_ms(h: &Harness) -> u64 {
    h.now.lock().unwrap().timestamp_millis() as u64
}

#[tokio::test]
async fn machine_report_records_latest_and_window() {
    let h = harness().await;
    let r = enroll(&h).await;
    for (secs, cpu) in [(15, 6100), (30, 6300)] {
        *h.now.lock().unwrap() = t0() + Duration::seconds(secs);
        let (s, v) = post_machine(&h, &r.credential, machine_report(cpu)).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v, json!({"recorded": true}));
    }
    let pool = h._db.pool().await;
    let mut conn = pool.acquire().await.unwrap();
    let facts = aq_swarm::machine::latest(&mut conn, &[r.node_id], now_ms(&h))
        .await
        .unwrap();
    let f = &facts[&r.node_id];
    assert_eq!(f.cpu_avg_15m_bps, Some(6200));
    assert_eq!(f.samples_15m, 2);
    assert_eq!(f.report.cpu_busy_bps, 6300);
}

#[tokio::test]
async fn machine_samples_older_than_window_are_pruned() {
    let h = harness().await;
    let r = enroll(&h).await;
    let (s, _) = post_machine(&h, &r.credential, machine_report(6100)).await;
    assert_eq!(s, StatusCode::OK);
    *h.now.lock().unwrap() = t0() + Duration::minutes(16);
    let (s, _) = post_machine(&h, &r.credential, machine_report(6300)).await;
    assert_eq!(s, StatusCode::OK);
    let pool = h._db.pool().await;
    let mut conn = pool.acquire().await.unwrap();
    let facts = aq_swarm::machine::latest(&mut conn, &[r.node_id], now_ms(&h))
        .await
        .unwrap();
    assert_eq!(facts[&r.node_id].samples_15m, 1);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM node_machine_samples")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn machine_report_rejects_invalid_and_unknown_fields() {
    let h = harness().await;
    let r = enroll(&h).await;
    let (s, _) = post_machine(&h, &r.credential, machine_report(10_001)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let mut extra = machine_report(100);
    extra["extra"] = json!(1);
    let (s, _) = post_machine(&h, &r.credential, extra).await;
    assert!(s.is_client_error(), "{s}");
}

#[tokio::test]
async fn machine_report_requires_credential() {
    let h = harness().await;
    let (s, _) = send(
        &h.worker,
        "POST",
        "/v1/worker/machine",
        None,
        Some(machine_report(100)),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

async fn samples_after_gaps(gaps_ms: [i64; 2]) -> (i64, i64) {
    let h = harness().await;
    let r = enroll(&h).await;
    let (mut at, mut last) = (0, 0);
    for (gap, cpu) in gaps_ms.into_iter().zip([6100, 6300]) {
        at += gap;
        *h.now.lock().unwrap() = t0() + Duration::milliseconds(at);
        let (s, v) = post_machine(&h, &r.credential, machine_report(cpu)).await;
        assert_eq!((s, v), (StatusCode::OK, json!({"recorded": true})));
        last = cpu as i64;
    }
    let pool = h._db.pool().await;
    let rows = sqlx::query_scalar("SELECT count(*) FROM node_machine_samples")
        .fetch_one(&pool)
        .await
        .unwrap();
    let cpu =
        sqlx::query_scalar("SELECT (report->>'cpu_busy_bps')::bigint FROM node_machine_reports")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(cpu, last, "the latest report is always updated");
    (rows, cpu)
}

#[tokio::test]
async fn machine_reports_one_second_apart_store_one_sample() {
    assert_eq!(samples_after_gaps([1_000, 1_000]).await.0, 1);
}

#[tokio::test]
async fn machine_reports_six_seconds_apart_store_two_samples() {
    assert_eq!(samples_after_gaps([1_000, 6_000]).await.0, 2);
}

fn slots_body(key: &str, slots: u32) -> Value {
    json!({"schema_version": 1, "machine_key": key, "slots": slots})
}

async fn post_slots(h: &Harness, bearer: Option<&str>, body: Value) -> (StatusCode, Value) {
    send(&h.worker, "POST", "/v1/worker/slots", bearer, Some(body)).await
}

#[tokio::test]
async fn slots_claim_key_and_mint_siblings_once_with_credentials() {
    let h = harness().await;
    let r = enroll(&h).await;
    let (s, v) = post_slots(&h, Some(&r.credential), slots_body("desk", 3)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["machine_key"], "desk");
    let slots = v["slots"].as_array().unwrap().clone();
    assert_eq!(slots.len(), 2);
    for slot in &slots {
        let cred = slot["credential"].as_str().unwrap();
        assert!(cred.starts_with("aqn_"));
        let (s, _) = send(
            &h.worker,
            "POST",
            "/v1/worker/heartbeat",
            Some(cred),
            Some(hb()),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
    }
    let pool = h._db.pool().await;
    let rows: Vec<(String, i32)> =
        sqlx::query_as("SELECT machine_key, slot FROM nodes ORDER BY slot")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [
            ("desk".to_string(), 1),
            ("desk".to_string(), 2),
            ("desk".to_string(), 3)
        ]
    );
    let (s, again) = post_slots(&h, Some(&r.credential), slots_body("desk", 3)).await;
    assert_eq!(s, StatusCode::OK);
    let again = again["slots"].as_array().unwrap().clone();
    assert_eq!(
        again.iter().map(|x| &x["node_id"]).collect::<Vec<_>>(),
        slots.iter().map(|x| &x["node_id"]).collect::<Vec<_>>()
    );
    assert!(again.iter().all(|x| x.get("credential").is_none()));
}

#[tokio::test]
async fn slots_refuses_sibling_caller_bounds_and_bad_key() {
    let h = harness().await;
    let r = enroll(&h).await;
    let (_, v) = post_slots(&h, Some(&r.credential), slots_body("desk", 2)).await;
    let sibling = v["slots"][0]["credential"].as_str().unwrap().to_string();
    let (s, _) = post_slots(&h, Some(&sibling), slots_body("desk", 2)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    for body in [
        slots_body("desk", 0),
        slots_body("desk", 9),
        slots_body("Desk", 2),
    ] {
        let (s, _) = post_slots(&h, Some(&r.credential), body).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }
    let (s, _) = post_slots(&h, None, slots_body("desk", 2)).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn slots_refuses_a_key_held_by_another_machine() {
    let h = harness().await;
    let a = enroll(&h).await;
    let b = enroll(&h).await;
    let (s, _) = post_slots(&h, Some(&a.credential), slots_body("desk", 1)).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = post_slots(&h, Some(&b.credential), slots_body("desk", 1)).await;
    assert_eq!(s, StatusCode::CONFLICT);
}

#[tokio::test]
async fn slots_refused_after_machine_revoked() {
    let h = harness().await;
    let r = enroll(&h).await;
    let (s, _) = post_slots(&h, Some(&r.credential), slots_body("desk", 2)).await;
    assert_eq!(s, StatusCode::OK);
    let pool = h._db.pool().await;
    let mut c = pool.acquire().await.unwrap();
    aq_machine_control::revoke_machine(&mut c, "desk", t0())
        .await
        .unwrap();
    let (s, _) = post_slots(&h, Some(&r.credential), slots_body("desk", 2)).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

async fn post_control(h: &Router, bearer: &str) -> (StatusCode, Value) {
    send(
        h,
        "POST",
        "/v1/worker/control",
        Some(bearer),
        Some(json!({"schema_version": 1})),
    )
    .await
}

async fn any_user(pool: &sqlx::PgPool) -> uuid::Uuid {
    sqlx::query_scalar("SELECT id FROM users LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn control_reports_desired_state_and_pending_handoffs() {
    let f = crate::common::profiled::fixture().await;
    let (attempt, pool, _) = crate::machine_store::granted(&f).await;
    let worker = build_worker_router(f.state.clone());
    let (s, v) = send(
        &worker,
        "POST",
        "/v1/worker/slots",
        Some(&f.credential),
        Some(slots_body("desk", 1)),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = post_control(&worker, &f.credential).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (
            &v["desired"],
            &v["generation"],
            v["handoff"].as_array().unwrap().len()
        ),
        (&json!("running"), &json!(1), 0)
    );
    let mut c = pool.acquire().await.unwrap();
    let who = any_user(&pool).await;
    aq_machine_control::set_desired(
        &mut c,
        "desk",
        aq_machine_control::DesiredState::Stopped,
        aq_machine_control::OwnerChange {
            expected_generation: 1,
            actor: who,
            operation_id: uuid::Uuid::new_v4(),
            now: t0(),
        },
    )
    .await
    .unwrap();
    aq_machine_control::request_handoffs(&mut c, "desk", t0())
        .await
        .unwrap();
    let (s, v) = post_control(&worker, &f.credential).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["desired"], "stopped");
    assert_eq!(v["generation"], 2);
    assert_eq!(v["handoff"], json!([attempt]));
    let seen: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT last_seen_at FROM nodes WHERE id=$1")
            .bind(f.node.node_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(seen.is_some());
}

#[tokio::test]
async fn control_refuses_a_legacy_node() {
    let h = harness().await;
    let r = enroll(&h).await;
    let (s, _) = post_control(&h.worker, &r.credential).await;
    assert_eq!(s, StatusCode::CONFLICT);
}

#[tokio::test]
async fn machine_control_generation_conflicts_and_idempotent_handoffs() {
    let f = crate::common::profiled::fixture().await;
    let (attempt, pool, _) = crate::machine_store::granted(&f).await;
    let worker = build_worker_router(f.state.clone());
    let (_, v) = send(
        &worker,
        "POST",
        "/v1/worker/slots",
        Some(&f.credential),
        Some(slots_body("desk", 2)),
    )
    .await;
    let sibling = v["slots"][0]["credential"].as_str().unwrap().to_string();
    let mut c = pool.acquire().await.unwrap();
    for _ in 0..2 {
        aq_machine_control::request_handoffs(&mut c, "desk", t0())
            .await
            .unwrap();
    }
    let rows = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM attempt_handoffs")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert_eq!(rows().await, 1);
    let who = any_user(&pool).await;
    let set = |expected| {
        let pool = pool.clone();
        async move {
            aq_machine_control::set_desired(
                &mut pool.acquire().await.unwrap(),
                "desk",
                aq_machine_control::DesiredState::Stopped,
                aq_machine_control::OwnerChange {
                    expected_generation: expected,
                    actor: who,
                    operation_id: uuid::Uuid::new_v4(),
                    now: t0(),
                },
            )
            .await
        }
    };
    set(1).await.unwrap();
    assert!(matches!(
        set(1).await,
        Err(aq_machine_control::Error::Conflict { generation: 2 })
    ));
    let notice = json!({"schema_version": 1, "attempt_id": attempt, "reason": "service_stop"});
    for _ in 0..2 {
        let (s, v) = send(
            &worker,
            "POST",
            "/v1/worker/handoffs",
            Some(&f.credential),
            Some(notice.clone()),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    assert_eq!(rows().await, 1);
    let (s, _) = send(
        &worker,
        "POST",
        "/v1/worker/handoffs",
        Some(&sibling),
        Some(notice),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

/// A commit a node kept instead of pushing is shown on its task, once, with where it is and why;
/// only the attempt's own node may report it.
#[tokio::test]
async fn a_kept_push_is_shown_on_its_task() {
    let f = crate::common::profiled::fixture().await;
    let (attempt, pool, _) = crate::machine_store::granted(&f).await;
    let worker = build_worker_router(f.state.clone());
    let (_, v) = send(
        &worker,
        "POST",
        "/v1/worker/slots",
        Some(&f.credential),
        Some(slots_body("desk", 2)),
    )
    .await;
    let sibling = v["slots"][0]["credential"].as_str().unwrap().to_string();
    let commit = "86b330a0".repeat(5);
    let report = |attempt: uuid::Uuid| {
        json!({"schema_version": 1, "attempt_id": attempt, "commit": commit,
            "reference": format!("refs/aq-kept/{attempt}"),
            "reason": "push refused (HTTP 403)\nby aq-git"})
    };
    let post = async |credential: &str, body: Value| {
        send(
            &worker,
            "POST",
            "/v1/worker/kept-pushes",
            Some(credential),
            Some(body),
        )
        .await
    };
    // Refused as 400: a worker keeps its report on a 404, which means a server without the route.
    assert_eq!(
        post(&sibling, report(attempt)).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post(&f.credential, report(uuid::Uuid::new_v4())).await.0,
        StatusCode::BAD_REQUEST
    );
    for _ in 0..2 {
        let (s, v) = post(&f.credential, report(attempt)).await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    let comments: Vec<(uuid::Uuid, String, String)> =
        sqlx::query_as("SELECT task_id,author_kind,body FROM task_comments")
            .fetch_all(&pool)
            .await
            .unwrap();
    let task: uuid::Uuid =
        sqlx::query_scalar("SELECT task_id FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert_eq!((comments[0].0, comments[0].1.as_str()), (task, "system"));
    for part in [
        commit.as_str(),
        &format!("refs/aq-kept/{attempt}"),
        "push refused (HTTP 403) by aq-git",
    ] {
        assert!(comments[0].2.contains(part), "{}", comments[0].2);
    }
}

#[tokio::test]
async fn control_sends_node_count_only_to_schema_two_and_counts_are_per_node() {
    let h = harness().await;
    let r = enroll(&h).await;
    let (status, siblings) =
        post_slots(&h, Some(&r.credential), slots_body("slots-desktop", 2)).await;
    assert_eq!(status, StatusCode::OK, "{siblings}");
    let (status, legacy) = post_control(&h.worker, &r.credential).await;
    assert_eq!(status, StatusCode::OK, "{legacy}");
    assert_eq!(legacy["schema_version"], 1);
    assert!(legacy.get("slots").is_none());
    assert!(legacy.get("limits").is_none());
    // The node limits Setting rides along with the slot count.
    sqlx::query("UPDATE role_settings SET node_limits='{\"sandbox_headroom_bytes\":1024,\"build_cache_keys_kept\":3,\"admission_deferral_attention_ms\":60000}'")
        .execute(&h._db.pool().await)
        .await
        .unwrap();
    sqlx::query("UPDATE worker_settings SET max_agents=3 WHERE kind='node' AND id=$1")
        .bind(r.node_id.to_string())
        .execute(&h._db.pool().await)
        .await
        .unwrap();
    for (credential, count) in [
        (r.credential.as_str(), 3),
        (siblings["slots"][0]["credential"].as_str().unwrap(), 2),
    ] {
        let (status, body) = send(
            &h.worker,
            "POST",
            "/v1/worker/control",
            Some(credential),
            Some(json!({"schema_version":2})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["schema_version"], 2);
        assert_eq!(body["slots"], count);
        assert_eq!(
            body["limits"],
            json!({"sandbox_headroom_bytes": 1024, "build_cache_keys_kept": 3}),
            "older workers refuse an unknown limit, so an unset one is omitted"
        );
    }
    sqlx::query(
        "UPDATE role_settings SET node_limits=node_limits || '{\"recovery_pass_limit\":0}'",
    )
    .execute(&h._db.pool().await)
    .await
    .unwrap();
    let (status, body) = send(
        &h.worker,
        "POST",
        "/v1/worker/control",
        Some(&r.credential),
        Some(json!({"schema_version":2})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["limits"]["recovery_pass_limit"], 0);
}

/// Spec 0022: schema 3 retains authenticated bundle inventory for selection and
/// includes the desired set when provider records are enabled.
#[tokio::test]
async fn control_accepts_a_schema_three_bundle_report_and_refuses_a_malformed_one() {
    let h = harness().await;
    let r = enroll(&h).await;
    let (status, body) = post_slots(&h, Some(&r.credential), slots_body("bundles-desk", 1)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let control = |body: Value| {
        send(
            &h.worker,
            "POST",
            "/v1/worker/control",
            Some(&r.credential),
            Some(body),
        )
    };
    let digest = "1b46028b579c9e14ddff352caa5d921a4e9c6bd81cdfa936ab4c48ec5c217210";
    let bundle = |digest: Option<&str>| {
        let mut b = json!({"name": "antigravity", "version": "1.5.25", "installed": true});
        if let Some(d) = digest {
            b["bundle_digest"] = json!(d);
        }
        b
    };
    // The node's slot count is the server's Setting (seeded from `node_slot_default`), not the
    // number of machine slots, so compare with what a schema-2 request gets.
    let (status, two) = control(json!({"schema_version": 2})).await;
    assert_eq!(status, StatusCode::OK, "{two}");
    assert!(two["slots"].is_u64() && two["limits"].is_object(), "{two}");
    let mut capable = bundle(Some(digest));
    capable["runnable_models"] = json!(["gemini-4-neon-high"]);
    capable["unsupported_models"] = json!([]);
    for report in [
        vec![capable],
        vec![bundle(Some(digest))],
        vec![bundle(None)],
        vec![],
    ] {
        let expected = json!(report);

        let (status, body) = control(json!({"schema_version": 3, "harnesses": report})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["schema_version"], 3);
        assert_eq!(body["slots"], two["slots"], "{body}");
        assert_eq!(body["limits"], two["limits"], "{body}");
        if cfg!(feature = "provider_records") {
            assert_eq!(body["harnesses"]["harnesses"], json!([]), "{body}");
        } else {
            assert!(body.get("harnesses").is_none(), "{body}");
        }
        let retained: Value =
            sqlx::query_scalar("SELECT harnesses FROM node_harness_bundles WHERE node_id=$1")
                .bind(r.node_id)
                .fetch_one(aq_server::test_support::store_pool(&h.store))
                .await
                .unwrap();
        assert_eq!(retained, expected);
    }
    let upper = digest.to_uppercase();
    for refused in [
        json!({"schema_version": 3, "harnesses": [bundle(Some(&upper))]}),
        json!({"schema_version": 3, "harnesses": [bundle(Some(&digest[1..]))]}),
        json!({"schema_version": 2, "harnesses": [bundle(Some(digest))]}),
        json!({"schema_version": 4}),
    ] {
        let (status, body) = control(refused.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused} -> {body}");
    }
}

/// A persisted scope change must be visible to the same router on its very
/// next reply, without an admission request refreshing the registry first.
#[cfg(feature = "provider_records")]
#[tokio::test]
async fn control_desired_harnesses_follow_machine_scope_without_restart() {
    use aq_provider_records::{Machines, Spec, store};
    let h = harness().await;
    let a = enroll(&h).await;
    let b = enroll(&h).await;
    for (node, key) in [(&a, "scope-a"), (&b, "scope-b")] {
        let (status, body) = post_slots(&h, Some(&node.credential), slots_body(key, 1)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let pool = h._db.pool().await;
    let mut conn = pool.acquire().await.unwrap();
    let mut spec = Spec {
        provider: "google".into(),
        credential_kind: "antigravity_oauth_token".into(),
        account_reference: "owner".into(),
        endpoint_reference: "cloud".into(),
        machines: Machines::Only(vec![a.node_id]),
        source_file: None,
        local_endpoints: vec![],
    };
    let record = store::insert(&mut conn, uuid::Uuid::new_v4(), &spec, None, 1)
        .await
        .unwrap();
    let control = |credential| {
        send(
            &h.worker,
            "POST",
            "/v1/worker/control",
            Some(credential),
            Some(json!({"schema_version":3})),
        )
    };
    let harness = aq_harness_catalog::catalog()
        .harness("antigravity")
        .unwrap();
    let expected = json!([{"name":harness.name, "version":harness.cli_version,
        "bundle_digest":harness.bundle.archive_sha256}]);
    for (credential, want) in [
        (&a.credential, expected.clone()),
        (&b.credential, json!([])),
    ] {
        let (status, body) = control(credential).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["harnesses"]["harnesses"], want);
        serde_json::from_value::<aq_protocol::ControlResponse>(body)
            .unwrap()
            .harnesses
            .unwrap()
            .validate()
            .unwrap();
    }
    spec.machines = Machines::Only(vec![b.node_id]);
    sqlx::query("UPDATE provider_records SET spec=$1 WHERE record_id=$2")
        .bind(json!(spec))
        .bind(record.id)
        .execute(&mut *conn)
        .await
        .unwrap();
    // Settings values are read again too; no schema migration is needed.
    sqlx::query("UPDATE role_settings SET node_limits=$1 WHERE singleton")
        .bind(json!({"sandbox_headroom_bytes":0,"build_cache_keys_kept":2,
            "admission_deferral_attention_ms":1000,"harness_fetch_timeout_ms":1234,
            "harness_max_bundle_bytes":5678}))
        .execute(&mut *conn)
        .await
        .unwrap();
    for (credential, want) in [(&a.credential, json!([])), (&b.credential, expected)] {
        let (status, body) = control(credential).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["harnesses"]["harnesses"], want);
        assert_eq!(body["harnesses"]["fetch_timeout_ms"], 1234);
        assert_eq!(body["harnesses"]["max_bundle_bytes"], 5678);
    }
    store::set_enabled(&mut conn, record.id, false, 2)
        .await
        .unwrap();
    let (status, body) = control(&b.credential).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["harnesses"]["harnesses"], json!([]));
    for schema in [1, 2] {
        let (status, body) = send(
            &h.worker,
            "POST",
            "/v1/worker/control",
            Some(&b.credential),
            Some(json!({"schema_version":schema})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.get("harnesses").is_none(), "{body}");
    }
}

/// The legacy agent-channel merge checkpoint body (task 7543bea6).
fn commit_body() -> Value {
    json!({"message": "Merge main", "merge": "main"})
}

fn assert_typed_refusal(v: &Value, code: &str, method: &str, path: &str) {
    assert_eq!(v["code"], code, "{v}");
    assert_eq!(v["error"], code, "{v}");
    assert_eq!(v["effect"], "none", "{v}");
    assert_eq!(v["retryable"], false, "{v}");
    assert_eq!(v["method"], method, "{v}");
    assert_eq!(v["path"], path, "{v}");
    let id = v["request_id"].as_str().expect("request_id");
    uuid::Uuid::parse_str(id).expect("request_id is a UUID");
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_legacy_workspace_commit_gets_a_typed_route_retired_refusal() {
    let h = harness().await;
    let path = "/v1/agent/workspace/commits";
    let (s, v) = send(&h.worker, "POST", path, None, Some(commit_body())).await;
    assert_eq!(s, StatusCode::GONE, "{v}");
    assert_typed_refusal(&v, "route_retired", "POST", path);
    assert_eq!(
        v["replacement"],
        json!({"method": "POST", "path": path, "served_by": "node_agent_channel"})
    );
    assert_eq!(v["minimum_worker_version"], "0.5.1");

    // A current node (0.5.1) forwarding it is told the route is retired.
    let r = enroll(&h).await;
    let current = json!({"worker_version": "0.5.1+377bdb59a1b9", "protocol_version": 1});
    let (s, v) = send(
        &h.worker,
        "POST",
        "/v1/worker/heartbeat",
        Some(&r.credential),
        Some(current),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = send(
        &h.worker,
        "POST",
        path,
        Some(&r.credential),
        Some(commit_body()),
    )
    .await;
    assert_eq!(s, StatusCode::GONE, "{v}");
    assert_typed_refusal(&v, "route_retired", "POST", path);
    assert!(
        !v.to_string().contains(&r.node_id.to_string()),
        "the node id is logged, not returned: {v}"
    );

    let fetch = "/v1/agent/workspace/fetch";
    let (s, v) = send(&h.worker, "POST", fetch, None, Some(json!({"ref": "main"}))).await;
    assert_eq!(s, StatusCode::GONE, "{v}");
    assert_typed_refusal(&v, "route_retired", "POST", fetch);
}

#[tokio::test]
async fn a_workspace_commit_from_a_node_below_the_minimum_gets_upgrade_required() {
    let h = harness().await;
    // `enroll_body` registers worker version 0.1.0.
    let r = enroll(&h).await;
    let path = "/v1/agent/workspace/commits";
    let (s, v) = send(
        &h.worker,
        "POST",
        path,
        Some(&r.credential),
        Some(commit_body()),
    )
    .await;
    assert_eq!(s, StatusCode::UPGRADE_REQUIRED, "{v}");
    assert_typed_refusal(&v, "upgrade_required", "POST", path);
    assert_eq!(v["minimum_worker_version"], "0.5.1");
    assert_eq!(v["replacement"]["served_by"], "node_agent_channel");
}

#[tokio::test]
async fn an_unknown_machine_api_path_gets_a_typed_route_not_found_refusal() {
    let h = harness().await;
    for (method, path) in [
        ("POST", "/v1/agent/workspace/no-such-route"),
        ("GET", "/v1/worker/no-such-route"),
        ("POST", "/v2/worker/no-such-route"),
        ("POST", "/v1/git/no-such-route"),
    ] {
        let (s, v) = send(&h.worker, method, path, None, Some(json!({}))).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{path}: {v}");
        assert_typed_refusal(&v, "route_not_found", method, path);
        assert_eq!(v["replacement"], Value::Null, "{v}");
    }
    // Outside the machine prefixes the generic answer is unchanged.
    let (s, v) = send(&h.worker, "GET", "/api/status", None, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(v["error"], "not_found", "{v}");
    assert!(v.get("effect").is_none(), "{v}");
}

/// aq-worker repository seeding: `POST /v1/git/seeds` is served (it used to
/// be an unmatched optional route). The reply contract is tested with project
/// bindings in `it_native` (`native_offers::git_grant::seeding`).
#[tokio::test]
async fn the_repository_seed_route_is_served() {
    let h = harness().await;
    let path = "/v1/git/seeds";
    let body = json!({"schema_version": 1, "repositories": []});
    let (s, v) = send(&h.worker, "POST", path, None, Some(body.clone())).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{v}");
    let r = enroll(&h).await;
    let (s, v) = send(&h.worker, "POST", path, Some(&r.credential), Some(body)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["schema_version"], 1, "{v}");
    assert_eq!(v["repositories"], json!([]), "no project is routable: {v}");
    assert!(v["retention_secs"].as_u64().is_some(), "{v}");
}

#[tokio::test]
async fn a_machine_api_refusal_logs_the_real_path_node_and_code() {
    let h = harness().await;
    let r = enroll(&h).await;
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let path = "/v1/agent/workspace/commits";
    let (_, retired) = send(
        &h.worker,
        "POST",
        path,
        Some(&r.credential),
        Some(commit_body()),
    )
    .await;
    let (_, unknown) = send(&h.worker, "POST", "/v1/agent/nowhere?cursor=9", None, None).await;
    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("API request refused"))
        .collect();
    assert_eq!(lines.len(), 2, "{text}");
    let (first, second) = (lines[0], lines[1]);
    assert!(first.contains("method=POST"), "{first}");
    assert!(first.contains(&format!("path={path}")), "{first}");
    assert!(first.contains(&format!("node_id={}", r.node_id)), "{first}");
    assert!(first.contains("code=upgrade_required"), "{first}");
    assert!(first.contains("status=426"), "{first}");
    assert!(
        first.contains(retired["request_id"].as_str().unwrap()),
        "{first}"
    );
    assert!(second.contains("path=/v1/agent/nowhere"), "{second}");
    assert!(!second.contains("cursor"), "{second}");
    assert!(second.contains("node_id=(unauthenticated)"), "{second}");
    assert!(second.contains("code=route_not_found"), "{second}");
    assert!(
        second.contains(unknown["request_id"].as_str().unwrap()),
        "{second}"
    );
    assert!(!text.contains("route=(unmatched)"), "{text}");
}

#[tokio::test]
async fn machine_report_accepts_and_persists_held_slot_identities() {
    let h = harness().await;
    let enrolled = enroll(&h).await;
    let pool = h._db.pool().await;
    let boot = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO delegated_node_boots(node_id,boot_id,registration) VALUES($1,$2,'{}')",
    )
    .bind(enrolled.node_id)
    .bind(boot)
    .execute(&pool)
    .await
    .unwrap();
    let mut report = machine_report(100);
    let observed = report["observed_at_ms"].as_u64().unwrap();
    report["slot_availability"] = json!({
        "node_id":enrolled.node_id,"boot_id":boot,"observed_at_ms":observed,
        "unavailable":[
            {"slot":1,"code":"local_recovery","since_ms":observed,
             "identity":{"status":"known","attempt_id":uuid::Uuid::new_v4(),
                "assignment_generation":u64::MAX,"boot_id":uuid::Uuid::new_v4()}},
            {"slot":2,"code":"local_recovery","since_ms":observed,
             "identity":{"status":"unknown","missing_evidence":"recovery_in_progress"}},
            {"slot":4,"code":"local_recovery","since_ms":observed}
        ]
    });
    let (status, body) = post_machine(&h, &enrolled.credential, report.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored: Value =
        sqlx::query_scalar("SELECT report FROM node_machine_reports WHERE node_id=$1")
            .bind(enrolled.node_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, report);
    let mut conn = pool.acquire().await.unwrap();
    let slots =
        aq_machine_control::slot_availability::latest(&mut conn, enrolled.node_id, now_ms(&h))
            .await
            .unwrap();
    assert_eq!(json!(slots.report.unwrap()), report["slot_availability"]);
}
