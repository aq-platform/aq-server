//! Label filters on both Work lists and the label progress read, over fake
//! Graphs: one that predates label reads (and ignores a label) and one that
//! serves them. The shared fixture is `protocol/human-graph/v1/examples/work-label-progress`.
use super::*;
use axum::{Json, routing::post};
use std::collections::BTreeSet;

const ALPHA: &str = include_str!(
    "../../../../../protocol/human-graph/v1/examples/work-label-progress/label-alpha.json"
);
/// The fixture's visible workspace, replaced by the test project's.
const FIXTURE_WORKSPACE: &str = "00000000-0000-0000-0000-000000000002";

/// What the fake Graph was asked: `(route, body or query)`.
type Calls = Arc<Mutex<Vec<(String, Value)>>>;

/// `fake_graph` plus the `extra` routes for the profiled fixture project's workspace.
pub(super) async fn serve(extra: impl FnOnce(Uuid) -> Router) -> Fixture {
    let mut f = common::profiled::fixture().await;
    common::profiled::insert(&f).await;
    let graph = Graph::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let app = graph_routes(&graph).merge(extra(f.selection.lineage.workspace_id));
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    f.state.agent_access = Some(Arc::new(graph_runtime(url, &dir).await));
    let app = human::routes(&f.state).with_state(f.state.clone());
    Fixture {
        f,
        graph,
        app,
        server,
        _dir: dir,
    }
}

pub(super) async fn send(app: &Router, path: &str, email: &str) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::get(path)
                .header("x-aq-dev-email", email)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
pub(super) async fn owner(x: &Fixture, path: &str) -> (StatusCode, Value) {
    send(&x.app, path, "owner@localhost").await
}
fn project_path(x: &Fixture, query: &str) -> String {
    format!(
        "/api/human/projects/{}/tasks?{query}",
        x.f.selection.lineage.project_id
    )
}
fn labelled(id: Uuid, w: Uuid, title: &str, state: &str, labels: &[&str]) -> Value {
    let mut node = task(id, w, title, state);
    node["labels"] = json!(labels);
    node
}
/// AQ's normal read problem for an unavailable Graph.
pub(super) fn assert_unavailable((status, body): (StatusCode, Value), what: &str) {
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {body}");
    assert_eq!(body["message"], "Graph read unavailable", "{what}: {body}");
}

/// A task list that ignores `label`, as a Graph without label filters would
/// if it accepted the field.
fn ignoring_task_list(w: Uuid, ids: [Uuid; 2]) -> Router {
    let items: Vec<Value> = ids
        .iter()
        .enumerate()
        .map(|(n, id)| json!({"id":id,"workspace_id":w,"title":format!("Task {n}"),"task_state":"active","updated_at":format!("2026-12-01T00:00:0{}Z", 9 - n)}))
        .collect();
    let page = json!({"items":items,"unavailable_workspaces":[],"has_more":false});
    Router::new().route(
        "/v1/task-list",
        post(move |Json(body): Json<Value>| {
            let mut page = page.clone();
            if body["state"] == "draft" {
                page["items"] = json!([]);
            }
            async move { reply(200, &page) }
        }),
    )
}
/// Graph reports the hidden workspace as unavailable only when it was requested.
fn asked(body: &Value, hidden: Uuid) -> Value {
    let requested = body["workspace_ids"].as_array().unwrap();
    json!(
        requested
            .iter()
            .filter(|w| **w == json!(hidden))
            .collect::<Vec<_>>()
    )
}
fn record(calls: &Calls, route: &str, value: Value) {
    calls.lock().unwrap().push((route.into(), value));
}
pub(super) fn all_capabilities() -> Router {
    Router::new().route(
        "/v1/capabilities",
        get(|| async {
            reply(
                200,
                &json!({"api_version":"1","capabilities":["label-progress","nodes.label","task-list.label"]}),
            )
        }),
    )
}

