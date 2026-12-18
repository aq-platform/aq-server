use super::*;

const CROSS: &str = "cross-project-dependencies";

async fn edit(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    let result = app
        .clone()
        .oneshot(
            Request::post(path)
                .header("x-aq-dev-email", OWNER)
                .header("X-AQ-Request", "1")
                .header("Content-Type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = result.status();
    let bytes = result.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"text":String::from_utf8_lossy(&bytes)})),
    )
}

async fn writer(url: String, path: PathBuf) -> Arc<Runtime> {
    Arc::new(
        Runtime::new(&AgentAccessConfig {
            graph_url: url,
            graph_token_file: path,
            mutation_actor_id: Some("aq-server".into()),
            credential_ttl_ms: 120000,
        })
        .await
        .unwrap(),
    )
}

fn add(other: Uuid, task: Uuid, version: &str) -> Value {
    json!({"action":"add","operation_id":Uuid::new_v4(),"expected_version":version,
        "blocker_project_id":other,"blocker_id":task})
}

#[tokio::test]
async fn cross_project_api_hides_removed_projects_and_fences_edits() {
    let mut f = common::profiled::fixture().await;
    common::profiled::insert(&f).await;
    let pool = f.db.pool().await;
    let project = f.selection.lineage.project_id;
    let workspace = f.selection.lineage.workspace_id;
    let (task, other, remote, remote_task, edge) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let graph_page = json!({"task_id":task,"version":"1","next_cursor":null,"can_add":true,
        "items":[{"edge_id":edge,"direction":"incoming","satisfied":false,
            "other":{"project_id":other,"workspace_id":remote,"task_id":remote_task,"title":"private","task_state":"active"}}]});
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", socket.local_addr().unwrap());
    let api = Router::new().route(
        &format!("/v1/workspaces/{workspace}/{CROSS}"),
        axum::routing::get(
            move || async move { ([("x-aq-graph-api-version", "1")], Json(graph_page)) },
        )
        .post(move |Json(body): Json<Value>| async move {
            assert_eq!(body["change"]["blocker_workspace_id"], json!(remote));
            assert_eq!(body["change"]["blocker_project_id"], json!(other));
            assert_eq!(body["task_id"], json!(task));
            assert_eq!(body["expected_version"], 1);
            (
                [("x-aq-graph-api-version", "1")],
                Json(json!({"edge_id":edge,"version":"2"})),
            )
        }),
    );
    let service = tokio::spawn(async move {
        axum::serve(socket, api).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    f.state.agent_access = Some(writer(origin, write_token(&dir, GRAPH_TOKEN)).await);
    let app = human::routes(&f.state).with_state(f.state.clone());
    let path = format!("/api/human/projects/{project}/tasks/{task}/{CROSS}");
    let private = ok(&app, &path).await;
    assert!(private["items"][0]["other"].is_null());
    for secret in [
        other.to_string(),
        remote.to_string(),
        remote_task.to_string(),
        "private".into(),
    ] {
        assert!(!private.to_string().contains(&secret));
    }
    assert_eq!(
        edit(&app, &path, add(other, remote_task, "1")).await.0,
        StatusCode::NOT_FOUND
    );
    copy_binding(
        &pool,
        project,
        other,
        json!({"graph_workspace_id":remote,"name":"Dependencies","enabled":false}),
    )
    .await;
    let disabled = ok(&app, &path).await;
    assert_eq!(disabled["items"][0]["other"]["enabled"], false);
    assert_eq!(
        disabled["items"][0]["other"]["project_name"],
        "Dependencies"
    );
    assert!(disabled["items"][0]["other"].get("workspace_id").is_none());
    assert_eq!(
        edit(&app, &path, add(other, remote_task, "1")).await.0,
        StatusCode::CONFLICT
    );
    sqlx::query("UPDATE project_execution_bindings SET binding=binding || '{\"enabled\":true}'::jsonb WHERE project_id=$1")
        .bind(other).execute(&pool).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    assert!(
        aq_human_work::cross_project::lock_task(&mut tx, task)
            .await
            .unwrap()
    );
    assert_eq!(
        edit(&app, &path, add(other, remote_task, "1")).await.0,
        StatusCode::CONFLICT
    );
    tx.rollback().await.unwrap();
    let (status, receipt) = edit(&app, &path, add(other, remote_task, "1")).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt, json!({"edge_id":edge,"version":"2"}));
    assert_eq!(
        edit(&app, &path, add(project, remote_task, "1")).await.0,
        StatusCode::BAD_REQUEST
    );
    let mut req = Request::get(&path)
        .header("x-aq-dev-email", OWNER)
        .body(Body::empty())
        .unwrap();
    req.extensions_mut()
        .insert(aq_supervisor_control::read::DelegatedSupervisor {
            actor_id: Uuid::new_v4(),
            project_id: Some(project),
        });
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    set_role(&pool, f.actor, "viewer").await;
    assert_eq!(read(&app, &path, OWNER).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        edit(&app, &path, add(other, remote_task, "1")).await.0,
        StatusCode::FORBIDDEN
    );
    service.abort();
}

async fn mutate(origin: &str, workspace: Uuid, operation: Value) {
    let res = reqwest::Client::new()
        .post(format!("{origin}/v1/workspaces/{workspace}/mutations"))
        .bearer_auth(GRAPH_TOKEN)
        .json(&json!({"idempotency_key":Uuid::new_v4().to_string(),"operations":[operation]}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::OK,
        "{}",
        res.text().await.unwrap()
    );
}

async fn supervisor_edit(
    state: &aq_server::AppState,
    token: &str,
    project: Uuid,
    task: Uuid,
    mut edit: Value,
) -> (StatusCode, Value) {
    let action = edit.as_object_mut().unwrap().remove("action").unwrap();
    let operation = edit
        .as_object_mut()
        .unwrap()
        .remove("operation_id")
        .unwrap();
    edit["project_id"] = json!(project);
    edit["task_id"] = json!(task);
    let response = aq_server::build_worker_router(state.clone())
        .oneshot(
            Request::post(format!(
                "/api/v1/commands/task.dependency.cross_project.{}",
                action.as_str().unwrap()
            ))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"operation_id":operation,"params":edit}).to_string(),
            ))
            .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit pinned AQ_TEST_GRAPH_BINARY and AQ_TEST_GRAPH_SHA256"]
