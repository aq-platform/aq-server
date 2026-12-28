use super::*;
const ADD: &str = "task.dependency.cross_project.add";
const REMOVE: &str = "task.dependency.cross_project.remove";

async fn binding(x: &Fixture, project: Uuid, workspace: Uuid) {
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
        SELECT $2,revision,binding || jsonb_build_object('project_id',$2::uuid,'graph_workspace_id',$3::uuid),validated_at_ms,binding_observation
        FROM project_execution_bindings WHERE project_id=$1")
        .bind(x.project()).bind(project).bind(workspace).execute(&x.f.db.pool().await).await.unwrap();
}
fn command(
    x: &Fixture,
    kind: &str,
    task: Uuid,
    revision: &str,
    mut params: Value,
) -> (String, Value) {
    params["task_id"] = json!(task);
    params["project_id"] = json!(x.project());
    params["expected_version"] = json!(revision);
    (
        format!("/api/v1/commands/{kind}"),
        json!({"operation_id":Uuid::new_v4(),"reason":"Wait for prerequisite", "params":params}),
    )
}
#[tokio::test]
async fn cross_project_commands_are_discoverable_scoped_revisioned_and_audited() {
    for scoped in [false, true] {
        let x = setup().await;
        let (task, other, workspace, blocker, edge) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        binding(&x, other, workspace).await;
        let mut subject = node(task, x.workspace(), "task", 1);
        subject["metadata"]["aq:project_id"] = json!(x.project());
        x.put(subject);
        let token = common::supervisor::supervisor_token(
            &x.f.state,
            &x.f.db.pool().await,
            scoped.then_some(x.project()),
        )
        .await;
        let (status, discovery) = machine(&x, &token, "/api/v1/commands", None).await;
        assert_eq!(status, 200, "{discovery}");
        for name in [ADD, REMOVE] {
            assert!(
                discovery["commands"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c["name"] == name),
                "{discovery}"
            );
        }
        let (path, request) = command(
            &x,
            ADD,
            task,
            "1",
            json!({"blocker_project_id":other,"blocker_id":blocker}),
        );
        x.reply(200, json!({"edge_id":edge,"version":"2"}));
        let (status, receipt) = machine(&x, &token, &path, Some(&request)).await;
        assert_eq!(status, 200, "{receipt}");
        assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
        let posted = &x.posts()[0];
        assert_eq!(posted["expected_version"], 1);
        assert_eq!(
            posted["change"],
            json!({"action":"add","blocker_workspace_id":workspace,"blocker_project_id":other,"blocker_id":blocker})
        );
        let (_, replay) = machine(&x, &token, &path, Some(&request)).await;
        assert_eq!(replay["data"], receipt["data"]);
        assert_eq!(x.posts().len(), 1);
        let operation: Uuid = request["operation_id"].as_str().unwrap().parse().unwrap();
        let audit: (Option<Uuid>, Option<Uuid>, String) = sqlx::query_as("SELECT owner_id,supervisor_session_id,kind FROM dashboard_operations WHERE operation_id=$1")
            .bind(operation).fetch_one(&x.f.db.pool().await).await.unwrap();
        assert!(audit.0.is_none());
        assert!(audit.1.is_some());
        assert_eq!(audit.2, ADD);
        // A stale subject revision refuses removal without a Graph write.
        let (remove_path, stale) = command(&x, REMOVE, task, "1", json!({"edge_id":edge}));
        let (_, conflict) = machine(&x, &token, &remove_path, Some(&stale)).await;
        assert_eq!(conflict["data"]["disposition"], "conflict", "{conflict}");
        assert_eq!(x.posts().len(), 1);
        let (_, remove) = command(&x, REMOVE, task, "2", json!({"edge_id":edge}));
        x.reply(200, json!({"edge_id":edge,"version":"3"}));
        let (_, removed) = machine(&x, &token, &remove_path, Some(&remove)).await;
        assert_eq!(removed["data"]["disposition"], "confirmed", "{removed}");
        assert_eq!(
            x.posts()[1]["change"],
            json!({"action":"remove","edge_id":edge})
        );
        assert_eq!(x.posts()[1]["expected_version"], 2);
        if scoped {
            let mut outside = request.clone();
            outside["operation_id"] = json!(Uuid::new_v4());
            outside["params"]["project_id"] = json!(other);
            let (status, denied) = machine(&x, &token, &path, Some(&outside)).await;
            assert_ne!(status, 200, "{denied}");
            assert_eq!(x.posts().len(), 2);
        }
    }
}
#[tokio::test]
async fn cross_project_refusals_do_not_release_holds_or_post_invalid_dependencies() {
    let x = setup().await;
    let token = supervisor_token(&x).await;
    let (task, other, workspace, blocker) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    binding(&x, other, workspace).await;
    let mut subject = node(task, x.workspace(), "task", 1);
    subject["metadata"]["aq:project_id"] = json!(x.project());
    x.put(subject);
    for params in [
        json!({"blocker_project_id":x.project(),"blocker_id":blocker}),
        json!({"blocker_project_id":other,"blocker_id":task}),
        json!({"blocker_project_id":other,"blocker_id":blocker,"resume_held":true}),
    ] {
        let (path, request) = command(&x, ADD, task, "1", params);
        let (_, result) = machine(&x, &token, &path, Some(&request)).await;
        assert_ne!(result["data"]["disposition"], "confirmed", "{result}");
    }
    assert!(x.posts().is_empty());
    x.reply(409, json!({"error":{"code":"conflict"}}));
    let (path, request) = command(
        &x,
        ADD,
        task,
        "1",
        json!({"blocker_project_id":other,"blocker_id":blocker}),
    );
    let (_, result) = machine(&x, &token, &path, Some(&request)).await;
    assert_eq!(result["data"]["disposition"], "rejected", "{result}");
    assert_eq!(result["data"]["reason"], "graph_rejected");
    assert_eq!(x.posts().len(), 1);
}

