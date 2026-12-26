//! Swarm read (spec 0007 phase 2): machine grouping, load, agents, states.
mod slots;
mod template_inventory;
use crate::common;
use aq_server::execution::profiled::{Status, Stop};
use aq_session_protocol::ProfiledGrant;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::time::Instant;
use tower::ServiceExt;
use uuid::Uuid;

async fn read(app: &Router, path: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header("x-aq-dev-email", "owner@localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn swarm_fixture(value: &Value) {
    if std::env::var_os("AQ_DASHBOARD_WRITE_FIXTURES").is_some() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../protocol/dashboard-read/v1/fixtures/swarm.json");
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(value).unwrap()),
        )
        .unwrap();
    }
}

/// Makes the fixture's attempt a running one (granted, stop `Running`).
fn make_running(f: &mut common::profiled::Fixture) {
    let now = common::profiled::NOW;
    f.profiled.status = Status::Granted;
    f.profiled.execution_deadline_ms = Some(now + 60_000);
    f.profiled.grant = Some(ProfiledGrant {
        binding: f.profiled.offer.binding.clone(),
        grant_id: Uuid::new_v4(),
        expires_at_ms: now + 5_000,
    });
    f.profiled.stop = Stop::Running;
}

async fn overview_running(app: &Router) -> Value {
    read(app, "/api/v1/overview").await.1["data"]["counts"]["running"]["value"].clone()
}

fn listed_agents(body: &Value) -> Vec<&Value> {
    body["data"]["machines"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["nodes"].as_array().unwrap())
        .flat_map(|n| n["agents"].as_array().unwrap())
        .collect()
}

async fn add_node(pool: &sqlx::PgPool, name: &str, seen_ms: Option<u64>) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at,last_seen_at) VALUES($1,$2,$3,'t',1,now(),to_timestamp($4::double precision/1000))")
        .bind(id).bind(name).bind(id.to_string()).bind(seen_ms.map(|s| s as f64)).execute(pool).await.unwrap();
    id
}

pub(super) async fn mark_seen(pool: &sqlx::PgPool, node: Uuid, now: u64) {
    sqlx::query(
        "UPDATE nodes SET last_seen_at=to_timestamp($2::double precision/1000) WHERE id=$1",
    )
    .bind(node)
    .bind(now as i64)
    .execute(pool)
    .await
    .unwrap();
}

fn windows_report() -> aq_swarm::machine::MachineReport {
    serde_json::from_str(include_str!(
        "../../../../protocol/worker-machine/v1/fixtures/report-windows-host.json"
    ))
    .unwrap()
}

#[tokio::test]
async fn swarm_requires_owner() {
    let f = common::profiled::fixture().await;
    let pool = f.db.pool().await;
    sqlx::query("INSERT INTO users(id,email,role,issuer,subject,created_at) VALUES($1,'swarm-viewer@localhost','viewer','dev','swarm-viewer@localhost',now())")
        .bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    let app = aq_server::build_admin_router(f.state.clone());
    for path in ["/api/v1/swarm", "/api/v1/swarm/allocations"] {
        let viewer = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header("x-aq-dev-email", "swarm-viewer@localhost")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(viewer.status(), StatusCode::FORBIDDEN, "{path}");
    }
}

async fn timed_read(app: &Router, path: &str) -> (StatusCode, Value) {
    let start = Instant::now();
    let (status, body) = read(app, path).await;
    eprintln!(
        "{path} HTTP {} {}ms",
        status.as_u16(),
        start.elapsed().as_millis()
    );
    (status, body)
}

pub(super) async fn journal(pool: &sqlx::PgPool, node_id: Uuid, boot_id: Uuid, now: u64) {
    let mut report = windows_report();
    report.observed_at_ms = now;
    report.slot_availability = Some(aq_dashboard_contract::SlotAvailabilityReport {
        recovery_incidents: Vec::new(),
        node_id,
        boot_id,
        observed_at_ms: now,
        unavailable: vec![],
    });
    aq_swarm::machine::record(pool, node_id, &report, now)
        .await
        .unwrap();
}

