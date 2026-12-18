//! The label durations read (`human-work-label-durations-1`) over a fake Graph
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
