use super::*;

pub(super) async fn supervisor_token(x: &Fixture) -> String {
    crate::common::supervisor::supervisor_token(&x.f.state, &x.f.db.pool().await, None).await
}

pub(super) async fn machine(
    x: &Fixture,
    token: &str,
    path: &str,
    request: Option<&Value>,
) -> (StatusCode, Value) {
    let res = aq_server::build_worker_router(x.f.state.clone())
        .oneshot(
            Request::builder()
                .method(if request.is_some() { "POST" } else { "GET" })
                .uri(path)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    request.map(Value::to_string).unwrap_or_default(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"raw":String::from_utf8_lossy(&bytes)})),
    )
}

#[tokio::test]
async fn supervisor_single_create_and_credential_denials() {
    let mut x = setup().await;
    let token = supervisor_token(&x).await;
    let id = Uuid::new_v4();
    let request = action(
        "task.create",
        Subject::Project(x.project(), "1"),
        json!({
            "operation_id":id,"expected_project_revision":"1","title":"Scoped single","body":"","acceptance_criteria":"","labels":[],"task_state":"draft","priority":42
        }),
    );
    x.reply(200, change_set(vec![node(id, x.workspace(), "task", 1)]));
    let (status, receipt) = machine(&x, &token, "/api/v1/actions", Some(&request)).await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["disposition"], "confirmed");
    let metadata = x.posts()[0]["operations"][0]["metadata"].clone();
    assert_eq!(metadata["aq:priority"], 42);
    assert!(metadata.get("aq:human_actor_id").is_none());
    assert!(metadata["aq:supervisor_session_id"].is_string());
    let path = format!("/api/v1/operations/{id}");
    let pool = x.f.db.pool().await;
    let principal: (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT owner_id,supervisor_session_id FROM dashboard_operations WHERE operation_id=$1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(principal.0, None);
    assert_eq!(
        json!(principal.1.unwrap()),
        metadata["aq:supervisor_session_id"]
    );
    // An Owner account credential never authenticates on the machine route.
    assert_eq!(machine(&x, "owner@localhost", &path, None).await.0, 401);
    let mut edit = request.clone();
    edit["kind"] = json!("task.edit");
    assert_eq!(
        machine(&x, &token, "/api/v1/actions", Some(&edit)).await.0,
        422
    );
    let now = (x.f.state.clock)().timestamp_millis();
    sqlx::query("UPDATE supervisor_session_credentials SET revoked_at_ms=$1")
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
    assert_credential_denied(&x, &token, &path, &request).await;
    // Issue a replacement credential, then advance the injected wall clock.
    let expired = supervisor_token(&x).await;
    x.f.state.clock =
        Arc::new(move || chrono::DateTime::from_timestamp_millis(now + 60_000).unwrap());
    assert_credential_denied(&x, &expired, &path, &request).await;
    assert_eq!(x.posts().len(), 1);
}

