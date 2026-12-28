//! Self-healing, end to end and simulated (owner decision 19d10804, option c4:
//! a simulated run in tests replaces the live exercise). One in-process run of
//! the whole loop against PostgreSQL, on a controllable clock, with no sleeps:
//!
//! a worker build with a product fault holds work on two machines; the
//! repeated failure signature files exactly one top-priority fix task in
//! Graph, and later failures attach to it; an agent finishes the fix and the
//! forge merges it, which lands the repair; the global supervisor starts a
//! worker rollout of the merge commit; the host updates the canary, an agent
//! on the canary finishes with a recorded result, the rollout verifies that
//! and updates the other machine; the held work is released and completes.
//! No owner action happens anywhere in the loop.
//!
//! The variant merges a fix that does not work. No agent on the canary
//! records a successful result by the verification deadline, so the rollout
//! rolls the canary back by itself and never touches the other machine. The
//! held work stays held, and its stalled hold escalates to root-cause work.
//!
//! Real server code: the recovery repair tick (observe, file, attach, land),
//! the supervisor command `worker.rollout.start` with a real session
//! credential, the worker rollout tick (host spool, canary proof, fleet,
//! rollback) and the task hold triggers. Simulated: the worker nodes (machine
//! reports, attempts, started receipts, results), the host's update receiver,
//! Graph, the forge and the agents.
use crate::common::supervisor::{supervised, supervisor_token};
use aq_dashboard_contract::{RecoveryIncident, SlotAvailabilityReport, UnavailableSlot};
use aq_host_control::{Outcome, Receipt, Request as HostRequest, spool::Spool};
use aq_role_settings as settings;
use aq_server::{
    AppState,
    agent_access::{AgentAccessConfig, Runtime},
    config::Config,
    identity::verifier_from_config,
    test_support::{self, TestDb},
};
use axum::{Router, extract::State, response::IntoResponse};
use chrono::{TimeZone, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    collections::BTreeMap,
    path::Path,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
};
use uuid::Uuid;

/// Simulated wall clock at the failure injection, in milliseconds.
const T0: i64 = 1_800_000_000_000;
/// The build every machine runs when the fault appears.
const OLD: &str = "0123456789abcdef0123456789abcdef01234567";
/// The exact cause the faulty build's reconciliation reports.
const CAUSE: &str = "3 recovery passes used: invalid candidate Git tree";
const SIGNATURE: &str = "recovery_exhausted: invalid candidate Git tree";
/// The server's supervisor tick (row retention runs the repair loop each minute).
const MINUTE: i64 = 60_000;
/// The settle tick of `server_control::run` drives the rollout every 5 s.
const SETTLE: i64 = 5_000;
/// How long the host takes to install a worker revision on one machine.
const INSTALL_MS: i64 = 90_000;
/// How long the simulated fix agent works, and an ordinary agent.
const FIX_AGENT_MS: i64 = 6 * MINUTE;
const AGENT_MS: i64 = 3 * MINUTE;
/// Review and checks before the forge merges the fix.
const MERGE_MS: i64 = 2 * MINUTE;
/// Supervisor Setting `server_control_timeout_ms`: the rollout's step and
/// canary verification deadline.
const STEP_TIMEOUT_MS: i64 = 5 * MINUTE;

/// One AQ worker node, as the simulated node service runs it.
struct Node {
    id: Uuid,
    machine: &'static str,
    boot: Uuid,
    build: String,
    /// Slots its exhausted recovery holds, with the work they hold.
    held: Vec<Held>,
}

#[derive(Clone, Copy, Debug)]
struct Held {
    task: Uuid,
    attempt: Uuid,
    slot: u32,
    since: i64,
}

/// A simulated agent: it recorded its started receipt and records a result
/// with `success` at `done_at`.
struct Agent {
    task: Uuid,
    attempt: Uuid,
    node: Uuid,
    done_at: i64,
    success: bool,
    done: bool,
}

/// A Graph service stand-in: creates nodes and replays a receipt for a
/// repeated idempotency key, as Graph does.
#[derive(Default)]
struct Graph {
    tasks: BTreeMap<Uuid, Value>,
    receipts: BTreeMap<String, Value>,
    posts: usize,
}
type SharedGraph = Arc<Mutex<Graph>>;

