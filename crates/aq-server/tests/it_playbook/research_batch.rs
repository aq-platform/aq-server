//! Batch creation against PostgreSQL and a local Graph transport fixture.
use aq_research::{
    plan::{BatchSpec, Template, plan},
    summary::Direction,
};
use aq_server::{
    AppState,
    agent_access::AgentAccessConfig,
    build_state,
    config::Config,
    research::{StartBatch, StartRefusal, drive_batch, start_batch, start_loop, stop_loop},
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
use tokio::{net::TcpListener, task::JoinHandle};
use uuid::Uuid;

#[derive(Default)]
struct Graph {
    nodes: BTreeMap<Uuid, Value>,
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

struct Fixture {
    state: AppState,
    pool: PgPool,
    _db: TestDb,
    graph: Arc<Mutex<Graph>>,
    listener: JoinHandle<()>,
    workspace: Uuid,
    project: Uuid,
    loop_id: Uuid,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

impl Fixture {
    async fn start() -> Self {
        let graph = Arc::new(Mutex::new(Graph::default()));
        let router = Router::new()
            .route("/v1/workspaces/{workspace}/nodes/{id}", get(node))
            .route("/v1/workspaces/{workspace}/mutations", post(mutate))
            .with_state(graph.clone());
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let listener = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });

        let db = TestDb::create().await;
        let store = db.store().await;
        let project = Uuid::new_v4();
        let workspace = Uuid::new_v4();
        let pool = db.pool().await;
        sqlx::query(
            "INSERT INTO project_execution_bindings
                (project_id,revision,binding,validated_at_ms,binding_observation)
             VALUES($1,1,$2,1,'{}')",
        )
        .bind(project)
        .bind(json!({"graph_workspace_id": workspace}))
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
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("graph-token");
        std::fs::write(&token, "g".repeat(48)).unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut config: Config = toml::from_str(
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
"#,
        )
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
        let loop_id = start_loop(
            &state,
            project,
            "research".into(),
            Direction::HigherIsBetter,
        )
        .await
        .unwrap();
        Self {
            state,
            pool,
            _db: db,
            graph,
            listener,
            workspace,
            project,
            loop_id,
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