#[cfg(feature = "project_environments")]
#[tokio::test]
async fn supervisor_task_create_keeps_postgres_required_through_graph_replay() {
    let x = setup().await;
    let token = supervisor_token(&x).await;
    let request = |id: Uuid| {
        action(
            "task.create",
            Subject::Project(x.project(), "1"),
            json!({
                "operation_id":id,"expected_project_revision":"1","title":"PostgreSQL verifier",
                "body":"","acceptance_criteria":"","labels":[],"task_state":"active",
                "workspace":[{"service":"postgres"}]
            }),
        )
    };
    let (status, refused) = machine(
        &x,
        &token,
        "/api/v1/actions",
        Some(&request(Uuid::new_v4())),
    )
    .await;
    assert_eq!(status, 200, "{refused}");
    assert_eq!(refused["data"]["disposition"], "rejected");
    assert_eq!(refused["data"]["reason"], "workspace_service_unavailable");
    assert!(x.posts().is_empty(), "the verifier must not become ready");

    let pool = x.f.db.pool().await;
    let template = format!("sha256:{}", "9".repeat(64));
    sqlx::query(
        "INSERT INTO environment_versions(environment_id,version,project_id,template_digest,image,provides)
         VALUES('confined-worktree','2',$1,$2,'registry.example/fixture@'||$2,'[\"postgres\"]')",
    )
    .bind(x.project())
    .bind(&template)
    .execute(&pool)
    .await
    .unwrap();
    let catalog = aq_server::profiled_execution::definitions::catalog(&x.f.state, &pool)
        .await
        .unwrap();
    let environment = catalog.admitted_for_node(x.f.node.node_id)[0]
        .definition
        .clone();
    sqlx::query(
        "INSERT INTO intelligence_node_snapshots(node_id,boot_id,sequence,revision,snapshot)
         VALUES($1,$2,1,1,$3)",
    )
    .bind(x.f.node.node_id)
    .bind(x.f.node.boot_id)
    .bind(json!({
        "expires_at_ms": (x.f.state.clock)().timestamp_millis() + 60_000,
        "harnesses": [{"environment":environment}]
    }))
    .execute(&pool)
    .await
    .unwrap();

    let id = Uuid::new_v4();
    let create = request(id);
    x.reply(200, change_set(vec![node(id, x.workspace(), "task", 1)]));
    x.graph.timeout_after_commit.store(true, Ordering::SeqCst);
    {
        let pending = machine(&x, &token, "/api/v1/actions", Some(&create));
        tokio::pin!(pending);
        tokio::select! {
            _ = x.graph.committed.notified() => {},
            result = &mut pending => panic!("request ended before Graph committed: {result:?}"),
        }
        let staged: Value = sqlx::query_scalar(
            "SELECT requirements FROM task_workspace_creations WHERE task_id=$1 AND dashboard_operation_id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(staged, json!(["Postgres"]));
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(3)).await;
        tokio::time::resume();
        let (status, unknown) = pending.await;
        assert_eq!(status, 202, "{unknown}");
        assert_eq!(unknown["data"]["disposition"], "unknown");
    }
    let (status, recovered) = machine(&x, &token, &format!("/api/v1/operations/{id}"), None).await;
    assert_eq!(status, 200, "{recovered}");
    assert_eq!(recovered["data"]["disposition"], "confirmed");
    let resources: (bool, Vec<String>) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM task_workspace_creations WHERE task_id=$2),
                ARRAY(SELECT service FROM task_workspace_services WHERE home_project_id=$1 AND task_id=$2)",
    )
    .bind(x.project())
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(resources, (false, vec!["postgres".into()]));
    let (_, replay) = machine(&x, &token, "/api/v1/actions", Some(&create)).await;
    assert_eq!(replay["data"], recovered["data"]);
    assert_eq!(x.posts().len(), 2);
    assert_eq!(x.posts()[0], x.posts()[1]);
}

#[tokio::test]
async fn graph_create_counts_parent_edges_at_atomic_limit() {
    let x = setup().await;
    let parent = Uuid::new_v4();
    let mut tasks: Vec<_> = (0..99)
        .map(|i| json!({"id":Uuid::new_v4(),"title":format!("Task {i}")}))
        .collect();
    tasks[1]["parent_id"] = tasks[0]["id"].clone();
    let request = action(
        "task.graph.create",
        Subject::Project(x.project(), "1"),
        json!({
            "operation_id":Uuid::new_v4(),"project_id":x.project(),"expected_version":"1","tasks":tasks
        }),
    );
    // 99 nodes + one parent edge fit; another parent would exceed the limit.
    let mut oversized = request.clone();
    oversized["payload"]["tasks"][2]["parent_id"] = json!(parent);
    assert_eq!(x.act(&oversized).await.0, 422);
    assert!(x.posts().is_empty());
    let mut results: Vec<_> = tasks
        .iter()
        .map(|t| {
            node(
                t["id"].as_str().unwrap().parse().unwrap(),
                x.workspace(),
                "task",
                1,
            )
        })
        .collect();
    results.push(edge(Uuid::new_v4(), x.workspace(), parent, parent));
    x.reply(200, change_set(results));
    let (status, receipt) = x.act(&request).await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
    let posts = x.posts();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["operations"].as_array().unwrap().len(), 100);
    assert_eq!(posts[0]["operations"][99]["edge_type"], "parent-child");
    assert_eq!(posts[0]["operations"][99]["source"], tasks[0]["id"]);
    assert_eq!(posts[0]["operations"][99]["target"], tasks[1]["id"]);
}

