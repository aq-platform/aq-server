use super::*;
use aq_server::project_bindings::domain;

#[test]
fn resolved_references_match_the_published_history_schema() {
    let mut history: Value = serde_json::from_str(include_str!(
        "../../../../../protocol/human-supervisor-conversation/v1/history-attachments.example.json"
    ))
    .unwrap();
    let tasks = [aq_human_work::task_references::Task {
        project_id: Uuid::from_u128(1),
        task_id: "12345678-1234-4000-8000-000000000001".parse().unwrap(),
        title: "A ticket title".into(),
    }];
    for item in history["items"].as_array_mut().unwrap() {
        let body = "See task:12345678";
        item["body"] = json!(body);
        item["task_references"] = json!(aq_human_work::task_references::resolve(body, &tasks));
    }
    schema(&history);
}

async fn bind(f: &Fixture, project: Uuid, workspace: Uuid) {
    let binding: domain::ProjectBinding = serde_json::from_value(json!({
        "schema_version":1,"project_id":project,"name":"Chat links","enabled":true,
        "repository_id":Uuid::new_v4(),"repository_binding_generation":1,
        "repository_adapter_reference":"aq.git.configured",
        "graph_adapter_reference":"aq.graph.configured","graph_workspace_id":workspace,
        "allowed_node_ids":[],"allowed_worker_groups":[],"allowed_environments":[],
        "policy":{"identity":"policy","revision":"1","digest":"b".repeat(64)},"context":[],
        "ceilings":{"permissions":[],"context_bytes":8192,"wall_time_ms":60000,
        "memory_bytes":268435456,"cpu_millis":60000,"process_limit":8,
        "cost_limit_microunits":null,"currency":null,"require_hard_cost_enforcement":false}
    }))
    .unwrap();
    let observation = domain::BindingObservation {
        repository_id: binding.repository_id,
        graph_workspace_id: workspace,
        repository_adapter_reference: "aq.git.configured".into(),
        graph_adapter_reference: "aq.graph.configured".into(),
        repository: domain::ExternalStatus::Verified,
        graph: domain::ExternalStatus::Verified,
        repository_generation: Some(1),
        observed_at_ms: 1_000_000,
        expires_at_ms: 1_030_000,
    };
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1000000,$3)")
        .bind(project).bind(json!(binding)).bind(json!(observation))
        .execute(&f.db.pool().await).await.unwrap();
}

