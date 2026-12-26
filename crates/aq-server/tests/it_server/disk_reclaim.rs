//! Disk reclaim (self-repair plan R34): under the Setting the server orders
//! one reclaim through the host spool, the host control service carries it
//! out, and the standing health check reports what it freed. A worker asks
//! which stopped attempts no longer hold their task.
use aq_host_control::{reclaim, spool::Spool};
use aq_role_settings::{self as settings, supervisor::SupervisorLimits};
use aq_server::{
    AppState,
    config::Config,
    disk_reclaim,
    identity::verifier_from_config,
    node_storage::{self, StorageReport},
    test_support::TestDb,
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;
use uuid::Uuid;

const GIB: u64 = 1 << 30;
/// The `reclaim_interval_ms` this test switches on; the default is 0, off.
const INTERVAL: i64 = 600_000;

async fn central_free(pool: &PgPool, free: u64, now: i64) {
    let report = StorageReport {
        disk_total_bytes: 1000 * GIB,
        disk_used_bytes: 1000 * GIB - free,
        disk_free_bytes: free,
        ..Default::default()
    };
    let mut conn = pool.acquire().await.unwrap();
    node_storage::record(&mut conn, None, &report, now as u64)
        .await
        .unwrap();
}

/// Every order, oldest first: its request and the host's answer.
async fn orders(pool: &PgPool) -> Vec<(Uuid, Value, Option<Value>)> {
    sqlx::query_as(
        "SELECT operation_id,request,receipt FROM disk_reclaims ORDER BY requested_at_ms",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn set_interval(pool: &PgPool, owner: Uuid, interval_ms: u64, now: i64) {
    let (limits, revision) = settings::supervisor_limits(pool).await.unwrap();
    let limits = SupervisorLimits {
        reclaim_interval_ms: interval_ms,
        ..limits
    };
    settings::save_supervisor_limits(
        settings::Writer::new(pool, owner, now).edit(revision, Uuid::new_v4()),
        &limits,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_low_disk_orders_one_reclaim_per_interval_and_the_health_check_reports_the_answer() {
    let db = TestDb::create().await;
    let store = db.store().await;
    let pool = db.pool().await;
    let spool = tempfile::tempdir().unwrap();
    // The host half reads the real clock for an order's expiry.
    let now = chrono::Utc::now().timestamp_millis();

    central_free(&pool, 40 * GIB, now).await;
    disk_reclaim::tick(&pool, spool.path(), now).await.unwrap();
    assert!(orders(&pool).await.is_empty(), "off by default");
    let owner = store
        .bootstrap_owner(
            "owner@localhost",
            "dev",
            "owner@localhost",
            chrono::Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
    set_interval(&pool, owner.id, INTERVAL as u64, now).await;

    central_free(&pool, 100 * GIB, now).await;
    disk_reclaim::tick(&pool, spool.path(), now).await.unwrap();
    assert!(orders(&pool).await.is_empty(), "above the Setting");

    central_free(&pool, 40 * GIB, now).await;
    disk_reclaim::tick(&pool, spool.path(), now).await.unwrap();
    disk_reclaim::tick(&pool, spool.path(), now + 5_000)
        .await
        .unwrap();
    let ordered = orders(&pool).await;
    assert_eq!(ordered.len(), 1, "one open order at a time");
    let (first, request, receipt) = &ordered[0];
    assert_eq!(request["dumps_kept"], 3);
    assert_eq!(request["old_secs"], 86_400);
    assert_eq!(receipt, &None);

    // The host: five dumps, of which the newest three stay.
    let host = tempfile::tempdir().unwrap();
    let dumps = host.path().join("backups");
    std::fs::create_dir(&dumps).unwrap();
    for n in 0..5u64 {
        let dump = dumps.join(format!("before-{n}.dump"));
        std::fs::write(&dump, vec![0u8; 4096]).unwrap();
        let written = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + n);
        std::fs::File::options()
            .write(true)
            .open(&dump)
            .unwrap()
            .set_modified(written)
            .unwrap();
    }
    let config = reclaim::Config {
        volume: host.path().into(),
        home_volume: host.path().into(),
        predeploy_config: None,
        worktree_roots: vec![],
        dump_dirs: vec![dumps.clone()],
        images: None,
        live_paths: None,
    };
    reclaim::reclaim_waiting(
        &Spool::new(spool.path()),
        Some(&config),
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    let left: Vec<_> = std::fs::read_dir(&dumps)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left.len(), 3, "{left:?}");
    assert!(!dumps.join("before-0.dump").exists() && !dumps.join("before-1.dump").exists());

    disk_reclaim::tick(&pool, spool.path(), now + 10_000)
        .await
        .unwrap();
    let ordered = orders(&pool).await;
    assert_eq!(ordered.len(), 1, "no second order inside the interval");
    let receipt = ordered[0].2.as_ref().expect("the answer is stored");
    assert_eq!(receipt["freed"].as_array().unwrap().len(), 2, "{receipt}");
    assert_eq!(receipt["error"], Value::Null);

    // The one read: the disk finding says what the reclaim did.
    let (limits, _) = settings::supervisor_limits(&pool).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let found =
        aq_playbook_domain::supervisor_digest::health::read(&mut conn, now + 60_000, &limits, now)
            .await
            .unwrap();
    drop(conn);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].cause, "disk space low");
    assert!(
        found[0]
            .detail
            .starts_with("central: 40.0 GiB free, under the 64.0 GiB of health_disk_free_bytes"),
        "{}",
        found[0].detail
    );
    assert!(
        found[0]
            .detail
            .contains("the reclaim AQ ordered 1m ago freed 0.0 GiB"),
        "{}",
        found[0].detail
    );
    assert!(
        found[0].detail.contains("nothing it may delete is left"),
        "{}",
        found[0].detail
    );

    // Still low after the interval: the next order. The host never answers it,
    // so it is closed at its expiry and the one after it is ordered.
    disk_reclaim::tick(&pool, spool.path(), now + INTERVAL + 1)
        .await
        .unwrap();
    assert_eq!(orders(&pool).await.len(), 2);
    disk_reclaim::tick(&pool, spool.path(), now + 2 * INTERVAL + 2)
        .await
        .unwrap();
    let ordered = orders(&pool).await;
    assert_eq!(ordered.len(), 3);
    assert_eq!(ordered[0].0, *first);
    assert_eq!(ordered[1].2, Some(json!({"error": "host_timeout"})));
    assert_eq!(ordered[2].2, None);

    // 0 switches the orders off.
    set_interval(&pool, owner.id, 0, now).await;
    disk_reclaim::tick(&pool, spool.path(), now + 9 * INTERVAL)
        .await
        .unwrap();
    let ordered = orders(&pool).await;
    assert_eq!(
        ordered.len(),
        3,
        "the open order is closed and none follows"
    );
    assert_eq!(ordered[2].2, Some(json!({"error": "host_timeout"})));
}

/// A server over `db`, with the owner signed in by the dev header.
async fn server(db: &TestDb) -> AppState {
    let store = db.store().await;
    store
        .bootstrap_owner(
            "owner@localhost",
            "dev",
            "owner@localhost",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let config: Config = toml::from_str(
        r#"
format_version=1
environment="development"
[server]
admin_bind="127.0.0.1:0"
worker_bind="127.0.0.1:0"
public_origin="http://127.0.0.1:8080"
[auth]
mode="dev"
dev_email="owner@localhost"
[bootstrap]
owner_email="owner@localhost"
enabled=true
"#,
    )
    .unwrap();
    AppState {
        internal_work: Default::default(),
        identity: verifier_from_config(&config.auth, reqwest::Client::new()),
        config: Arc::new(config),
        store,
        clock: Arc::new(chrono::Utc::now),
        agent_access: None,
        source_retention: None,
    }
}

/// The one read: `platform.diagnostics` returns the health findings.
#[tokio::test]
async fn platform_diagnostics_returns_the_standing_health_findings() {
    let db = TestDb::create().await;
    let state = server(&db).await;
    let pool = db.pool().await;
    central_free(&pool, 40 * GIB, chrono::Utc::now().timestamp_millis()).await;
    let request = Request::get("/api/platform/diagnostics")
        .header("x-aq-dev-email", "owner@localhost")
        .header("X-AQ-Request", "1")
        .body(Body::empty())
        .unwrap();
    let response = aq_server::build_admin_router(state)
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let health = &serde_json::from_slice::<Value>(&bytes).unwrap()["health"];
    assert_eq!(health.as_array().map(Vec::len), Some(1), "{health}");
    assert_eq!(health[0]["signal"], "health");
    assert_eq!(health[0]["cause"], "disk space low");
    assert_eq!(health[0]["subject"], "central");
    assert!(
        health[0]["detail"]
            .as_str()
            .unwrap()
            .contains("AQ orders no reclaim while reclaim_interval_ms is 0"),
        "{health}"
    );
}

#[tokio::test]
async fn a_worker_is_told_which_stopped_attempts_no_longer_hold_their_task() {
    let db = TestDb::create().await;
    let state = server(&db).await;
    let pool = db.pool().await;
    let worker = aq_server::build_worker_router(state);

    // A fake node: slot 1 of machine `desk`, with slot 2 beside it and a node
    // of another machine.
    let credential = aq_server::tokens::new_node_credential();
    let [me, beside, elsewhere] = [(); 3].map(|()| Uuid::new_v4());
    for (id, hash, machine, slot) in [
        (
            me,
            aq_server::tokens::verifier(&credential),
            Some("desk"),
            Some(1),
        ),
        (beside, beside.to_string(), Some("desk"), Some(2)),
        (elsewhere, elsewhere.to_string(), None, None),
    ] {
        sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at,machine_key,slot) VALUES($1,$1::text,$2,'0.5.1',1,now(),$3,$4)")
            .bind(id).bind(hash).bind(machine).bind(slot)
            .execute(&pool).await.unwrap();
    }
    let [mine, besides, holding, others, unknown] = [(); 5].map(|()| Uuid::new_v4());
    let mut tx = pool.begin().await.unwrap();
    // Fixture construction only: the attempts' tasks and offers are not stored.
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    for (attempt, node, holds) in [
        (mine, me, false),
        (besides, beside, false),
        (holding, me, true),
        (others, elsewhere, false),
    ] {
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,$6,'{}')")
            .bind(attempt).bind(Uuid::new_v4()).bind(node).bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(holds)
            .execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();

    let ask = |bearer: Option<&str>| {
        let mut request = Request::builder()
            .method("POST")
            .uri("/v1/worker/storage/reclaimable")
            .header("content-type", "application/json");
        if let Some(bearer) = bearer {
            request = request.header("authorization", format!("Bearer {bearer}"));
        }
        let body = json!({"attempts": [mine, besides, holding, others, unknown]});
        worker
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
    };
    assert_eq!(ask(None).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let response = ask(Some(&credential)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let answer: Value = serde_json::from_slice(&bytes).unwrap();
    let mut released = [mine, besides];
    released.sort();
    assert_eq!(
        answer,
        json!({"reclaim_below_bytes": 64 * GIB, "released": released}),
        "an attempt that holds its task, another machine's and an unknown one stay"
    );
}

#[tokio::test]
async fn home_disk_has_its_own_threshold_and_retention_runs_above_both_thresholds() {
    let db = TestDb::create().await;
    let state = server(&db).await;
    let pool = db.pool().await;
    let spool = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    central_free(&pool, 100 * GIB, now).await;
    std::fs::create_dir(spool.path().join("status")).unwrap();
    let sample = |free, observed_at_ms| {
        std::fs::write(
            spool.path().join("status/home-disk.json"),
            serde_json::to_vec(&reclaim::HomeDisk {
                free_bytes: free,
                observed_at_ms,
            })
            .unwrap(),
        )
        .unwrap();
    };
    sample(40 * GIB, now);
    disk_reclaim::tick(&pool, spool.path(), now).await.unwrap();
    assert!(orders(&pool).await.is_empty(), "off means no deletion");
    let (mut limits, revision) = settings::supervisor_limits(&pool).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let findings =
        aq_playbook_domain::supervisor_digest::health::read(&mut conn, now, &limits, now)
            .await
            .unwrap();
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert!(
        findings[0]
            .detail
            .starts_with("central home: 40.0 GiB free")
    );
    assert!(findings[0].detail.contains("health_home_disk_free_bytes"));
    limits.health_home_disk_free_bytes = 0;
    assert!(
        aq_playbook_domain::supervisor_digest::health::read(&mut conn, now, &limits, now)
            .await
            .unwrap()
            .is_empty()
    );
    drop(conn);
    let owner: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE email='owner@localhost'")
        .fetch_one(&pool)
        .await
        .unwrap();
    limits.reclaim_interval_ms = INTERVAL as u64;
    settings::save_supervisor_limits(
        settings::Writer::new(&pool, owner, now).edit(revision, Uuid::new_v4()),
        &limits,
    )
    .await
    .unwrap();
    sample(100 * GIB, now);
    disk_reclaim::tick(&pool, spool.path(), now).await.unwrap();
    let ordered = orders(&pool).await;
    assert_eq!(
        ordered.len(),
        1,
        "retention runs even above both thresholds"
    );
    assert_eq!(ordered[0].1["predeploy_dumps_kept"], 5);
    assert_eq!(
        ordered[0].1["dumps_kept"], 0,
        "generic dumps need Docker pressure"
    );
    assert_eq!(
        ordered[0].1["old_secs"], 0,
        "images and build folders need Docker pressure"
    );
    // A central disk refresh preserves the independent host sample.
    central_free(&pool, 101 * GIB, now + 1).await;
    let report: sqlx::types::Json<StorageReport> =
        sqlx::query_scalar("SELECT report FROM node_storage_reports WHERE subject='central'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(report.home_disk_free_bytes, Some(100 * GIB));
    // Even while an order is open, stale home samples are removed.
    disk_reclaim::tick(&pool, spool.path(), now + 120_001)
        .await
        .unwrap();
    let report: Value =
        sqlx::query_scalar("SELECT report FROM node_storage_reports WHERE subject='central'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(report.get("home_disk_free_bytes").is_none());
    drop(state);
}