fn allocation_node(body: &Value, id: Uuid) -> &Value {
    body["data"]["machines"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["nodes"].as_array().unwrap())
        .find(|n| n["node_id"] == json!(id))
        .unwrap()
}

#[tokio::test]
async fn rollout_snapshot_refreshes_and_fails_closed_without_dashboard_database_reads() {
    let mut f = common::profiled::fixture().await;
    make_running(&mut f);
    let now = common::profiled::NOW;
    f.profiled.grant.as_mut().unwrap().expires_at_ms = now + 120_000;
    f.profiled.execution_deadline_ms = Some(now + 120_000);
    let attempt = common::profiled::insert(&f).await;
    let pool = f.db.pool().await;
    let (node, boot) = (f.node.node_id, f.node.boot_id);
    let sibling = add_node(&pool, "sibling", Some(now)).await;
    let sibling_boot = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO delegated_node_boots(node_id,boot_id,registration) VALUES($1,$2,'{}')",
    )
    .bind(sibling)
    .bind(sibling_boot)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE nodes SET machine_key='rollout', slot=CASE WHEN id=$1 THEN 1 ELSE 2 END WHERE id IN ($1,$2)")
        .bind(node).bind(sibling).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,kind,state)
         SELECT gen_random_uuid(),gen_random_uuid(),n,gen_random_uuid(),gen_random_uuid(),
                'profiled_v1','{\"schema_version\":1,\"status\":\"offered\"}'
         FROM unnest($1::uuid[]) AS n",
    )
    .bind(vec![node, node, node, sibling, sibling, sibling, sibling])
    .execute(&pool)
    .await
    .unwrap();
    let session = Uuid::new_v4();
    sqlx::query("INSERT INTO manual_agent_sessions(id,actor_id,node_id,project_id,spec,status,stage,created_at_ms,updated_at_ms) VALUES($1,$2,$3,$4,'{}','pending','test',1,1)")
        .bind(session).bind(f.actor).bind(node).bind(f.selection.lineage.project_id)
        .execute(&pool).await.unwrap();
    let app = aq_server::build_admin_router(f.state.clone()).layer(
        axum::extract::connect_info::MockConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            12345,
        ))),
    );
    let path = "/api/v1/swarm/allocations";
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_test_writer()
        .with_env_filter("aq_server::swarm_read=debug")
        .finish();
    let _trace = tracing::subscriber::set_default(subscriber);

    // Exercise multiple report refreshes while the same attempt and manual
    // session keep their allocations. The fixture clock advances without sleeps.
    for at in [now, now + 20_000, now + 40_000] {
        f.time.store(at as i64, Ordering::SeqCst);
        let refresh = async {
            for (id, boot_id) in [(node, boot), (sibling, sibling_boot)] {
                mark_seen(&pool, id, at).await;
                journal(&pool, id, boot_id, at).await;
            }
        };
        if at == now {
            refresh.await;
        } else {
            let ((), (status, body)) = tokio::join!(refresh, timed_read(&app, path));
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                allocation_node(&body, node)["allocation"]["compute_claims"],
                4
            );
            assert_eq!(
                allocation_node(&body, sibling)["slot_availability"]["state"],
                "fresh"
            );
        }
        let (status, body) = timed_read(&app, path).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let row = allocation_node(&body, node);
        assert_eq!(row["boot_id"], json!(boot));
        assert_eq!(row["slot_availability"]["state"], "fresh");
        assert_eq!(row["slot_availability"]["report"]["observed_at_ms"], at);
        assert_eq!(
            row["allocation"]["observed_at"],
            body["observation"]["observed_at"]
        );
        assert_eq!(row["allocation"]["compute_claims"], 4);
        assert_eq!(row["allocation"]["manual_sessions"], 1);
        assert_eq!(
            allocation_node(&body, sibling)["allocation"]["compute_claims"],
            4
        );
    }

    let mut blocked = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE node_storage_reports IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocked)
        .await
        .unwrap();
    let ((dashboard, _), (allocation, _), (ready, _)) = tokio::join!(
        timed_read(&app, "/api/v1/swarm"),
        timed_read(&app, path),
        timed_read(&app, "/readyz")
    );
    assert_eq!(dashboard, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(allocation, StatusCode::OK);
    assert_eq!(ready, StatusCode::OK);
    blocked.rollback().await.unwrap();
    let (status, dashboard) = timed_read(&app, "/api/v1/swarm").await;
    assert_eq!(status, StatusCode::OK, "{dashboard}");
    assert_eq!(dashboard["data"]["server"]["running_agents"], 1);

    let at = now + 100_000;
    f.time.store(at as i64, Ordering::SeqCst);
    mark_seen(&pool, node, at).await;
    let (_, stale) = timed_read(&app, path).await;
    let row = allocation_node(&stale, node);
    assert_eq!(row["slot_availability"]["state"], "stale");
    assert!(row["allocation"].is_null() && row["fresh_until"].is_null());

    let next_boot = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO delegated_node_boots(node_id,boot_id,registration) VALUES($1,$2,'{}')
                 ON CONFLICT (node_id) DO UPDATE SET boot_id=EXCLUDED.boot_id",
    )
    .bind(node)
    .bind(next_boot)
    .execute(&pool)
    .await
    .unwrap();
    let (_, superseded) = timed_read(&app, path).await;
    let row = allocation_node(&superseded, node);
    assert_eq!(row["slot_availability"]["state"], "superseded_boot");
    assert!(row["allocation"].is_null());
    journal(&pool, node, next_boot, at).await;
    let (_, renewed) = timed_read(&app, path).await;
    let row = allocation_node(&renewed, node);
    assert_eq!(row["boot_id"], json!(next_boot));
    assert_eq!(row["allocation"]["compute_claims"], 4);
    assert_eq!(row["allocation"]["manual_sessions"], 1);
    let held: bool =
        sqlx::query_scalar("SELECT holds_task FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(held);

    let mut blocked = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE execution_attempts IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocked)
        .await
        .unwrap();
    assert_eq!(
        timed_read(&app, path).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    blocked.rollback().await.unwrap();
}