async fn graph_mutations(
    State(graph): State<SharedGraph>,
    axum::extract::Path(workspace): axum::extract::Path<Uuid>,
    axum::Json(body): axum::Json<Value>,
) -> axum::response::Response {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../protocol/agent-access/v1/fixtures/qualified-graph.json"
    ))
    .unwrap();
    let template = &fixture["nodes"][Uuid::from_u128(1).to_string()];
    let mut graph = graph.lock().unwrap();
    graph.posts += 1;
    let key = body["idempotency_key"].as_str().unwrap().to_owned();
    if let Some(receipt) = graph.receipts.get(&key) {
        let receipt = receipt.clone();
        return ([("X-AQ-Graph-API-Version", "1")], axum::Json(receipt)).into_response();
    }
    let mut results = Vec::new();
    for op in body["operations"].as_array().unwrap() {
        assert_eq!(op["op"], "create_node", "{op}");
        let mut node = template.clone();
        for field in [
            "id",
            "kind",
            "title",
            "body",
            "acceptance_criteria",
            "labels",
            "task_state",
            "metadata",
        ] {
            node[field] = op[field].clone();
        }
        node["workspace_id"] = json!(workspace);
        node["version"] = json!(1);
        node["content_revision"] = json!(1);
        node["created_by"] = json!("aq-server");
        let id: Uuid = op["id"].as_str().unwrap().parse().unwrap();
        graph.tasks.insert(id, node.clone());
        results.push(node);
    }
    let receipt = json!({"change_set_id": Uuid::new_v4(), "results": results});
    graph.receipts.insert(key, receipt.clone());
    ([("X-AQ-Graph-API-Version", "1")], axum::Json(receipt)).into_response()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=agent",
            "-c",
            "user.email=agent@example.test",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

struct World {
    _db: TestDb,
    pool: PgPool,
    state: AppState,
    /// The machine router with the owner bridge, as supervisors reach it.
    machine: Router,
    now: Arc<AtomicI64>,
    spool: tempfile::TempDir,
    forge: tempfile::TempDir,
    _checkout: tempfile::TempDir,
    _secrets: tempfile::TempDir,
    _graph: tokio::task::JoinHandle<()>,
    graph: SharedGraph,
    project: Uuid,
    nodes: Vec<Node>,
    /// Builds whose node service reconciles the exhausted recovery.
    fixed: Vec<String>,
    /// Held work its node has released, waiting for a new attempt.
    released: Vec<(usize, Held)>,
    agents: Vec<Agent>,
    /// Host requests in progress and when the host finishes each.
    installing: Vec<(HostRequest, i64)>,
    /// Simulated time of each stage boundary.
    marks: Vec<(&'static str, i64)>,
}

impl World {
    async fn new() -> Self {
        let db = TestDb::create().await;
        let store = db.store().await;
        let started = Utc.timestamp_millis_opt(T0).unwrap();
        store
            .bootstrap_owner("owner@localhost", "dev", "owner@localhost", started)
            .await
            .unwrap();
        let pool = db.pool().await;
        let owner: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE role='owner'")
            .fetch_one(&pool)
            .await
            .unwrap();

        // The forge: main holds the build every machine runs.
        let forge = tempfile::tempdir().unwrap();
        git(forge.path(), &["init", "--quiet", "-b", "main"]);
        git(
            forge.path(),
            &["commit", "--quiet", "--allow-empty", "-m", "release"],
        );
        let checkout = tempfile::tempdir().unwrap();
        git(
            checkout.path(),
            &["clone", "--quiet", forge.path().to_str().unwrap(), "."],
        );

        // Graph, reached with an ordinary service credential.
        let graph = SharedGraph::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let service = Router::new()
            .route(
                "/v1/workspaces/{workspace}/mutations",
                axum::routing::post(graph_mutations),
            )
            .with_state(graph.clone());
        let graph_task = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
        let secrets = tempfile::tempdir().unwrap();
        let token_file = secrets.path().join("graph-token");
        std::fs::write(&token_file, format!("graph-service-{}", "0".repeat(40))).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let runtime = Runtime::new(&AgentAccessConfig {
            mutation_actor_id: None,
            graph_url: origin,
            graph_token_file: token_file,
            credential_ttl_ms: 10_000,
        })
        .await
        .unwrap();

        let spool = tempfile::tempdir().unwrap();
        let config: Config = toml::from_str(&format!(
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
[host_control]
spool_dir={:?}
repository={:?}
fetch=false
worker_rollout_enabled=true
"#,
            spool.path().display().to_string(),
            checkout.path().display().to_string()
        ))
        .unwrap();
        let now = Arc::new(AtomicI64::new(T0));
        let clock = {
            let now = now.clone();
            Arc::new(move || {
                Utc.timestamp_millis_opt(now.load(Ordering::SeqCst))
                    .unwrap()
            })
        };
        let state = AppState {
            internal_work: Default::default(),
            identity: verifier_from_config(&config.auth, reqwest::Client::new()),
            config: Arc::new(config),
            store,
            clock,
            agent_access: Some(Arc::new(runtime)),
            source_retention: None,
        };
        let machine = aq_server::build_worker_router_with_owner_app(
            state.clone(),
            aq_server::build_admin_router(state.clone()),
        );

        // Two machines, each with one node on the faulty build and a hosted
        // update receiver.
        let mut nodes = Vec::new();
        for machine in ["canary-host", "fleet-host"] {
            let node = Node {
                id: Uuid::new_v4(),
                machine,
                boot: Uuid::new_v4(),
                build: OLD.into(),
                held: Vec::new(),
            };
            sqlx::query(
                "INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at,machine_key,slot)
                 VALUES ($1,$2,$1::text,$3,1,now(),$2,1)",
            )
            .bind(node.id)
            .bind(machine)
            .bind(format!("0.1.0+{OLD}"))
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO delegated_node_boots(node_id,boot_id,registration) VALUES($1,$2,'{}')",
            )
            .bind(node.id)
            .bind(node.boot)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO worker_diagnostic_receivers(node_id,seen_at_ms,version,features)
                 VALUES ($1,$2,1,'[\"receiver_update_v1\"]')",
            )
            .bind(node.id)
            .bind(T0)
            .execute(&pool)
            .await
            .unwrap();
            nodes.push(node);
        }

