use super::{TEMPLATE, admit_web, docker_local, full_work, offered, placed, unpin};
use crate::common::{
    native_offer::{Case, assembled, poll, post},
    presence, roles, selection,
};
use aq_admission::{
    control::{ControlReply, decode_reply},
    scoped_presence::InventoryV2,
    transport::{Register, TransportDocument, WorkerIdentity},
};
use aq_playbook_domain::supervisor_digest::{WorkerScope, store};
use aq_server::{AppState, agent_access::supervisor_conversation::digest_in};
use serde_json::{Value, json};
use std::{sync::Arc, sync::atomic::Ordering};
use tower::ServiceExt;
use uuid::Uuid;

const ENVIRONMENT: &str = "example.web@2";
const MACHINE: &str = "environment-worker";

async fn worker(state: &AppState, credential: &str, path: &str, body: Value) -> Value {
    let response = post(state, credential, path, body.to_string().into_bytes()).await;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1_048_576)
        .await
        .unwrap();
    assert_eq!(status, 200, "{path}: {}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

async fn enroll(c: &Case) -> (Uuid, String) {
    let env = &c.env.env;
    let now = (env.state.clock)();
    let code = Uuid::new_v4().to_string();
    env.state
        .store
        .create_enrollment(
            &aq_server::tokens::verifier(&code),
            c.env.actor,
            now,
            now + chrono::Duration::minutes(5),
        )
        .await
        .unwrap();
    let enrolled = worker(
        &env.state,
        "",
        "/v1/worker/enroll",
        json!({
            "code": code, "name": MACHINE, "worker_version": "test", "protocol_version": 1
        }),
    )
    .await;
    let enrolled: aq_protocol::EnrollResponse = serde_json::from_value(enrolled).unwrap();
    (enrolled.node_id, enrolled.credential)
}

async fn register(c: &Case, credential: &str, identity: &WorkerIdentity) {
    let env = &c.env.env;
    let original: Value = sqlx::query_scalar(
        "SELECT state#>'{native,request}' FROM execution_nodes WHERE node_id=$1",
    )
    .bind(env.node)
    .fetch_one(&env.pool)
    .await
    .unwrap();
    let mut request: Register = serde_json::from_value(original).unwrap();
    request.identity = identity.clone();
    request.operation_id = Uuid::new_v4();
    let response = aq_server::build_worker_router(env.state.clone())
        .oneshot(
            axum::http::Request::post("/v1/worker/profiled/register")
                .header("authorization", format!("Bearer {credential}"))
                .header(aq_admission::node_slots::SLOTS_HEADER, "2")
                .body(axum::body::Body::from(
                    serde_json::to_vec(&TransportDocument::Register(request)).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

async fn control(c: &Case, action: &str, generation: u64) {
    let operation_id = Uuid::new_v4();
    let (status, body) = selection::call(&c.env.env.app, "/api/v1/actions", Some(json!({
        "operation_id": operation_id, "kind": action,
        "subject": {"type": "machine", "id": MACHINE}, "expected_versions": {},
        "payload": {"operation_id": operation_id, "machine": MACHINE, "expected_generation": generation.to_string()}
    })), "owner@localhost").await;
    assert!(status.is_success(), "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
}

async fn publish(state: &AppState, credential: &str, inventory: &mut InventoryV2) {
    inventory.operation_id = Uuid::new_v4();
    worker(
        state,
        credential,
        "/v1/worker/profiled/inventory-v2",
        json!(inventory),
    )
    .await;
    inventory.sequence += 1;
}

async fn bind(c: &Case, expected: u64, nodes: &[Uuid]) {
    let env = &c.env.env;
    let mut binding = env.body.clone();
    binding["allowed_environments"] = json!([roles::ENVIRONMENT, ENVIRONMENT]);
    binding["default_environment"] = json!(ENVIRONMENT);
    binding["allow_enrolled_nodes"] = json!(false);
    binding["allowed_worker_groups"] = json!([]);
    binding["allowed_node_ids"] = json!(nodes);
    let (status, body) = selection::call(
        &env.app,
        &selection::path(),
        Some(json!({
            "operation_id": Uuid::new_v4(), "expected_revision": expected, "binding": binding
        })),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{body}");
}

async fn digest(c: &Case, delivered: usize) -> String {
    let env = &c.env.env;
    let tick = store::tick(
        &env.pool,
        (env.state.clock)().timestamp_millis(),
        WorkerScope {
            #[cfg(feature = "project_environments")]
            boot: None,
            projects: &env.state.config.projects,
            offline_after_secs: env.state.config.workers.offline_after_secs,
        },
        false,
        std::collections::BTreeSet::new(),
        async |_| Vec::new(),
        digest_in,
    )
    .await
    .unwrap();
    assert_eq!(
        tick,
        store::Tick {
            composed: 1,
            delivered
        }
    );
    sqlx::query_scalar(
        "SELECT m.body FROM mailbox_messages m JOIN supervisor_conversation_ids i ON m.thread_id=i.inbox_id
         WHERE i.project_id=$1 ORDER BY m.cursor DESC LIMIT 1",
    ).bind(c.env.lineage.project_id).fetch_one(&env.pool).await.unwrap()
}

// Placement and Work must agree even when the raw inventory has a long TTL.
async fn serves_project(c: &Case, harness: &str) -> bool {
    let env = &c.env.env;
    let binding: Value =
        sqlx::query_scalar("SELECT binding FROM project_execution_bindings WHERE project_id=$1")
            .bind(c.env.lineage.project_id)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    let binding = serde_json::from_value(binding).unwrap();
    let catalog = aq_environments::Catalog::load(
        &env.pool,
        &aq_environments::BootEnvironments::new([], None),
    )
    .await
    .unwrap();
    let scope = aq_environments::WorkerScope {
        binding: &binding,
        projects: &env.state.config.projects,
        offline_after_secs: env.state.config.workers.offline_after_secs,
        harnesses: Some(&[harness.to_owned()]),
    };
    aq_environments::served(
        &env.pool,
        &catalog,
        scope,
        ENVIRONMENT,
        &[],
        (env.state.clock)().timestamp_millis(),
    )
    .await
    .unwrap()
}

async fn readiness(c: &Case) -> Value {
    full_work(c, c.env.lineage.task_id).await["readiness"].clone()
}

#[tokio::test]
async fn work_and_supervisor_recheck_the_worker_that_returns_with_the_exact_environment() {
    let subscriber = tracing_subscriber::fmt()
        .with_test_writer()
        .with_env_filter("aq_refusal=debug,aq_server::profiled_execution=debug")
        .finish();
    let _trace = tracing::subscriber::set_default(subscriber);
    let presence::Case { mut c, mut request } = presence::setup().await;
    let boot = docker_local(&mut c).await;
    admit_web(&c, "2", &boot).await;
    unpin(&c).await;
    let (pool, time, original) = (
        c.env.env.pool.clone(),
        c.env.env.time.clone(),
        c.env.env.node,
    );
    let project = c.env.lineage.project_id;
    bind(&c, 2, &[original]).await;

    // Plant one fleet sample and enable the project digest. The worker paths below
    // own all inventory and machine-control changes.
    let now = time.load(Ordering::SeqCst);
    sqlx::query("UPDATE supervisor_controls c SET enabled=TRUE,profile='{}',approved_by=$2
        FROM supervisor_conversation_ids i WHERE c.conversation_id=i.conversation_id AND i.project_id=$1")
        .bind(project).bind(c.env.actor).execute(&pool).await.unwrap();
    aq_role_settings::save_supervisor_limits(
        aq_role_settings::Writer::new(&pool, c.env.actor, now).edit(0, Uuid::new_v4()),
        &aq_role_settings::supervisor::SupervisorLimits {
            digest_interval_ms: 1000,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let minute = now / 60_000 * 60_000;
    sqlx::query("INSERT INTO performance_fleet_minutes(minute_ms,observed_at_ms,inventory_complete,ready_count,ready_accuracy,ready_by_project)
        VALUES($1,$2,TRUE,1,'exact',$3)")
        .bind(minute).bind(now).bind(json!({project.to_string(): 1})).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO performance_machine_minutes VALUES($1,$2,$2,'online',2,0,2,0)")
        .bind(minute)
        .bind(MACHINE)
        .execute(&pool)
        .await
        .unwrap();

    // No worker has asked for work. A direct Work read and the independent
    // inventory sweep must agree, including after the sweep restarts.
    let task = c.env.lineage.task_id;
    let before = readiness(&c).await;
    assert_eq!(
        before["reasons"][0]["code"], "no_node_has_environment",
        "{before}"
    );
    let mut timestamps = vec![];
    for _ in 0..2 {
        let mut scan = aq_server::agent_access::human::placement::Sweep::default();
        scan.tick(&c.env.env.state).await.unwrap();
        let observed: (String,i64) = sqlx::query_as("SELECT refusal->>'code',recorded_at_ms FROM task_offer_refusals WHERE task_id=$1 AND project_id=$2")
            .bind(task).bind(project).fetch_one(&pool).await.unwrap();
        assert_eq!(observed.0, "no_node_has_environment");
        timestamps.push(observed.1);
    }
    assert_eq!(timestamps[0], timestamps[1]);
    let attempts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(attempts, 0);
    let (status, body) = poll(&c).await;
    assert_eq!(status, 200, "{body}");
    assert!(offered(&body).is_empty(), "{body}");
    assembled(&c).await;
    let absent = readiness(&c).await["reasons"][0].clone();
    assert_eq!(absent["code"], "no_node_has_environment", "{absent}");
    assert_eq!(absent["environment"], ENVIRONMENT);
    assert!(digest(&c, 1).await.contains("no_node_has_environment"));

    let (node, credential) = enroll(&c).await;
    // Qualify the arriving worker for the fixture credential without changing
    // its project authorization.
    let env = &mut c.env.env;
    let mut config = (*env.state.config).clone();
    let mut intelligence = config.intelligence.as_ref().unwrap().config.clone();
    intelligence.revision += 1;
    intelligence.credentials[0].allowed_node_ids.push(node);
    selection::replace_startup_registry(&mut config, intelligence.load().unwrap());
    env.state.config = Arc::new(config);
    env.app = aq_server::build_admin_router(env.state.clone());
    let (status, body) = selection::call(
        &env.app,
        "/api/intelligence/register",
        Some(json!({})),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let state = env.state.clone();

    let mut arriving = request.clone();
    arriving.ttl_ms = 10_000;
    arriving.identity = WorkerIdentity {
        node_id: node,
        boot_id: Uuid::new_v4(),
    };
    let _slots = worker(
        &state,
        &credential,
        "/v1/worker/slots",
        json!({"schema_version": 1, "machine_key": MACHINE, "slots": 1}),
    )
    .await;
    register(&c, &credential, &arriving.identity).await;
    control(&c, "worker.drain", 1).await;
    let machine = worker(
        &state,
        &credential,
        "/v1/worker/control",
        json!({"schema_version": 2}),
    )
    .await;
    assert_eq!(machine["desired"], "draining");
    assert_eq!(machine["slots"], 2);
    worker(
        &state,
        &credential,
        "/v1/worker/environments/ready",
        json!({"ready": [TEMPLATE]}),
    )
    .await;
    time.fetch_add(1000, Ordering::SeqCst);
    let expires = time.load(Ordering::SeqCst) + arriving.ttl_ms as i64;
    let mut request_on_arrival = c.request.clone();
    request_on_arrival.identity = arriving.identity.clone();
    request_on_arrival.inventory_sequence = arriving.sequence;
    request_on_arrival.operation_id = Uuid::new_v4();
    publish(&state, &credential, &mut arriving).await;
    let listed: Value = sqlx::query_scalar(
        "SELECT snapshot->'harnesses' FROM intelligence_node_snapshots WHERE node_id=$1",
    )
    .bind(node)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["environment"]["id"] == "example.web" && h["environment"]["version"] == "2")
    );
    let response = worker(
        &state,
        &credential,
        "/v1/worker/profiled/poll",
        json!(request_on_arrival),
    )
    .await;
    assert!(
        matches!(decode_reply(response.to_string().as_bytes()).unwrap(), ControlReply::Poll(page) if page.offers.is_empty())
    );

    let held = readiness(&c).await["reasons"][0].clone();
    assert_eq!(held["code"], "environment_workers_ineligible", "{held}");
    assert_eq!(held["environment"], ENVIRONMENT);
    assert_eq!(
        held["capacity"],
        json!({
            "reporting_nodes": 1, "draining_nodes": 1, "stopped_nodes": 0, "unauthorized_nodes": 1,
            "offer_held_nodes": 0, "eligible_nodes": 0, "eligible_idle_slots": 0
        })
    );
    let mail = digest(&c, 1).await;
    for fact in [
        "Machine draining: 1",
        "Missing project authorization: 1",
        "0 project-eligible idle slots",
        "Fleet sample: 2 free slots",
    ] {
        assert!(mail.contains(fact), "{fact}: {mail}");
    }
    time.fetch_add(1000, Ordering::SeqCst);
    assert_eq!(digest(&c, 0).await, mail);
    let (revision, authorized): (i64, Value) = sqlx::query_as(
        "SELECT revision,binding->'allowed_node_ids' FROM project_execution_bindings WHERE project_id=$1"
    ).bind(project).fetch_one(&pool).await.unwrap();
    assert_eq!((revision, authorized), (3, json!([original])));

    time.fetch_add(1000, Ordering::SeqCst);
    control(&c, "worker.start", 2).await;
    assert!(
        !serves_project(&c, &boot.harness).await,
        "unauthorized worker"
    );
    let held = readiness(&c).await["reasons"][0].clone();
    assert_eq!(held["capacity"]["draining_nodes"], 0, "{held}");
    assert_eq!(held["capacity"]["unauthorized_nodes"], 1, "{held}");
    assert!(
        digest(&c, 1)
            .await
            .contains("Missing project authorization: 1")
    );

    time.fetch_add(1000, Ordering::SeqCst);
    bind(&c, 3, &[original, node]).await;
    assert!(serves_project(&c, &boot.harness).await);
    assert!(!serves_project(&c, "not-installed").await);
    // An open Graph prerequisite still prevents this task from being runnable.
    c.mode.store(15, Ordering::SeqCst);
    let waiting = readiness(&c).await;
    assert_eq!(waiting["state"], "waiting", "{waiting}");
    assert!(
        waiting["reasons"].as_array().unwrap().is_empty(),
        "{waiting}"
    );
    let mail = digest(&c, 1).await;
    assert!(mail.contains("2 project-eligible idle slots"), "{mail}");
    assert!(mail.contains("Missing project authorization: 0"), "{mail}");
    c.mode.store(0, Ordering::SeqCst);

    time.store(expires, Ordering::SeqCst);
    assert!(
        !serves_project(&c, &boot.harness).await,
        "expired inventory"
    );
    worker(
        &state,
        &credential,
        "/v1/worker/control",
        json!({"schema_version": 2}),
    )
    .await;
    assert_eq!(readiness(&c).await["reasons"][0], absent);
    assert!(digest(&c, 1).await.contains("no_node_has_environment"));

    time.fetch_add(1000, Ordering::SeqCst);
    control(&c, "worker.drain", 3).await;
    publish(&state, &credential, &mut arriving).await;
    assert!(!serves_project(&c, &boot.harness).await, "draining worker");
    let original_credential = c.env.env.credential.clone();
    worker(
        &state,
        &original_credential,
        "/v1/worker/environments/ready",
        json!({"ready": [TEMPLATE]}),
    )
    .await;
    c.request.inventory_sequence = request.sequence;
    publish(&state, &original_credential, &mut request).await;
    assert_eq!(readiness(&c).await["state"], "ready");
    let mail = digest(&c, 1).await;
    assert!(
        mail.contains("1 project-eligible workers with 1 project-eligible idle slots"),
        "{mail}"
    );
    assert!(mail.contains("Machine draining: 1"), "{mail}");

    // The eligibility change was missed by any earlier sweep. The new
    // process must clear this same wait before another worker polls.
    let mut restarted = aq_server::agent_access::human::placement::Sweep::default();
    restarted.tick(&c.env.env.state).await.unwrap();
    assert!(
        aq_role_settings::refusals::shown(&pool, task)
            .await
            .is_none()
    );
    // A different owner can record a new reason while placement is healthy.
    let refusal = aq_role_settings::refusals::OfferRefusal::RouteApprovalMissing;
    aq_role_settings::refusals::record(
        &pool,
        aq_role_settings::refusals::RefusedTask { task, project },
        &refusal,
        expires,
    )
    .await;
    restarted.tick(&c.env.env.state).await.unwrap();
    assert_eq!(
        aq_role_settings::refusals::shown(&pool, task)
            .await
            .unwrap()["code"],
        refusal.code()
    );
    aq_role_settings::refusals::clear(&pool, task).await;

    // The clock advance also aged the fixture's independent provider observation.
    let registry: i64 =
        sqlx::query_scalar("SELECT revision FROM intelligence_registry WHERE singleton")
            .fetch_one(&pool)
            .await
            .unwrap();
    let (status, body) = selection::call(
        &c.env.env.app,
        "/api/intelligence/observations",
        Some(json!({
            "operation_id": Uuid::new_v4(),
            "expected_revision": registry,
            "sequence": 2,
            "scope": c.env.input.observations[0].scope,
            "state": "available",
            "ttl_ms": 30_000,
            "cooldown_ms": 0,
        })),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{body}");

    c.request.operation_id = Uuid::new_v4();
    let (status, body) = poll(&c).await;
    assert_eq!(status, 200, "{body}");
    let attempts = if offered(&body).is_empty() {
        assembled(&c).await;
        c.request.operation_id = Uuid::new_v4();
        let (status, body) = poll(&c).await;
        assert_eq!(status, 200, "{body}");
        offered(&body)
    } else {
        offered(&body)
    };
    assert_eq!(attempts.len(), 1);
    assert_eq!(placed(&c, attempts[0]).await, ENVIRONMENT);
}