#[tokio::test]
async fn swarm_groups_nodes_reports_load_and_lists_running_agents() {
    let now = common::profiled::NOW;
    let mut f = common::profiled::fixture().await;
    make_running(&mut f);
    let attempt = common::profiled::insert(&f).await;
    let pool = f.db.pool().await;
    mark_seen(&pool, f.node.node_id, now).await;
    let second = add_node(&pool, "local-2", Some(now)).await;
    let registration = json!({"backend":{"kind":"docker-local","capabilities":[],"max_concurrent_sandboxes":2,"spend_ceiling":null,"templates":[]}});
    sqlx::query("INSERT INTO delegated_node_boots(node_id,boot_id,registration) VALUES($1,$2,$3)")
        .bind(second)
        .bind(Uuid::new_v4())
        .bind(registration)
        .execute(&pool)
        .await
        .unwrap();
    for node in [f.node.node_id, second] {
        aq_swarm::machine::record(&pool, node, &windows_report(), now)
            .await
            .unwrap();
    }
    // A machine whose report has no sample in the window: averages are null.
    let quiet = add_node(&pool, "quiet", Some(now)).await;
    let mut report = windows_report();
    report.machine.key = Some("quiet-box".into());
    report.machine.label = Some("quiet-box".into());
    sqlx::query("INSERT INTO node_machine_reports(node_id,report,received_at_ms) VALUES($1,$2,$3)")
        .bind(quiet)
        .bind(serde_json::to_value(&report).unwrap())
        .bind(now as i64)
        .execute(&pool)
        .await
        .unwrap();
    let app = aq_server::build_admin_router(f.state.clone());
    let (status, body) = read(&app, "/api/v1/swarm").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let machines = body["data"]["machines"].as_array().unwrap();
    assert_eq!(machines.len(), 2, "{body}");
    assert_machine_samples(&machines[0], &machines[1]);
    let machine = &machines[0];
    assert_session_matches_agent(&app, machine, attempt).await;
    assert_eq!(body["data"]["server"]["running_agents"], 1, "{body}");
    assert_eq!(listed_agents(&body).len(), 1);
    assert_eq!(overview_running(&app).await, json!(1));
    swarm_fixture(&body);
}