        // The AQ project that repairs are filed in, bound to its Graph workspace.
        let (project, workspace) = (Uuid::new_v4(), Uuid::new_v4());
        let binding = json!({"schema_version":1,"project_id":project,"name":"AQ","enabled":true,
            "repository_id":Uuid::new_v4(),"repository_binding_generation":1,
            "repository_adapter_reference":"aq.git.configured","graph_adapter_reference":"aq.graph.configured",
            "graph_workspace_id":workspace,"allowed_node_ids":[nodes[0].id,nodes[1].id],
            "allowed_worker_groups":[],"allowed_environments":["confined-worktree"],
            "policy":{"identity":"aq-policy","revision":"1","digest":aq_session_protocol::Digest::of(b"aq-policy")},
            "context":[],"ceilings":{"permissions":[],"context_bytes":8192,"wall_time_ms":60000,
            "memory_bytes":268435456,"cpu_millis":60000,"process_limit":8,"cost_limit_microunits":null,
            "currency":null,"require_hard_cost_enforcement":false}});
        let typed: aq_server::project_bindings::domain::ProjectBinding =
            serde_json::from_value(binding).unwrap();
        typed.validate(&Default::default()).unwrap();
        let observed = aq_server::project_bindings::domain::BindingObservation {
            repository_id: typed.repository_id,
            graph_workspace_id: workspace,
            repository_adapter_reference: "aq.git.configured".into(),
            graph_adapter_reference: "aq.graph.configured".into(),
            repository: aq_server::project_bindings::domain::ExternalStatus::Verified,
            graph: aq_server::project_bindings::domain::ExternalStatus::Verified,
            repository_generation: Some(1),
            observed_at_ms: T0 as u64,
            expires_at_ms: T0 as u64 + 30_000,
        };
        sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,$3,$4)")
            .bind(project).bind(serde_json::to_value(&typed).unwrap()).bind(T0).bind(json!(observed))
            .execute(&pool).await.unwrap();

        // Standing configuration made before the fault: deployment is on and
        // repairs are filed in the AQ project. Nothing below is an owner step.
        let (mut limits, revision) = settings::supervisor_limits(&pool).await.unwrap();
        limits.server_deploy_enabled = 1;
        limits.repair_project = Some(project);
        limits.server_control_timeout_ms = STEP_TIMEOUT_MS as u64;
        settings::save_supervisor_limits(
            settings::Writer::new(&pool, owner, T0).edit(revision, Uuid::new_v4()),
            &limits,
        )
        .await
        .unwrap();

        World {
            _db: db,
            pool,
            state,
            machine,
            now,
            spool,
            forge,
            _checkout: checkout,
            _secrets: secrets,
            _graph: graph_task,
            graph,
            project,
            nodes,
            fixed: Vec::new(),
            released: Vec::new(),
            agents: Vec::new(),
            installing: Vec::new(),
            marks: vec![("failure injected", T0)],
        }
    }

    fn at(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }

    fn mark(&mut self, stage: &'static str) {
        let at = self.at();
        self.marks.push((stage, at));
    }

    /// Prints the simulated duration of each stage and returns them.
    fn timings(&self) -> Vec<(&'static str, i64)> {
        println!("self-healing simulated timeline (clock starts at the failure injection):");
        let mut stages = Vec::new();
        for pair in self.marks.windows(2) {
            let ((_, from), (stage, to)) = (pair[0], pair[1]);
            println!(
                "  +{:>5}s  {:<28} {:>4}s",
                (to - T0) / 1000,
                stage,
                (to - from) / 1000
            );
            stages.push((stage, to - from));
        }
        let last = self.marks.last().unwrap().1;
        println!("  total {}s simulated", (last - T0) / 1000);
        stages
    }

    /// A new attempt of `task` on node `node`, as the scheduler's offer
    /// records it: the attempt captures the node's running build.
    async fn attempt(&self, task: Uuid, node: usize) -> Uuid {
        let attempt = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,state)
             VALUES ($1,$2,$3,$4,$5,'{}')",
        )
        .bind(attempt)
        .bind(task)
        .bind(self.nodes[node].id)
        .bind(Uuid::new_v4())
        .bind(Uuid::new_v4())
        .execute(&self.pool)
        .await
        .unwrap();
        attempt
    }

    /// Work that the faulty build's exhausted recovery holds: an attempt in
    /// `slot` of `node` and the task hold the server records for it.
    async fn hold(&mut self, node: usize, slot: u32) -> Held {
        let task = Uuid::new_v4();
        let attempt = self.attempt(task, node).await;
        let since = self.at();
        sqlx::query(
            "INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at)
             VALUES ($1,$2,1,$3,'recovery_retry',$4,'Recovery remains pending',to_timestamp($5::bigint/1000.0))",
        )
        .bind(Uuid::new_v4())
        .bind(task)
        .bind(self.project)
        .bind(attempt)
        .bind(since)
        .execute(&self.pool)
        .await
        .unwrap();
        let held = Held {
            task,
            attempt,
            slot,
            since,
        };
        self.nodes[node].held.push(held);
        held
    }

    /// Starts a simulated agent on `node`: its started receipt now, its
    /// result after `ms`.
    async fn start_agent(&mut self, task: Uuid, node: usize, ms: i64, success: bool) -> Uuid {
        let attempt = self.attempt(task, node).await;
        // The started receipt as the receipt table stores it; like the result
        // below, only the fields readers use are seeded, past the guard that
        // checks the whole launch.
        let body = serde_json::to_vec(&json!({"recorded_at_ms": self.at()})).unwrap();
        let mut tx = self.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO profiled_started_receipts(attempt_id,node_id,operation_id,request_bytes,request_digest,receipt_bytes,before_record_revision) VALUES($1,$2,$3,$4,encode(sha256($4),'hex'),$4,1)")
            .bind(attempt).bind(self.nodes[node].id).bind(Uuid::new_v4()).bind(body)
            .execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        self.agents.push(Agent {
            task,
            attempt,
            node: self.nodes[node].id,
            done_at: self.at() + ms,
            success,
            done: false,
        });
        attempt
    }

    /// The agent's result report and result head, as the result pipeline
    /// leaves them. Only the fields that readers use are seeded, so the
    /// table guards that check the whole launch are bypassed for this write.
    async fn record_result(&self, attempt: Uuid, node: Uuid, success: bool) {
        let report = Uuid::new_v4();
        let mut tx = self.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        let outcome = if success { "success" } else { "failure" };
        sqlx::query("INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,report_bytes,report_digest,receipt_bytes,outcome_artifact_id)
                     SELECT $1,$2,$3,$4,body,encode(sha256(body),'hex'),
                            convert_to(jsonb_build_object('recorded_at_ms',$5::bigint)::text,'UTF8'),$4
                     FROM (SELECT convert_to(jsonb_build_object('outcome',$6::text)::text,'UTF8') AS body) report")
            .bind(report).bind(attempt).bind(node).bind(Uuid::new_v4()).bind(self.at()).bind(outcome)
            .execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO profiled_result_heads(attempt_id,report_id) VALUES($1,$2)")
            .bind(attempt)
            .bind(report)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    /// Every node's machine report from its running boot, through the same
    /// recorder as `POST /v1/worker/machine`. A build that fixes the fault
    /// reconciles its exhausted recovery first: it archives the held attempt
    /// and releases its claim, which frees the slot.
    async fn report(&mut self, index: usize) {
        let now = self.at();
        if self.fixed.contains(&self.nodes[index].build) {
            for held in std::mem::take(&mut self.nodes[index].held) {
                sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
                    .bind(held.attempt)
                    .execute(&self.pool)
                    .await
                    .unwrap();
                self.released.push((index, held));
            }
        }
        let node = &self.nodes[index];
        let mut report: aq_swarm::machine::MachineReport = serde_json::from_str(include_str!(
            "../../../../protocol/worker-machine/v1/fixtures/report-linux.json"
        ))
        .unwrap();
        report.machine.key = Some(node.machine.into());
        report.observed_at_ms = now as u64;
        report.sandbox_admission = None;
        report.slot_availability = Some(SlotAvailabilityReport {
            node_id: node.id,
            boot_id: node.boot,
            observed_at_ms: now as u64,
            unavailable: node
                .held
                .iter()
                .map(|held| UnavailableSlot {
                    slot: held.slot,
                    code: "recovery_exhausted".into(),
                    since_ms: held.since as u64,
                    identity: None,
                })
                .collect(),
            recovery_incidents: node
                .held
                .iter()
                .map(|held| RecoveryIncident {
                    slot: held.slot,
                    attempt_id: Some(held.attempt),
                    archive_id: None,
                    code: "recovery_exhausted".into(),
                    cause: CAUSE.into(),
                })
                .collect(),
        });
        report.validate().unwrap();
        aq_swarm::machine::record(&self.pool, node.id, &report, now as u64)
            .await
            .unwrap();
    }

    /// The host's update receiver: claims each worker update, installs it on
    /// every node of its machine after [`INSTALL_MS`] (a new boot that
    /// reports at once) and writes the receipt.
    async fn host(&mut self) {
        let spool = Spool::new(self.spool.path());
        let now = self.at();
        let (done, waiting) = std::mem::take(&mut self.installing)
            .into_iter()
            .partition::<Vec<_>, _>(|(_, at)| *at <= now);
        self.installing = waiting;
        for (request, _) in done {
            let target = request.worker.clone().expect("a worker update");
            let commit = request.commit.clone().unwrap();
            for index in 0..self.nodes.len() {
                if self.nodes[index].machine != target.machine {
                    continue;
                }
                let boot = Uuid::new_v4();
                self.nodes[index].boot = boot;
                self.nodes[index].build = commit.clone();
                let id = self.nodes[index].id;
                sqlx::query("UPDATE nodes SET worker_version=$2 WHERE id=$1")
                    .bind(id)
                    .bind(format!("0.1.0+{commit}"))
                    .execute(&self.pool)
                    .await
                    .unwrap();
                sqlx::query("UPDATE delegated_node_boots SET boot_id=$2 WHERE node_id=$1")
                    .bind(id)
                    .bind(boot)
                    .execute(&self.pool)
                    .await
                    .unwrap();
                self.report(index).await;
            }
            let receipt = Receipt {
                commit: Some(commit),
                detail: "worker revision installed".into(),
                finished_at_ms: now,
                ..Receipt::new(&request, Outcome::Succeeded, None)
            };
            spool.write_receipt(&receipt).unwrap();
        }
        for request in spool.pending().unwrap() {
            assert!(spool.claim(request.operation_id).unwrap());
            self.installing.push((request, now + INSTALL_MS));
        }
    }

    /// `ms` of simulated time, then one pass of everything that runs on its
    /// own: agents finish, nodes report, released work is offered again, the
    /// server's repair and rollout loops tick, and the host acts.
    async fn pass(&mut self, ms: i64) {
        self.now.fetch_add(ms, Ordering::SeqCst);
        let now = self.at();
        for index in 0..self.agents.len() {
            let agent = &self.agents[index];
            if !agent.done && agent.done_at <= now {
                let (attempt, node, success) = (agent.attempt, agent.node, agent.success);
                self.record_result(attempt, node, success).await;
                self.agents[index].done = true;
            }
        }
        for index in 0..self.nodes.len() {
            self.report(index).await;
        }
        for (node, held) in std::mem::take(&mut self.released) {
            self.start_agent(held.task, node, AGENT_MS, true).await;
        }
        test_support::recovery_repair_tick(&self.state)
            .await
            .unwrap();
        test_support::worker_rollout_tick(&self.state)
            .await
            .unwrap();
        self.host().await;
    }

    fn fix_tasks(&self) -> Vec<(Uuid, Value)> {
        let graph = self.graph.lock().unwrap();
        graph.tasks.iter().map(|(k, v)| (*k, v.clone())).collect()
    }

    async fn attached(&self, task: Uuid) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM recovery_failure_evidence WHERE repair_task_id=$1")
            .bind(task)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn rollout(&self, operation: Uuid) -> Value {
        sqlx::query_scalar("SELECT to_jsonb(w) FROM worker_rollouts w WHERE operation_id=$1")
            .bind(operation)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// Settle ticks until the rollout reaches `state`.
    async fn until_rollout(&mut self, operation: Uuid, state: &str) -> Value {
        for _ in 0..1000 {
            let rollout = self.rollout(operation).await;
            if rollout["state"] == state {
                return rollout;
            }
            self.pass(SETTLE).await;
        }
        panic!(
            "rollout never reached {state}: {}",
            self.rollout(operation).await
        );
    }

    /// Detection and the fix, shared by both runs: the fault holds work on
    /// both machines, exactly one repair is filed and later failures attach
    /// to it, an agent fixes it, the forge merges `change` and the repair
    /// lands. Returns the fix task and the merge commit.
    async fn detect_and_fix(&mut self, change: &str) -> (Uuid, String) {
        let first = self.hold(0, 1).await;
        let second = self.hold(1, 1).await;
        assert_ne!(first.task, second.task);
        self.pass(MINUTE).await;
        let tasks = self.fix_tasks();
        assert_eq!(tasks.len(), 1, "the repeated signature files one fix task");
        let (fix, node) = tasks[0].clone();
        self.mark("fix task filed");
        assert_eq!(node["title"], "Fix AQ repeated failure");
        assert_eq!(node["metadata"]["aq:priority"], 300, "top priority");
        assert_eq!(node["metadata"]["aq:project_id"], json!(self.project));
        assert!(node["body"].as_str().unwrap().contains(SIGNATURE));
        let (signature, confirmed): (String, bool) =
            sqlx::query_as("SELECT signature,confirmed FROM recovery_repairs WHERE task_id=$1")
                .bind(fix)
                .fetch_one(&self.pool)
                .await
                .unwrap();
        assert_eq!(signature, SIGNATURE);
        assert!(confirmed, "Graph confirmed the fix task");
        assert_eq!(self.attached(fix).await, 2);

        // The fault keeps holding work: a third failure attaches to the open
        // repair, and no further task is filed or posted.
        self.pass(MINUTE).await;
        self.hold(1, 2).await;
        self.pass(MINUTE).await;
        assert_eq!(self.attached(fix).await, 3, "the duplicate attaches");
        self.mark("duplicate attached");
        assert_eq!(self.fix_tasks().len(), 1);
        assert_eq!(self.graph.lock().unwrap().posts, 1, "filed once");

        // A simulated agent works on the fix task and records its result.
        let agent = self.start_agent(fix, 0, FIX_AGENT_MS, true).await;
        while !self.agents.iter().any(|a| a.attempt == agent && a.done) {
            self.pass(MINUTE).await;
        }
        self.mark("fix result recorded");

        // The forge merges the agent's branch after review and checks, and
        // delivery records the merge.
        let forge = self.forge.path();
        let branch = format!("aq/{fix}");
        git(forge, &["checkout", "--quiet", "-b", &branch]);
        std::fs::write(forge.join("reconcile.txt"), change).unwrap();
        git(forge, &["add", "reconcile.txt"]);
        git(
            forge,
            &["commit", "--quiet", "-m", "Archive exhausted recoveries"],
        );
        let head = git(forge, &["rev-parse", "HEAD"]);
        git(forge, &["checkout", "--quiet", "main"]);
        git(
            forge,
            &[
                "merge",
                "--quiet",
                "--no-ff",
                &branch,
                "-m",
                "Merge the fix",
            ],
        );
        let merge = git(forge, &["rev-parse", "HEAD"]);
        for _ in 0..MERGE_MS / MINUTE {
            self.pass(MINUTE).await;
        }
        sqlx::query(
            "INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,pull_request,target,
                target_ref,expected_head_sha,merge_sha,observed_at_ms)
             VALUES($1,$2,$3,1,'{}','refs/heads/main',$4,$5,$6)",
        )
        .bind(Uuid::new_v4())
        .bind(self.project)
        .bind(fix)
        .bind(&head)
        .bind(&merge)
        .bind(self.at())
        .execute(&self.pool)
        .await
        .unwrap();
        self.mark("fix merged");
        self.pass(MINUTE).await;
        let landed: Option<i64> =
            sqlx::query_scalar("SELECT landed_at_ms FROM recovery_repairs WHERE task_id=$1")
                .bind(fix)
                .fetch_one(&self.pool)
                .await
                .unwrap();
        assert_eq!(landed, Some(self.at()), "the merge lands the repair");
        self.mark("repair landed");
        (fix, merge)
    }

    /// The global supervisor rolls `revision` out with the canary first,
    /// through its own command and credential.
    async fn supervisor_rolls_out(&mut self, revision: &str, fix: Uuid) -> Uuid {
        let token = supervisor_token(&self.state, &self.pool, None).await;
        let operation = Uuid::new_v4();
        let params = json!({"operation_id":operation,"canary_node_id":self.nodes[0].id,
            "revision":revision,"reason":format!("Ship fix task {fix}")});
        let (status, body) =
            supervised(&self.machine, &token, "worker.rollout.start", params).await;
        assert!(status.is_success(), "{status}: {body}");
        let rollout = self.rollout(operation).await;
        assert_eq!(rollout["requested_via"], "supervisor");
        assert_eq!(rollout["state"], "canary");
        let machines: Vec<_> = rollout["targets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["worker"]["machine"].clone())
            .collect();
        assert_eq!(machines, ["canary-host", "fleet-host"], "canary first");
        self.mark("rollout started");
        operation
    }

    async fn worker_version(&self, node: usize) -> String {
        sqlx::query_scalar("SELECT worker_version FROM nodes WHERE id=$1")
            .bind(self.nodes[node].id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// Whether `task` is held: a current task hold and an attempt that still
    /// holds it.
    async fn still_held(&self, task: Uuid) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM task_holds_current WHERE task_id=$1)
                AND EXISTS(SELECT 1 FROM execution_attempts WHERE task_id=$1 AND holds_task)",
        )
        .bind(task)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    /// The outcome of `task`'s newest result, and the build it ran on.
    async fn completed(&self, task: Uuid) -> Option<(String, String)> {
        sqlx::query_as(
            "SELECT convert_from(r.report_bytes,'UTF8')::jsonb->>'outcome', a.worker_build->>'worker_commit'
             FROM execution_attempts a JOIN profiled_result_heads h USING (attempt_id)
             JOIN profiled_result_reports r ON r.report_id=h.report_id
             WHERE a.task_id=$1 ORDER BY (convert_from(r.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint DESC LIMIT 1",
        )
        .bind(task)
        .fetch_optional(&self.pool)
        .await
        .unwrap()
    }

    async fn held_slots(&self, node: usize) -> usize {
        let mut conn = self.pool.acquire().await.unwrap();
        let seen = aq_machine_control::slot_availability::latest(
            &mut conn,
            self.nodes[node].id,
            self.at() as u64,
        )
        .await
        .unwrap();
        assert_eq!(
            seen.state,
            aq_machine_control::slot_availability::SlotAvailabilityState::Fresh
        );
        seen.report.unwrap().unavailable.len()
    }

    fn held_tasks(&self) -> Vec<Uuid> {
        self.nodes
            .iter()
            .flat_map(|node| node.held.iter().map(|held| held.task))
            .collect()
    }
}

/// The whole loop with a fix that works: detected, one fix task, merged,
/// rolled to the canary, verified by an agent's recorded result there, rolled
/// to every machine, and the held work recovered and completed.
#[tokio::test]
async fn a_held_work_failure_is_fixed_shipped_and_recovered_without_a_human() {
    let mut w = World::new().await;
    let (fix, merge) = w.detect_and_fix("archive exhausted recoveries").await;
    w.fixed.push(merge.clone());
    let held = w.held_tasks();
    assert_eq!(held.len(), 3);
    for task in &held {
        assert!(w.still_held(*task).await, "the fault holds {task}");
    }

    let operation = w.supervisor_rolls_out(&merge, fix).await;
    w.until_rollout(operation, "verifying").await;
    w.mark("canary updated");
    assert_eq!(w.worker_version(0).await, format!("0.1.0+{merge}"));
    assert_eq!(w.worker_version(1).await, format!("0.1.0+{OLD}"));
    assert_eq!(w.held_slots(0).await, 0, "the fixed canary freed its slot");
    assert_eq!(w.held_slots(1).await, 2, "the fleet is not updated yet");

    // The canary's released work runs again there; its recorded result is
    // the rollout's proof.
    let rollout = w.until_rollout(operation, "fleet").await;
    w.mark("canary verified");
    let proof = &rollout["proof"];
    let (task, commit): (Uuid, Option<String>) = sqlx::query_as(
        "SELECT task_id, worker_build->>'worker_commit' FROM execution_attempts WHERE attempt_id=$1",
    )
    .bind(proof["attempt_id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(task, held[0], "the canary's held work proved the build");
    assert_eq!(commit.as_deref(), Some(merge.as_str()));
    assert_eq!(proof["node_id"], json!(w.nodes[0].id));

    let rollout = w.until_rollout(operation, "succeeded").await;
    w.mark("all machines updated");
    assert!(rollout["error"].is_null(), "{rollout}");
    assert_eq!(w.worker_version(1).await, format!("0.1.0+{merge}"));
    assert_eq!(w.held_slots(1).await, 0);

    // Every held task runs again on the fixed build and completes.
    for _ in 0..100 {
        let mut done = true;
        for task in &held {
            done &= w.completed(*task).await.is_some();
        }
        if done {
            break;
        }
        w.pass(MINUTE).await;
    }
    w.mark("held work completed");
    for task in &held {
        assert_eq!(
            w.completed(*task).await,
            Some(("success".into(), merge.clone())),
            "{task} completed on the fixed build"
        );
        assert!(!w.still_held(*task).await);
    }
    let holds: i64 = sqlx::query_scalar("SELECT count(*) FROM task_holds_current")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(holds, 0, "no work is held");
    assert_eq!(w.fix_tasks().len(), 1, "exactly one fix task in the loop");
    let repairs: i64 = sqlx::query_scalar("SELECT count(*) FROM recovery_repairs")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(repairs, 1);
    // Every request in the loop came from the supervisor or the server itself.
    let owner_requests: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM worker_rollouts WHERE requested_via<>'supervisor')
              + (SELECT count(*) FROM server_operations)",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(owner_requests, 0);
    let stages = w.timings();
    assert_eq!(stages.len(), 10);
}

/// The merged fix does not work: the canary records no successful result by
/// the verification deadline, the rollout rolls the canary back to the
/// previous build by itself, the other machine is never touched, and the held
/// work stays held until its stalled hold escalates to root-cause work.
#[tokio::test]
async fn a_canary_that_cannot_verify_rolls_back_and_the_held_work_stays_held() {
    let mut w = World::new().await;
    let (fix, merge) = w.detect_and_fix("a change that misses the cause").await;
    let held = w.held_tasks();
    let operation = w.supervisor_rolls_out(&merge, fix).await;
    w.until_rollout(operation, "verifying").await;
    w.mark("canary updated");
    assert_eq!(
        w.held_slots(0).await,
        1,
        "the new build still holds the slot"
    );

    // An agent on the new canary build finishes, but without success.
    let probe = Uuid::new_v4();
    w.start_agent(probe, 0, AGENT_MS, false).await;
    while !w.agents.iter().any(|a| a.task == probe && a.done) {
        w.pass(MINUTE).await;
    }
    assert_eq!(w.completed(probe).await.unwrap().0, "failure");
    w.mark("canary agent failed");

    let rolled = w.until_rollout(operation, "rolling_back").await;
    assert_eq!(rolled["error"], "canary_result_not_verified");
    w.mark("verification deadline");
    let rollout = w.until_rollout(operation, "rolled_back").await;
    w.mark("canary rolled back");
    assert!(rollout["proof"].is_null(), "{rollout}");
    let targets = rollout["targets"].as_array().unwrap();
    assert_eq!(targets[0]["rollback"]["outcome"], "succeeded");
    assert!(
        targets[1]["update"].is_null(),
        "the fleet never got the build"
    );
    assert_eq!(w.worker_version(0).await, format!("0.1.0+{OLD}"));
    assert_eq!(w.worker_version(1).await, format!("0.1.0+{OLD}"));

    // Nothing is lost: every held task is still held, by its original
    // attempt, with its failure evidence on the landed repair.
    assert_eq!(held.len(), 3);
    for task in &held {
        assert!(w.still_held(*task).await, "{task} stays held");
        assert!(w.completed(*task).await.is_none());
        let attempts: i64 =
            sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
                .bind(task)
                .fetch_one(&w.pool)
                .await
                .unwrap();
        assert_eq!(attempts, 1, "no attempt replaced the held one");
    }
    assert_eq!(w.held_slots(0).await, 1);
    assert_eq!(w.held_slots(1).await, 2);
    assert_eq!(w.attached(fix).await, 3);
    assert_eq!(w.fix_tasks().len(), 1);

    // The held work keeps no progress, so its stalled hold files the
    // root-cause task, with the held tasks as evidence.
    let mut passes = 0;
    while w.fix_tasks().len() < 2 {
        assert!(passes < 60, "the stalled hold escalates");
        w.pass(MINUTE).await;
        passes += 1;
    }
    w.mark("stalled hold escalated");
    let root_cause = w
        .fix_tasks()
        .into_iter()
        .find(|(task, _)| *task != fix)
        .unwrap();
    assert!(
        root_cause.1["body"]
            .as_str()
            .unwrap()
            .contains("stalled task hold: recovery_retry")
    );
    // The hold that began later attaches once it, too, has stalled.
    while w.attached(root_cause.0).await < 3 {
        assert!(passes < 60, "every stalled hold attaches");
        w.pass(MINUTE).await;
        passes += 1;
    }
    assert_eq!(w.fix_tasks().len(), 2, "attached, not filed again");
    let escalated: Vec<Uuid> = sqlx::query_scalar(
        "SELECT e.task_id FROM recovery_failure_evidence e JOIN recovery_repairs r ON r.task_id=e.repair_task_id
         WHERE r.signature='stalled task hold: recovery_retry' ORDER BY e.task_id",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    let mut expected = held.clone();
    expected.sort();
    assert_eq!(escalated, expected);
    let stages = w.timings();
    assert_eq!(stages.len(), 11);
}
