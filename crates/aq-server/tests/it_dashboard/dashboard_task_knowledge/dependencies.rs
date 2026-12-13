use super::{supervisors::machine, task_creation::edge, *};

struct Tasks {
    fixture: Fixture,
    other: Uuid,
    workspace: Uuid,
    subject: Uuid,
    blocker: Uuid,
}

impl Tasks {
    async fn new() -> Self {
        let fixture = setup().await;
        let [other, workspace, subject, blocker] = std::array::from_fn(|_| Uuid::new_v4());
        sqlx::query(
            "INSERT INTO project_execution_bindings
             (project_id,revision,binding,validated_at_ms,binding_observation)
             SELECT $1,revision,binding || jsonb_build_object(
                'project_id',$1::uuid,'graph_workspace_id',$2::uuid,'name','Blocker project'),
                validated_at_ms,binding_observation
             FROM project_execution_bindings WHERE project_id=$3",
        )
        .bind(other)
        .bind(workspace)
        .bind(fixture.project())
        .execute(&fixture.f.db.pool().await)
        .await
        .unwrap();
        let mut task = node(subject, fixture.workspace(), "task", 1);
        task["metadata"]["aq:project_id"] = json!(fixture.project());
        fixture.put(task.clone());
        fixture
            .graph
            .contexts
            .lock()
            .unwrap()
            .insert(subject, context(task, vec![]));
        let mut task = node(blocker, workspace, "task", 1);
        task["title"] = json!("Finish the prerequisite");
        task["metadata"]["aq:project_id"] = json!(other);
        fixture.put(task.clone());
        fixture
            .graph
            .contexts
            .lock()
            .unwrap()
            .insert(blocker, context(task, vec![]));
        Self {
            fixture,
            other,
            workspace,
            subject,
            blocker,
        }
    }

    fn add(&self, blocker: Uuid) -> Value {
        self.fixture.route_action(
            "task.dependency.add",
            (self.subject, "1"),
            json!({"blocker_id":blocker,"blocker_project_id":self.other}),
        )
    }

    async fn call(&self, method: Request<Body>) -> (StatusCode, Value) {
        let response = aq_server::build_admin_router(self.fixture.f.state.clone())
            .oneshot(method)
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn read(&self, project: Uuid, task: Uuid, suffix: &str) -> Value {
        let (status, body) = self
            .call(
                Request::get(format!(
                    "/api/human/projects/{project}/tasks/{task}{suffix}"
                ))
                .header("x-aq-dev-email", "owner@localhost")
                .body(Body::empty())
                .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["data"].clone()
    }

    async fn readiness(&self) -> Value {
        self.read(self.fixture.project(), self.subject, "/work")
            .await["readiness"]
            .clone()
    }

    async fn command_read(&self, name: &str, project: Uuid, task: Uuid) -> Value {
        let request = Request::post(format!("/api/v1/commands/{name}"))
            .header("x-aq-dev-email", "owner@localhost")
            .header("x-aq-request", "1")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"params":{"project_id":project,"task_id":task}}).to_string(),
            ))
            .unwrap();
        let (status, body) = self.call(request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["data"].clone()
    }

    fn blocker_state(&self, state: &str, deleted: bool) {
        let mut nodes = self.fixture.graph.nodes.lock().unwrap();
        let node = nodes.get_mut(&self.blocker).unwrap();
        node["task_state"] = json!(state);
        node["deleted"] = json!(deleted);
    }
}

fn context(node: Value, edges: Vec<Value>) -> Value {
    json!({"node":node,"nodes":[],"edges":edges,"pinned_revisions":[],
        "truncated":false,"omitted_relationships":{}})
}

