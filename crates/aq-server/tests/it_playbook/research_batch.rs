//! Batch creation and finishing against PostgreSQL, a local Graph transport
//! fixture and a local aq-git socket fixture answering `blob`.
use aq_research::{
    output::OutputError,
    plan::{BatchSpec, Template, plan},
    summary::{Direction, LoopFacts, Scored},
};
use aq_server::{
    AppState,
    agent_access::AgentAccessConfig,
    build_state,
    config::Config,
    research::{
        Finished, StartBatch, StartRefusal, drive_batch, read_output, start_batch, start_loop,
        stop_loop, sweep,
    },
    test_support::TestDb,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, TimeDelta};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, UnixListener},
    task::JoinHandle,
};
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct Graph {
    pub(crate) nodes: BTreeMap<Uuid, Value>,
    edges: Vec<Value>,
    posts: Vec<Vec<Value>>,
    reads: BTreeSet<Uuid>,
    lose_reply_on: Option<usize>,
}

impl Graph {
    fn post_sizes(&self) -> Vec<usize> {
        self.posts.iter().map(Vec::len).collect()
    }
}

const VERSION: [(&str, &str); 1] = [("x-aq-graph-api-version", "1")];

async fn node(
    State(graph): State<Arc<Mutex<Graph>>>,
    Path((workspace, id)): Path<(Uuid, Uuid)>,
) -> Response {
    let mut graph = graph.lock().unwrap();
    graph.reads.insert(id);
    match graph.nodes.get(&id) {
        Some(node) if node["workspace_id"] == json!(workspace) => {
            (VERSION, Json(node.clone())).into_response()
        }
        _ => (StatusCode::NOT_FOUND, VERSION).into_response(),
    }
}

async fn mutate(
    State(graph): State<Arc<Mutex<Graph>>>,
    Path(workspace): Path<Uuid>,
    Json(body): Json<Value>,
) -> Response {
    let mut graph = graph.lock().unwrap();
    let operations = body["operations"].as_array().unwrap();
    graph.posts.push(operations.clone());
    let results: Vec<_> = operations
        .iter()
        .map(|op| {
            if op["op"] == "update_node" {
                let id: Uuid = serde_json::from_value(op["id"].clone()).unwrap();
                let node = graph.nodes.get_mut(&id).unwrap();
                assert_eq!(node["version"], op["expected_version"]);
                for (key, value) in op["patch"].as_object().unwrap() {
                    node[key] = value.clone();
                }
                node["version"] = json!(node["version"].as_u64().unwrap() + 1);
                return node.clone();
            }
            let mut row = op.clone();
            row.as_object_mut().unwrap().remove("op");
            row["workspace_id"] = json!(workspace);
            row["version"] = json!(1);
            row["deleted"] = json!(false);
            row["created_at"] = json!("2026-12-01T00:00:00Z");
            if op["op"] == "create_node" {
                row.as_object_mut().unwrap().extend(
                    json!({
                        "content_revision": 1, "verification": "unverified",
                        "provenance": [], "retired": false, "updated_at": "2026-12-01T00:00:00Z",
                        "created_by": "research-fixture", "last_verified_by": null,
                        "last_verified_at": null, "retirement_reason": null,
                        "content_type": null, "summary": null, "summary_of_revision": null,
                        "valid_from": null, "valid_until": null, "review_at": null, "successor_id": null
                    })
                    .as_object().unwrap().clone(),
                );
                let id = serde_json::from_value(row["id"].clone()).unwrap();
                assert!(graph.nodes.insert(id, row.clone()).is_none(), "duplicate {id}");
            } else {
                assert_eq!(op["op"], "add_edge");
                graph.edges.push(row.clone());
            }
            row
        })
        .collect();
    if graph.lose_reply_on == Some(graph.posts.len()) {
        // Graph applied the atomic mutation, but the gateway can't read its receipt.
        return StatusCode::BAD_GATEWAY.into_response();
    }
    (
        VERSION,
        Json(json!({"change_set_id": Uuid::new_v4(), "results": results})),
    )
        .into_response()
}

/// Files by commit, as the fixture's aq-git `blob` answers them.
#[derive(Default)]
pub(crate) struct Git {
    files: BTreeMap<String, Option<Vec<u8>>>,
    reads: Vec<String>,
}

