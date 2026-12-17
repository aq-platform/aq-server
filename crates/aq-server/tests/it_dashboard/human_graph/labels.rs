//! Label filters and label progress through actual, pinned Graph processes
//! seeded with the fixture shared with aq-graph and aq-dashboard
//! (`protocol/human-graph/v1/examples/work-label-progress`).
use super::*;
use std::collections::BTreeSet;

const FIXTURE: &str =
    include_str!("../../../../../protocol/human-graph/v1/examples/work-label-progress/tasks.json");
const ALPHA: &str = include_str!(
    "../../../../../protocol/human-graph/v1/examples/work-label-progress/label-alpha.json"
);
const PREFIX: &str = include_str!(
    "../../../../../protocol/human-graph/v1/examples/work-label-progress/prefix-group.json"
);
const OPEN: &str = include_str!(
    "../../../../../protocol/human-graph/v1/examples/work-label-progress/prefix-group-open.json"
);
/// The credential of the workspace no AQ request may read.
const HIDDEN_TOKEN: &str = "label-fixture-hidden-workspace-service-token";

fn uuid(v: &Value) -> Uuid {
    v.as_str().unwrap().parse().unwrap()
}
/// The Graph create operation of a fixture row.
fn create(row: &Value, kind: &str) -> Value {
    let mut op = json!({"op":"create_node","id":row["id"],"kind":kind,"title":row["title"],"labels":row["labels"]});
    if kind == "task" {
        op["task_state"] = row["task_state"].clone();
        if let Some(points) = row["story_points"].as_u64() {
            op["metadata"] = json!({"aq:story_points": points});
        }
    } else {
        op["content_type"] = row["content_type"].clone();
    }
    op
}
/// One task per story-point precedence case, labelled `parity:NN`, plus a
/// group with only a canceled task (both percentages have no denominator).
fn parity_ops(fixture: &Value) -> Vec<Value> {
    let cases = fixture["precedence_cases"].as_array().unwrap();
    let mut ops: Vec<Value> = cases
        .iter()
        .enumerate()
        .map(|(n, case)| {
            let mut labels = case["labels"].as_array().unwrap().clone();
            labels.push(json!(format!("parity:{n:02}")));
            let row = json!({"id":Uuid::new_v4(),"title":case["case"],"task_state":"completed",
                "labels":labels,"story_points":case["story_points"]});
            create(&row, "task")
        })
        .collect();
    let canceled = json!({"id":Uuid::new_v4(),"title":"Only canceled","task_state":"canceled",
        "labels":["parity:canceled"],"story_points":5});
    ops.push(create(&canceled, "task"));
    ops
}
/// The fixture's rows in `workspace`: creations, then deletions of deleted rows.
fn fixture_ops(fixture: &Value, workspace: Uuid) -> Vec<Value> {
    let mut ops = Vec::new();
    let mut deletions = Vec::new();
    for (key, kind) in [("tasks", "task"), ("knowledge", "knowledge")] {
        for row in fixture[key].as_array().unwrap() {
            if uuid(&row["workspace_id"]) != workspace {
                continue;
            }
            ops.push(create(row, kind));
            if row["deleted"] == true {
                deletions.push(json!({"op":"delete_node","id":row["id"],"expected_version":1}));
            }
        }
    }
    ops.extend(deletions);
    ops
}
async fn mutate(origin: &str, workspace: Uuid, token: &str, operations: Vec<Value>) {
    let response = reqwest::Client::new()
        .post(format!("{origin}/v1/workspaces/{workspace}/mutations"))
        .bearer_auth(token)
        .header("X-AQ-Graph-API-Version", "1")
        .json(&json!({"idempotency_key":format!("label-fixture-{workspace}"),"operations":operations}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert!(status.is_success(), "{status} {body}");
}

/// A Graph seeded with the shared fixture: the hidden workspace by its own
/// credential first, then the visible one (plus `extra` rows). Returns the
/// running Graph, its origin and the visible project, with a second project
/// bound to the hidden workspace.
struct Seeded {
    child: tokio::process::Child,
    app: Router,
    visible_project: Uuid,
    hidden_project: Uuid,
    _graph_db: TestDb,
    _dir: tempfile::TempDir,
}
async fn seed(binary: &str, f: &mut common::profiled::Fixture, extra: Vec<Value>) -> Seeded {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let visible = uuid(&fixture["visible_project"]["workspace_id"]);
    let hidden = fixture["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| uuid(&t["workspace_id"]))
        .find(|w| *w != visible)
        .unwrap();
    let graph_db = TestDb::create().await;
    let dir = tempfile::tempdir().unwrap();
    let hidden_dir = tempfile::tempdir().unwrap();
    let hidden_token = write_token(&hidden_dir, HIDDEN_TOKEN);
    let (mut child, origin) = spawn_graph(binary, &graph_db, hidden, &hidden_token).await;
    mutate(&origin, hidden, HIDDEN_TOKEN, fixture_ops(&fixture, hidden)).await;
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    let token_path = write_token(&dir, GRAPH_TOKEN);
    let (child, origin) = spawn_graph(binary, &graph_db, visible, &token_path).await;
    let mut ops = fixture_ops(&fixture, visible);
    ops.extend(extra);
    mutate(&origin, visible, GRAPH_TOKEN, ops).await;
    let pool = f.db.pool().await;
    let project = f.selection.lineage.project_id;
    let (visible_project, hidden_project) = (Uuid::new_v4(), Uuid::new_v4());
    let bind = |name: &str, w: Uuid| json!({"name":name,"graph_workspace_id":w.to_string()});
    copy_binding(&pool, project, visible_project, bind("Visible", visible)).await;
    copy_binding(&pool, project, hidden_project, bind("Hidden", hidden)).await;
    f.state.agent_access = runtime(origin, token_path).await;
    Seeded {
        child,
        app: human::routes(&f.state).with_state(f.state.clone()),
        visible_project,
        hidden_project,
        _graph_db: graph_db,
        _dir: dir,
    }
}
fn ids(items: &Value) -> BTreeSet<Uuid> {
    items
        .as_array()
        .unwrap()
        .iter()
        .map(|i| uuid(&i["id"]))
        .collect()
}
/// The fixture's live, visible `group:alpha` task IDs in `state` (any when None).
fn alpha(state: Option<&str>) -> BTreeSet<Uuid> {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let visible = &fixture["visible_project"]["workspace_id"];
    let rows = fixture["tasks"].as_array().unwrap().iter();
    rows.filter(|t| &t["workspace_id"] == visible && t["deleted"] == false)
        .filter(|t| {
            t["labels"]
                .as_array()
                .unwrap()
                .contains(&json!("group:alpha"))
        })
        .filter(|t| state.is_none_or(|s| t["task_state"] == s))
        .map(|t| uuid(&t["id"]))
        .collect()
}
/// An expected label progress reply: the shared example, with this server's
/// unavailable project count: the hidden project. (The profiled base project is
/// bound to the fixture's visible workspace too, so it is available.)
/// Percentages are JSON floats (`40.0`); the example writes `40`.
fn expected(example: &str) -> Value {
    let mut value: Value = serde_json::from_str(example).unwrap();
    value["unavailable_projects"] = json!(1);
    for group in value["groups"].as_array_mut().unwrap() {
        for key in ["by_count", "by_points"] {
            let percent = &mut group["percent_complete"][key];
            *percent = json!(percent.as_f64());
        }
    }
    value
}
/// A timed owner read that must succeed.
async fn timed(app: &Router, path: &str) -> Value {
    let started = std::time::Instant::now();
    let body = ok(app, path).await;
    eprintln!("{path}: {} ms", started.elapsed().as_millis());
    body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit pinned AQ_TEST_GRAPH_BINARY and AQ_TEST_GRAPH_SHA256 of an aq-graph with label reads"]
async fn actual_graph_label_reads_match_the_shared_fixture() {
    let binary = pinned_graph_binary();
    let mut f = common::profiled::fixture().await;
    common::profiled::insert(&f).await;
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let mut s = seed(&binary, &mut f, parity_ops(&fixture)).await;
    let app = &s.app;

    // All-project Work list: exactly the six visible alpha tasks, narrowed by state.
    let page = timed(app, "/api/human/work/tasks?label=group%3Aalpha").await;
    assert_eq!(ids(&page["items"]), alpha(None));
    assert_eq!(page["unavailable_projects"], 1);
    for (state, n) in [
        ("draft", 2),
        ("active", 1),
        ("completed", 2),
        ("canceled", 1),
    ] {
        let path = format!("/api/human/work/tasks?label=group%3Aalpha&state={state}");
        let page = ok(app, &path).await;
        assert_eq!(ids(&page["items"]), alpha(Some(state)), "{state}");
        assert_eq!(page["items"].as_array().unwrap().len(), n);
    }
    let first = ok(app, "/api/human/work/tasks?label=group%3Aalpha&limit=4").await;
    let cursor = first["next_cursor"].as_str().unwrap();
    let path = format!("/api/human/work/tasks?label=group%3Aalpha&limit=4&cursor={cursor}");
    let second = ok(app, &path).await;
    assert!(second["next_cursor"].is_null());
    let paged: BTreeSet<Uuid> = ids(&first["items"])
        .union(&ids(&second["items"]))
        .copied()
        .collect();
    assert_eq!(paged, alpha(None));
    // The cursor is bound to its label.
    let other = format!("/api/human/work/tasks?label=group%3Abeta&limit=4&cursor={cursor}");
    assert_eq!(status(app, &other).await, StatusCode::CONFLICT);

    // Project Work list: the same six, every row carrying the label, paged.
    let base = format!("/api/human/projects/{}/tasks", s.visible_project);
    let page = timed(app, &format!("{base}?label=group%3Aalpha&limit=64")).await;
    assert_eq!(page["contract"], "human-graph-1");
    assert_eq!(page["data"]["state_counts"]["open"], "3");
    let drafts = ok(
        app,
        &format!("{base}?label=group%3Aalpha&state=draft&sort=readiness"),
    )
    .await;
    assert_eq!(ids(&drafts["data"]["items"]), alpha(Some("draft")));
    assert_eq!(drafts["data"]["state_counts"]["draft"], "2");
    let plain = ok(app, &format!("{base}?q=group%3Aalpha")).await;
    assert!(ids(&plain["data"]["items"]).is_superset(&alpha(None)));
    let all = ok(app, "/api/human/work/tasks?q=group%3Aalpha").await;
    assert!(ids(&all["items"]).is_superset(&alpha(None)));
    assert_eq!(ids(&page["data"]["items"]), alpha(None));
    for item in page["data"]["items"].as_array().unwrap() {
        assert!(
            item["labels"]
                .as_array()
                .unwrap()
                .contains(&json!("group:alpha"))
        );
    }
    let first = ok(app, &format!("{base}?label=group%3Aalpha&limit=4")).await;
    let cursor = first["data"]["next_cursor"].as_str().unwrap();
    let second = ok(
        app,
        &format!("{base}?label=group%3Aalpha&limit=4&cursor={cursor}"),
    )
    .await;
    assert!(second["data"]["next_cursor"].is_null());
    let paged: BTreeSet<Uuid> = ids(&first["data"]["items"])
        .union(&ids(&second["data"]["items"]))
        .copied()
        .collect();
    assert_eq!(paged, alpha(None));
    let unlabelled = format!("{base}?limit=4&cursor={cursor}");
    assert_eq!(status(app, &unlabelled).await, StatusCode::CONFLICT);
    let search = ok(app, &format!("{base}?q=slice&label=group%3Aalpha")).await;
    let titles: BTreeSet<&str> = search["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["title"].as_str().unwrap())
        .collect();
    assert_eq!(
        titles,
        BTreeSet::from([
            "Alpha: ship first slice",
            "Alpha: ship second slice",
            "Alpha: active slice",
            "Alpha: canceled slice"
        ])
    );
    // The hidden workspace's project cannot be read at all.
    let hidden = format!(
        "/api/human/projects/{}/tasks?label=group%3Aalpha",
        s.hidden_project
    );
    assert_eq!(status(app, &hidden).await, StatusCode::SERVICE_UNAVAILABLE);

    // Label progress: the shared examples exactly, computed by Graph, percentages by AQ.
    let progress = timed(app, "/api/human/work/label-progress?label=group%3Aalpha").await;
    assert_eq!(progress, expected(ALPHA));
    let path = format!(
        "/api/human/work/label-progress?label=group%3Aalpha&project_id={}",
        s.visible_project
    );
    let scoped = ok(app, &path).await;
    assert_eq!(scoped["unavailable_projects"], 0);
    assert_eq!(scoped["groups"], progress["groups"]);
    let path = "/api/human/work/label-progress?label_prefix=group%3A&limit=100";
    assert_eq!(timed(app, path).await, expected(PREFIX));
    let path = "/api/human/work/label-progress?label_prefix=group%3A&open_only=true&limit=100";
    assert_eq!(timed(app, path).await, expected(OPEN));
    let path = "/api/human/work/label-progress?label_prefix=group%3A&limit=1";
    let first = ok(app, path).await;
    assert_eq!(first["has_more"], true);
    assert_eq!(first["groups"].as_array().unwrap().len(), 1);
    let none = ok(app, "/api/human/work/label-progress?label=group%3Agamma").await;
    assert_eq!(none["groups"], json!([]));

    // Story-point parity: each precedence case is its own completed task.
    let path = "/api/human/work/label-progress?label_prefix=parity%3A&limit=100";
    let parity = timed(app, path).await;
    let groups = parity["groups"].as_array().unwrap();
    let cases = fixture["precedence_cases"].as_array().unwrap();
    assert_eq!(groups.len(), cases.len() + 1);
    for (n, case) in cases.iter().enumerate() {
        let group = &groups[n];
        assert_eq!(group["label"], format!("parity:{n:02}"));
        let what = case["case"].as_str().unwrap();
        let points = case["expected"].as_u64();
        assert_eq!(
            group["story_points"]["completed"],
            points.unwrap_or(0),
            "{what}"
        );
        assert_eq!(
            group["unestimated_tasks"],
            u64::from(points.is_none()),
            "{what}"
        );
        assert_eq!(
            group["percent_complete"]["by_count"],
            json!(100.0),
            "{what}"
        );
        let by_points = points.map_or(Value::Null, |_| json!(100.0));
        assert_eq!(group["percent_complete"]["by_points"], by_points, "{what}");
    }
    let canceled = &groups[cases.len()];
    assert_eq!(canceled["label"], "parity:canceled");
    assert_eq!(
        canceled["percent_complete"],
        json!({"by_count":null,"by_points":null})
    );
    s.child.kill().await.unwrap();
    s.child.wait().await.unwrap();
}

/// The Graph release before label reads: no capabilities route, no label
/// progress, and the label is an unknown field of its task list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit pinned AQ_TEST_PREVIOUS_GRAPH_BINARY and AQ_TEST_PREVIOUS_GRAPH_SHA256 of the aq-graph before label reads"]
async fn previous_graph_keeps_unfiltered_reads_and_refuses_label_reads() {
    use sha2::Digest as _;
    let binary = std::env::var("AQ_TEST_PREVIOUS_GRAPH_BINARY").unwrap();
    assert_eq!(
        hex::encode(sha2::Sha256::digest(std::fs::read(&binary).unwrap())),
        std::env::var("AQ_TEST_PREVIOUS_GRAPH_SHA256").unwrap()
    );
    let mut f = common::profiled::fixture().await;
    common::profiled::insert(&f).await;
    let mut s = seed(&binary, &mut f, vec![]).await;
    let app = &s.app;
    let base = format!("/api/human/projects/{}/tasks", s.visible_project);
    let all = ok(app, "/api/human/work/tasks").await;
    assert!(ids(&all["items"]).is_superset(&alpha(None)));
    let page = ok(app, &format!("{base}?limit=64")).await;
    assert!(ids(&page["data"]["items"]).is_superset(&alpha(None)));
    for path in [
        format!("{base}?label=group%3Aalpha"),
        format!("{base}?label=group%3Aalpha&limit=1"),
        "/api/human/work/tasks?label=group%3Aalpha".into(),
        "/api/human/work/tasks?label=group%3Agamma&state=draft".into(),
        "/api/human/work/label-progress?label=group%3Aalpha".into(),
        "/api/human/work/label-progress?label_prefix=group%3A".into(),
    ] {
        let (status, body) = read(app, &path, OWNER).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {body}");
        assert_eq!(body["message"], "Graph read unavailable", "{path}");
    }
    s.child.kill().await.unwrap();
    s.child.wait().await.unwrap();
}