#[tokio::test]
async fn supervisor_graph_lost_response_replays_original_batch() {
    let x = setup().await;
    let token = supervisor_token(&x).await;
    let (a, b, e) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let request = graph_create(x.project(), a, b, e);
    let op: Uuid = request["operation_id"].as_str().unwrap().parse().unwrap();
    let receipt = change_set(vec![
        node(a, x.workspace(), "task", 1),
        node(b, x.workspace(), "task", 1),
        edge(e, x.workspace(), a, b),
    ]);
    x.reply(200, receipt.clone());
    x.graph.timeout_after_commit.store(true, Ordering::SeqCst);
    let app = aq_server::build_worker_router(x.f.state.clone());
    let mut pending = tokio::spawn(
        app.oneshot(
            Request::post("/api/v1/actions")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(request.to_string()))
                .unwrap(),
        ),
    );
    tokio::select! {
        _ = x.graph.committed.notified() => {},
        result = &mut pending => panic!("request ended before Graph committed: {result:?}"),
    }
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(3)).await;
    tokio::time::resume();
    let response = pending.await.unwrap().unwrap();
    assert_eq!(response.status(), 202);
    let unknown: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(unknown["data"]["disposition"], "unknown");
    let (status, recovered) = machine(&x, &token, &format!("/api/v1/operations/{op}"), None).await;
    assert_eq!(status, 200, "{recovered}");
    assert_eq!(recovered["data"]["disposition"], "confirmed");
    assert_eq!(
        recovered["data"]["receipt_refs"][0]["id"],
        receipt["change_set_id"]
    );
    let (_, replay) = machine(&x, &token, "/api/v1/actions", Some(&request)).await;
    assert_eq!(replay["data"], recovered["data"]);
    let bodies = x.graph.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0], bodies[1]);
    assert_eq!(
        x.graph.receipts.lock().unwrap().len(),
        1,
        "one atomic commit"
    );
}

#[tokio::test]
async fn enqueue_principal_migration_preserves_retired_tombstones() {
    use aq_server::test_support::{TestDb, migrate_profile};
    let db = TestDb::create().await;
    let pool = db.pool().await;
    migrate_profile(&pool, 56).await.unwrap();
    let principal = Uuid::new_v4();
    let operation = Uuid::new_v4();
    sqlx::query("INSERT INTO users(id,email,role,created_at) VALUES($1,'migration@example.test','owner',now())")
        .bind(principal)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO dashboard_operations(operation_id,principal_id,kind,scope,request_digest,disposition,response,created_at,updated_at,retired_at) VALUES($1,$2,'task.create','{\"kind\":\"project\"}', $3,'confirmed',NULL,'1970-01-01','1970-01-01','1971-01-01')")
        .bind(operation).bind(principal).bind(format!("sha256:{}", "0".repeat(64))).execute(&pool).await.unwrap();
    let before: Value =
        sqlx::query_scalar("SELECT to_jsonb(d) FROM dashboard_operations d WHERE operation_id=$1")
            .bind(operation)
            .fetch_one(&pool)
            .await
            .unwrap();
    migrate_profile(&pool, aq_server::STATE_FORMAT_VERSION)
        .await
        .expect("retired operation receipts must upgrade");
    let mut after: Value =
        sqlx::query_scalar("SELECT to_jsonb(d) FROM dashboard_operations d WHERE operation_id=$1")
            .bind(operation)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(after["owner_id"], json!(principal));
    assert!(after["supervisor_session_id"].is_null());
    after.as_object_mut().unwrap().remove("owner_id");
    after
        .as_object_mut()
        .unwrap()
        .remove("supervisor_session_id");
    // Migration 196: a retired tombstone is never acknowledged.
    for column in ["acknowledged_by", "acknowledged_at"] {
        assert!(after[column].is_null(), "{column}");
        after.as_object_mut().unwrap().remove(column);
    }
    assert_eq!(
        before, after,
        "immutable tombstone identity must survive exactly"
    );
    assert!(
        sqlx::query("UPDATE dashboard_operations SET scope='{}' WHERE operation_id=$1")
            .bind(operation)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE dashboard_operations SET owner_id=NULL WHERE operation_id=$1")
            .bind(operation)
            .execute(&pool)
            .await
            .is_err()
    );
}

async fn assert_credential_denied(x: &Fixture, token: &str, path: &str, request: &Value) {
    assert_eq!(machine(x, token, path, None).await.0, 401);
    assert_eq!(
        machine(x, token, "/api/v1/actions", Some(request)).await.0,
        401
    );
}