async fn git_socket(listener: UnixListener, git: Arc<Mutex<Git>>) {
    use base64::Engine as _;
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let git = git.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stream);
            let mut line = Vec::new();
            reader.read_until(b'\n', &mut line).await.unwrap();
            let r: Value = serde_json::from_slice(&line).unwrap();
            assert_eq!(r["operation"], "blob");
            assert_eq!(r["params"]["path"], ".aq/research/output.json");
            let commit = r["params"]["commit"]["hex"].as_str().unwrap().to_owned();
            let max = r["params"]["max_bytes"].as_u64().unwrap();
            let file = {
                let mut git = git.lock().unwrap();
                git.reads.push(commit.clone());
                git.files.get(&commit).cloned().flatten()
            };
            let error = |code: &str, details: Value| json!({"ok":false,"error":{"code":code,"message":code,"details":details,"retry":"refresh_inputs"}});
            let mut reply = match file {
                None => error("not_found", json!({"path":r["params"]["path"]})),
                Some(bytes) if bytes.len() as u64 > max => {
                    error("too_large", json!({"size":bytes.len(),"max_bytes":max}))
                }
                Some(bytes) => json!({"ok":true,"result":{
                    "oid":{"algorithm":"sha1","hex":"f".repeat(40)},"size":bytes.len(),
                    "content_base64":base64::engine::general_purpose::STANDARD.encode(&bytes)}}),
            };
            reply["protocol_version"] = json!(1);
            reply["request_id"] = r["request_id"].clone();
            let mut bytes = serde_json::to_vec(&reply).unwrap();
            bytes.push(b'\n');
            reader.into_inner().write_all(&bytes).await.unwrap();
        });
    }
}

/// A bound project on PostgreSQL with a local Graph and aq-git; `start`
/// also starts a loop. `research_loop` runs playbooks on it.
pub(crate) struct Fixture {
    pub(crate) state: AppState,
    pub(crate) pool: PgPool,
    pub(crate) _db: TestDb,
    pub(crate) _dir: tempfile::TempDir,
    pub(crate) graph: Arc<Mutex<Graph>>,
    pub(crate) git: Arc<Mutex<Git>>,
    listener: JoinHandle<()>,
    git_listener: JoinHandle<()>,
    pub(crate) workspace: Uuid,
    pub(crate) project: Uuid,
    repository: Uuid,
    worker: Uuid,
    pub(crate) loop_id: Uuid,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.listener.abort();
        self.git_listener.abort();
    }
}

impl Fixture {
    async fn start() -> Self {
        let mut f = Self::without_loop().await;
        f.loop_id = start_loop(
            &f.state,
            f.project,
            "research".into(),
            Direction::HigherIsBetter,
        )
        .await
        .unwrap();
        f
    }