fn assert_machine_samples(active: &Value, quiet: &Value) {
    assert_eq!(quiet["label"], "quiet-box");
    let quiet_load = &quiet["load"];
    assert_eq!(quiet_load["samples_15m"], 0);
    for metric in ["cpu_avg_15m_bps", "memory_avg_15m_bps"] {
        assert!(quiet_load[metric].is_null(), "{metric}");
    }
    assert_eq!(active["label"], "desktop");
    assert_eq!(active["nodes"].as_array().unwrap().len(), 2);
    let active_load = &active["load"];
    assert_eq!(active_load["source"], "windows_host");
    assert_eq!(active_load["fresh"], true);
}
async fn assert_session_matches_agent(app: &Router, machine: &Value, attempt: Uuid) {
    let (_, list) = read(app, "/api/v1/sessions").await;
    let session = list["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["attempt_id"] == json!(attempt))
        .unwrap()["id"]
        .clone();
    let (_, detail) = read(
        app,
        &format!("/api/v1/sessions/{}", session.as_str().unwrap()),
    )
    .await;
    let agent = machine["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|n| n["agents"].as_array().unwrap())
        .find(|a| a["attempt_id"] == json!(attempt))
        .unwrap_or_else(|| panic!("agent missing from machine: {machine}"));
    assert_eq!(agent["provider"], detail["data"]["profile"]["provider"]);
    assert_eq!(agent["model"], detail["data"]["profile"]["model"]);
}

#[tokio::test]
async fn swarm_keeps_an_attempt_finishing_when_its_stop_is_unverified() {
    use aq_server::execution::authority::hot::{HotState, LaunchOwner};
    let now = common::profiled::NOW;
    let f = common::profiled::fixture().await;
    let attempt = common::profiled::insert(&f).await;
    let pool = f.db.pool().await;
    mark_seen(&pool, f.node.node_id, now).await;
    let app = aq_server::build_admin_router(f.state.clone());
    let mut hot = HotState::from_compat(&f.profiled).unwrap();
    sqlx::query("INSERT INTO profiled_authority_hot(attempt_id,state,record_revision,authority_revision,grant_revision) VALUES($1,$2,1,1,0)")
        .bind(attempt)
        .bind(json!(hot))
        .execute(&pool)
        .await
        .unwrap();
    hot.status = Status::Finished;
    hot.owner = Some(LaunchOwner {
        guardian_id: Uuid::new_v4(),
        launch_id: Uuid::new_v4(),
        reservation_id: Uuid::new_v4(),
    });
    hot.stop = Stop::Stopped {
        receipt: common::profiled::artifact("stop", b"stop"),
    };
    sqlx::query("UPDATE profiled_authority_hot SET state=$2 WHERE attempt_id=$1")
        .bind(attempt)
        .bind(json!(hot))
        .execute(&pool)
        .await
        .unwrap();
    let held: bool =
        sqlx::query_scalar("SELECT holds_task FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(held, "the stopped attempt must still hold its task");
    let (status, body) = read(&app, "/api/v1/swarm").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["server"]["running_agents"], 0, "{body}");
    assert_eq!(
        body["data"]["machines"][0]["nodes"][0]["slots"]["occupied"], 2,
        "a stopped unbound allocation without proof blocks every configured slot: {body}"
    );
    let listed = listed_agents(&body);
    assert_eq!(listed.len(), 1, "{body}");
    let finishing = &listed[0];
    assert_eq!(finishing["attempt_id"], json!(attempt));
    assert_eq!(finishing["phase"], "finishing", "{body}");
    assert_eq!(overview_running(&app).await, json!(0));
}

#[tokio::test]
async fn swarm_offline_node_without_report_is_its_own_offline_machine() {
    let f = common::profiled::fixture().await;
    let pool = f.db.pool().await;
    let cold = add_node(&pool, "cold", None).await;
    let app = aq_server::build_admin_router(f.state.clone());
    let (status, body) = read(&app, "/api/v1/swarm").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let machine = body["data"]["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == json!(format!("node:{cold}")))
        .unwrap();
    assert_eq!(machine["state"], "offline");
    assert!(machine["load"].is_null());
}

#[tokio::test]
async fn swarm_waiting_reason_when_no_machine_online() {
    let f = common::profiled::fixture().await;
    let pool = f.db.pool().await;
    add_node(&pool, "cold", None).await;
    sqlx::query("UPDATE nodes SET last_seen_at=NULL")
        .execute(&pool)
        .await
        .unwrap();
    let app = aq_server::build_admin_router(f.state.clone());
    let (status, body) = read(&app, "/api/v1/swarm").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["waiting"]["reasons"][0]["code"],
        "no_machine_online"
    );
}

#[tokio::test]
async fn bootstrap_advertises_swarm_read_for_owner() {
    let f = common::profiled::fixture().await;
    let app = aq_server::build_admin_router(f.state.clone());
    let (_, bootstrap) = read(&app, "/api/v1/bootstrap").await;
    assert!(
        bootstrap["data"]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["name"] == "swarm.read" && v["version"] == "1" && v["enabled"] == true)
    );
}

#[tokio::test]
async fn service_machine_reports_control_and_service_state() {
    use aq_machine_control as mc;
    let now = common::profiled::NOW;
    let f = common::profiled::fixture().await;
    let pool = f.db.pool().await;
    mark_seen(&pool, f.node.node_id, now).await;
    let mut c = pool.acquire().await.unwrap();
    let caller = mc::claim_key(&mut c, f.node.node_id, "desk").await.unwrap();
    let hashes = ["a", "b"].map(|s| format!("{s}-{}", Uuid::new_v4()));
    let new = mc::NewSlot {
        base_name: "profiled-fixture",
        worker_version: "0.1.0",
        protocol_version: 1,
    };
    let at = chrono::Utc::now();
    let minted = mc::mint_slots(
        &mut c,
        &caller,
        mc::SlotRequest {
            wanted: 3,
            template: &new,
            hashes: &hashes,
        },
        at,
    )
    .await
    .unwrap();
    for m in &minted {
        mark_seen(&pool, m.node_id, now).await;
    }
    let owner: Uuid = sqlx::query_scalar("SELECT id FROM users LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    mc::set_desired(
        &mut c,
        "desk",
        mc::DesiredState::Draining,
        mc::OwnerChange {
            expected_generation: 1,
            actor: owner,
            operation_id: Uuid::new_v4(),
            now: at,
        },
    )
    .await
    .unwrap();
    let app = aq_server::build_admin_router(f.state.clone());
    let (status, body) = read(&app, "/api/v1/swarm").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let machines = body["data"]["machines"].as_array().unwrap();
    assert_eq!(machines.len(), 1, "{body}");
    let m = &machines[0];
    assert_eq!(m["id"], "desk");
    assert_eq!(m["control"]["desired"], "draining");
    assert_eq!(m["control"]["generation"], "2");
    let nodes = m["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 3);
    for n in nodes {
        assert_eq!(n["service"]["state"], "draining", "{body}");
        let codes: Vec<&Value> = n["holding"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| &h["code"])
            .collect();
        assert!(codes.contains(&&json!("worker_draining")), "{body}");
    }
}

#[tokio::test]
async fn slot_holders_are_capped_and_most_recent_first() {
    let f = common::profiled::fixture().await;
    let pool = f.db.pool().await;
    let n = aq_swarm::assemble::MAX_CANDIDATES + 3;
    for i in 0..n {
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,state,execution_deadline_ms) VALUES($1,$2,$3,$4,$5,'{}',$6)")
            .bind(Uuid::new_v4())
            .bind(Uuid::new_v4())
            .bind(f.node.node_id)
            .bind(Uuid::new_v4())
            .bind(Uuid::new_v4())
            .bind(1_000 + i as i64)
            .execute(&pool)
            .await
            .unwrap();
    }
    let mut c = pool.acquire().await.unwrap();
    let ids = [f.node.node_id];
    let query = |limit| aq_swarm::agents::Query {
        nodes: &ids,
        project: None,
        runtime: None,
        summaries: true,
        now_ms: common::profiled::NOW,
        limit,
    };
    let max = aq_swarm::assemble::MAX_CANDIDATES;
    let held = aq_swarm::agents::load(&mut c, query(max)).await.unwrap();
    assert_eq!(held.agents.len(), max);
    assert!(held.cut);
    let kept: Vec<i64> = sqlx::query_scalar("SELECT execution_deadline_ms FROM execution_attempts WHERE attempt_id=ANY($1) ORDER BY execution_deadline_ms")
        .bind(held.agents.iter().map(|(_, a)| a.attempt_id).collect::<Vec<_>>())
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(kept[0], 1_003, "the three oldest are dropped");
    let held = aq_swarm::agents::load(&mut c, query(n)).await.unwrap();
    assert_eq!((held.agents.len(), held.cut), (n, false));
}

/// The offer and worker report rate limits were removed (owner, 2026-11-13): a node and
/// its project past the old offer limits, and a node past the old 720 reports an hour,
/// show no hold, and nothing reads `history_rate_limited`.
#[tokio::test]
async fn swarm_shows_no_rate_hold_past_the_old_offer_and_report_limits() {
    let now = common::profiled::NOW;
    let f = common::profiled::fixture().await;
    let pool = f.db.pool().await;
    mark_seen(&pool, f.node.node_id, now).await;
    let project = f.selection.lineage.project_id;
    common::sealed::offers(&pool, f.node.node_id, project, now as i64 - 1_000, 31).await;
    common::sealed::spread_offers(&pool, Some(project), 210, now as i64 - 1_000).await;
    common::sealed::inventories(&pool, f.node.node_id, 721, now as i64 - 60_000).await;
    let app = aq_server::build_admin_router(f.state.clone());
    let (status, body) = read(&app, "/api/v1/swarm").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let node = body["data"]["machines"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["nodes"].as_array().unwrap())
        .find(|n| n["node"]["id"] == json!(f.node.node_id.to_string()))
        .unwrap();
    assert!(
        !node["holding"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["code"].as_str().unwrap().starts_with("history_")),
        "{node}"
    );
    let text = body.to_string();
    assert!(!text.contains("history_rate_limited"), "{text}");
    assert!(!text.contains("rate limit reached"), "{text}");
}

#[test]
fn swarm_routing_profile_is_an_additive_pinned_schema_field() {
    let generated = aq_dashboard_contract::schema_bytes();
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../protocol/dashboard-read/v1/schema.json");
    if std::env::var_os("AQ_DASHBOARD_WRITE_FIXTURES").is_some() {
        std::fs::write(&path, &generated).unwrap();
    }
    assert_eq!(std::fs::read(path).unwrap(), generated);
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../protocol/dashboard-read/v1/fixtures/swarm.json"
    ))
    .unwrap();
    let legacy: aq_dashboard_contract::Swarm =
        serde_json::from_value(fixture["data"].clone()).unwrap();
    assert!(
        legacy
            .machines
            .iter()
            .flat_map(|m| &m.nodes)
            .flat_map(|n| &n.agents)
            .all(|a| a.routing_profile.is_none())
    );
}
#[test]
fn internal_work_attention_is_an_additive_pinned_schema_kind() {
    let schema: Value = serde_json::from_slice(&aq_dashboard_contract::schema_bytes()).unwrap();
    let kinds = &schema["$defs"]["AttentionKind"]["enum"];
    assert_eq!(kinds.as_array().unwrap().last().unwrap(), "internal_work");
    // Overviews recorded before the kind existed still read.
    for fixture in [
        include_str!("../../../../protocol/dashboard-read/v1/fixtures/overview-nonempty.json"),
        include_str!("../../../../protocol/dashboard-read/v1/fixtures/overview.json"),
    ] {
        let fixture: Value = serde_json::from_str(fixture).unwrap();
        let _: aq_dashboard_contract::Overview =
            serde_json::from_value(fixture["data"].clone()).unwrap();
    }
}
/// Owner decision 2026-12-09: the published examples list open questions with
/// their task, text, choices and recommendation, and no kind the owner cannot
/// answer; they decode losslessly through the strict contract types.
#[test]
fn published_attention_examples_list_only_what_the_owner_answers() {
    use aq_dashboard_contract::{AttentionItem, Overview, attention::AttentionPage};
    let check = |items: &[AttentionItem]| {
        assert!(items.iter().all(|i| i.kind.listed() && !i.dismissible));
        let question = (items.iter().find_map(|i| i.question.as_ref())).expect("an open question");
        let recommended = question.recommended_choice.as_ref().unwrap();
        assert!(question.choices.contains(recommended));
    };
    for fixture in [
        include_str!("../../../../protocol/dashboard-read/v1/fixtures/overview-nonempty.json"),
        include_str!("../../../../protocol/dashboard-read/v1/fixtures/overview-partial.json"),
    ] {
        let fixture: Value = serde_json::from_str(fixture).unwrap();
        let overview: Overview = serde_json::from_value(fixture["data"].clone()).unwrap();
        assert_eq!(serde_json::to_value(&overview).unwrap(), fixture["data"]);
        check(&overview.attention);
        assert_eq!(
            overview.counts.needs_you.value,
            Some(overview.attention.len() as u32)
        );
    }
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../protocol/dashboard-read/v1/fixtures/attention-nonempty.json"
    ))
    .unwrap();
    let page: AttentionPage = serde_json::from_value(fixture["data"].clone()).unwrap();
    assert_eq!(serde_json::to_value(&page).unwrap(), fixture["data"]);
    check(&page.items);
    for fixture in [
        include_str!("../../../../protocol/dashboard-read/v1/fixtures/overview-empty.json"),
        include_str!("../../../../protocol/dashboard-read/v1/fixtures/overview-unknown.json"),
    ] {
        let fixture: Value = serde_json::from_str(fixture).unwrap();
        let _: Overview = serde_json::from_value(fixture["data"].clone()).unwrap();
        assert!(!fixture.to_string().contains("_owner_not_mounted"));
    }
}
/// Spec 0014 §8: placement needs no measurement, so the swarm read shows no
/// measurement hold: not for a node with a registered native runtime that
/// nothing ever measured.
#[tokio::test]
async fn a_node_nothing_measured_has_no_measurement_hold() {
    let now = common::profiled::NOW;
    let f = common::profiled::fixture().await;
    let pool = f.db.pool().await;
    let a = |id: &str| json!(common::profiled::artifact(id, id.as_bytes()));
    let (runtime, qualification) = (a("swarm-runtime"), a("swarm-runtime-qualification"));
    mark_seen(&pool, f.node.node_id, now).await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO execution_nodes(node_id,state) VALUES($1,$2) ON CONFLICT(node_id) DO UPDATE SET state=execution_nodes.state||excluded.state")
        .bind(f.node.node_id)
        .bind(json!({"native":{"request":{"runtime":runtime},"qualification":qualification}}))
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let app = aq_server::build_admin_router(f.state.clone());
    let (status, body) = read(&app, "/api/v1/swarm").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let nodes: Vec<&Value> = (body["data"]["machines"].as_array().unwrap().iter())
        .flat_map(|m| m["nodes"].as_array().unwrap())
        .collect();
    assert!(!nodes.is_empty(), "{body}");
    let measurement: Vec<&str> = (nodes.iter())
        .flat_map(|n| n["holding"].as_array().unwrap())
        .filter_map(|h| h["code"].as_str().filter(|c| c.starts_with("measurement")))
        .collect();
    assert!(measurement.is_empty(), "{body}");
}