#[tokio::test]
async fn label_reads_are_unavailable_on_a_graph_without_label_reads() {
    let (alpha, other) = (Uuid::new_v4(), Uuid::new_v4());
    // No capabilities, label progress or label filters; node and task lists ignore a label.
    let x = serve(|w| ignoring_task_list(w, [alpha, other])).await;
    let w = x.w();
    let nodes = [
        (
            alpha,
            labelled(alpha, w, "Alpha", "active", &["group:alpha"]),
        ),
        (other, labelled(other, w, "Other", "active", &[])),
    ];
    x.put_mutual(&nodes);
    // Unfiltered reads keep working on the previous Graph.
    let (status, page) = owner(&x, &project_path(&x, "limit=10")).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["data"]["items"].as_array().unwrap().len(), 2);
    let (status, page) = owner(&x, "/api/human/work/tasks").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["items"][0]["workspace_id"], json!(w));
    // Filtered and rollup reads never fall back to an unfiltered answer, even
    // when every returned row happens to match or the page is empty.
    let reads = [
        project_path(&x, "label=group%3Aalpha"),
        "/api/human/work/tasks?label=group%3Aalpha".into(),
        "/api/human/work/tasks?label=group%3Aalpha&state=active".into(),
        "/api/human/work/label-progress?label=group%3Aalpha".into(),
        "/api/human/work/label-progress?label_prefix=group%3A&open_only=true".into(),
    ];
    for path in &reads {
        assert_unavailable(owner(&x, path).await, path);
    }
    x.graph.nodes.lock().unwrap().retain(|id, _| *id == alpha);
    assert_unavailable(
        owner(&x, &project_path(&x, "label=group%3Aalpha")).await,
        "a page whose rows all carry the label",
    );
    x.graph.nodes.lock().unwrap().clear();
    assert_unavailable(
        owner(&x, &project_path(&x, "label=group%3Aalpha")).await,
        "an empty page",
    );
}

#[tokio::test]
async fn a_graph_that_advertises_label_reads_but_returns_another_label_is_unavailable() {
    let x = serve(|_| all_capabilities()).await;
    let (w, id) = (x.w(), Uuid::new_v4());
    let beta = labelled(id, w, "Beta", "active", &["group:beta"]);
    x.graph.nodes.lock().unwrap().insert(id, beta);
    assert_unavailable(
        owner(&x, &project_path(&x, "label=group%3Aalpha")).await,
        "a row without the requested label",
    );
}

/// A Graph serving the label reads over the shared fixture; it records each request.
fn label_graph(calls: Calls, workspace: Uuid, hidden: Uuid) -> Router {
    let (progress_calls, list_calls, search_calls) = (calls.clone(), calls.clone(), calls.clone());
    let fixture = ALPHA.replace(FIXTURE_WORKSPACE, &workspace.to_string());
    let task_items: Vec<Value> = (1..=6u128)
        .map(|n| json!({"id":Uuid::from_u128(0xa0000 + n),"workspace_id":workspace,"title":format!("Alpha {n}"),"task_state":"draft","updated_at":format!("2026-12-01T00:00:0{n}Z")}))
        .rev()
        .collect();
    all_capabilities()
        .route(
            "/v1/label-progress",
            post(move |Json(body): Json<Value>| {
                record(&progress_calls, "label-progress", body.clone());
                let mut raw: Value = serde_json::from_str(&fixture).unwrap();
                let object = raw.as_object_mut().unwrap();
                object.remove("contract");
                object.remove("unavailable_projects");
                object.insert("unavailable_workspaces".into(), asked(&body, hidden));
                for group in object["groups"].as_array_mut().unwrap() {
                    group.as_object_mut().unwrap().remove("percent_complete");
                }
                async move { reply(200, &raw) }
            }),
        )
        .route(
            "/v1/task-list",
            post(move |Json(body): Json<Value>| {
                record(&list_calls, "task-list", body.clone());
                let items = if body["label"] == "group:alpha" && body["state"] != "active" {
                    task_items.clone()
                } else {
                    vec![]
                };
                let unavailable = asked(&body, hidden);
                let page =
                    json!({"items":items,"unavailable_workspaces":unavailable,"has_more":false});
                async move { reply(200, &page) }
            }),
        )
        .route(
            "/v1/workspaces/{w}/search",
            get(move |Query(q): Query<HashMap<String, String>>| {
                record(&search_calls, "search", json!(q));
                let rows = [
                    labelled(
                        Uuid::from_u128(1),
                        workspace,
                        "Alpha slice",
                        "active",
                        &["group:alpha"],
                    ),
                    labelled(
                        Uuid::from_u128(2),
                        workspace,
                        "Beta slice",
                        "active",
                        &["group:beta"],
                    ),
                ];
                async move { reply(200, &json!({"items":rows,"next_cursor":null})) }
            }),
        )
}