    /// The bound project with no loop (`loop_id` is nil).
    pub(crate) async fn without_loop() -> Self {
        let graph = Arc::new(Mutex::new(Graph::default()));
        let router = Router::new()
            .route("/v1/workspaces/{workspace}/nodes/{id}", get(node))
            .route("/v1/workspaces/{workspace}/mutations", post(mutate))
            .with_state(graph.clone());
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let listener = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let git = Arc::new(Mutex::new(Git::default()));
        let socket = dir.path().join("aq-git.sock");
        let git_listener = tokio::spawn(git_socket(
            UnixListener::bind(&socket).unwrap(),
            git.clone(),
        ));

        let db = TestDb::create().await;
        let store = db.store().await;
        let project = Uuid::new_v4();
        let workspace = Uuid::new_v4();
        let repository = Uuid::new_v4();
        let pool = db.pool().await;
        // The binding as the server stores it: owner actions read it whole.
        let binding = json!({"schema_version":1,"project_id":project,"name":"Research",
            "enabled":true,"repository_id":repository,"repository_binding_generation":1,
            "repository_adapter_reference":"aq.git.configured",
            "graph_adapter_reference":"aq.graph.configured","graph_workspace_id":workspace,
            "allowed_node_ids":[],"allowed_worker_groups":[],
            "allowed_environments":["confined-worktree"],
            "policy":{"identity":"research-policy","revision":"1",
                "digest":aq_admission::Digest::of(b"research-policy")},
            "context":[],"ceilings":{"permissions":[],"context_bytes":8192,
                "wall_time_ms":60000,"memory_bytes":268435456,"cpu_millis":60000,
                "process_limit":8,"cost_limit_microunits":null,"currency":null,
                "require_hard_cost_enforcement":false}});
        let typed: aq_server::project_bindings::domain::ProjectBinding =
            serde_json::from_value(binding).unwrap();
        use aq_server::project_bindings::domain::{BindingObservation, ExternalStatus};
        let observed = BindingObservation {
            repository_id: repository,
            graph_workspace_id: workspace,
            repository_adapter_reference: "aq.git.configured".into(),
            graph_adapter_reference: "aq.graph.configured".into(),
            repository: ExternalStatus::Verified,
            graph: ExternalStatus::Verified,
            repository_generation: Some(1),
            observed_at_ms: 1,
            expires_at_ms: 2,
        };
        sqlx::query(
            "INSERT INTO project_execution_bindings
                (project_id,revision,binding,validated_at_ms,binding_observation)
             VALUES($1,1,$2,1,$3)",
        )
        .bind(project)
        .bind(serde_json::to_value(&typed).unwrap())
        .bind(json!(observed))
        .execute(&pool)
        .await
        .unwrap();
        let worker = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at)
             VALUES($1,'research-worker',$2,'test',1,now())",
        )
        .bind(worker)
        .bind(worker.to_string())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,commands,
                events,capabilities,facts,markdown,revision,updated_at_ms)
             VALUES('research','registered','aq.research','project','Research','research',
                '[]','[]','[]','[]','# Research',1,1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let token = dir.path().join("graph-token");
        std::fs::write(&token, "g".repeat(48)).unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut config: Config = toml::from_str(&format!(
            r#"format_version=1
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
[source_retention]
keep_per_task = 2
max_age = 2592000
staging_root = {staging:?}
git_root = {root:?}
git_socket = {socket:?}
bulk_concurrency = 1
incomplete_ttl_secs = 60
git_deadline_ms = 30000
"#,
            staging = dir.path().join("staging"),
            root = dir.path().join("git"),
        ))
        .unwrap();
        config.agent_access = Some(AgentAccessConfig {
            graph_url: format!("http://{addr}/"),
            graph_token_file: token,
            credential_ttl_ms: 10_000,
            mutation_actor_id: Some("research-fixture".into()),
        });
        let mut state = build_state(config, store, reqwest::Client::new())
            .await
            .unwrap();
        state.clock = Arc::new(|| DateTime::from_timestamp(1_800_000_000, 0).unwrap());
        state
            .store
            .bootstrap_owner("owner@localhost", "dev", "owner@localhost", (state.clock)())
            .await
            .unwrap()
            .unwrap();
        Self {
            state,
            pool,
            _db: db,
            _dir: dir,
            graph,
            git,
            listener,
            git_listener,
            workspace,
            project,
            repository,
            worker,
            loop_id: Uuid::nil(),
        }
    }

    fn batch(&self, items: usize) -> StartBatch {
        let template = |title: &str| Template {
            title: title.into(),
            body: "Try {{item}}.".into(),
            acceptance_criteria: "Write the research output.".into(),
            role: Some("developer".into()),
            labels: vec!["research".into()],
        };
        StartBatch {
            loop_id: self.loop_id,
            batch_id: Uuid::new_v4(),
            spec: BatchSpec {
                stage: "policy-selected-stage".into(),
                run: template("Run {{item}}"),
                score: Some(template("Score {{run_task}}")),
                items: (0..items).map(|index| json!(index)).collect(),
                base_task: Some(Uuid::new_v4()),
            },
            deadline_at: (self.state.clock)() + TimeDelta::hours(1),
        }
    }

    async fn progress(&self, id: Uuid) -> (String, i32, i32) {
        sqlx::query_as("SELECT state,chunks_posted,chunks_total FROM research_batches WHERE id=$1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_batch_creates_run_and_score_pairs_with_edges() {
    let f = Fixture::start().await;
    let request = f.batch(5);
    let expected = plan(request.batch_id, &request.spec, 100, 1 << 20).unwrap();
    let batch = start_batch(&f.state, request).await.unwrap();
    assert_eq!(f.progress(batch).await, ("running".into(), 1, 1));
    let rows: Vec<(Uuid, Option<Uuid>, Option<Uuid>, String)> = sqlx::query_as(
        "SELECT task_id,pair_run,base_task,state FROM research_tasks
         WHERE batch_id=$1 ORDER BY item_index,kind",
    )
    .bind(batch)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    let graph = f.graph.lock().unwrap();
    assert_eq!(graph.nodes.len(), 10);
    assert_eq!(graph.edges.len(), 5);
    assert_eq!(rows.len(), 10);
    for (task, row) in expected.iter().flatten().zip(rows) {
        assert_eq!(
            row,
            (task.id, task.pair_run, task.base_task, "pending".into())
        );
        let node = &graph.nodes[&task.id];
        assert_eq!(node["workspace_id"], json!(f.workspace));
        assert_eq!(node["metadata"]["aq:project_id"], json!(f.project));
        assert_eq!(node["metadata"]["aq:role"], "developer");
        assert_eq!(node["task_state"], "active");
        if let Some(run) = task.pair_run {
            assert!(graph.edges.iter().any(|edge| {
                edge["source"] == json!(run)
                    && edge["target"] == json!(task.id)
                    && edge["edge_type"] == "blocks"
            }));
        }
    }
}

#[tokio::test]
async fn a_repeated_start_creates_nothing_more() {
    let f = Fixture::start().await;
    let request = f.batch(5);
    let mut repeated = request.clone();
    repeated.spec = f.batch(70).spec;
    let id = start_batch(&f.state, request).await.unwrap();
    assert_eq!(start_batch(&f.state, repeated).await.unwrap(), id);
    let graph = f.graph.lock().unwrap();
    assert_eq!(graph.post_sizes(), [15]);
    assert_eq!(graph.nodes.len(), 10);
}

#[tokio::test]
async fn a_stopped_loop_refuses_a_batch() {
    let f = Fixture::start().await;
    stop_loop(&f.state, f.loop_id, "policy stopped")
        .await
        .unwrap();
    assert_eq!(
        start_batch(&f.state, f.batch(5)).await,
        Err(StartRefusal::LoopStopped)
    );
    assert!(f.graph.lock().unwrap().posts.is_empty());
}

#[tokio::test]
async fn a_second_open_batch_is_refused() {
    let f = Fixture::start().await;
    let (left, right) = tokio::join!(
        start_batch(&f.state, f.batch(5)),
        start_batch(&f.state, f.batch(5)),
    );
    assert!(matches!(
        (left, right),
        (Ok(_), Err(StartRefusal::BatchOpen)) | (Err(StartRefusal::BatchOpen), Ok(_))
    ));
    assert_eq!(f.graph.lock().unwrap().post_sizes(), [15]);
}

#[tokio::test]
async fn an_unknown_chunk_outcome_is_reconciled_without_duplicates() {
    let f = Fixture::start().await;
    f.graph.lock().unwrap().lose_reply_on = Some(2);
    let request = f.batch(70);
    let expected = plan(request.batch_id, &request.spec, 100, 1 << 20).unwrap();
    let id = start_batch(&f.state, request.clone()).await.unwrap();
    assert_eq!(f.progress(id).await, ("creating".into(), 1, 3));
    assert_eq!(f.graph.lock().unwrap().post_sizes(), [99, 99]);
    assert_eq!(start_batch(&f.state, request).await.unwrap(), id);
    assert_eq!(f.graph.lock().unwrap().post_sizes(), [99, 99]);
    f.graph.lock().unwrap().reads.clear();

    // A Settings edit must not change the boundaries of a retained plan.
    let mut limits = aq_role_settings::StoreLimits::default();
    limits.driver.research_chunk_operations = 3;
    sqlx::query("UPDATE role_settings SET limits=$1 WHERE singleton")
        .bind(json!(limits))
        .execute(&f.pool)
        .await
        .unwrap();
    drive_batch(&f.state, id).await.unwrap();
    assert_eq!(f.progress(id).await, ("running".into(), 3, 3));
    let graph = f.graph.lock().unwrap();
    assert_eq!(graph.post_sizes(), [99, 99, 12]);
    assert!(
        expected[0]
            .iter()
            .all(|task| !graph.reads.contains(&task.id))
    );
    assert!(
        expected[1]
            .iter()
            .all(|task| graph.reads.contains(&task.id))
    );
    assert_eq!(
        graph.nodes.keys().copied().collect::<BTreeSet<_>>(),
        expected.iter().flatten().map(|task| task.id).collect()
    );
    assert_eq!(graph.edges.len(), 70);
}

#[tokio::test]
async fn a_batch_of_70_pairs_posts_in_three_chunks() {
    let f = Fixture::start().await;
    let request = f.batch(70);
    let expected = plan(request.batch_id, &request.spec, 100, 1 << 20).unwrap();
    let id = start_batch(&f.state, request).await.unwrap();
    assert_eq!(f.progress(id).await, ("running".into(), 3, 3));
    let graph = f.graph.lock().unwrap();
    assert_eq!(graph.post_sizes(), [99, 99, 12]);
    for (operations, chunk) in graph.posts.iter().zip(expected) {
        let posted: Vec<_> = operations
            .iter()
            .filter(|op| op["op"] == "create_node")
            .map(|op| op["id"].clone())
            .collect();
        let planned: Vec<_> = chunk.iter().map(|task| json!(task.id)).collect();
        assert_eq!(posted, planned);
    }
    assert_eq!(graph.nodes.len(), 140);
    assert_eq!(graph.edges.len(), 70);
}

// Finishing a batch (B6). The sweep's `now` is the injected clock.

type Pair = (Uuid, Uuid);

impl Fixture {
    fn now(&self) -> aq_server::research::Timestamp {
        (self.state.clock)()
    }

    fn unscored(&self, items: usize) -> StartBatch {
        let mut request = self.batch(items);
        request.spec.score = None;
        request
    }

    /// Start the batch and return its (run, score) task ids by item.
    async fn open(&self, request: StartBatch) -> (Uuid, Vec<Pair>) {
        let planned = plan(request.batch_id, &request.spec, 100, 1 << 20).unwrap();
        let id = start_batch(&self.state, request).await.unwrap();
        let tasks: Vec<_> = planned.into_iter().flatten().collect();
        let pairs = tasks
            .iter()
            .filter(|task| task.pair_run.is_none())
            .map(|run| {
                let score = tasks.iter().find(|task| task.pair_run == Some(run.id));
                (run.id, score.map_or(Uuid::nil(), |score| score.id))
            })
            .collect();
        (id, pairs)
    }

    pub(crate) fn set(&self, task: Uuid, field: &str, value: Value) {
        let mut graph = self.graph.lock().unwrap();
        let node = graph.nodes.get_mut(&task).unwrap();
        node[field] = value;
        node["version"] = json!(node["version"].as_u64().unwrap() + 1);
    }

    pub(crate) fn complete(&self, task: Uuid) {
        self.set(task, "task_state", json!("completed"));
    }

    pub(crate) fn task_state(&self, task: Uuid) -> Value {
        self.graph.lock().unwrap().nodes[&task]["task_state"].clone()
    }

    /// Record the head the task pushed to its branch, holding `file` (or no
    /// output file) at `.aq/research/output.json`.
    pub(crate) async fn push(&self, task: Uuid, file: Option<&[u8]>) {
        let head = format!("{:0>40}", task.simple().to_string());
        let attempt = Uuid::new_v4();
        let task_ref = format!("refs/heads/aq/{task}");
        sqlx::query(
            "INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state)
             VALUES($1,$2,$3,$4,$5,false,'{}')",
        )
        .bind(attempt)
        .bind(task)
        .bind(self.worker)
        .bind(Uuid::new_v4())
        .bind(Uuid::new_v4())
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO delivery_git_grants(attempt_id,repository_id,base,task_ref) VALUES($1,$2,$3,$4)",
        )
        .bind(attempt)
        .bind(self.repository)
        .bind("a".repeat(40))
        .bind(&task_ref)
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head) VALUES($1,$2,$3,$4)",
        )
        .bind(Uuid::new_v4())
        .bind(attempt)
        .bind(task_ref)
        .bind(&head)
        .execute(&self.pool)
        .await
        .unwrap();
        self.git
            .lock()
            .unwrap()
            .files
            .insert(head, file.map(<[u8]>::to_vec));
    }

    /// Complete the pair: the run, and the score task with `file` as output.
    async fn score(&self, (run, score): Pair, file: Option<&[u8]>) {
        self.complete(run);
        self.push(score, file).await;
        self.complete(score);
    }

    async fn rows(&self, batch: Uuid) -> Vec<(Uuid, String, Option<f64>)> {
        sqlx::query_as(
            "SELECT task_id,state,score FROM research_tasks WHERE batch_id=$1 ORDER BY item_index,kind",
        )
        .bind(batch)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn finished_at(&self, batch: Uuid) -> (String, Option<DateTime<chrono::Utc>>) {
        sqlx::query_as("SELECT state,finished_event_at FROM research_batches WHERE id=$1")
            .bind(batch)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// Finish one scored pair whose score task wrote `file`; its run must be unscored.
    async fn assert_unscored_by(&self, file: Option<&[u8]>) {
        let (batch, pairs) = self.open(self.batch(1)).await;
        self.score(pairs[0], file).await;
        let [finished] = sweep(&self.state, self.now()).await.try_into().unwrap();
        assert_eq!(finished.batch_id, batch);
        assert_eq!(finished.summary.finished, 1);
        assert_eq!(finished.summary.unscored, 1);
        assert_eq!(finished.summary.top, []);
        let rows = self.rows(batch).await;
        assert_eq!(rows[1], (pairs[0].1, "finished".into(), None));
        assert_eq!(
            self.git.lock().unwrap().reads.len(),
            1,
            "the score task's own output was read"
        );
    }
}

#[tokio::test]
async fn a_batch_finishes_when_every_pair_is_terminal_and_reports_ranked_scores() {
    let f = Fixture::start().await;
    let (batch, pairs) = f.open(f.batch(4)).await;
    for (pair, score) in pairs.iter().zip(["0.25", "0.9", "-3", "0.5"]) {
        f.score(*pair, Some(format!(r#"{{"score": {score}}}"#).as_bytes()))
            .await;
    }
    // Item 3's score task is still running.
    f.set(pairs[3].1, "task_state", json!("active"));
    assert_eq!(sweep(&f.state, f.now()).await, []);
    assert_eq!(f.finished_at(batch).await, ("running".into(), None));

    f.complete(pairs[3].1);
    let [finished] = sweep(&f.state, f.now()).await.try_into().unwrap();
    let Finished {
        batch_id,
        loop_id,
        project_id,
        stage,
        summary,
        facts,
        timed_out,
    } = finished;
    assert_eq!(
        (batch_id, loop_id, project_id),
        (batch, f.loop_id, f.project)
    );
    assert_eq!(stage, "policy-selected-stage");
    assert!(!timed_out);
    assert_eq!(
        (
            summary.finished,
            summary.failed,
            summary.cancelled,
            summary.unscored
        ),
        (4, 0, 0, 0)
    );
    let scored = |item: usize, score| Scored {
        task: pairs[item].0,
        score,
    };
    assert_eq!(
        summary.top,
        [
            scored(1, 0.9),
            scored(3, 0.5),
            scored(0, 0.25),
            scored(2, -3.0)
        ]
    );
    assert_eq!(
        facts,
        LoopFacts {
            round: 1,
            best_score: Some(0.9),
            best_task: Some(pairs[1].0),
            rounds_since_improvement: 0,
        }
    );
    // The score is stored on the score task's row of its run.
    let rows = f.rows(batch).await;
    assert_eq!(rows[3], (pairs[1].1, "finished".into(), Some(0.9)));
    assert_eq!(rows[2], (pairs[1].0, "finished".into(), None));
    assert_eq!(
        f.finished_at(batch).await,
        ("finished".into(), Some(f.now()))
    );
}

#[tokio::test]
async fn a_batch_finishes_at_its_deadline_and_cancels_the_rest() {
    let f = Fixture::start().await;
    let request = f.batch(3);
    let deadline = request.deadline_at;
    let (batch, pairs) = f.open(request).await;
    f.score(pairs[0], Some(br#"{"score": 2}"#)).await;
    f.complete(pairs[1].0);

    let before = deadline - TimeDelta::milliseconds(1);
    assert_eq!(sweep(&f.state, before).await, []);
    assert_eq!(f.finished_at(batch).await.0, "running");

    let [finished] = sweep(&f.state, deadline).await.try_into().unwrap();
    assert!(finished.timed_out);
    // Item 1's run finished but its score task was cancelled: unscored.
    assert_eq!(
        (
            finished.summary.finished,
            finished.summary.cancelled,
            finished.summary.unscored
        ),
        (2, 1, 2)
    );
    assert_eq!(
        finished.summary.top,
        [Scored {
            task: pairs[0].0,
            score: 2.0
        }]
    );
    for task in [pairs[1].1, pairs[2].0, pairs[2].1] {
        assert_eq!(f.task_state(task), "canceled", "{task}");
    }
    let cancels: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM dashboard_operations WHERE kind='task.cancel' AND disposition='confirmed'",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(cancels, 3, "cancelled through the owner's task.cancel");
    let states: Vec<_> = f.rows(batch).await.into_iter().map(|row| row.1).collect();
    assert_eq!(
        states,
        [
            "finished",
            "finished",
            "finished",
            "cancelled",
            "cancelled",
            "cancelled"
        ]
    );
    assert_eq!(
        f.finished_at(batch).await,
        ("finished".into(), Some(deadline))
    );
}

#[tokio::test]
async fn a_missing_output_file_leaves_the_run_unscored() {
    let f = Fixture::start().await;
    f.assert_unscored_by(None).await;
}

#[tokio::test]
async fn an_invalid_json_output_file_leaves_the_run_unscored() {
    let f = Fixture::start().await;
    f.assert_unscored_by(Some(br#"{"score": 0.5"#)).await;
}

#[tokio::test]
async fn a_non_finite_score_leaves_the_run_unscored() {
    let f = Fixture::start().await;
    f.assert_unscored_by(Some(br#"{"score": 1e999}"#)).await;
}

#[tokio::test]
async fn an_output_file_over_the_limit_leaves_the_run_unscored() {
    let f = Fixture::start().await;
    let mut limits = aq_role_settings::StoreLimits::default();
    limits.driver.research_output_max_bytes = 16;
    sqlx::query("UPDATE role_settings SET limits=$1 WHERE singleton")
        .bind(json!(limits))
        .execute(&f.pool)
        .await
        .unwrap();
    f.assert_unscored_by(Some(br#"{"score": 0.5, "notes": "over sixteen bytes"}"#))
        .await;
}

#[tokio::test]
async fn read_output_reports_why_a_file_was_not_read() {
    let f = Fixture::start().await;
    let (_, pairs) = f.open(f.batch(3)).await;
    let (run, score) = pairs[0];
    assert_eq!(
        read_output(&f.state, run).await,
        Err(OutputError::NotPushed)
    );
    assert_eq!(
        read_output(&f.state, Uuid::new_v4()).await,
        Err(OutputError::NotPushed)
    );
    f.push(score, Some(br#"{"score": 1}"#)).await;
    assert_eq!(
        read_output(&f.state, score).await.unwrap(),
        br#"{"score": 1}"#
    );
    f.push(run, None).await;
    assert_eq!(read_output(&f.state, run).await, Err(OutputError::NotFound));
    let large = vec![b' '; 1024 * 1024 + 1];
    f.push(pairs[1].0, Some(&large)).await;
    assert_eq!(
        read_output(&f.state, pairs[1].0).await,
        Err(OutputError::OverLimit { limit: 1024 * 1024 })
    );
}

#[tokio::test]
async fn a_failed_score_task_leaves_its_run_unscored() {
    let f = Fixture::start().await;
    let (batch, pairs) = f.open(f.batch(2)).await;
    f.score(pairs[0], Some(br#"{"score": 1}"#)).await;
    f.complete(pairs[1].0);
    // The score task failed: retired in Graph, though it pushed a score.
    f.push(pairs[1].1, Some(br#"{"score": 5}"#)).await;
    f.set(pairs[1].1, "retired", json!(true));
    let [finished] = sweep(&f.state, f.now()).await.try_into().unwrap();
    assert_eq!(
        (
            finished.summary.finished,
            finished.summary.failed,
            finished.summary.unscored
        ),
        (2, 0, 1)
    );
    assert_eq!(
        finished.summary.top,
        [Scored {
            task: pairs[0].0,
            score: 1.0
        }]
    );
    assert_eq!(f.rows(batch).await[3], (pairs[1].1, "failed".into(), None));
    assert_eq!(f.git.lock().unwrap().reads.len(), 1, "never read");
}

#[tokio::test]
async fn a_finished_batch_is_reported_once() {
    let f = Fixture::start().await;
    let request = f.batch(1);
    let deadline = request.deadline_at;
    let (batch, pairs) = f.open(request).await;
    f.score(pairs[0], Some(br#"{"score": 1}"#)).await;
    let (first, second) = tokio::join!(sweep(&f.state, f.now()), sweep(&f.state, f.now()));
    assert_eq!(first.len() + second.len(), 1, "{first:?} {second:?}");
    assert_eq!(first.iter().chain(&second).next().unwrap().batch_id, batch);
    assert_eq!(sweep(&f.state, deadline).await, []);
    assert_eq!(
        f.finished_at(batch).await,
        ("finished".into(), Some(f.now()))
    );
    let round: i64 = sqlx::query_scalar("SELECT round FROM research_loops WHERE id=$1")
        .bind(f.loop_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(round, 1, "advanced once");
}

#[tokio::test]
async fn loop_facts_track_best_and_rounds_since_improvement() {
    let f = Fixture::start().await;
    let mut facts = Vec::new();
    for scores in [["0.5", "0.7"], ["0.6", "0.1"], ["0.9", "0.2"]] {
        let (_, pairs) = f.open(f.batch(2)).await;
        for (pair, score) in pairs.iter().zip(scores) {
            f.score(*pair, Some(format!(r#"{{"score": {score}}}"#).as_bytes()))
                .await;
        }
        let [finished] = sweep(&f.state, f.now()).await.try_into().unwrap();
        facts.push((finished.facts, finished.summary.top[0].task, pairs));
    }
    let best = |n: usize, item: usize| facts[n].2[item].0;
    assert_eq!(
        facts.iter().map(|(facts, ..)| *facts).collect::<Vec<_>>(),
        [
            LoopFacts {
                round: 1,
                best_score: Some(0.7),
                best_task: Some(best(0, 1)),
                rounds_since_improvement: 0,
            },
            LoopFacts {
                round: 2,
                best_score: Some(0.7),
                best_task: Some(best(0, 1)),
                rounds_since_improvement: 1,
            },
            LoopFacts {
                round: 3,
                best_score: Some(0.9),
                best_task: Some(best(2, 0)),
                rounds_since_improvement: 0,
            },
        ]
    );
    let stored: (i64, Option<f64>, Option<Uuid>, i64) = sqlx::query_as(
        "SELECT round,best_score,best_task,rounds_since_improvement FROM research_loops WHERE id=$1",
    )
    .bind(f.loop_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(stored, (3, Some(0.9), Some(best(2, 0)), 0));
}

#[tokio::test]
async fn an_unscored_stage_does_not_advance_the_round() {
    let f = Fixture::start().await;
    let (batch, pairs) = f.open(f.unscored(2)).await;
    assert!(pairs.iter().all(|(_, score)| score.is_nil()));
    f.complete(pairs[0].0);
    f.set(pairs[1].0, "task_state", json!("canceled"));
    let [finished] = sweep(&f.state, f.now()).await.try_into().unwrap();
    assert_eq!(finished.batch_id, batch);
    assert_eq!(
        (
            finished.summary.finished,
            finished.summary.cancelled,
            finished.summary.unscored
        ),
        (1, 1, 2)
    );
    assert_eq!(
        finished.facts,
        LoopFacts {
            round: 0,
            best_score: None,
            best_task: None,
            rounds_since_improvement: 0,
        }
    );
    assert!(f.git.lock().unwrap().reads.is_empty());
    let round: i64 = sqlx::query_scalar("SELECT round FROM research_loops WHERE id=$1")
        .bind(f.loop_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(round, 0);
}

/// B8: a batch whose report was lost (or that a second start names) is
/// reported again from what is stored, as the sweep first reported it.
#[tokio::test]
async fn a_finished_batch_is_reported_again_from_what_is_stored() {
    let f = Fixture::start().await;
    let (batch, pairs) = f.open(f.batch(2)).await;
    assert_eq!(
        aq_research::finish::reported(&f.pool, batch).await.unwrap(),
        None,
        "not while it runs"
    );
    f.score(pairs[0], Some(br#"{"score": 0.5}"#)).await;
    f.score(pairs[1], Some(br#"{"score": 0.25}"#)).await;
    let [finished] = sweep(&f.state, f.now()).await.try_into().unwrap();
    let again = aq_research::finish::reported(&f.pool, batch).await.unwrap();
    assert_eq!(again, Some(finished));
    assert_eq!(
        aq_research::finish::task_count(&f.pool, batch)
            .await
            .unwrap(),
        4
    );
}