/// Every attempt that holds a slot is listed under its own node with its
/// phase, title, times and `ran_with`; unavailable slots can exceed the listed
/// agents when an unbound allocation blocks the node; settled attempts are omitted.
#[tokio::test]
async fn swarm_lists_every_slot_holding_attempt_with_its_phase() {
    let mut f = common::profiled::fixture().await;
    let (slots, mut c) = slots::SlotPopulation::new(&mut f).await;
    let app = aq_server::build_admin_router(f.state.clone());
    let (status, body) = read(&app, "/api/v1/swarm").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    slots.assert_dashboard(&body);
    slots.assert_batch(&mut c).await;
}

/// dashboard.swarm `nodes[].repositories[]` carries each repository's seeding
/// episode: `seeding_started_at` and `ready_at` (null when unknown) and the
/// offer polls routing excluded it on the node while it was seeding.
#[tokio::test]
async fn swarm_shows_when_each_repository_started_seeding_and_became_ready() {
    use aq_server::repository_seeds::{Reported, SeedState, record};
    let f = common::profiled::fixture().await;
    let pool = f.db.pool().await;
    let node = f.node.node_id;
    let (seeded, already) = (Uuid::new_v4(), Uuid::new_v4());
    let entry = |repository_id, state| Reported {
        repository_id,
        state,
        partial: true,
        bytes: 4096,
    };
    let mut conn = pool.acquire().await.unwrap();
    let first = [entry(seeded, SeedState::Seeding)];
    record(&mut conn, node, &first).await.unwrap();
    sqlx::query(
        "UPDATE node_repository_seeds SET seeding_exclusions=3, \
         first_excluded_at=now(), last_excluded_at=now() WHERE node_id=$1",
    )
    .bind(node)
    .execute(&pool)
    .await
    .unwrap();
    let second = [
        entry(seeded, SeedState::Ready),
        entry(already, SeedState::Ready),
    ];
    record(&mut conn, node, &second).await.unwrap();
    let app = aq_server::build_admin_router(f.state.clone());
    let (status, body) = read(&app, "/api/v1/swarm").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let swarm: aq_dashboard_contract::Swarm =
        serde_json::from_value(body["data"].clone()).expect("the contract decodes it");
    let listed = (swarm.machines.iter())
        .flat_map(|m| &m.nodes)
        .find(|n| n.node.id == node)
        .expect("the node is listed");
    let find = |id| {
        (listed.repositories.iter())
            .find(|r| r.repository_id == id)
            .unwrap_or_else(|| panic!("{id} listed: {body}"))
    };
    let seeded = find(seeded);
    assert!(seeded.seeding_started_at.is_some() && seeded.ready_at.is_some());
    assert!(seeded.seeding_started_at.as_ref().unwrap().0 <= seeded.ready_at.as_ref().unwrap().0);
    assert_eq!(seeded.seeding_exclusions, 3);
    assert!(seeded.last_seeding_exclusion_at.is_some());
    let already = find(already);
    assert!(already.seeding_started_at.is_none() && already.ready_at.is_some());
    assert_eq!(already.seeding_exclusions, 0);
    assert!(already.last_seeding_exclusion_at.is_none());
    // Unknown times are published as null, not omitted.
    let raw = (body["data"]["machines"].as_array().unwrap().iter())
        .flat_map(|m| m["nodes"].as_array().unwrap())
        .flat_map(|n| n["repositories"].as_array().unwrap())
        .find(|r| r["repository_id"] == json!(already.repository_id))
        .unwrap();
    assert_eq!(raw["seeding_started_at"], Value::Null, "{raw}");
    assert!(raw.as_object().unwrap().contains_key("seeding_started_at"));

    // The pinned dashboard-read schema publishes both fields.
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../protocol/dashboard-read/v1/schema.json");
    let schema: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let properties = &schema["$defs"]["NodeRepository"]["properties"];
    for field in ["seeding_started_at", "ready_at", "seeding_exclusions"] {
        assert!(properties.get(field).is_some(), "{field}: {properties}");
    }
}