#[tokio::test]
async fn supervisor_creates_graph_with_dependencies_idempotently() {
    let x = setup().await;
    let token = supervisor_token(&x).await;
    let (a, b, e) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    x.reply(
        200,
        change_set(vec![
            node(a, x.workspace(), "task", 1),
            node(b, x.workspace(), "task", 1),
            edge(e, x.workspace(), a, b),
        ]),
    );
    let request = graph_create(x.project(), a, b, e);
    let (status, receipt) = machine(&x, &token, "/api/v1/actions", Some(&request)).await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
    assert_eq!(
        receipt["data"]["affected_entities"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(x.posts().len(), 1);
    assert_eq!(x.posts()[0]["operations"].as_array().unwrap().len(), 3);
    assert_eq!(
        x.posts()[0]["operations"][0]["metadata"]["aq:priority"],
        300
    );
    let (_, replay) = machine(&x, &token, "/api/v1/actions", Some(&request)).await;
    assert_eq!(replay["data"], receipt["data"]);
    let path = format!(
        "/api/v1/operations/{}",
        request["operation_id"].as_str().unwrap()
    );
    let (status, lookup) = machine(&x, &token, &path, None).await;
    assert_eq!(status, 200, "{lookup}");
    assert_eq!(lookup["data"], receipt["data"]);
    let mut changed = request.clone();
    changed["payload"]["tasks"][0]["title"] = json!("Changed");
    assert_eq!(
        machine(&x, &token, "/api/v1/actions", Some(&changed))
            .await
            .0,
        409
    );
    assert_eq!(x.act(&request).await.0, 404);
    assert_eq!(
        machine(&x, "invalid", "/api/v1/actions", Some(&request))
            .await
            .0,
        401
    );
}

#[tokio::test]
async fn dependency_add_checks_project_scope_for_owner_and_supervisor() {
    for supervisor in [false, true] {
        let x = setup().await;
        let token = if supervisor {
            Some(supervisor_token(&x).await)
        } else {
            None
        };
        let (task, blocker, elsewhere, shared_workspace, missing) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        x.put(node(task, x.workspace(), "task", 1));
        let mut same = node(blocker, x.workspace(), "task", 1);
        same["metadata"]["aq:project_id"] = json!(x.project());
        x.put(same);
        let other_project = Uuid::new_v4();
        let mut other = node(elsewhere, Uuid::new_v4(), "task", 1);
        other["metadata"]["aq:project_id"] = json!(other_project);
        x.put(other);
        let mut shared = node(shared_workspace, x.workspace(), "task", 1);
        shared["metadata"]["aq:project_id"] = json!(other_project);
        x.put(shared);
        let request = |blocker, resume_held| {
            x.route_action(
                "task.dependency.add",
                (task, "1"),
                json!({"blocker_id":blocker,"resume_held":resume_held}),
            )
        };
        let act = async |action: &Value| {
            if let Some(token) = &token {
                machine(&x, token, "/api/v1/actions", Some(action)).await
            } else {
                x.act(action).await
            }
        };
        // Cross-workspace, same-workspace/different-project and absent IDs all
        // receive an actionable refusal before recording an edge or a hold override.
        for blocker in [elsewhere, shared_workspace, missing] {
            for resume in [false, true] {
                let action = request(blocker, resume);
                let (status, body) = act(&action).await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
                assert_eq!(body["code"], "blocker_not_in_project", "{body}");
                assert_eq!(body["retryable"], false);
                let retained: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM dashboard_operations WHERE operation_id=$1",
                )
                .bind(
                    action["operation_id"]
                        .as_str()
                        .unwrap()
                        .parse::<Uuid>()
                        .unwrap(),
                )
                .fetch_one(&x.f.db.pool().await)
                .await
                .unwrap();
                assert_eq!(retained, 0, "refusal precedes intent retention");
            }
        }
        assert!(x.posts().is_empty());
        let action = request(blocker, false);
        let edge_id = action["operation_id"].as_str().unwrap().parse().unwrap();
        x.reply(
            200,
            change_set(vec![edge(edge_id, x.workspace(), blocker, task)]),
        );
        let (status, body) = act(&action).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
        assert_eq!(x.posts().len(), 1);
        assert_eq!(x.posts()[0]["operations"][0]["source"], json!(blocker));
        assert_eq!(x.posts()[0]["operations"][0]["target"], json!(task));
    }
}

mod cross_project;
