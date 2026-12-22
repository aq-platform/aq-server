use super::*;

#[tokio::test]
async fn an_agent_finding_reaches_the_project_supervisor_and_explains_edge_removal() {
    let nodes = Nodes::new();
    let task = id(&nodes.own);
    let project = id(&nodes.project);
    let blocker = nodes.active;
    let edge = Uuid::new_v4();
    let posted = Arc::new(Mutex::new(Vec::new()));
    let mut fixture = nodes.fixture(Arc::new(Mutex::new(None)));
    fixture.edges.push(json!({"id":edge,"source":blocker,"target":task,
        "edge_type":"blocks","source_revision":null,"target_revision":null,"description":"API contract",
        "workspace_id":nodes.workspace,"version":1,"deleted":false,"created_at":"2026-11-07T00:00:00Z"}));
    let (url, graph) = CreatingGraph {
        workspace: nodes.workspace.clone(),
        project: nodes.project.clone(),
        bare: Arc::new(AtomicBool::new(false)),
        posted: posted.clone(),
        draft: Some(fixture),
    }
    .serve()
    .await;
    let e = setup_graph_with(
        Some(json!([{"operation":"task.read","scope":"task:self"}])),
        &url,
        Some("dev-service"),
        |_, _| {},
    )
    .await;
    install_task_project(&e, nodes.workspace, nodes.project).await;
    let _global = crate::common::supervisor::supervisor_token(&e.state, &e.pool, None).await;
    let supervisor =
        crate::common::supervisor::supervisor_token(&e.state, &e.pool, Some(project)).await;

    let params = json!({"findings":[{"kind":"needed_nothing","blocker_id":blocker}]});
    let (status, first) = invoke(&e, "task.dependency.report", params.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let finding: Uuid = serde_json::from_value(first["finding_ids"][0].clone())
        .unwrap_or_else(|error| panic!("{error}: {first}"));
    let (status, replay) = invoke(&e, "task.dependency.report", params).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["finding_ids"], json!([finding]));
    let messages: Vec<(Option<Uuid>, String)> = sqlx::query_as(
        "SELECT i.project_id,m.body FROM mailbox_messages m
         JOIN supervisor_conversation_ids i ON i.inbox_id=m.thread_id
         WHERE m.body LIKE 'Dependency finding %'",
    )
    .fetch_all(&e.pool)
    .await
    .unwrap();
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert_eq!(messages[0].0, Some(project));
    assert!(messages[0].1.contains(&finding.to_string()));
    assert!(messages[0].1.contains("needed_nothing"));
    assert!(messages[0].1.contains(&blocker.to_string()));

    let operation = Uuid::new_v4();
    let (status, removed) = send(
        &e.app,
        "/api/v1/commands/task.dependency.remove",
        Some(&supervisor),
        Some(
            json!({"operation_id":operation,"params":{"project_id":project,"task_id":task,
            "expected_version":"1","edge_id":edge,"edge_version":"1","finding_id":finding}}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    assert_eq!(removed["data"]["disposition"], "confirmed", "{removed}");
    {
        let posts = posted.lock().unwrap();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0]["reason"], format!("Dependency finding {finding}"));
        assert_eq!(
            posts[0]["operations"],
            json!([{"op":"remove_edge","id":edge,"expected_version":1}])
        );
    }
    let resolved: Uuid = sqlx::query_scalar(
        "SELECT graph_operation_id FROM task_dependency_findings WHERE finding_id=$1",
    )
    .bind(finding)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(resolved, operation);
    graph.abort();
}
