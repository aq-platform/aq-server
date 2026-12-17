//! `task.parent.set`: set, replace and clear the parent of an existing task
//! through Graph's `set_parent`, with typed refusals before any write.
use super::*;

impl Fixture {
    /// A task of this project at `version`, with the incoming Context its
    /// ancestry read returns (`edges` are its ancestry's parent-child edges).
    fn project_task(&self, version: u64, edges: Vec<Value>) -> Uuid {
        let id = Uuid::new_v4();
        let mut task = node(id, self.workspace(), "task", version);
        task["metadata"] = json!({"aq:project_id":self.project()});
        self.put(task.clone());
        self.ancestry(id, task, edges);
        id
    }
    fn ancestry(&self, id: Uuid, node: Value, edges: Vec<Value>) {
        self.graph.contexts.lock().unwrap().insert(
            id,
            json!({"node":node,"nodes":[],"edges":edges,"pinned_revisions":[],
                "truncated":false,"omitted_relationships":{}}),
        );
    }
    fn parent_set(&self, (task, version): (Uuid, &str), parent: Option<Uuid>) -> Value {
        let mut request = self.route_action(
            "task.parent.set",
            (task, version),
            json!({"parent_id":parent}),
        );
        request["reason"] = json!("Re-parent under its epic");
        request
    }
    /// The task's next version, as Graph's set_parent result.
    fn moved(&self, task: Uuid, version: u64) {
        let mut moved = node(task, self.workspace(), "task", version);
        moved["metadata"] = json!({"aq:project_id":self.project()});
        self.reply(200, change_set(vec![moved]));
    }
}
fn parent_child(workspace: Uuid, parent: Uuid, child: Uuid) -> Value {
    let mut e = edge(Uuid::new_v4(), workspace, parent, child);
    e["edge_type"] = json!("parent-child");
    e
}
async fn journaled(x: &Fixture, op: &Value) -> (String, String) {
    let id: Uuid = op.as_str().unwrap().parse().unwrap();
    sqlx::query_as("SELECT kind,disposition FROM dashboard_operations WHERE operation_id=$1")
        .bind(id)
        .fetch_one(&x.f.db.pool().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn owner_sets_replaces_and_clears_a_task_parent_idempotently() {
    let x = setup().await;
    let task = x.project_task(1, vec![]);
    let (first, second) = (x.project_task(1, vec![]), x.project_task(1, vec![]));
    for (expected, parent) in (1u64..).zip([Some(first), Some(second), None]) {
        let version = expected.to_string();
        let request = x.parent_set((task, &version), parent);
        x.moved(task, expected + 1);
        let posts = x.posts().len();
        let (status, body) = x.act(&request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
        let posted = x.posts()[posts].clone();
        assert_eq!(
            posted["operations"],
            json!([{"op":"set_parent","id":task,"expected_version":expected,"parent_id":parent}])
        );
        assert_eq!(posted["reason"], "Re-parent under its epic");
        // The owner's journal records the operation.
        assert_eq!(
            journaled(&x, &request["operation_id"]).await,
            ("task.parent.set".into(), "confirmed".into())
        );
        // The same operation ID has no second effect.
        let (_, replay) = x.act(&request).await;
        assert_eq!(replay["data"], body["data"]);
        assert_eq!(x.posts().len(), posts + 1);
    }
    // A stale expected version is a conflict naming the current one.
    let request = x.parent_set((task, "1"), Some(first));
    let posts = x.posts().len();
    let (_, stale) = x.act(&request).await;
    assert_eq!(stale["data"]["disposition"], "conflict", "{stale}");
    assert_eq!(stale["data"]["current_versions"], json!({"task":"4"}));
    assert_eq!(x.posts().len(), posts);
    // The change needs a reason.
    let mut unexplained = x.parent_set((task, "4"), Some(first));
    unexplained.as_object_mut().unwrap().remove("reason");
    let (status, body) = x.act(&unexplained).await;
    assert!(status.is_client_error(), "{status} {body}");
    assert_eq!(x.posts().len(), posts);
}

#[tokio::test]
async fn parent_set_refuses_cycles_self_other_projects_and_closed_parents() {
    let x = setup().await;
    let w = x.workspace();
    let task = x.project_task(1, vec![]);
    let child = x.project_task(1, vec![]);
    // A grandchild of the task: its ancestry reaches the task.
    let grandchild = Uuid::new_v4();
    {
        let mut node = node(grandchild, w, "task", 1);
        node["metadata"] = json!({"aq:project_id":x.project()});
        x.put(node.clone());
        x.ancestry(
            grandchild,
            node,
            vec![
                parent_child(w, child, grandchild),
                parent_child(w, task, child),
            ],
        );
    }
    let variant = |change: &dyn Fn(&mut Value)| {
        let id = x.project_task(1, vec![]);
        let mut node = x.graph.nodes.lock().unwrap()[&id].clone();
        change(&mut node);
        x.put(node);
        id
    };
    let other_project = variant(&|n| n["metadata"]["aq:project_id"] = json!(Uuid::new_v4()));
    let deleted = variant(&|n| n["deleted"] = json!(true));
    let retired = variant(&|n| {
        n["retired"] = json!(true);
        n["retirement_reason"] = json!("Superseded");
    });
    let completed = variant(&|n| n["task_state"] = json!("completed"));
    let elsewhere = Uuid::new_v4();
    x.put(node(elsewhere, Uuid::new_v4(), "task", 1));
    for (parent, reason) in [
        (task, "parent_is_task"),
        (grandchild, "parent_cycle"),
        (other_project, "parent_not_in_project"),
        (elsewhere, "parent_not_in_project"),
        (Uuid::new_v4(), "parent_not_in_project"),
        (deleted, "parent_deleted"),
        (retired, "parent_retired"),
        (completed, "parent_closed"),
    ] {
        let request = x.parent_set((task, "1"), Some(parent));
        let (_, body) = x.act(&request).await;
        assert_eq!(body["data"]["disposition"], "rejected", "{reason}: {body}");
        assert_eq!(body["data"]["reason"], reason, "{body}");
        assert!(x.posts().is_empty(), "{reason}");
    }
    // A task of another project is not moved, nor its parent cleared.
    let foreign = variant(&|n| n["metadata"]["aq:project_id"] = json!(Uuid::new_v4()));
    let (_, body) = x.act(&x.parent_set((foreign, "1"), None)).await;
    assert_ne!(body["data"]["disposition"], "confirmed", "{body}");
    assert!(x.posts().is_empty());
}

#[tokio::test]
async fn supervisor_sets_a_task_parent_through_its_action_route() {
    let x = setup().await;
    let token = supervisors::supervisor_token(&x).await;
    let (task, epic) = (x.project_task(7, vec![]), x.project_task(3, vec![]));
    let request = x.parent_set((task, "7"), Some(epic));
    x.moved(task, 8);
    let (status, body) = supervisors::machine(&x, &token, "/api/v1/actions", Some(&request)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert_eq!(
        x.posts()[0]["operations"],
        json!([{"op":"set_parent","id":task,"expected_version":7,"parent_id":epic}])
    );
    let (_, replay) = supervisors::machine(&x, &token, "/api/v1/actions", Some(&request)).await;
    assert_eq!(replay["data"], body["data"]);
    assert_eq!(x.posts().len(), 1);
    // A refusal names its reason for the supervisor too.
    let cycle = x.parent_set((task, "8"), Some(task));
    let (_, refused) = supervisors::machine(&x, &token, "/api/v1/actions", Some(&cycle)).await;
    assert_eq!(refused["data"]["reason"], "parent_is_task", "{refused}");
    assert_eq!(x.posts().len(), 1);
}