#[tokio::test]
async fn cross_project_lookup_replays_the_retained_native_intent_after_response_loss() {
    let x = setup().await;
    let token = supervisor_token(&x).await;
    let (task, other, workspace, blocker, edge) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    binding(&x, other, workspace).await;
    let mut subject = node(task, x.workspace(), "task", 1);
    subject["metadata"]["aq:project_id"] = json!(x.project());
    x.put(subject);
    x.reply(200, json!({"edge_id":edge,"version":"2"}));
    x.graph.timeout_after_commit.store(true, Ordering::SeqCst);
    let (path, request) = command(
        &x,
        ADD,
        task,
        "1",
        json!({"blocker_project_id":other,"blocker_id":blocker}),
    );
    let (_, unknown) = machine(&x, &token, &path, Some(&request)).await;
    assert_eq!(unknown["data"]["disposition"], "unknown", "{unknown}");
    assert_eq!(unknown["data"]["reason"], "effect_unknown", "{unknown}");
    let lookup = format!(
        "/api/v1/operations/{}",
        request["operation_id"].as_str().unwrap()
    );
    let (_, confirmed) = machine(&x, &token, &lookup, None).await;
    assert_eq!(confirmed["data"]["disposition"], "confirmed", "{confirmed}");
    assert_eq!(x.posts().len(), 2);
    assert_eq!(x.posts()[0], x.posts()[1]);
}

#[tokio::test]
async fn both_dependency_add_commands_name_version_mismatch() {
    let x = setup().await;
    let token = supervisor_token(&x).await;
    let (task, blocker) = (Uuid::new_v4(), Uuid::new_v4());
    for id in [task, blocker] {
        let mut n = node(id, x.workspace(), "task", 2);
        n["metadata"]["aq:project_id"] = json!(x.project());
        x.put(n);
    }
    for name in ["task.dependency.add", ADD] {
        let mut params = json!({"blocker_id":blocker});
        if name == ADD {
            params["blocker_project_id"] = json!(Uuid::new_v4());
        }
        let (path, request) = command(&x, name, task, "1", params);
        let (status, result) = machine(&x, &token, &path, Some(&request)).await;
        assert_eq!(status, 200, "{result}");
        assert_eq!(result["data"]["disposition"], "conflict", "{result}");
        assert_eq!(result["data"]["reason"], "version_mismatch", "{result}");
        assert_eq!(result["data"]["current_versions"]["task"], "2", "{result}");
        let (_, replay) = machine(&x, &token, &path, Some(&request)).await;
        assert_eq!(replay["data"], result["data"]);
    }
    assert!(x.posts().is_empty());
}

#[test]
fn dependency_add_documentation_matches_the_published_command_catalog() {
    let published: Value = serde_json::from_str(include_str!(
        "../../../../../../protocol/commands/v1/commands.json"
    ))
    .unwrap();
    let document = aq_server::commands::document();
    for name in ["task.dependency.add", ADD] {
        let entry = document["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap();
        assert!(
            published["commands"].as_array().unwrap().contains(entry),
            "{name}"
        );
        let summary = entry["summary"].as_str().unwrap();
        for term in [
            "result_ready",
            "replacement_facts_ready",
            "version_mismatch",
            "task_held_by_attempt",
        ] {
            assert!(summary.contains(term), "{name}: {summary}");
        }
    }
}
