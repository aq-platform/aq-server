//! The label and project duration reads over a fake Graph
//! seeded with `protocol/human-graph/v1/examples/work-label-durations`.
use super::labels::{all_capabilities, assert_unavailable, owner, send, serve};
use super::*;

const TASKS: &str =
    include_str!("../../../../../protocol/human-graph/v1/examples/work-label-durations/tasks.json");
const ALPHA: &str = include_str!(
    "../../../../../protocol/human-graph/v1/examples/work-label-durations/label-alpha.json"
);
const SCHEMA: &str =
    include_str!("../../../../../protocol/human-graph/v1/label-durations.schema.json");
const PROJECT_SCHEMA: &str =
    include_str!("../../../../../protocol/human-graph/v1/project-durations.schema.json");
const PROJECT: &str = include_str!(
    "../../../../../protocol/human-graph/v1/examples/work-label-durations/project.json"
);
const PROJECT_PATH: &str = "/api/human/work/project-durations";

/// Serves the fixture's tasks, in the test project's workspace, with their
/// recorded histories newest first.
fn seed(x: &Fixture) {
    let fixture: Value = serde_json::from_str(TASKS).unwrap();
    for row in fixture["tasks"].as_array().unwrap() {
        let id: Uuid = row["id"].as_str().unwrap().parse().unwrap();
        let mut node = task(id, x.w(), "Alpha", row["task_state"].as_str().unwrap());
        node["labels"] = row["labels"].clone();
        node["updated_at"] = row["updated_at"].clone();
        if let Some(points) = row.get("story_points") {
            node["metadata"] = json!({"aq:story_points": points});
        }
        x.graph.nodes.lock().unwrap().insert(id, node);
        let items: Vec<Value> = row["history"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .map(|e| {
                let category = e["category"].as_str().unwrap();
                let operation = e["operation"].as_str().unwrap();
                let sequence = e["sequence"].as_u64().unwrap();
                let mut entry = history_entry(sequence, category, operation, e["data"].clone());
                entry["created_at"] = e["created_at"].clone();
                entry
            })
            .collect();
        x.graph
            .histories
            .lock()
            .unwrap()
            .insert(id, json!({"items":items,"next_cursor":null}));
    }
}
fn path(project: Uuid, label: &str) -> String {
    format!("/api/human/work/label-durations?project_id={project}&label={label}")
}

#[tokio::test]
async fn label_durations_match_the_published_example_and_schema() {
    let x = serve(|_| all_capabilities()).await;
    seed(&x);
    let project = x.f.selection.lineage.project_id;
    let (status, body) = owner(&x, &path(project, "group%3Aalpha")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let schema: Value = serde_json::from_str(SCHEMA).unwrap();
    assert!(aq_agent_api::check(&schema, &schema, &body), "{body}");
    let mut expected: Value = serde_json::from_str(ALPHA).unwrap();
    expected["project_id"] = json!(project);
    assert_eq!(body, expected);
}

#[tokio::test]
async fn label_durations_are_an_owner_read_of_one_owned_project() {
    let x = serve(|_| all_capabilities()).await;
    seed(&x);
    let project = x.f.selection.lineage.project_id;
    for invalid in [
        "/api/human/work/label-durations?label=group%3Aalpha".to_owned(),
        format!("/api/human/work/label-durations?project_id={project}"),
        path(project, ""),
        path(project, "a%0Ab"),
        format!("{}&limit=5", path(project, "group%3Aalpha")),
        path(Uuid::nil(), "group%3Aalpha"),
    ] {
        let (status, body) = owner(&x, &invalid).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}: {body}");
    }
    // A project the owner does not have: refresh.
    let (status, body) = owner(&x, &path(Uuid::new_v4(), "group%3Aalpha")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let viewer = Uuid::new_v4();
    sqlx::query("INSERT INTO users(id,email,role,issuer,subject,created_at) VALUES($1,'viewer@localhost','viewer','dev','viewer@localhost',now())")
        .bind(viewer).execute(&x.pool().await).await.unwrap();
    let read = path(project, "group%3Aalpha");
    let (status, _) = send(&x.app, &read, "viewer@localhost").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // A label no task carries any more: nothing remaining, nothing measured.
    x.graph.nodes.lock().unwrap().clear();
    let (status, empty) = owner(&x, &read).await;
    assert_eq!(status, StatusCode::OK, "{empty}");
    assert_eq!(empty["completed"]["tasks"], 0);
    assert_eq!(empty["samples"], json!([]));
    assert_eq!(empty["aggregate"]["seconds_per_point"], Value::Null);
}

#[tokio::test]
async fn label_durations_are_unavailable_without_label_filtered_node_lists() {
    // No `nodes.label` capability: the node list could ignore the label.
    let x = serve(|_| Router::new()).await;
    seed(&x);
    let project = x.f.selection.lineage.project_id;
    assert_unavailable(
        owner(&x, &path(project, "group%3Aalpha")).await,
        "no capability",
    );
}

#[tokio::test]
async fn project_durations_match_the_published_example_and_schema() {
    // The project read works against Graph without the label-list capability.
    let x = serve(|_| Router::new()).await;
    seed(&x);
    let project = x.f.selection.lineage.project_id;
    for (n, labels, points, retired, start, end) in [
        (0xd0008, json!([]), json!(4), false, "09:30:00", "10:30:00"),
        (
            0xd0009,
            json!(["group:beta"]),
            Value::Null,
            true,
            "10:30:00",
            "11:00:00",
        ),
    ] {
        let id = Uuid::from_u128(n);
        let mut row = task(id, x.w(), "Project history", "completed");
        row["labels"] = labels;
        row["retired"] = json!(retired);
        row["metadata"] = json!({"aq:story_points": points});
        x.graph.nodes.lock().unwrap().insert(id, row);
        let mut started = history_entry(1, "lifecycle", "created", json!({"to": "active"}));
        started["created_at"] = json!(format!("2026-11-02T{start}Z"));
        let mut completed =
            history_entry(2, "lifecycle", "transitioned", json!({"to": "completed"}));
        completed["created_at"] = json!(format!("2026-11-02T{end}Z"));
        x.graph.histories.lock().unwrap().insert(
            id,
            json!({"items": [completed, started], "next_cursor": null}),
        );
    }
    let (status, body) = owner(&x, &format!("{PROJECT_PATH}?project_id={project}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let schema: Value = serde_json::from_str(PROJECT_SCHEMA).unwrap();
    assert!(aq_agent_api::check(&schema, &schema, &body), "{body}");
    let mut expected: Value = serde_json::from_str(PROJECT).unwrap();
    expected["project_id"] = json!(project);
    assert_eq!(body, expected);
}

#[tokio::test]
async fn project_durations_require_one_owned_project_and_allow_empty_history() {
    let x = serve(|_| Router::new()).await;
    let project = x.f.selection.lineage.project_id;
    let read = format!("{PROJECT_PATH}?project_id={project}");
    for invalid in [
        PROJECT_PATH.to_owned(),
        format!("{PROJECT_PATH}?project_id={}", Uuid::nil()),
        format!("{read}&project_id={project}"),
        format!("{read}&label=*"),
        format!("{read}&scope=project"),
    ] {
        let (status, body) = owner(&x, &invalid).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}: {body}");
    }
    let (status, body) = owner(&x, &format!("{PROJECT_PATH}?project_id={}", Uuid::new_v4())).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    sqlx::query("INSERT INTO users(id,email,role,issuer,subject,created_at) VALUES($1,'viewer@localhost','viewer','dev','viewer@localhost',now())")
        .bind(Uuid::new_v4()).execute(&x.pool().await).await.unwrap();
    let (status, _) = send(&x.app, &read, "viewer@localhost").await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, empty) = owner(&x, &read).await;
    assert_eq!(status, StatusCode::OK, "{empty}");
    let schema: Value = serde_json::from_str(PROJECT_SCHEMA).unwrap();
    assert!(aq_agent_api::check(&schema, &schema, &empty), "{empty}");
    assert_eq!(empty["completed"]["tasks"], 0);
    assert_eq!(empty["aggregate"]["sample_count"], 0);
    assert_eq!(empty["aggregate"]["mean_duration_seconds"], Value::Null);
    assert_eq!(empty["aggregate"]["seconds_per_point"], Value::Null);
    assert_eq!(empty["samples"], json!([]));

    let id = Uuid::new_v4();
    x.graph
        .nodes
        .lock()
        .unwrap()
        .insert(id, task(id, x.w(), "No recorded history", "completed"));
    x.graph
        .histories
        .lock()
        .unwrap()
        .insert(id, json!({"items": [], "next_cursor": null}));
    let (status, body) = owner(&x, &read).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["completed"]["tasks"], 1);
    assert_eq!(body["completed"]["unmeasured"]["no_recorded_completion"], 1);
    assert_eq!(body["aggregate"], empty["aggregate"]);
    assert_eq!(body["samples"], json!([]));
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn project_durations_supervisors_read_only_projects_in_their_scope() {
    use common::supervisor::{supervised, supervisor_token};

    let x = serve(|_| Router::new()).await;
    seed(&x);
    let project = x.f.selection.lineage.project_id;
    let state = &x.f.state;
    let pool = x.pool().await;
    let global = supervisor_token(state, &pool, None).await;
    let scoped = supervisor_token(state, &pool, Some(project)).await;
    let machine = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state.clone()),
    );
    let params = json!({"project_id":project});
    let (status, expected) =
        supervised(&machine, &global, "task.project_durations", params.clone()).await;
    assert_eq!(status, StatusCode::OK, "{expected}");
    let (status, actual) = supervised(&machine, &scoped, "task.project_durations", params).await;
    assert_eq!(status, StatusCode::OK, "{actual}");
    assert_eq!(actual, expected);
    assert!(
        !actual["samples"].as_array().unwrap().is_empty(),
        "{actual}"
    );

    let (status, refused) = supervised(
        &machine,
        &scoped,
        "task.project_durations",
        json!({"project_id":Uuid::new_v4()}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refused["error"], "supervisor_refused", "{refused}");
}