#[tokio::test]
async fn labelled_lists_and_progress_read_the_authorized_workspaces() {
    let calls = Calls::default();
    let hidden = Uuid::new_v4();
    let x = serve(|w| label_graph(calls.clone(), w, hidden)).await;
    let workspace = x.w();
    // A second project bound to a workspace this Graph credential cannot read.
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) SELECT $2,1,binding || jsonb_build_object('project_id',$2::text,'name','Hidden project','graph_workspace_id',$3::text),validated_at_ms,binding_observation FROM project_execution_bindings WHERE project_id=$1")
        .bind(x.f.selection.lineage.project_id).bind(Uuid::new_v4()).bind(hidden.to_string())
        .execute(&x.pool().await).await.unwrap();
    let requested = || BTreeSet::from([workspace, hidden]);
    let last = |route: &str| {
        let calls = calls.lock().unwrap();
        let found = calls.iter().rev().find(|(r, _)| r == route);
        found.map(|(_, v)| v.clone()).unwrap()
    };

    // Rollup: AQ chooses the workspaces, Graph answers, AQ adds percentages.
    let (status, progress) = owner(&x, "/api/human/work/label-progress?label=group%3Aalpha").await;
    assert_eq!(status, StatusCode::OK, "{progress}");
    let body = last("label-progress");
    let sent: BTreeSet<Uuid> = serde_json::from_value(body["workspace_ids"].clone()).unwrap();
    assert_eq!(sent, requested());
    assert_eq!(body["label"], "group:alpha");
    assert_eq!(
        (body["open_only"].clone(), body["limit"].clone()),
        (json!(false), json!(50))
    );
    let mut expected: Value =
        serde_json::from_str(&ALPHA.replace(FIXTURE_WORKSPACE, &workspace.to_string())).unwrap();
    expected["unavailable_projects"] = json!(1);
    // AQ's percentages are JSON floats (`40.0`); the example writes `40`.
    for key in ["by_count", "by_points"] {
        let percent = &mut expected["groups"][0]["percent_complete"][key];
        *percent = json!(percent.as_f64());
    }
    assert_eq!(progress, expected);
    let percent = &progress["groups"][0]["percent_complete"];
    assert_eq!(percent["by_count"].as_f64(), Some(40.0));
    assert_eq!(percent["by_points"].as_f64(), Some(800.0 / 13.0));
    let path = format!(
        "/api/human/work/label-progress?label=group%3Aalpha&project_id={}",
        x.f.selection.lineage.project_id
    );
    let (status, scoped) = owner(&x, &path).await;
    assert_eq!(status, StatusCode::OK, "{scoped}");
    assert_eq!(scoped["unavailable_projects"], 0);
    assert_eq!(last("label-progress")["workspace_ids"], json!([workspace]));
    let path = format!(
        "/api/human/work/label-progress?label=group%3Aalpha&project_id={}",
        Uuid::new_v4()
    );
    assert_eq!(owner(&x, &path).await.0, StatusCode::CONFLICT);
    // The prefix is forwarded as a parameter, and exact groups are refused for it.
    let path = "/api/human/work/label-progress?label_prefix=group%3Aal&open_only=true&limit=100";
    assert_eq!(owner(&x, path).await.0, StatusCode::OK);
    let body = last("label-progress");
    assert_eq!(body["label_prefix"], "group:al");
    assert!(body.get("label").is_none());
    assert_eq!(
        (body["open_only"].clone(), body["limit"].clone()),
        (json!(true), json!(100))
    );
    let path = "/api/human/work/label-progress?label_prefix=group%3Abeta";
    assert_unavailable(owner(&x, path).await, "groups outside the prefix");

    // The all-project list passes the label with state, search and paging.
    let path = "/api/human/work/tasks?label=group%3Aalpha&state=draft&q=alpha&limit=10";
    let (status, page) = owner(&x, path).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["contract"], "human-work-task-list-1");
    assert_eq!(page["items"].as_array().unwrap().len(), 6);
    assert_eq!(page["unavailable_projects"], 1);
    assert_eq!(page["state_counts"]["draft"], 6);
    let body = last("task-list");
    assert_eq!(
        (
            body["label"].clone(),
            body["state"].clone(),
            body["q"].clone()
        ),
        (json!("group:alpha"), json!("draft"), json!("alpha"))
    );
    let sent: BTreeSet<Uuid> = serde_json::from_value(body["workspace_ids"].clone()).unwrap();
    assert_eq!(sent, requested());
    // The project list sends the label to Graph's node list...
    let a = Uuid::new_v4();
    let alpha = labelled(a, workspace, "Alpha", "draft", &["group:alpha"]);
    x.graph.nodes.lock().unwrap().insert(a, alpha);
    let (status, page) = owner(&x, &project_path(&x, "label=group%3Aalpha&limit=5")).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["contract"], "human-graph-1");
    assert_eq!(page["data"]["items"][0]["labels"], json!(["group:alpha"]));
    // ...and keeps only labelled rows of a search, which Graph cannot filter.
    let (status, page) = owner(&x, &project_path(&x, "q=slice&label=group%3Aalpha")).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let items = page["data"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["title"], "Alpha slice");
    let search = last("search");
    assert_eq!(search["q"], "slice");
    assert!(search.get("label").is_none());
}

