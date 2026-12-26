//! G11 Work-view contracts (X8-X13) on human-graph-1 over a fake Graph API.
use crate::common;
use aq_server::agent_access::{AgentAccessConfig, Runtime, human};
use axum::{
    Router,
    body::Body,
    extract::{Path, Query, State},
    http::{Request, StatusCode},
    response::Response,
    routing::get,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    os::unix::fs::PermissionsExt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use tower::ServiceExt;
use uuid::Uuid;

mod hold_observation;
mod label_durations;
mod labels;
mod list_states;
mod offer_waits;
mod routing_decisions;
mod worker_build;

#[derive(Clone, Default)]
struct Graph {
    nodes: Arc<Mutex<HashMap<Uuid, Value>>>,
    contexts: Arc<Mutex<HashMap<Uuid, Value>>>,
    stall_context: Arc<AtomicBool>,
    context_started: Arc<tokio::sync::Notify>,
    trees: Arc<Mutex<HashMap<Uuid, Value>>>,
    cursors: Arc<Mutex<Vec<Option<String>>>>,
    /// A first history page served instead of the synthetic one.
    history: Arc<Mutex<Option<Value>>>,
    /// Whole history pages by task, served before `history`.
    histories: Arc<Mutex<HashMap<Uuid, Value>>>,
    revisions: Arc<Mutex<HashMap<u64, Value>>>,
    /// Graph's blocker aggregate per task; a task without one answers 404.
    readiness: Arc<Mutex<HashMap<Uuid, Value>>>,
}
fn reply(status: u16, body: &Value) -> Response {
    Response::builder()
        .status(status)
        .header("X-AQ-Graph-API-Version", "1")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}
fn found(v: Option<&Value>) -> Response {
    match v {
        Some(v) => reply(200, v),
        None => reply(
            404,
            &json!({"error":{"code":"not_found","message":"missing"}}),
        ),
    }
}
async fn read_node(State(g): State<Graph>, Path((_, id)): Path<(Uuid, Uuid)>) -> Response {
    found(g.nodes.lock().unwrap().get(&id))
}
async fn read_context(State(g): State<Graph>, Path((_, id)): Path<(Uuid, Uuid)>) -> Response {
    if g.stall_context.load(Ordering::SeqCst) {
        g.context_started.notify_one();
        return std::future::pending().await;
    }
    found(g.contexts.lock().unwrap().get(&id))
}
async fn read_readiness(State(g): State<Graph>, Path((_, id)): Path<(Uuid, Uuid)>) -> Response {
    found(g.readiness.lock().unwrap().get(&id))
}
/// Graph's cross-project dependency list: no task here has such an edge.
async fn read_cross_project(Query(q): Query<HashMap<String, String>>) -> Response {
    reply(
        200,
        &json!({"task_id":q.get("task_id"),"version":"1","can_add":true,"items":[],"next_cursor":null}),
    )
}
async fn read_tree(State(g): State<Graph>, Path((_, id)): Path<(Uuid, Uuid)>) -> Response {
    found(g.trees.lock().unwrap().get(&id))
}
async fn list_nodes(State(g): State<Graph>, Query(q): Query<HashMap<String, String>>) -> Response {
    let mut items: Vec<Value> = g.nodes.lock().unwrap().values().cloned().collect();
    items.sort_by_key(|n| n["id"].as_str().unwrap().to_owned());
    let offset = q
        .get("cursor")
        .map(|c| c.parse::<usize>().unwrap())
        .unwrap_or(0);
    let limit = q
        .get("limit")
        .map(|n| n.parse::<usize>().unwrap())
        .unwrap_or(25);
    let next = (items.len() > offset + limit).then(|| (offset + limit).to_string());
    let items: Vec<_> = items.into_iter().skip(offset).take(limit).collect();
    reply(200, &json!({"items":items,"next_cursor":next}))
}
async fn read_history(
    State(g): State<Graph>,
    Path((_, id)): Path<(Uuid, Uuid)>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let cursor = q.get("cursor").cloned();
    g.cursors.lock().unwrap().push(cursor.clone());
    if let Some(page) = g.histories.lock().unwrap().get(&id) {
        return reply(200, page);
    }
    if let Some(page) = g.history.lock().unwrap().clone() {
        return reply(200, &page);
    }
    let secret = |n: u64| history_entry(n, "lifecycle", "set_task_state", secret_data());
    match cursor {
        None => reply(
            200,
            &json!({"items":[secret(2),secret(1)],"next_cursor":"upstream-page-2"}),
        ),
        Some(_) => reply(200, &json!({"items":[],"next_cursor":null})),
    }
}

async fn read_revision(
    State(g): State<Graph>,
    Path((_, _, n)): Path<(Uuid, Uuid, u64)>,
) -> Response {
    found(g.revisions.lock().unwrap().get(&n))
}

/// Entry data the human read must never pass through.
fn secret_data() -> Value {
    json!({"secret":"must-not-escape"})
}
fn history_entry(n: u64, category: &str, operation: &str, data: Value) -> Value {
    json!({"sequence":n,"entry_id":Uuid::new_v4(),"category":category,"actor_id":"fixture",
        "operation":operation,"reason":null,"change_set_id":Uuid::new_v4(),
        "data":data,"created_at":"2026-01-01T00:00:00Z"})
}
fn task(id: Uuid, w: Uuid, title: &str, state: &str) -> Value {
    json!({"id":id,"workspace_id":w,"kind":"task","version":1,"content_revision":1,
        "title":title,"body":"","acceptance_criteria":"","labels":[],"metadata":{},"task_state":state,
        "verification":"unverified","provenance":[],"retired":false,"deleted":false,
        "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","created_by":"fixture",
        "last_verified_by":null,"last_verified_at":null,"retirement_reason":null,"content_type":"note",
        "summary":null,"summary_of_revision":null,"valid_from":null,"valid_until":null,"review_at":null,
        "successor_id":null})
}
fn knowledge(id: Uuid, w: Uuid) -> Value {
    let mut k = task(id, w, "Note", "active");
    k["kind"] = json!("knowledge");
    k["task_state"] = Value::Null;
    k
}
fn edge(w: Uuid, source: Uuid, target: Uuid, edge_type: &str) -> Value {
    json!({"id":Uuid::new_v4(),"workspace_id":w,"source":source,"target":target,"edge_type":edge_type,
        "source_revision":null,"target_revision":null,"version":1,"deleted":false,
        "created_at":"2026-01-01T00:00:00Z","description":null})
}
fn context(root: &Value, nodes: Vec<Value>, edges: Vec<Value>, truncated: bool) -> Value {
    json!({"node":root,"nodes":nodes,"edges":edges,"pinned_revisions":[],"truncated":truncated,"omitted_relationships":{}})
}
/// A complete Context with no neighbours.
fn alone(root: &Value) -> Value {
    context(root, vec![], vec![], false)
}
/// A complete Context of `root`, blocked by the node `blocker` alone.
fn blocked_by(root: &Value, blocker: &Value) -> Value {
    let uuid = |v: &Value| v.as_str().unwrap().parse::<Uuid>().unwrap();
    let w = uuid(&root["workspace_id"]);
    let blocks = edge(w, uuid(&blocker["id"]), uuid(&root["id"]), "blocks");
    context(root, vec![blocker.clone()], vec![blocks], false)
}

/// A Context bounded to `shown` of `root`'s `completed` blockers (plus the
/// `open` one when it is not omitted), with Graph's exact omitted count, and
/// Graph's aggregate over all of them.
fn many_blockers(
    root: &Value,
    completed: usize,
    shown: usize,
    open: Option<&Value>,
) -> (Value, Value) {
    let uuid = |v: &Value| v.as_str().unwrap().parse::<Uuid>().unwrap();
    let w = uuid(&root["workspace_id"]);
    let blockers: Vec<Value> = (0..completed)
        .map(|n| task(Uuid::new_v4(), w, &format!("Done {n}"), "completed"))
        .collect();
    let edges: Vec<Value> = blockers
        .iter()
        .take(shown)
        .map(|b| edge(w, uuid(&b["id"]), uuid(&root["id"]), "blocks"))
        .collect();
    let total = completed + usize::from(open.is_some());
    let shown_nodes: Vec<Value> = blockers.into_iter().take(shown).collect();
    let mut context = context(root, shown_nodes, edges, true);
    context["omitted_relationships"] = json!({"blocks": total - shown});
    let unsatisfied: Vec<Value> = open.iter().map(|o| o["id"].clone()).collect();
    let aggregate = json!({"ready":open.is_none(),"total_blockers":total,"satisfied_blockers":completed,
        "unsatisfied_blocker_ids":unsatisfied,"unsatisfied_blockers_truncated":false});
    (context, aggregate)
}

/// A child task under a parent and a grandparent.
struct Chain {
    child: Uuid,
    parent: Uuid,
    grand: Uuid,
    nodes: Vec<Value>,
    edges: Vec<Value>,
}
impl Chain {
    /// The parent and grandparent take `states`, in that order.
    fn new(w: Uuid, states: [&str; 2]) -> Self {
        let (child, parent, grand) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let nodes = vec![
            task(parent, w, "Parent", states[0]),
            task(grand, w, "Grand", states[1]),
        ];
        let edges = vec![
            edge(w, parent, child, "parent-child"),
            edge(w, grand, parent, "parent-child"),
        ];
        Chain {
            child,
            parent,
            grand,
            nodes,
            edges,
        }
    }
}

struct Fixture {
    f: common::profiled::Fixture,
    graph: Graph,
    app: Router,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}
fn fake_graph(graph: &Graph) -> Router {
    graph_routes(graph).merge(
        Router::new()
            .route("/v1/task-list", axum::routing::post(list_states::task_list))
            .with_state(graph.clone()),
    )
}
fn graph_routes(graph: &Graph) -> Router {
    Router::new()
        .route("/v1/workspaces/{w}/nodes", get(list_nodes))
        .route("/v1/workspaces/{w}/nodes/{id}", get(read_node))
        .route("/v1/workspaces/{w}/nodes/{id}/context", get(read_context))
        .route(
            "/v1/workspaces/{w}/nodes/{id}/readiness",
            get(read_readiness),
        )
        .route("/v1/workspaces/{w}/nodes/{id}/tree", get(read_tree))
        .route(
            "/v1/workspaces/{w}/cross-project-dependencies",
            get(read_cross_project),
        )
        .route("/v1/workspaces/{w}/nodes/{id}/history", get(read_history))
        .route(
            "/v1/workspaces/{w}/nodes/{id}/revisions/{n}",
            get(read_revision),
        )
        .with_state(graph.clone())
}
async fn graph_runtime(url: String, dir: &tempfile::TempDir) -> Runtime {
    let key = dir.path().join("graph-key");
    std::fs::write(&key, b"synthetic-graph-service-key-000000000000").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    Runtime::new(&AgentAccessConfig {
        graph_url: url,
        graph_token_file: key,
        mutation_actor_id: None,
        credential_ttl_ms: 120000,
    })
    .await
    .unwrap()
}
async fn setup() -> Fixture {
    let f = common::profiled::fixture().await;
    common::profiled::insert(&f).await;
    setup_graph(f).await
}

async fn setup_graph(mut f: common::profiled::Fixture) -> Fixture {
    let graph = Graph::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let app = fake_graph(&graph);
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    f.state.agent_access = Some(Arc::new(graph_runtime(url, &dir).await));
    // One router: cursors are bound to the router's boot key.
    let app = human::routes(&f.state).with_state(f.state.clone());
    Fixture {
        f,
        graph,
        app,
        server,
        _dir: dir,
    }
}

#[tokio::test]
async fn swarm_remains_available_while_graph_titles_stall_and_recovers() {
    let f = setup().await;
    let pool = f.f.db.pool().await;
    let (node, boot) = (f.f.node.node_id, f.f.node.boot_id);
    let now = common::profiled::NOW;
    super::dashboard_swarm::mark_seen(&pool, node, now).await;
    super::dashboard_swarm::journal(&pool, node, boot, now).await;
    let task_id = f.held();
    f.put_context(
        task_id,
        alone(&task(task_id, f.w(), "Recovered title", "active")),
    );
    f.graph.stall_context.store(true, Ordering::SeqCst);
    let app = aq_server::build_admin_router(f.f.state.clone());
    let subscriber = tracing_subscriber::fmt()
        .with_test_writer()
        .with_env_filter("aq_server::swarm_read=debug")
        .finish();
    let _trace = tracing::subscriber::set_default(subscriber);
    let read = |path| {
        let app = app.clone();
        async move {
            let start = Instant::now();
            let response = app
                .oneshot(
                    Request::get(path)
                        .header("x-aq-dev-email", "owner@localhost")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            eprintln!(
                "{path} HTTP {} {}ms",
                status.as_u16(),
                start.elapsed().as_millis()
            );
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            serde_json::from_slice::<Value>(&body).unwrap()
        }
    };
    let allocations = async {
        tokio::time::timeout(
            std::time::Duration::from_secs(4),
            f.graph.context_started.notified(),
        )
        .await
        .expect("Graph title request started");
        read("/api/v1/swarm/allocations").await
    };
    let (slow, allocation) = tokio::join!(read("/api/v1/swarm"), allocations);
    let evidence = &allocation["data"]["machines"][0]["nodes"][0];
    assert_eq!(evidence["boot_id"], json!(boot));
    assert_eq!(evidence["allocation"]["compute_claims"], 1);
    let title = |body: &Value| {
        body["data"]["machines"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["nodes"].as_array().unwrap())
            .flat_map(|n| n["agents"].as_array().unwrap())
            .find(|a| a["task"]["id"] == json!(task_id))
            .unwrap()["task"]["title"]
            .clone()
    };
    assert_eq!(title(&slow), task_id.to_string());
    f.graph.stall_context.store(false, Ordering::SeqCst);
    assert_eq!(title(&read("/api/v1/swarm").await), "Recovered title");
}
impl Fixture {
    fn w(&self) -> Uuid {
        self.f.selection.lineage.workspace_id
    }
    /// The fixture's attempt holds this task.
    fn held(&self) -> Uuid {
        self.f.selection.lineage.task_id
    }
    fn put_readiness(&self, id: Uuid, aggregate: Value) {
        self.graph.readiness.lock().unwrap().insert(id, aggregate);
    }
    fn put_context(&self, id: Uuid, context: Value) {
        self.graph.contexts.lock().unwrap().insert(id, context);
    }
    /// Serves each node, and a complete Context of it that holds the others.
    fn put_mutual(&self, nodes: &[(Uuid, Value)]) {
        self.graph.nodes.lock().unwrap().extend(nodes.to_vec());
        for (id, node) in nodes {
            let others = nodes.iter().filter(|(other, _)| other != id);
            let others: Vec<Value> = others.map(|(_, n)| n.clone()).collect();
            self.put_context(*id, context(node, others, vec![], false));
        }
    }
    /// Serves `chain`'s child, in `state`, with its parent and grandparent.
    fn put_chain(&self, chain: Chain, state: &str, truncated: bool) -> Uuid {
        let child = task(chain.child, self.w(), "Child", state);
        let c = context(&child, chain.nodes, chain.edges, truncated);
        self.put_context(chain.child, c);
        chain.child
    }
    async fn get(&self, path: &str) -> Value {
        let project = self.f.selection.lineage.project_id;
        let res = self
            .app
            .clone()
            .oneshot(
                Request::get(format!("/api/human/projects/{project}{path}"))
                    .header("x-aq-dev-email", "owner@localhost")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let body: Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        let schema: Value = serde_json::from_str(include_str!(
            "../../../../protocol/human-graph/v1/schema.json"
        ))
        .unwrap();
        assert!(
            aq_agent_api::check(&schema, &schema, &body),
            "schema {path}: {body}"
        );
        assert!(!body.to_string().contains("must-not-escape"));
        body["data"].clone()
    }
    async fn work(&self, id: Uuid) -> Value {
        self.get(&format!("/tasks/{id}/work")).await
    }
    async fn pool(&self) -> sqlx::PgPool {
        self.f.db.pool().await
    }
}

#[tokio::test]
async fn graph_reports_parent_omitted_counts_and_expansion() {
    let x = setup().await;
    let w = x.w();
    let (root, parent) = (Uuid::new_v4(), Uuid::new_v4());
    let kids: Vec<Uuid> = (0..3).map(|_| Uuid::new_v4()).collect();
    let note = Uuid::new_v4();
    let root_node = task(root, w, "Root", "active");
    let mut nodes = vec![task(parent, w, "Epic", "active")];
    nodes.extend(
        kids.iter()
            .zip(["completed", "completed", "active"])
            .map(|(k, s)| task(*k, w, "Child", s)),
    );
    nodes.push(knowledge(note, w));
    let mut edges = vec![
        edge(w, parent, root, "parent-child"),
        edge(w, root, note, "references"),
    ];
    edges.extend(kids.iter().map(|k| edge(w, root, *k, "parent-child")));
    x.put_context(root, context(&root_node, nodes, edges, false));

    let g = x.get(&format!("/tasks/{root}/graph?limit=1")).await;
    assert_eq!(g["parent"]["id"], json!(parent));
    assert_eq!(g["parent"]["title"], "Epic");
    assert_eq!(g["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(g["truncated"], true);
    let omitted = &g["omitted"];
    assert_eq!(omitted["tasks"], "3");
    assert_eq!(omitted["tasks_by_state"]["completed"], "2");
    assert_eq!(omitted["tasks_by_state"]["active"], "1");
    assert_eq!(omitted["other_nodes"], "1");
    assert_eq!(omitted["edges"], "4");
    assert_eq!(omitted["exact"], true);
    assert_eq!(g["expansion"]["limit"], "4");

    let full = x.get(&format!("/tasks/{root}/graph")).await;
    assert_eq!(full["nodes"].as_array().unwrap().len(), 5);
    assert_eq!(full["omitted"]["tasks"], "0");
    assert_eq!(full["expansion"], Value::Null);
}

#[tokio::test]
async fn work_explains_readiness_blockers_and_attached_execution() {
    let x = setup().await;
    let w = x.w();
    let held = x.held();
    let (waiting, ready, unknown, blocker, done) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let open = task(blocker, w, "Schema first", "active");
    let closed = task(done, w, "Done first", "completed");
    x.put_context(held, blocked_by(&task(held, w, "Held", "active"), &open));
    x.put_context(
        waiting,
        blocked_by(&task(waiting, w, "Waiting", "active"), &open),
    );
    x.put_context(
        ready,
        blocked_by(&task(ready, w, "Ready", "active"), &closed),
    );
    let unsure = task(unknown, w, "Unknown", "active");
    x.put_context(unknown, context(&unsure, vec![], vec![], true));

    let running = x.work(held).await;
    assert_eq!(running["readiness"]["state"], "running");
    assert_eq!(running["execution"]["task_id"], json!(held));
    assert!(running["execution"]["session_id"].is_string());

    let blocked = x.work(waiting).await;
    assert_eq!(blocked["readiness"]["state"], "waiting");
    assert_eq!(blocked["execution"], Value::Null);
    let b = &blocked["readiness"]["blockers"][0];
    assert_eq!(b["id"], json!(blocker));
    assert_eq!(b["title"], "Schema first");
    assert_eq!(b["satisfied"], false);

    let free = x.work(ready).await;
    assert_eq!(free["readiness"]["state"], "ready");
    assert_eq!(free["readiness"]["blockers"][0]["satisfied"], true);

    let unsure = x.work(unknown).await;
    assert_eq!(unsure["readiness"]["state"], "unknown");
    assert_eq!(unsure["readiness"]["complete"], false);
    assert_eq!(
        unsure["readiness"]["reasons"][0]["code"],
        "context_truncated"
    );
}

/// A task with more completed blockers than the Context holds is ready, and one
/// with an open blocker among the omitted ones waits naming it; neither is
/// `unknown`. Without Graph's aggregate the truncation still makes it unknown.
#[tokio::test]
async fn a_truncated_context_settles_blockers_from_graphs_aggregate() {
    let x = setup().await;
    let w = x.w();
    let (many, waiting, failed) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (many_node, waiting_node) = (
        task(many, w, "Many", "active"),
        task(waiting, w, "Waiting", "active"),
    );
    let (mut context, aggregate) = many_blockers(&many_node, 120, 62, None);
    // The first prerequisite completed between Context and readiness reads.
    context["nodes"][0]["task_state"] = json!("active");
    x.put_context(many, context);
    x.put_readiness(many, aggregate);
    let open = task(Uuid::new_v4(), w, "Last one", "active");
    let (context, aggregate) = many_blockers(&waiting_node, 120, 62, Some(&open));
    x.put_context(waiting, context);
    x.put_readiness(waiting, aggregate);
    let (context, _) = many_blockers(&task(failed, w, "Failed", "active"), 120, 62, None);
    x.put_context(failed, context);

    let ready = x.work(many).await["readiness"].clone();
    assert_eq!(ready["state"], "ready");
    assert_eq!(ready["complete"], true);
    assert_eq!(ready["reasons"], json!([]));
    assert_eq!(
        ready["blocker_counts"],
        json!({"total":"120","satisfied":"120","unsatisfied":"0"})
    );
    assert_eq!(ready["blockers"].as_array().unwrap().len(), 62);

    let blocked = x.work(waiting).await["readiness"].clone();
    assert_eq!(blocked["state"], "waiting");
    assert_eq!(
        blocked["blocker_counts"],
        json!({"total":"121","satisfied":"120","unsatisfied":"1"})
    );
    let named = (blocked["blockers"].as_array().unwrap().iter())
        .find(|b| b["satisfied"] == false)
        .unwrap();
    assert_eq!(named["id"], open["id"]);
    assert_eq!(named["edge_id"], Value::Null);

    let unknown = x.work(failed).await["readiness"].clone();
    assert_eq!(unknown["state"], "unknown");
    assert_eq!(unknown["reasons"][0]["code"], "context_truncated");
    assert!(unknown.get("blocker_counts").is_none());
}

/// A remote prerequisite is outside the complete local Context and may also
/// be outside the reader's authority to name. Its counts still gate the task.
#[tokio::test]
async fn complete_local_context_keeps_cross_project_prerequisite_counts() {
    let x = setup().await;
    let id = Uuid::new_v4();
    x.put_context(id, alone(&task(id, x.w(), "Remote dependency", "active")));
    x.put_readiness(
        id,
        json!({"ready":false,"total_blockers":1,"satisfied_blockers":0,
        "unsatisfied_blocker_ids":[],"unsatisfied_blockers_truncated":true}),
    );
    let work = x.work(id).await;
    let readiness = &work["readiness"];
    assert_eq!(readiness["state"], "waiting", "{work}");
    assert_eq!(readiness["complete"], true);
    assert_eq!(readiness["blockers"], json!([]));
    assert_eq!(
        readiness["blocker_counts"],
        json!({"total":"1","satisfied":"0","unsatisfied":"1"})
    );
}

/// A truncated Context's graph read reports the relationships it left out.
#[tokio::test]
async fn graph_reports_the_true_edge_count_of_a_truncated_context() {
    let x = setup().await;
    let root = Uuid::new_v4();
    let (context, _) = many_blockers(&task(root, x.w(), "Root", "active"), 120, 62, None);
    x.put_context(root, context);
    let g = x.get(&format!("/tasks/{root}/graph")).await;
    assert_eq!(g["truncated"], true);
    assert_eq!(g["omitted"]["relationships"], json!({"blocks":"58"}));
    assert_eq!(g["omitted"]["edges_total"], "120");
    assert_eq!(g["omitted"]["exact"], false);
}

/// Graph's ready query leaves out a task under a draft or retired ancestor
/// and a container with live children; the work read must not say `ready`.
#[tokio::test]
async fn work_names_the_hierarchy_that_keeps_an_active_task_out_of_the_queue() {
    let x = setup().await;
    draft_parent_holds_a_child_with_a_satisfied_prerequisite(&x).await;
    draft_or_retired_grandparent_holds_the_child(&x).await;
    active_ancestors_leave_a_runnable_leaf_ready(&x).await;
    live_children_hold_an_active_container(&x).await;
    unreturned_parent_or_truncated_context_is_unknown(&x).await;
    terminal_tasks_and_a_running_attempt_keep_their_state(&x).await;
}

/// The reproduced case: a satisfied prerequisite and a draft parent.
async fn draft_parent_holds_a_child_with_a_satisfied_prerequisite(x: &Fixture) {
    let w = x.w();
    let mut chain = Chain::new(w, ["draft", "active"]);
    let parent = chain.parent;
    let done = Uuid::new_v4();
    chain.nodes.push(task(done, w, "Done", "completed"));
    chain.edges.push(edge(w, done, chain.child, "blocks"));
    let child = x.put_chain(chain, "active", false);
    let r = x.work(child).await;
    assert_eq!(r["readiness"]["state"], "waiting", "{r}");
    assert_eq!(r["readiness"]["blockers"][0]["satisfied"], true);
    let h = &r["readiness"]["hierarchy"];
    assert_eq!(h.as_array().unwrap().len(), 1, "{h}");
    assert_eq!(h[0]["relationship"], "ancestor");
    assert_eq!(
        (&h[0]["code"], &h[0]["level"]),
        (&json!("ancestor_draft"), &json!(1))
    );
    assert_eq!(
        (&h[0]["id"], &h[0]["task_state"]),
        (&json!(parent), &json!("draft"))
    );
    assert_eq!(r["parent"]["id"], json!(parent));
}

/// The grandparent is the third level; a retired one blocks as well.
async fn draft_or_retired_grandparent_holds_the_child(x: &Fixture) {
    let chain = Chain::new(x.w(), ["active", "draft"]);
    let grand = chain.grand;
    let child = x.put_chain(chain, "active", false);
    let r = x.work(child).await;
    assert_eq!(r["readiness"]["state"], "waiting", "{r}");
    assert_eq!(r["readiness"]["hierarchy"][0]["id"], json!(grand));
    assert_eq!(r["readiness"]["hierarchy"][0]["level"], 2);

    let mut chain = Chain::new(x.w(), ["active", "active"]);
    let grand = chain.grand;
    chain.nodes[1]["retired"] = json!(true);
    let child = x.put_chain(chain, "active", false);
    let r = x.work(child).await;
    assert_eq!(r["readiness"]["state"], "waiting", "{r}");
    assert_eq!(r["readiness"]["hierarchy"][0]["code"], "ancestor_retired");
    assert_eq!(r["readiness"]["hierarchy"][0]["id"], json!(grand));
}

/// Active ancestors: a genuinely runnable leaf stays ready, with no new field.
async fn active_ancestors_leave_a_runnable_leaf_ready(x: &Fixture) {
    let child = x.put_chain(Chain::new(x.w(), ["active", "active"]), "active", false);
    let r = x.work(child).await;
    assert_eq!(r["readiness"]["state"], "ready", "{r}");
    assert!(r["readiness"].get("hierarchy").is_none());
}

/// An active container is not a leaf: its live children run instead.
async fn live_children_hold_an_active_container(x: &Fixture) {
    let w = x.w();
    let (container, kid) = (Uuid::new_v4(), Uuid::new_v4());
    x.put_context(
        container,
        context(
            &task(container, w, "Child", "active"),
            vec![task(kid, w, "Kid", "active")],
            vec![edge(w, container, kid, "parent-child")],
            false,
        ),
    );
    let r = x.work(container).await;
    assert_eq!(r["readiness"]["state"], "waiting", "{r}");
    let h = &r["readiness"]["hierarchy"][0];
    assert_eq!(
        (&h["relationship"], &h["code"]),
        (&json!("child"), &json!("has_live_children"))
    );
    assert_eq!(h["id"], json!(kid));
}

/// A parent Graph did not return, or a truncated Context, is unknown.
async fn unreturned_parent_or_truncated_context_is_unknown(x: &Fixture) {
    let w = x.w();
    let (child, parent) = (Uuid::new_v4(), Uuid::new_v4());
    x.put_context(
        child,
        context(
            &task(child, w, "Child", "active"),
            vec![],
            vec![edge(w, parent, child, "parent-child")],
            false,
        ),
    );
    let r = x.work(child).await;
    assert_eq!(r["readiness"]["state"], "unknown", "{r}");
    assert_eq!(r["readiness"]["complete"], false);
    let child = x.put_chain(Chain::new(w, ["active", "active"]), "active", true);
    assert_eq!(x.work(child).await["readiness"]["state"], "unknown");
}

/// Terminal tasks and a running attempt keep their own state.
async fn terminal_tasks_and_a_running_attempt_keep_their_state(x: &Fixture) {
    let w = x.w();
    for state in ["completed", "canceled", "draft"] {
        let child = x.put_chain(Chain::new(w, ["draft", "draft"]), state, false);
        let r = x.work(child).await;
        assert_eq!(r["readiness"]["state"], state, "{r}");
        assert!(r["readiness"].get("hierarchy").is_none());
    }
    let held = x.held();
    let chain = Chain::new(w, ["draft", "active"]);
    let held_under_draft = context(
        &task(held, w, "Child", "active"),
        chain.nodes,
        vec![edge(w, chain.parent, held, "parent-child")],
        false,
    );
    x.put_context(held, held_under_draft);
    let r = x.work(held).await;
    assert_eq!(r["readiness"]["state"], "running", "{r}");
}

fn role(id: &str, source: &str) -> Value {
    json!({"id":id,"source":source})
}

/// Spec 0014 §5.5: every task read shows the effective role and where it
/// comes from, and the work read holds a task whose role is disabled or gone.
#[tokio::test]
async fn task_reads_show_the_effective_role_and_hold_a_disabled_or_missing_one() {
    let x = setup().await;
    let (w, pool) = (x.w(), x.pool().await);
    let named = |id: Uuid, title: &str, role: &str| {
        let mut t = task(id, w, title, "active");
        t["metadata"] = json!({"aq:role":role,"aq:task_type":"feature"});
        t
    };
    let (plain, review, gone, draft) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    common::save_role(&pool, x.f.actor, "developer", "tester", true).await;
    let mut drafted = named(draft, "Draft", "reviewer");
    drafted["task_state"] = json!("draft");
    x.put_mutual(&[
        (plain, task(plain, w, "Plain", "active")),
        (review, named(review, "Review", "reviewer")),
        (gone, named(gone, "Gone", "tester")),
        (draft, drafted),
    ]);
    let expected = [
        (plain, role("developer", "project_default")),
        (review, role("reviewer", "task")),
        (gone, role("tester", "task")),
        (draft, role("reviewer", "task")),
    ];
    every_task_read_shows_the_role(&x, plain, &expected).await;
    assert_eq!(x.work(review).await["readiness"]["state"], "ready");

    // A disabled role and a role that no longer exists hold their tasks.
    common::save_role(&pool, x.f.actor, "reviewer", "reviewer", false).await;
    common::delete_role(&pool, x.f.actor, "tester").await;
    disabled_and_missing_roles_hold_their_tasks(&x, review, gone).await;
    // A task on the default role is not affected, and a draft is not held.
    let free = x.work(plain).await;
    assert_eq!(free["readiness"]["state"], "ready");
    assert_eq!(free["readiness"]["reasons"], json!([]));
    let idle = x.work(draft).await;
    assert_eq!(idle["readiness"]["state"], "draft");
    assert_eq!(idle["readiness"]["reasons"], json!([]));
    // Enabling the role again releases the task.
    common::save_role(&pool, x.f.actor, "reviewer", "reviewer", true).await;
    assert_eq!(x.work(review).await["readiness"]["state"], "ready");
}

/// Task detail, the task page, the graph (around `root`) and the work read
/// agree on each task's role, and nothing holds a task yet.
async fn every_task_read_shows_the_role(x: &Fixture, root: Uuid, expected: &[(Uuid, Value)]) {
    let page = x.get("/tasks?limit=10").await;
    let graph = x.get(&format!("/tasks/{root}/graph")).await;
    for (id, role) in expected {
        assert_eq!(&x.get(&format!("/tasks/{id}")).await["role"], role);
        for listed in [&page["items"], &graph["nodes"]] {
            let found = listed.as_array().unwrap().iter();
            let found = found.clone().find(|n| n["id"] == json!(id)).unwrap();
            assert_eq!(&found["role"], role, "{found}");
        }
        let work = x.work(*id).await;
        assert_eq!(&work["role"], role);
        assert_eq!(work["readiness"]["reasons"], json!([]), "{work}");
    }
}

async fn disabled_and_missing_roles_hold_their_tasks(x: &Fixture, review: Uuid, gone: Uuid) {
    let held = x.work(review).await;
    assert_eq!(held["readiness"]["state"], "held", "{held}");
    let reason = &held["readiness"]["reasons"][0];
    assert_eq!(reason["code"], "role_disabled");
    assert_eq!(reason["label"], "Task role unavailable");
    assert_eq!(
        reason["ends_when"],
        "The hold ends when the role is enabled or the task uses an available role."
    );
    assert_eq!(reason["role"], "reviewer");
    assert_eq!(
        reason["message"],
        "AQ does not offer this task: its role `reviewer` is disabled. Enable the role in Settings or change the task's role."
    );
    let missing = x.work(gone).await;
    assert_eq!(missing["readiness"]["state"], "held", "{missing}");
    assert_eq!(missing["role"], role("tester", "task"));
    let reason = &missing["readiness"]["reasons"][0];
    assert_eq!(
        (&reason["code"], &reason["role"]),
        (&json!("role_missing"), &json!("tester"))
    );
    assert!(
        reason["message"]
            .as_str()
            .unwrap()
            .contains("its role `tester` does not exist")
    );
}

/// A supervisor can tell a hung launch from a quiet run: the attached execution names its
/// node and the last time the server recorded an event of it.
#[tokio::test]
async fn work_execution_shows_node_and_last_event_time() {
    let x = setup().await;
    let (held, pool) = (x.held(), x.pool().await);
    x.put_context(held, alone(&task(held, x.w(), "Held", "active")));
    let attempt = x.f.profiled.offer.binding.attempt_id;
    let node: Uuid =
        sqlx::query_scalar("SELECT node_id FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&pool)
            .await
            .unwrap();
    let silent = x.get(&format!("/tasks/{held}/work")).await;
    assert_eq!(silent["execution"]["node_id"], json!(node));
    // Task b5e1c7a3: the generation `result.delivery.ancestry` and
    // `result.delivery.merged` name for this attempt's result.
    let generation = x.f.profiled.offer.binding.assignment_generation;
    assert_eq!(
        silent["execution"]["assignment_generation"],
        json!(generation)
    );
    assert_eq!(silent["execution"]["last_event_at_ms"], Value::Null);
    sqlx::query("INSERT INTO observation_nodes(node_id,event_count,retained_bytes) VALUES($1,2,0)")
        .bind(node)
        .execute(&pool)
        .await
        .unwrap();
    for (sequence, at) in [(1_i64, 1_000_i64), (2, 5_000)] {
        sqlx::query("INSERT INTO observation_events(event_id,node_id,sequence,lineage_id,attempt_id,recorded_at_ms,record,decision) VALUES($1,$2,$3,$4,$5,$6,'{}','{}')")
            .bind(Uuid::new_v4())
            .bind(node)
            .bind(sequence)
            .bind(held)
            .bind(attempt)
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
    }
    let seen = x.get(&format!("/tasks/{held}/work")).await;
    assert_eq!(seen["execution"]["last_event_at_ms"], json!(5_000));
}

#[tokio::test]
async fn task_pages_carry_attached_executions() {
    let x = setup().await;
    let w = x.w();
    let held = x.held();
    let other = Uuid::new_v4();
    x.graph.nodes.lock().unwrap().extend([
        (held, task(held, w, "Held", "active")),
        (other, task(other, w, "Idle", "active")),
    ]);
    let page = x.get("/tasks?limit=10").await;
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    let executions = page["executions"].as_array().unwrap();
    assert_eq!(executions.len(), 1);
    assert_eq!(executions[0]["task_id"], json!(held));
    assert_eq!(
        executions[0]["assignment_generation"],
        json!(x.f.profiled.offer.binding.assignment_generation)
    );
}

#[tokio::test]
async fn history_pages_graph_entries_and_attempts_with_bound_cursor() {
    let x = setup().await;
    let held = x.held();
    let node = task(held, x.w(), "Held", "active");
    x.graph.nodes.lock().unwrap().insert(held, node);
    let h = x.get(&format!("/tasks/{held}/history")).await;
    assert_eq!(h["items"].as_array().unwrap().len(), 2);
    assert_eq!(h["items"][0]["sequence"], "2");
    assert_eq!(h["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(h["attempts"][0]["holds_task"], true);
    // Task e3a91f5c: every attempt names what started it.
    let started = &h["attempts"][0]["started_by"];
    assert!(started["mechanism"].is_string(), "{h}");
    assert!(started.get("predecessor_attempt_id").is_some(), "{h}");
    let cursor = h["next_cursor"].as_str().unwrap();
    assert_ne!(cursor, "upstream-page-2");
    let next = x
        .get(&format!("/tasks/{held}/history?cursor={cursor}"))
        .await;
    assert_eq!(next["next_cursor"], Value::Null);
    assert_eq!(
        x.graph.cursors.lock().unwrap().clone(),
        vec![None, Some("upstream-page-2".to_owned())]
    );
    // Spec 0014 §7.1: an attempt of the timeline shows what it ran with, in
    // the shape of the attached execution; without a summary, no key.
    assert!(h["attempts"][0].get("ran_with").is_none());
    let attempt: Uuid = h["attempts"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let summary = record_ran_with(&x, attempt).await;
    let shown = x.get(&format!("/tasks/{held}/history")).await;
    assert_eq!(
        shown["attempts"][0]["ran_with"],
        serde_json::to_value(&summary).unwrap()
    );
}

async fn record_ran_with(x: &Fixture, attempt: Uuid) -> aq_role_settings::attempts::RanWith {
    let summary = aq_role_settings::attempts::RanWith {
        role: "developer".into(),
        level: "standard-high".into(),
        provider: "anthropic".into(),
        model: "claude-sonnet-5-5".into(),
        reasoning: "high".into(),
        harness: "claude".into(),
        execution_profile: "sandbox".into(),
        snapshot_digest: None,
    };
    let pool = x.pool().await;
    let mut conn = pool.acquire().await.unwrap();
    aq_role_settings::attempts::record(&mut conn, attempt, &summary)
        .await
        .unwrap();
    summary
}

#[tokio::test]
async fn summary_counts_descendant_completion_and_marks_truncation() {
    let x = setup().await;
    let w = x.w();
    let (root, a, b, c) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let leaf = |id, s| json!({"node":task(id, w, "Leaf", s),"children":[],"truncated":false});
    let tree = json!({"node":task(root, w, "Epic", "active"),"truncated":false,"children":[
        leaf(a, "completed"),
        {"node":task(b, w, "Mid", "active"),"truncated":true,"children":[leaf(c, "completed")]},
    ]});
    x.graph.trees.lock().unwrap().insert(root, tree);
    let s = x.get(&format!("/tasks/{root}/summary")).await;
    let implementation = &s["implementation"];
    assert_eq!(implementation["total"], "3");
    assert_eq!(implementation["by_state"]["completed"], "2");
    assert_eq!(implementation["by_state"]["active"], "1");
    assert_eq!(implementation["complete"], false);
    assert_eq!(s["delivery"]["state"], "unavailable");
}

#[tokio::test]
async fn work_reports_a_stopped_holding_attempt_as_held_with_its_reason() {
    // QA P1-01: the AQ cancel drill's attempt was cancelled and stopped, but
    // keeps the task claim; readiness said `running`.
    let x = setup().await;
    let held = x.held();
    let attempt = x.f.profiled.offer.binding.attempt_id;
    x.put_context(held, alone(&task(held, x.w(), "Held", "active")));
    let running = x.work(held).await;
    assert_eq!(running["readiness"]["state"], "running");
    assert_eq!(running["readiness"]["reasons"], json!([]));

    cancel_and_stop_keeping_the_claim(&x, attempt).await;

    let held_work = x.work(held).await;
    let readiness = &held_work["readiness"];
    assert_eq!(readiness["state"], "held", "{held_work}");
    assert_eq!(
        readiness["reasons"][0]["code"],
        "cancelled_attempt_holds_task"
    );
    assert_eq!(readiness["reasons"][0]["attempt_id"], json!(attempt));
    assert_eq!(held_work["execution"]["status"], "finished");
}

/// Records the attempt's authority as finished, cancelled and stopped, with
/// its launch owner and claim still in place.
async fn cancel_and_stop_keeping_the_claim(x: &Fixture, attempt: Uuid) {
    use aq_server::execution::{
        authority::hot::{HotState, LaunchOwner},
        profiled::{Status, Stop},
    };
    let pool = x.pool().await;
    let mut hot = HotState::from_compat(&x.f.profiled).unwrap();
    sqlx::query("INSERT INTO profiled_authority_hot(attempt_id,state,record_revision,authority_revision,grant_revision) VALUES($1,$2,1,1,0)")
        .bind(attempt).bind(json!(hot)).execute(&pool).await.unwrap();
    hot.status = Status::Finished;
    hot.owner = Some(LaunchOwner {
        guardian_id: Uuid::new_v4(),
        launch_id: Uuid::new_v4(),
        reservation_id: Uuid::new_v4(),
    });
    hot.stop = Stop::Stopped {
        receipt: common::profiled::artifact("stop", b"stop"),
    };
    hot.cancellation_id = Some(Uuid::new_v4());
    hot.revoked = true;
    sqlx::query("UPDATE profiled_authority_hot SET state=$2 WHERE attempt_id=$1")
        .bind(attempt)
        .bind(json!(hot))
        .execute(&pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn history_entries_say_what_changed() {
    // QA P1-08: entries named only the operation and category.
    let x = setup().await;
    let w = x.w();
    let held = x.held();
    let blocker = Uuid::new_v4();
    let snapshot = |revision: u64, priority: i64, title: &str| {
        let mut n = task(held, w, title, "active");
        n["content_revision"] = json!(revision);
        n["metadata"] = json!({"aq:priority": priority});
        n
    };
    x.graph
        .nodes
        .lock()
        .unwrap()
        .insert(held, task(held, w, "Held", "active"));
    x.graph.revisions.lock().unwrap().insert(
        1,
        json!({"node":snapshot(1, 0, "Held"),"links":null,"relationships_available":false}),
    );
    let transition = json!({"from":"active","to":"completed","version":3});
    *x.graph.history.lock().unwrap() = Some(json!({"items":[
        history_entry(5, "revision", "updated", snapshot(2, 5, "Held")),
        history_entry(6, "lifecycle", "transitioned", transition),
        history_entry(7, "edge", "added", edge(w, blocker, held, "blocks")),
        history_entry(8, "lifecycle", "set_task_state", secret_data()),
    ],"next_cursor":null}));
    let h = x.get(&format!("/tasks/{held}/history")).await;
    let items = h["items"].as_array().unwrap();
    assert_eq!(
        items[0]["change"]["fields"],
        json!([{"field":"priority","from":"0","to":"5"}])
    );
    assert_eq!(
        items[0]["change"]["complete"], true,
        "revision 1 read from Graph"
    );
    assert_eq!(items[1]["change"]["summary"], "active → completed");
    assert_eq!(
        items[2]["change"]["edge"],
        json!({"edge_type":"blocks","direction":"incoming","node_id":blocker})
    );
    assert_eq!(items[3]["change"], Value::Null);
}

#[test]
fn work_and_history_examples_match_the_schema() {
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../protocol/human-graph/v1/schema.json"
    ))
    .unwrap();
    for example in [
        include_str!("../../../../protocol/human-graph/v1/examples/work.json"),
        include_str!("../../../../protocol/human-graph/v1/examples/history.json"),
    ] {
        let body: Value = serde_json::from_str(example).unwrap();
        assert!(aq_agent_api::check(&schema, &schema, &body), "{body}");
    }
    // An unknown readiness state or hold code is rejected.
    let mut work: Value = serde_json::from_str(include_str!(
        "../../../../protocol/human-graph/v1/examples/work.json"
    ))
    .unwrap();
    work["data"]["readiness"]["reasons"][0]["code"] = json!("held_for_fun");
    assert!(!aq_agent_api::check(&schema, &schema, &work));
    work["data"]["readiness"] = aq_human_work::readiness(
        Some("active"),
        None,
        vec![],
        aq_human_work::TaskDependencies::new(vec![], false),
    );
    assert!(aq_agent_api::check(&schema, &schema, &work), "{work}");
}

#[test]
fn work_schema_accepts_milestone_capture_policy() {
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../protocol/human-graph/v1/schema.json"
    ))
    .unwrap();
    let mut work: Value = serde_json::from_str(include_str!(
        "../../../../protocol/human-graph/v1/examples/work.json"
    ))
    .unwrap();
    // The endpoint emits these fields even on ordinary tasks.
    work["data"]["milestone"] = json!(false);
    work["data"]["capture_policy"] = Value::Null;
    assert!(aq_agent_api::check(&schema, &schema, &work), "{work}");
    work["data"]["milestone"] = json!(true);
    work["data"]["capture_policy"] = json!({"revision":"1","requirements":[]});
    assert!(aq_agent_api::check(&schema, &schema, &work), "{work}");
    let feedback: Value = serde_json::from_str(include_str!(
        "../../../../protocol/results-feedback/v1/schema.json"
    ))
    .unwrap();
    // Reuse the result policy contract, including its nested closed objects.
    for name in ["CapturePolicy", "CaptureRequirement", "Viewport"] {
        assert_eq!(schema["$defs"][name], feedback["$defs"][name]);
    }
    for kind in ["image", "video"] {
        work["data"]["capture_policy"]["requirements"] = json!([{
            "id":"capture-1", "policy_revision":"1", "kind":kind,
            "scenario":"Show checkout", "steps":[],
            "viewport":{"width_css":1280,"height_css":720,"dpr_milli":1000},
            "environment":"milestone:capture-1", "count":1,"required":true,
            "applicability":"always","gate_binding":"delivery_playbook"
        }]);
        assert!(aq_agent_api::check(&schema, &schema, &work), "{work}");
    }
    let valid = work.clone();
    work["data"]["capture_policy"]["requirements"][0]["count"] = json!("1");
    assert!(!aq_agent_api::check(&schema, &schema, &work));
    work = valid;
    work["data"]["capture_policy"]["requirements"][0]["unexpected"] = json!(true);
    assert!(!aq_agent_api::check(&schema, &schema, &work));
}

async fn set_routing(pool: &sqlx::PgPool, enabled: bool) {
    sqlx::query("UPDATE routing_state SET enabled=$1 WHERE singleton")
        .bind(enabled)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn work_read_reports_waiting_then_routed() {
    let x = setup().await;
    let (w, id) = (x.w(), Uuid::new_v4());
    let node = task(id, w, "Unrouted", "active");
    x.put_context(id, alone(&node));
    let pool = x.pool().await;
    set_routing(&pool, true).await;
    let waiting = x.work(id).await;
    assert_eq!(waiting["readiness"]["state"], "ready");
    // The read has no ready time, so the node's updated_at (2026-01-01T00:00:00Z) is used.
    assert_eq!(
        waiting["routing"],
        json!({"state":"waiting","since_ms":1767225600000_i64})
    );
    // Routing on, not ready (an open blocker), no route: nothing is held back for routing.
    let (blocked, blocker) = (Uuid::new_v4(), Uuid::new_v4());
    x.put_context(
        blocked,
        blocked_by(
            &task(blocked, w, "Blocked", "active"),
            &task(blocker, w, "First", "active"),
        ),
    );
    let held = x.work(blocked).await;
    assert_eq!(held["readiness"]["state"], "waiting");
    assert_eq!(held["routing"], json!({"state":"unrouted"}));
    // Routing off and no route: the owner can still route by hand.
    set_routing(&pool, false).await;
    assert_eq!(x.work(id).await["routing"], json!({"state":"unrouted"}));
    set_routing(&pool, true).await;

    route_by_owner(&x, &node).await;
    assert_eq!(
        x.work(id).await["routing"],
        json!({"state":"routed","since_ms":1790000000000_i64,"route":{"class":"standard-high",
            "harnesses":["codex"],"providers":["openai"],"prefer":[],"lane":"backend",
            "prefer_providers":["openai"],"prefer_harnesses":["codex"],
            "sequence":1,"required_harnesses":["codex"],"required_providers":["openai"],
            "provider_intent":"any","source":"owner","policy_digest":null}})
    );
    swarm_ceiling_holds_a_routed_task_until_it_expires(&x, id).await;
    no_capable_node_is_reported_instead_of_a_slot_wait(&x, id).await;
}

/// Records an owner route for `node` and serves the node with it.
async fn route_by_owner(x: &Fixture, node: &Value) {
    let id: Uuid = node["id"].as_str().unwrap().parse().unwrap();
    let route: aq_routing::Route = serde_json::from_value(json!({"class":"standard-high",
        "harnesses":["codex"],"providers":["openai"],"prefer":[],"lane":"backend",
        "provider_intent":"any","reasons":[],"classification":null,"policy_digest":null,
        "structure_revision":null,"source":"owner"}))
    .unwrap();
    sqlx::query(
        "INSERT INTO task_routes(task_id,sequence,route,at_ms) VALUES($1,1,$2,1790000000000)",
    )
    .bind(id)
    .bind(sqlx::types::Json(&route))
    .execute(&x.pool().await)
    .await
    .unwrap();
    let mut routed = node.clone();
    routed["metadata"] =
        aq_routing::with_route(&node["metadata"], Some(&route.compact(1).unwrap())).unwrap();
    x.put_context(id, alone(&routed));
}

async fn swarm_ceiling_holds_a_routed_task_until_it_expires(x: &Fixture, id: Uuid) {
    let pool = x.pool().await;
    sqlx::query("INSERT INTO swarm_waiting(task_id,provider,intelligence_class,reason,observed_at_ms,expires_at_ms) VALUES($1,'openai','standard-high','swarm_concurrency_limit_reached',0,$2)")
        .bind(id).bind(i64::MAX).execute(&pool).await.unwrap();
    let queued = x.work(id).await;
    assert_eq!(queued["readiness"]["state"], "waiting");
    assert_eq!(queued["routing"]["state"], "routed");
    let reason = &queued["readiness"]["reasons"][0];
    assert_eq!(reason["code"], aq_swarm_settings::admission::CEILING);
    assert!(
        reason["message"]
            .as_str()
            .unwrap()
            .contains("openai standard-high")
    );
    sqlx::query("UPDATE swarm_waiting SET expires_at_ms=1 WHERE task_id=$1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(x.work(id).await["readiness"]["state"], "ready");
}

/// No node in this fixture advertises the routed harness: readiness names it,
/// and the swarm counts do not show the task as waiting for a slot.
async fn no_capable_node_is_reported_instead_of_a_slot_wait(x: &Fixture, id: Uuid) {
    use aq_swarm_settings::admission;
    let pool = x.pool().await;
    let mut conn = pool.acquire().await.unwrap();
    let required = vec!["codex".to_string()];
    let missing = admission::unadvertised(&mut conn, &required, 1)
        .await
        .unwrap()
        .expect("no node advertises codex");
    assert_eq!(missing, required);
    let reason = admission::harness_unavailable_reason(&missing);
    sqlx::query("INSERT INTO swarm_waiting(task_id,provider,intelligence_class,reason,observed_at_ms,expires_at_ms) VALUES($1,'openai','standard-high',$2,0,$3) ON CONFLICT(task_id) DO UPDATE SET reason=EXCLUDED.reason,expires_at_ms=EXCLUDED.expires_at_ms")
        .bind(id).bind(reason).bind(i64::MAX).execute(&pool).await.unwrap();
    let queued = x.work(id).await;
    assert_eq!(queued["readiness"]["state"], "waiting");
    let shown = &queued["readiness"]["reasons"][0];
    assert_eq!(shown["code"], admission::HARNESS_UNAVAILABLE);
    assert_eq!(shown["harnesses"], json!(["codex"]));
    assert!(shown["message"].as_str().unwrap().contains("codex harness"));
    let counts = admission::counts_at(&mut conn, 0).await.unwrap();
    let cell =
        |c: &&admission::Count| c.provider == "openai" && c.intelligence_class == "standard-high";
    assert!(
        counts.iter().filter(cell).all(|c| c.waiting == 0),
        "{counts:?}"
    );
    admission::clear_waiting(&mut conn, id).await.unwrap();
}

#[tokio::test]
async fn routes_history_lists_reasons_newest_first() {
    let x = setup().await;
    let id = Uuid::new_v4();
    let pool = x.pool().await;
    let route = json!({"class":"complex-max","harnesses":[],"providers":[],"prefer":["codex"],
        "lane":null,"provider_intent":"pinned",
        "reasons":[{"code":"class_raised_for_risk","detail":"Risk is high, so the class is raised."}],
        "classification":null,"policy_digest":"ab12","structure_revision":3,"source":"router"});
    for (sequence, route, at) in [(1, Some(route.clone()), 1000_i64), (2, None, 2000)] {
        sqlx::query("INSERT INTO task_routes(task_id,sequence,route,at_ms) VALUES($1,$2,$3,$4)")
            .bind(id)
            .bind(sequence)
            .bind(route.map(sqlx::types::Json))
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
    }
    let app = aq_server::build_admin_router(x.f.state.clone());
    let request = Request::get(format!("/api/tasks/{id}/routes"))
        .header("x-aq-dev-email", "owner@localhost")
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(request).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let mut effective = route.clone();
    effective["provider_intent"] = json!("any");
    effective["prefer_providers"] = json!([]);
    effective["prefer_harnesses"] = json!(["codex"]);
    effective["required_harnesses"] = json!([]);
    effective["required_providers"] = json!([]);
    assert_eq!(
        body,
        json!({"items":[{"sequence":2,"at_ms":2000,"route":null},
            {"sequence":1,"at_ms":1000,"route":effective}]})
    );
    let stored: Value =
        sqlx::query_scalar("SELECT route FROM task_routes WHERE task_id=$1 AND sequence=1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, route);
}

/// Spec 0017 §5.4: every task read shows what the task needs (`aq:needs`,
/// sorted; empty when it names none).
#[cfg(feature = "project_environments")]
#[tokio::test]
async fn task_reads_show_the_needs() {
    let x = setup().await;
    let w = x.w();
    let (plain, web) = (Uuid::new_v4(), Uuid::new_v4());
    let mut needing = task(web, w, "Web", "active");
    needing["metadata"] = json!({"aq:needs":["playwright","node"]});
    x.put_mutual(&[(plain, task(plain, w, "Plain", "active")), (web, needing)]);
    let page = x.get("/tasks?limit=10").await;
    let graph = x.get(&format!("/tasks/{plain}/graph")).await;
    for (id, needs) in [(plain, json!([])), (web, json!(["node", "playwright"]))] {
        assert_eq!(x.get(&format!("/tasks/{id}")).await["needs"], needs);
        assert_eq!(x.work(id).await["needs"], needs);
        for listed in [&page["items"], &graph["nodes"]] {
            let mut found = listed.as_array().unwrap().iter();
            let found = found.find(|n| n["id"] == json!(id)).unwrap();
            assert_eq!(found["needs"], needs, "{found}");
        }
    }
}