async fn actual_cross_project_dependency_controls_scheduler_and_owner_work() {
    let binary = pinned_graph_binary();
    let mut f = common::profiled::fixture().await;
    common::profiled::insert(&f).await;
    let pool = f.db.pool().await;
    let workspace = f.selection.lineage.workspace_id;
    let project = f.selection.lineage.project_id;
    let (task, other, remote, blocker) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    copy_binding(
        &pool,
        project,
        other,
        json!({"graph_workspace_id":remote,"name":"Blocker project"}),
    )
    .await;
    let graph_db = TestDb::create().await;
    let dir = tempfile::tempdir().unwrap();
    let token_path = write_token(&dir, GRAPH_TOKEN);
    let (mut service, origin) = spawn_graph(&binary, &graph_db, workspace, &token_path).await;
    let (mut boot, _) = spawn_graph(&binary, &graph_db, remote, &token_path).await;
    boot.kill().await.unwrap();
    let graph = writer(origin.clone(), token_path).await;
    f.state.agent_access = Some(graph.clone());
    let app = human::routes(&f.state).with_state(f.state.clone());
    for (w, p, t) in [(workspace, project, task), (remote, other, blocker)] {
        mutate(&origin,w,json!({"op":"create_node","id":t,"kind":"task","title":"Run a controlled dependency probe",
            "task_state":"active","metadata":{"aq:project_id":p}})).await;
    }
    let base = format!("/api/human/projects/{project}/tasks/{task}");
    let path = format!("{base}/{CROSS}");
    let ready = || async {
        graph
            .scheduling_ready(workspace, 8, None)
            .await
            .unwrap()
            .items
            .into_iter()
            .any(|item| item.revision.task_id == task)
    };
    assert!(ready().await);
    let token = common::supervisor::supervisor_token(&f.state, &pool, Some(project)).await;
    let add_request = add(other, blocker, "1");
    let (status, receipt) =
        supervisor_edit(&f.state, &token, project, task, add_request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(
        supervisor_edit(&f.state, &token, project, task, add_request).await,
        (status, receipt.clone())
    );
    assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
    let edge = receipt["data"]["affected_entities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "graph_edge")
        .unwrap()["id"]
        .clone();
    assert!(!ready().await);
    let work = ok(&app, &format!("{base}/work")).await;
    assert_eq!(work["data"]["readiness"]["state"], "waiting", "{work}");
    assert_eq!(
        work["data"]["readiness"]["blocker_counts"]["unsatisfied"],
        "1"
    );
    let admission = ok(&app, &format!("{base}/admission")).await;
    assert_eq!(admission["data"]["graph_ready"], false);
    let incoming = ok(&app, &path).await;
    assert_eq!(incoming["items"][0]["other"]["task_id"], json!(blocker));
    let outgoing = ok(&app, &format!("/api/human/projects/{other}/{CROSS}")).await;
    assert_eq!(outgoing["items"][0]["direction"], "outgoing");
    assert_eq!(outgoing["items"][0]["task_id"], json!(blocker));
    let other_path = format!("/api/human/projects/{other}/tasks/{blocker}/{CROSS}");
    assert_eq!(
        edit(&app, &other_path, add(project, task, "1")).await.0,
        StatusCode::CONFLICT
    );
    mutate(&origin,remote,json!({"op":"update_node","id":blocker,"expected_version":1,"patch":{"task_state":"completed"}})).await;
    assert!(ready().await);
    assert_eq!(
        ok(&app, &format!("{base}/admission")).await["data"]["graph_ready"],
        true
    );
    assert_eq!(ok(&app, &path).await["items"][0]["satisfied"], true);
    mutate(&origin,remote,json!({"op":"update_node","id":blocker,"expected_version":2,"patch":{"task_state":"active"}})).await;
    assert!(!ready().await);
    let remove = json!({"action":"remove","edge_id":edge,"expected_version":"2","operation_id":Uuid::new_v4()});
    let global = common::supervisor::supervisor_token(&f.state, &pool, None).await;
    let (_, removed) = supervisor_edit(&f.state, &global, project, task, remove).await;
    assert_eq!(removed["data"]["disposition"], "confirmed", "{removed}");
    assert!(ready().await);
    assert_eq!(ok(&app, &path).await["items"], json!([]));
    service.kill().await.unwrap();
}