#[tokio::test]
async fn invalid_label_reads_are_refused_before_graph_and_progress_is_owner_only() {
    let calls = Calls::default();
    let x = serve(|w| label_graph(calls.clone(), w, Uuid::new_v4())).await;
    let long = "a".repeat(129);
    let mut invalid = vec![
        project_path(&x, "label="),
        project_path(&x, &format!("label={long}")),
        project_path(&x, "label=group%3A%0Aalpha"),
        project_path(&x, "label=a&label=b"),
        format!(
            "/api/human/projects/{}/knowledge?label=group%3Aalpha",
            x.f.selection.lineage.project_id
        ),
        "/api/human/work/tasks?label=".into(),
        format!("/api/human/work/tasks?label={long}"),
        "/api/human/work/tasks?label=%7F".into(),
        "/api/human/work/label-progress".into(),
        "/api/human/work/label-progress?label=group%3Aalpha&label_prefix=group%3A".into(),
        "/api/human/work/label-progress?label_prefix=".into(),
        "/api/human/work/label-progress?label=%C2%85".into(),
        "/api/human/work/label-progress?label=a&limit=0".into(),
        "/api/human/work/label-progress?label=a&limit=101".into(),
        "/api/human/work/label-progress?label=a&open_only=maybe".into(),
        "/api/human/work/label-progress?label=a&workspace_ids=x".into(),
    ];
    // 129 UTF-8 bytes; 128 are accepted below.
    invalid.push(format!(
        "/api/human/work/tasks?label={}a",
        "%C3%A9".repeat(64)
    ));
    for path in &invalid {
        let (status, body) = owner(&x, path).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
    }
    assert!(
        calls.lock().unwrap().is_empty(),
        "no Graph read for invalid input"
    );
    let ok = format!("/api/human/work/tasks?label={}", "%C3%A9".repeat(64));
    assert_eq!(owner(&x, &ok).await.0, StatusCode::OK);
    assert_eq!(last_label(&calls), json!("é".repeat(64)));
    let viewer = Uuid::new_v4();
    sqlx::query("INSERT INTO users(id,email,role,issuer,subject,created_at) VALUES($1,'viewer@localhost','viewer','dev','viewer@localhost',now())")
        .bind(viewer).execute(&x.pool().await).await.unwrap();
    let path = "/api/human/work/label-progress?label=group%3Aalpha";
    assert_eq!(
        send(&x.app, path, "viewer@localhost").await.0,
        StatusCode::FORBIDDEN
    );
}

fn last_label(calls: &Calls) -> Value {
    let calls = calls.lock().unwrap();
    calls.last().map(|(_, body)| body["label"].clone()).unwrap()
}