#[tokio::test]
async fn history_exposes_resolved_titles_and_preserves_text_when_graph_is_unavailable() {
    let mut f = fixture().await;
    let (graph, server, _dir) = crate::dashboard_task_knowledge::graph_runtime(&mut f.state).await;
    let workspace = Uuid::new_v4();
    let project = Uuid::new_v4();
    bind(&f, project, workspace).await;
    let task: Uuid = "12345678-1234-4000-8000-000000000001".parse().unwrap();
    let node = crate::dashboard_task_knowledge::node(task, workspace, "task", 1);
    graph.nodes.lock().unwrap().insert(task, node);
    f.app = supervisor_conversation::routes(&f.state).with_state(f.state.clone());
    let conversation = discovery(&f).await;
    let body = format!("😀 Review task:12345678 and {task}; unknown deadbeef.");
    let (status, _) = post(&f.app, &messages_path(conversation), &create(&body)).await;
    assert_eq!(status, StatusCode::OK);
    let token =
        crate::common::supervisor::supervisor_token(&f.state, &f.db.pool().await, None).await;
    let machine = supervisor_conversation::supervisor_routes(&f.state).with_state(f.state.clone());
    let (status, bytes) = send(
        &machine,
        Request::post("/v1/supervisor/post")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"operation_id":Uuid::new_v4(),"body":"See #12345678"}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let (status, history) = get(&f.app, &messages_path(conversation)).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    schema(&history);
    let item = &history["items"][0];
    assert_eq!(item["body"], body);
    let refs = item["task_references"].as_array().unwrap();
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0]["start"], 10);
    assert_eq!(refs[0]["title"], "Original title");
    assert_eq!(refs[0]["task_id"], json!(task));
    assert_eq!(refs[0]["project_id"], json!(project));
    assert_eq!(history["items"][1]["author"]["kind"], "supervisor");
    assert_eq!(
        history["items"][1]["task_references"][0]["title"],
        "Original title"
    );

    // Put a collision beyond the first 200-item page: uniqueness must not be
    // inferred from a truncated sample. The full ID still resolves.
    for i in 1..=200 {
        let id = Uuid::from_u128(i);
        graph.nodes.lock().unwrap().insert(
            id,
            crate::dashboard_task_knowledge::node(id, workspace, "task", 1),
        );
    }
    let collision = "12345678-5678-4000-8000-000000000002".parse().unwrap();
    graph.nodes.lock().unwrap().insert(
        collision,
        crate::dashboard_task_knowledge::node(collision, workspace, "task", 1),
    );
    let (_, ambiguous) = get(&f.app, &messages_path(conversation)).await;
    assert_eq!(
        ambiguous["items"][0]["task_references"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        ambiguous["items"][0]["task_references"][0]["task_id"],
        json!(task)
    );

    // A mismatched upstream workspace invalidates the entire catalog.
    let foreign = Uuid::new_v4();
    graph.nodes.lock().unwrap().insert(
        foreign,
        crate::dashboard_task_knowledge::node(foreign, Uuid::new_v4(), "task", 1),
    );
    let (status, invalid) = get(&f.app, &messages_path(conversation)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(invalid["items"][0].get("task_references").is_none());

    server.abort();
    let (status, plain) = get(&f.app, &messages_path(conversation)).await;
    assert_eq!(status, StatusCode::OK, "{plain}");
    schema(&plain);
    assert_eq!(plain["items"][0]["body"], body);
    assert_eq!(plain["items"][0]["body_digest"], item["body_digest"]);
    assert!(plain["items"][0].get("task_references").is_none());
}

#[tokio::test]
async fn global_and_project_history_respect_qualified_targets_and_owner_access() {
    use aq_server::agent_access::{AgentAccessConfig, Runtime};
    use axum::{Json, extract::Path, routing::get as route_get};

    let mut f = fixture().await;
    insert_user(&f.db.pool().await, "viewer@localhost", "viewer").await;
    let projects = [Uuid::new_v4(), Uuid::new_v4()];
    let workspaces = [Uuid::new_v4(), Uuid::new_v4()];
    let tasks: [Uuid; 2] = [
        "12345678-1234-4000-8000-000000000001".parse().unwrap(),
        "12345678-5678-4000-8000-000000000002".parse().unwrap(),
    ];
    for i in 0..2 {
        bind(&f, projects[i], workspaces[i]).await;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let graph = Router::new().route(
        "/v1/workspaces/{workspace}/nodes",
        route_get(move |Path(workspace): Path<Uuid>| async move {
            let items: Vec<_> = workspaces
                .iter()
                .position(|w| *w == workspace)
                .map(|i| {
                    let mut node =
                        crate::dashboard_task_knowledge::node(tasks[i], workspace, "task", 1);
                    node["title"] = json!("<img src=x onerror=alert(1)>");
                    node
                })
                .into_iter()
                .collect();
            (
                [("X-AQ-Graph-API-Version", "1")],
                Json(json!({"items":items,"next_cursor":null})),
            )
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, graph).await.unwrap() });
    let key = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(key.path(), Uuid::new_v4().to_string()).unwrap();
    f.state.agent_access = Some(Arc::new(
        Runtime::new(&AgentAccessConfig {
            graph_url: url,
            graph_token_file: key.path().into(),
            mutation_actor_id: Some("dashboard-fixture-service".into()),
            credential_ttl_ms: 120000,
        })
        .await
        .unwrap(),
    ));
    f.app = supervisor_conversation::routes(&f.state).with_state(f.state.clone());
    let global = discovery(&f).await;
    let project_chat: Uuid = sqlx::query_scalar(
        "SELECT conversation_id FROM supervisor_conversation_ids WHERE project_id=$1",
    )
    .bind(projects[0])
    .fetch_one(&f.db.pool().await)
    .await
    .unwrap();
    // The shared prefix is ambiguous; the qualified reference selects the
    // other project even in this project's conversation. Mismatches and URLs
    // stay plain text, and the original body is never interpreted as markup.
    let body = format!(
        "😀 <script>alert(1)</script> {} task:{}/12345678 12345678 deadbeef task:{}/{} https://example.test/{}",
        tasks[0], projects[1], projects[0], tasks[1], tasks[0]
    );
    for conversation in [global, project_chat] {
        let path = messages_path(conversation);
        assert_eq!(post(&f.app, &path, &create(&body)).await.0, StatusCode::OK);
        let (status, history) = get(&f.app, &path).await;
        assert_eq!(status, StatusCode::OK, "{history}");
        schema(&history);
        let item = &history["items"][0];
        assert_eq!(item["body"], body);
        let refs = item["task_references"].as_array().unwrap();
        assert_eq!(refs.len(), 2, "{history}");
        for i in 0..2 {
            assert_eq!(refs[i]["task_id"], json!(tasks[i]));
            assert_eq!(refs[i]["project_id"], json!(projects[i]));
            assert_eq!(refs[i]["title"], "<img src=x onerror=alert(1)>");
            assert!(refs[i].get("href").is_none());
        }
        let start = body[..body.find(&tasks[0].to_string()).unwrap()]
            .encode_utf16()
            .count();
        assert_eq!(refs[0]["start"], start);
        assert_eq!(refs[0]["end"], start + 36);
        assert_eq!(
            request(&f.app, &path, None, "viewer@localhost").await.0,
            StatusCode::FORBIDDEN
        );
    }
    // Once the other project is deleted it cannot contribute any links.
    sqlx::query("UPDATE project_execution_bindings SET deleted='{}' WHERE project_id=$1")
        .bind(projects[1])
        .execute(&f.db.pool().await)
        .await
        .unwrap();
    let (status, history) = get(&f.app, &messages_path(global)).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(history["items"][0]["body"], body);
    let refs = history["items"][0]["task_references"].as_array().unwrap();
    assert_eq!(refs.len(), 2); // The bare prefix is now unique in the catalog.
    assert!(refs.iter().all(|r| r["project_id"] == json!(projects[0])));
    server.abort();
}