#[tokio::test]
async fn cross_project_dependency_follows_live_blocker_and_lists_both_directions() {
    let t = Tasks::new().await;
    let project = t.fixture.project();
    assert_eq!(t.readiness().await["state"], "ready");
    // Same generic command request that the CLI sends for these flags.
    let request = Request::post("/api/v1/commands/task.dependency.add")
        .header("x-aq-dev-email", "owner@localhost")
        .header("x-aq-request", "1")
        .header("content-type", "application/json")
        .body(Body::from(json!({"operation_id":Uuid::new_v4(),"params":{"task_id":t.subject,"project_id":project,
            "expected_version":"1","blocker_id":t.blocker,"blocker_project_id":t.other}}).to_string()))
        .unwrap();
    let (status, body) = t.call(request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    let edge_id = body["data"]["affected_entities"][0]["id"].clone();
    let readiness = t.readiness().await;
    assert_eq!(readiness["state"], "waiting", "{readiness}");
    assert_eq!(
        readiness["blockers"],
        json!([{
            "id":t.blocker,"project_id":t.other,"project_label":"Blocker project",
            "title":"Finish the prerequisite","task_state":"active","satisfied":false,
            "edge_id":edge_id,"edge_version":"1"
        }])
    );
    assert_eq!(
        t.command_read("task.show", project, t.subject).await["blockers"],
        readiness["blockers"]
    );
    let reverse = t.command_read("task.show", t.other, t.blocker).await;
    assert_eq!(reverse["blocks"][0]["id"], json!(t.subject));
    assert_eq!(reverse["blocks"][0]["project_id"], json!(project));
    let graph = t.command_read("task.graph.show", project, t.subject).await;
    assert_eq!(graph["edges"][0]["id"], edge_id);
    assert_eq!(graph["edges"][0]["source"], json!(t.blocker));
    assert_eq!(graph["edges"][0]["target"], json!(t.subject));
    assert_eq!(graph["edges"][0]["project_id"], json!(t.other));
    assert_eq!(graph["edges"][0]["project_label"], "Blocker project");
    assert_eq!(graph["edges"][0]["title"], "Finish the prerequisite");
    assert_eq!(graph["edges"][0]["task_state"], "active");

    t.blocker_state("canceled", false);
    assert_eq!(t.readiness().await["state"], "waiting");
    t.blocker_state("completed", false);
    assert_eq!(t.readiness().await["state"], "ready");
    t.blocker_state("canceled", true);
    let deleted = t.readiness().await;
    assert_eq!(deleted["state"], "ready");
    assert_eq!(deleted["blockers"], json!([]));
    assert!(
        t.fixture.posts().is_empty(),
        "AQ must not copy or link Graph nodes"
    );
}

#[tokio::test]
async fn cross_project_dependency_remove_cycle_and_authority() {
    let t = Tasks::new().await;
    let pool = t.fixture.f.db.pool().await;
    let scoped =
        common::supervisor::supervisor_token(&t.fixture.f.state, &pool, Some(t.fixture.project()))
            .await;
    let (status, denied) = machine(
        &t.fixture,
        &scoped,
        "/api/v1/actions",
        Some(&t.add(t.blocker)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
    assert_eq!(denied["code"], "blocker_project_forbidden", "{denied}");
    let (status, missing) = t.fixture.act(&t.add(Uuid::new_v4())).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    assert_eq!(missing["code"], "blocker_not_found", "{missing}");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM cross_project_task_dependencies")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);

    let global = common::supervisor::supervisor_token(&t.fixture.f.state, &pool, None).await;
    let add = t.add(t.blocker);
    let (status, body) = machine(&t.fixture, &global, "/api/v1/actions", Some(&add)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert_eq!(t.readiness().await["state"], "waiting");

    // In B, a Graph edge from this task to the blocker completes the return
    // path through B -> A. A -> predecessor would close the mixed cycle.
    let predecessor = Uuid::new_v4();
    let local = node(predecessor, t.workspace, "task", 1);
    t.fixture.put(local.clone());
    t.fixture.graph.contexts.lock().unwrap().insert(
        predecessor,
        context(
            local,
            vec![edge(Uuid::new_v4(), t.workspace, predecessor, t.blocker)],
        ),
    );
    let reverse = action(
        "task.dependency.add",
        Subject::Task(predecessor, "1"),
        json!({"operation_id":Uuid::new_v4(),"expected_version":"1","project_id":t.other,
            "blocker_id":t.subject,"blocker_project_id":t.fixture.project()}),
    );
    let (_, cycle) = t.fixture.act(&reverse).await;
    assert_eq!(cycle["data"]["disposition"], "rejected", "{cycle}");
    assert_eq!(cycle["data"]["reason"], "dependency_cycle", "{cycle}");

    let removal = t.fixture.route_action(
        "task.dependency.remove",
        (t.subject, "1"),
        json!({"edge_id":add["operation_id"],"edge_version":"1"}),
    );
    let (status, body) = t.fixture.act(&removal).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert_eq!(t.readiness().await["state"], "ready");
    assert!(t.fixture.posts().is_empty());
}

#[tokio::test]
async fn cross_project_cycle_check_includes_unresolved_local_writes() {
    let t = Tasks::new().await;
    let (_, added) = t.fixture.act(&t.add(t.blocker)).await;
    assert_eq!(added["data"]["disposition"], "confirmed", "{added}");

    let predecessor = Uuid::new_v4();
    let local = node(predecessor, t.workspace, "task", 1);
    t.fixture.put(local.clone());
    t.fixture
        .graph
        .contexts
        .lock()
        .unwrap()
        .insert(predecessor, context(local, vec![]));
    let add_in_other = |subject, blocker, project| {
        action(
            "task.dependency.add",
            Subject::Task(subject, "1"),
            json!({"operation_id":Uuid::new_v4(),"expected_version":"1","project_id":t.other,
                "blocker_id":blocker,"blocker_project_id":project}),
        )
    };
    // Graph gives no receipt. The local edge could still appear on replay.
    t.fixture.reply(
        503,
        json!({"error":{"code":"unavailable","message":"unavailable"}}),
    );
    let (_, local) = t
        .fixture
        .act(&add_in_other(t.blocker, predecessor, t.other))
        .await;
    assert_eq!(local["data"]["disposition"], "unknown", "{local}");
    assert_eq!(t.fixture.posts().len(), 1);

    let (_, cycle) = t
        .fixture
        .act(&add_in_other(predecessor, t.subject, t.fixture.project()))
        .await;
    assert_eq!(cycle["data"]["disposition"], "rejected", "{cycle}");
    assert_eq!(cycle["data"]["reason"], "dependency_cycle", "{cycle}");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM cross_project_task_dependencies")
        .fetch_one(&t.fixture.f.db.pool().await)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}
