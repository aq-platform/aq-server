//! The owner bridge (`/v1/supervisor/owner`) on the machine listener: a
//! supervisor bearer with the `owner` scope reaches the live owner app as the
//! owner who approved the supervisor, and nothing else does.
use super::Fixture;
use crate::dashboard_task_knowledge::{Graph, Subject, action, change_set, graph_runtime, node};
use aq_server::{config::AuthConfig, identity::verifier_from_config, project_bindings::domain};
use aq_supervisor_control::{owner::DELEGATED_OWNER, read::ReadOwner};
use axum::{
    Extension, Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, Uri},
    routing::any,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const PREFIX: &str = "/v1/supervisor/owner";

struct Owner {
    f: Fixture,
    token: String,
    machine: Router,
    owner: Router,
    project: Uuid,
    /// A second bound project.
    other: Uuid,
    workspace: Uuid,
    graph: Graph,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}
impl Drop for Owner {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// A global supervisor with a running session and a credential, over a state
/// with a bound project on a fake Graph. A request without the dev header is
/// not the owner, so only the bridge can make a headerless request the owner's.
async fn owner() -> Owner {
    build(false).await
}

/// [`owner`], but the supervisor is the project supervisor of `project`.
async fn project_owner() -> Owner {
    build(true).await
}

async fn build(scoped: bool) -> Owner {
    let mut f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    let (project, workspace) = (Uuid::new_v4(), Uuid::new_v4());
    bind(&f, project, workspace).await;
    if scoped {
        f.scope_to(project).await;
    }
    f.send().await;
    let token = f.token().await;
    f.state.identity = verifier_from_config(
        &AuthConfig::Dev {
            dev_email: "nobody@localhost".into(),
        },
        reqwest::Client::new(),
    );
    let (graph, server, dir) = graph_runtime(&mut f.state).await;
    let other = Uuid::new_v4();
    bind(&f, other, Uuid::new_v4()).await;
    // Wired, so the owner routes can tell a supervisor (`supervisor.escalate`).
    let clock = f.state.clock.clone();
    f.state.internal_work =
        aq_server::InternalWork::new(f.pool.clone(), clock, None, None).unwrap();
    let owner = aq_server::build_admin_router(f.state.clone());
    let machine = aq_server::build_worker_router_with_owner_app(f.state.clone(), owner.clone());
    Owner {
        f,
        token,
        machine,
        owner,
        project,
        other,
        workspace,
        graph,
        server,
        _dir: dir,
    }
}

/// A project bound to `workspace` on the configured Graph adapter.
async fn bind(f: &Fixture, project: Uuid, workspace: Uuid) {
    let repository = Uuid::new_v4();
    let binding: domain::ProjectBinding = serde_json::from_value(json!({"schema_version":1,
        "project_id":project,"name":"Owner bridge","enabled":true,"repository_id":repository,
        "repository_binding_generation":1,"repository_adapter_reference":"aq.git.configured",
        "graph_adapter_reference":"aq.graph.configured","graph_workspace_id":workspace,
        "allowed_node_ids":[],"allowed_worker_groups":[],"allowed_environments":["confined-worktree"],
        "policy":{"identity":"policy","revision":"1","digest":"b".repeat(64)},"context":[],
        "ceilings":{"permissions":[],"context_bytes":8192,"wall_time_ms":60000,"memory_bytes":268435456,
        "cpu_millis":60000,"process_limit":8,"cost_limit_microunits":null,"currency":null,
        "require_hard_cost_enforcement":false}}))
    .unwrap();
    let observed = domain::BindingObservation {
        repository_id: repository,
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
        .bind(project)
        .bind(json!(binding))
        .bind(json!(observed))
        .execute(&f.pool)
        .await
        .unwrap();
}

enum As<'a> {
    Supervisor(&'a str),
    /// The dev-mode owner browser, with or without the CSRF header.
    Owner {
        csrf: bool,
    },
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    who: As<'_>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    request = match who {
        As::Supervisor(token) => request.header("authorization", format!("Bearer {token}")),
        As::Owner { csrf } => {
            let request = request.header("x-aq-dev-email", "owner@localhost");
            if csrf {
                request.header("x-aq-request", "1")
            } else {
                request
            }
        }
    };
    let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
    let response = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

impl Owner {
    async fn supervisor(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let path = format!("{PREFIX}{path}");
        call(
            &self.machine,
            method,
            &path,
            As::Supervisor(&self.token),
            body,
        )
        .await
    }
    /// A draft task at version 3, and Graph's answer to activating it.
    fn draft(&self) -> (Uuid, Value) {
        let id = Uuid::new_v4();
        let mut draft = node(id, self.workspace, "task", 3);
        draft["task_state"] = json!("draft");
        self.graph.nodes.lock().unwrap().insert(id, draft.clone());
        let mut active = draft;
        active["version"] = json!(4);
        active["task_state"] = json!("active");
        *self.graph.reply.lock().unwrap() = Some((200, change_set(vec![active])));
        let payload =
            json!({"operation_id":Uuid::new_v4(),"project_id":self.project,"expected_version":"3"});
        (id, action("task.activate", Subject::Task(id, "3"), payload))
    }
}

fn owner_path(name: &str) -> &'static str {
    aq_server::commands::registry()
        .get(name)
        .and_then(|c| c.owner.as_ref())
        .unwrap_or_else(|| panic!("{name} has an owner route"))
        .path
}

#[tokio::test]
async fn supervisor_activates_a_draft_through_the_owner_mount() {
    let o = owner().await;
    let (id, activate) = o.draft();
    let (status, out) = o
        .supervisor("POST", "/api/v1/actions", Some(activate))
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["disposition"], "confirmed", "{out}");
    // Re-read as the owner on the admin listener.
    let path = format!("/api/human/projects/{}/tasks/{id}", o.project);
    let (status, task) = call(&o.owner, "GET", &path, As::Owner { csrf: false }, None).await;
    assert_eq!(status, StatusCode::OK, "{task}");
    assert_eq!(task["data"]["task_state"], "active", "{task}");
}

#[tokio::test]
async fn supervisor_reads_swarm_and_supervisor_list_through_the_owner_mount() {
    let o = owner().await;
    for name in ["dashboard.swarm", "worker.list", "supervisor.list"] {
        let path = owner_path(name);
        let (status, out) = o.supervisor("GET", path, None).await;
        assert_eq!(status, StatusCode::OK, "{name} {path}: {out}");
        // Without the bridge the same headerless request is not the owner.
        let (status, _) = call(&o.owner, "GET", path, As::Supervisor(&o.token), None).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{name} on the admin listener"
        );
    }
}

#[tokio::test]
async fn owner_mount_refuses_without_bearer_even_with_dev_owner_header() {
    let o = owner().await;
    let path = format!("{PREFIX}{}", owner_path("supervisor.list"));
    let (status, out) = call(&o.machine, "GET", &path, As::Owner { csrf: true }, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{out}");
    let (_, activate) = o.draft();
    let (status, _) = call(
        &o.machine,
        "POST",
        &format!("{PREFIX}/api/v1/actions"),
        As::Owner { csrf: true },
        Some(activate),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(o.graph.posts.lock().unwrap().is_empty(), "nothing written");
}

#[tokio::test]
async fn owner_mount_refuses_expired_and_revoked_credentials() {
    let o = owner().await;
    let path = owner_path("supervisor.list");
    assert_eq!(o.supervisor("GET", path, None).await.0, StatusCode::OK);
    // Expiry: the credential was issued at 999000 for 60000 ms.
    o.f.skew.store(60_000, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        o.supervisor("GET", path, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    o.f.skew.store(0, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(o.supervisor("GET", path, None).await.0, StatusCode::OK);
    sqlx::query(
        "UPDATE supervisor_session_credentials SET revoked_at_ms=999500 WHERE conversation_id=$1",
    )
    .bind(o.f.conversation)
    .execute(&o.f.pool)
    .await
    .unwrap();
    assert_eq!(
        o.supervisor("GET", path, None).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn admin_listener_still_requires_csrf() {
    let o = owner().await;
    let (_, activate) = o.draft();
    let post = |csrf| {
        call(
            &o.owner,
            "POST",
            "/api/v1/actions",
            As::Owner { csrf },
            Some(activate.clone()),
        )
    };
    let (status, out) = post(false).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(out["code"], "forbidden", "{out}");
    assert!(o.graph.posts.lock().unwrap().is_empty(), "nothing written");
    // The header was all that was missing.
    let (status, out) = post(true).await;
    assert_eq!(status, StatusCode::OK, "{out}");
}

#[tokio::test]
async fn owner_mount_does_not_forward_the_bearer() {
    let o = owner().await;
    let echo = Router::new().route(
        "/{*rest}",
        any(
            |uri: Uri, headers: HeaderMap, Extension(owner): Extension<ReadOwner>| async move {
                let has = |name: &str| headers.contains_key(name);
                axum::Json(json!({
                    "uri": uri.to_string(),
                    "authorization": has("authorization"),
                    "cookie": has("cookie"),
                    "dev": has("x-aq-dev-email"),
                    "csrf": headers.get("x-aq-request").and_then(|v| v.to_str().ok()),
                    "owner": owner.email,
                    "delegated": DELEGATED_OWNER.try_with(|o| o.id).ok(),
                }))
            },
        ),
    );
    let machine = aq_server::build_worker_router_with_owner_app(o.f.state.clone(), echo);
    let response = machine
        .oneshot(
            Request::post(format!("{PREFIX}/api/v1/echo?x=1&y=2"))
                .header("authorization", format!("Bearer {}", o.token))
                .header("cookie", "session=browser")
                .header("x-aq-dev-email", "someone@localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let seen: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        seen,
        json!({"uri": "/api/v1/echo?x=1&y=2", "authorization": false, "cookie": false,
            "dev": false, "csrf": "1", "owner": "owner@localhost", "delegated": o.f.user.id})
    );
}

#[test]
fn owner_prefix_matches_the_bridge() {
    assert_eq!(
        aq_command_registry::OWNER_PREFIX,
        aq_supervisor_control::owner::PREFIX
    );
    assert_eq!(PREFIX, aq_supervisor_control::owner::PREFIX);
}

impl Owner {
    /// `POST /api/v1/commands/{name}` on the machine listener as the supervisor.
    async fn command(&self, name: &str, request: Value) -> (StatusCode, Value) {
        let path = format!("/api/v1/commands/{name}");
        let who = As::Supervisor(&self.token);
        call(&self.machine, "POST", &path, who, Some(request)).await
    }
}

#[tokio::test]
async fn supervisor_invokes_owner_commands_through_the_command_endpoint() {
    let o = owner().await;
    let (id, a) = o.draft();
    let request = json!({"operation_id":a["operation_id"],"subject":a["subject"],
        "expected_versions":a["expected_versions"],"params":a["payload"]});
    let (status, out) = o.command("task.activate", request).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["disposition"], "confirmed", "{out}");
    assert_eq!(o.graph.nodes.lock().unwrap()[&id]["task_state"], "active");
    let who = As::Supervisor(&o.token);
    let (status, listed) = call(&o.machine, "GET", "/api/v1/commands", who, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let names: Vec<&str> = listed["commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    for name in [
        "task.delete",
        "message.send",
        "playbook.catalog.definitions",
    ] {
        assert!(names.contains(&name), "{name}: {names:?}");
    }
}

#[tokio::test]
async fn task_list_limit_survives_the_bridge() {
    let o = owner().await;
    for version in 1..=3 {
        let task = node(Uuid::new_v4(), o.workspace, "task", version);
        let id = task["id"].as_str().unwrap().parse().unwrap();
        o.graph.nodes.lock().unwrap().insert(id, task);
    }
    let params = json!({"project_id":o.project,"limit":2});
    let (status, out) = o.command("task.list", json!({"params":params})).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["items"].as_array().unwrap().len(), 2, "{out}");
    assert!(out["data"]["next_cursor"].is_string(), "{out}");
}

impl Owner {
    /// The supervisor's own (not bridged) routes on the machine listener.
    async fn direct(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        call(
            &self.machine,
            method,
            path,
            As::Supervisor(&self.token),
            body,
        )
        .await
    }
    /// A `task.create` in the fixture project, and Graph's answer to it.
    fn create(&self) -> Value {
        let id = Uuid::new_v4();
        let created = change_set(vec![node(id, self.workspace, "task", 1)]);
        *self.graph.reply.lock().unwrap() = Some((200, created));
        let payload = json!({"operation_id":id,"expected_project_revision":"1","title":"Single",
            "body":"","acceptance_criteria":"","labels":[],"task_state":"active"});
        action("task.create", Subject::Project(self.project, "1"), payload)
    }
}

#[tokio::test]
async fn project_supervisor_cannot_create_a_task_in_another_project() {
    let mut o = project_owner().await;
    let (status, out) = o.direct("POST", "/api/v1/actions", Some(o.create())).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    // Another project is refused as invalid, as without full access.
    o.project = o.other;
    let (status, out) = o.direct("POST", "/api/v1/actions", Some(o.create())).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
}

#[tokio::test]
async fn project_supervisor_operation_show_has_no_owner_fallback() {
    let o = project_owner().await;
    let (_, a) = o.draft();
    let request = json!({"operation_id":a["operation_id"],"subject":a["subject"],
        "expected_versions":a["expected_versions"],"params":a["payload"]});
    let (status, sent) = o.command("task.activate", request).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    let path = format!("/api/v1/operations/{}", a["operation_id"].as_str().unwrap());
    let (status, shown) = o.direct("GET", &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{shown}");
}

#[tokio::test]
async fn operation_show_finds_an_operation_sent_through_the_owner_mount() {
    let o = owner().await;
    let (_, a) = o.draft();
    let request = json!({"operation_id":a["operation_id"],"subject":a["subject"],
        "expected_versions":a["expected_versions"],"params":a["payload"]});
    let (status, sent) = o.command("task.activate", request).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    let path = format!("/api/v1/operations/{}", a["operation_id"].as_str().unwrap());
    let (status, shown) = o.direct("GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["data"], sent["data"]);
}

#[tokio::test]
async fn operation_show_still_finds_the_supervisors_own_task_create() {
    let o = owner().await;
    let create = o.create();
    let (status, sent) = o
        .direct("POST", "/api/v1/actions", Some(create.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    let path = format!(
        "/api/v1/operations/{}",
        create["operation_id"].as_str().unwrap()
    );
    let (status, shown) = o.direct("GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["data"], sent["data"]);
}

const REFUSAL: &str = "Project supervisor can act only on its own project";

#[tokio::test]
async fn task_create_persists_story_points_and_task_show_returns_them() {
    let o = owner().await;
    let mut create = o.create();
    create["payload"]["story_points"] = json!(5);
    let id = create["operation_id"].as_str().unwrap();
    let (status, sent) = o
        .direct("POST", "/api/v1/actions", Some(create.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    assert_eq!(sent["data"]["disposition"], "confirmed", "{sent}");
    assert_eq!(
        o.graph.posts.lock().unwrap()[0]["operations"][0]["metadata"]["aq:story_points"],
        5
    );
    let (status, shown) = o
        .command(
            "task.show",
            json!({"params":{"project_id":o.project,"task_id":id}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["data"]["story_points"], 5, "{shown}");
}

#[tokio::test]
async fn task_graph_create_persists_story_points_per_node() {
    let o = owner().await;
    let ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    *o.graph.reply.lock().unwrap() = Some((
        200,
        change_set(
            ids.iter()
                .map(|id| node(*id, o.workspace, "task", 1))
                .collect(),
        ),
    ));
    let create = action(
        "task.graph.create",
        Subject::Project(o.project, "1"),
        json!({
            "operation_id":Uuid::new_v4(),"project_id":o.project,"expected_version":"1",
            "tasks":[
                {"id":ids[0],"title":"First","story_points":5},
                {"id":ids[1],"title":"Second","story_points":2},
                {"id":ids[2],"title":"Unestimated"}
            ]
        }),
    );
    let (status, sent) = o.direct("POST", "/api/v1/actions", Some(create)).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    assert_eq!(sent["data"]["disposition"], "confirmed", "{sent}");
    for (id, expected) in ids.into_iter().zip([json!(5), json!(2), Value::Null]) {
        assert_eq!(
            o.graph.nodes.lock().unwrap()[&id]["metadata"]["aq:story_points"],
            expected
        );
        let (status, shown) = o
            .command(
                "task.show",
                json!({"params":{"project_id":o.project,"task_id":id}}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{shown}");
        assert_eq!(shown["data"]["story_points"], expected, "{shown}");
    }
}

#[tokio::test]
async fn project_supervisor_activates_and_comments_in_its_own_project() {
    let o = project_owner().await;
    let (id, a) = o.draft();
    let request = json!({"operation_id":a["operation_id"],"subject":a["subject"],
        "expected_versions":a["expected_versions"],"params":a["payload"]});
    let (status, out) = o.command("task.activate", request).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(o.graph.nodes.lock().unwrap()[&id]["task_state"], "active");
    // A supervisor's comment is a status note unless it says it is input.
    for (flag, input) in [(None, false), (Some(true), true)] {
        let op = Uuid::new_v4();
        let mut params =
            json!({"task_id":id,"project_id":o.project,"operation_id":op,"body":"Own"});
        if let Some(flag) = flag {
            params["input"] = json!(flag);
        }
        let (status, out) = o
            .command(
                "task.comment.add",
                json!({"operation_id":op,"params":params}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{out}");
        let stored: bool =
            sqlx::query_scalar("SELECT input FROM task_comments WHERE comment_id=$1")
                .bind(op)
                .fetch_one(&o.f.pool)
                .await
                .unwrap();
        assert_eq!(stored, input);
    }
    let params = json!({"project_id":o.project});
    let (status, out) = o.command("task.list", json!({"params":params})).await;
    assert_eq!(status, StatusCode::OK, "{out}");
}

#[tokio::test]
async fn project_supervisor_can_submit_the_retry_form_from_a_budget_notification() {
    let o = project_owner().await;
    let (task, _) = o.draft();
    let operation = Uuid::new_v4();
    let (status, out) = o
        .command(
            "task.retry",
            json!({
                "operation_id":operation, "reason":"The reported prerequisite has been resolved.",
                "params":{"project_id":o.project,"task_id":task,"expected_version":"3"}
            }),
        )
        .await;
    // The registered action examined this exact task. It has never had an attempt.
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["disposition"], "rejected", "{out}");
    assert_eq!(out["data"]["operation_id"], operation.to_string());
    assert_eq!(
        out["data"]["subject_refs"],
        json!([{"type":"task","id":task,"revision":"3"}])
    );
}

#[cfg(feature = "project_environments")]
#[tokio::test]
async fn project_supervisor_sets_postgres_on_an_existing_task() {
    let o = project_owner().await;
    let (task, _) = o.draft();
    let mut updated = o.graph.nodes.lock().unwrap()[&task].clone();
    updated["version"] = json!(4);
    updated["metadata"]["aq:needs"] = json!(["postgres"]);
    *o.graph.reply.lock().unwrap() = Some((200, change_set(vec![updated])));
    let request = json!({"operation_id":Uuid::new_v4(),"params":{
        "project_id":o.project,"task_id":task,"expected_version":"3",
        "needs":[{"service":"postgres"}]
    }});
    let mut other = request.clone();
    other["params"]["project_id"] = json!(o.other);
    let (status, out) = o.command("task.needs.set", other).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    let (status, out) = o.command("task.needs.set", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["disposition"], "confirmed", "{out}");
    let (status, replay) = o.command("task.needs.set", request).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["data"], out["data"]);
    let posts = o.graph.posts.lock().unwrap();
    assert_eq!(posts.len(), 1);
    assert_eq!(
        posts[0]["operations"][0]["patch"]["metadata"]["aq:needs"],
        json!(["postgres"])
    );
}

#[tokio::test]
async fn project_supervisor_is_refused_outside_its_project() {
    let o = project_owner().await;
    let (_, mut a) = o.draft();
    a["payload"]["project_id"] = json!(o.other);
    let activate = json!({"operation_id":a["operation_id"],"subject":a["subject"],
        "expected_versions":a["expected_versions"],"params":a["payload"]});
    let list = json!({"params":{"project_id":o.other}});
    for (name, request) in [
        ("task.activate", activate),
        ("task.list", list),
        ("dashboard.swarm", json!({})),
        // Inventory remains refused even for our own project: build evidence
        // is attached to authorized attempts through attempt.show/task.work.
        ("worker.list", json!({})),
        ("playbook.source.list", json!({})),
    ] {
        let (status, out) = o.command(name, request).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {out}");
        assert_eq!(out["message"], REFUSAL, "{name}: {out}");
    }
    // Supplying our own project to the inventory route cannot widen access.
    let path = format!("/api/workers?project_id={}", o.project);
    let (status, out) = o.supervisor("GET", &path, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(out["message"], REFUSAL, "{out}");
    assert!(o.graph.posts.lock().unwrap().is_empty(), "nothing written");
}

#[tokio::test]
async fn project_supervisor_escalates_to_the_global_supervisor_for_its_own_project_only() {
    let o = project_owner().await;
    let who = As::Supervisor(&o.token);
    let (_, listed) = call(&o.machine, "GET", "/api/v1/commands", who, None).await;
    let listed = listed["commands"].as_array().unwrap();
    let escalate = listed.iter().find(|c| c["name"] == "supervisor.escalate");
    let summary = escalate.unwrap()["summary"].as_str().unwrap();
    assert!(summary.starts_with("Escalate a decision"), "{summary}");
    let task = Uuid::new_v4();
    let decision = "Add PostgreSQL to the sandbox image? Thirteen tasks fail without it.";
    let params = json!({"project_id":o.project,"task_id":task,"decision_needed":decision});
    let (status, out) = o
        .command("supervisor.escalate", json!({"params":params}))
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["disposition"], "confirmed", "{out}");
    let message: Uuid = out["message_id"].as_str().unwrap().parse().unwrap();
    let (thread, body): (Uuid, String) =
        sqlx::query_as("SELECT thread_id,body FROM mailbox_messages WHERE message_id=$1")
            .bind(message)
            .fetch_one(&o.f.pool)
            .await
            .unwrap();
    // Long-running supervisors: the escalation is mail in the global
    // supervisor's inbox, not a line the owner reads in its conversation.

    let column = "inbox_id";

    let global: Uuid = sqlx::query_scalar(&format!(
        "SELECT {column} FROM supervisor_conversation_ids WHERE project_id IS NULL"
    ))
    .fetch_one(&o.f.pool)
    .await
    .unwrap();
    assert_eq!(thread, global, "the global supervisor's mailbox");
    for want in [o.project.to_string(), task.to_string(), decision.into()] {
        assert!(body.contains(&want), "{want} in {body}");
    }
    // Another project's id is refused, and nothing more is posted.
    let count = "SELECT count(*) FROM mailbox_messages WHERE thread_id=$1";
    let posted = async || -> i64 {
        let query = sqlx::query_scalar(count).bind(global);
        query.fetch_one(&o.f.pool).await.unwrap()
    };
    let before = posted().await;
    let params = json!({"project_id":o.other,"decision_needed":decision});
    let (status, out) = o
        .command("supervisor.escalate", json!({"params":params}))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(out["message"], REFUSAL, "{out}");
    assert_eq!(posted().await, before);
    // The project supervisor cannot read the global inbox it escalated to.

    {
        let global_conversation: Uuid = sqlx::query_scalar(
            "SELECT conversation_id FROM supervisor_conversation_ids WHERE project_id IS NULL",
        )
        .fetch_one(&o.f.pool)
        .await
        .unwrap();
        let list = json!({"recipient":{"kind":"global_supervisor","conversation_id":global_conversation},"after":"0","limit":10});
        let who = As::Supervisor(&o.token);
        let (status, _) = call(&o.machine, "POST", "/v1/supervisor/inbox", who, Some(list)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn project_supervisor_action_body_bounds() {
    let o = project_owner().await;
    let path = format!("{PREFIX}/api/v1/actions");
    for (body, expected) in [
        ("{not json".to_string(), StatusCode::BAD_REQUEST),
        (" ".repeat(70_000), StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let request = Request::post(&path)
            .header("authorization", format!("Bearer {}", o.token))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = o.machine.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected);
    }
}

#[tokio::test]
async fn project_supervisor_is_refused_when_its_workspace_is_shared() {
    let o = project_owner().await;
    let path = format!("/api/human/projects/{}/tasks", o.project);
    assert_eq!(o.supervisor("GET", &path, None).await.0, StatusCode::OK);
    let shared = Uuid::new_v4();
    bind(&o.f, shared, o.workspace).await;
    let (status, out) = o.supervisor("GET", &path, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(out["message"], REFUSAL, "{out}");
}

/// `repo_sync` asks `project.show` for the repository id; a shared Graph workspace must not
/// hide the project's own binding, and the project's repository is then fetchable.
#[tokio::test]
async fn project_supervisor_shows_its_own_binding_when_its_workspace_is_shared() {
    let o = project_owner().await;
    bind(&o.f, Uuid::new_v4(), o.workspace).await;
    let tasks = format!("/api/human/projects/{}/tasks", o.project);
    assert_eq!(
        o.supervisor("GET", &tasks, None).await.0,
        StatusCode::FORBIDDEN
    );
    let (status, shown) = o
        .command("project.show", json!({"params":{"project_id":o.project}}))
        .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let repository = shown["binding"]["repository_id"].as_str().unwrap();
    assert!(Uuid::parse_str(repository).is_ok(), "{shown}");
    // Another project's binding stays out of reach.
    let params = json!({"project_id":o.other});
    let (status, out) = o.command("project.show", json!({"params":params})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
}

#[tokio::test]
async fn project_supervisor_cannot_replace_its_binding() {
    let o = project_owner().await;
    let path = format!("/api/projects/{}", o.project);
    let (status, shown) = o.supervisor("GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let mut binding = shown["binding"].clone();
    binding["graph_workspace_id"] = json!(Uuid::new_v4());
    let put = json!({"operation_id":Uuid::new_v4(),"expected_revision":1,"binding":binding});
    let (status, out) = o.supervisor("POST", &path, Some(put)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(out["message"], REFUSAL, "{out}");
    let (_, after) = o.supervisor("GET", &path, None).await;
    assert_eq!(after, shown, "binding unchanged");
}

#[tokio::test]
async fn project_supervisor_cannot_send_playbook_actions() {
    let o = project_owner().await;
    let payload = json!({"operation_id":Uuid::new_v4(),"project_id":o.project});
    let start = action(
        "playbook.run.start",
        Subject::Project(o.project, "1"),
        payload,
    );
    let (status, out) = o.supervisor("POST", "/api/v1/actions", Some(start)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(out["message"], REFUSAL, "{out}");
}

/// Read-only code access (`/v1/supervisor/git`): aq-git's git socket is a fake served by
/// `git http-backend` that holds both bound projects' repositories, and its operation
/// socket a fake that syncs each one's `main` from a remote ([`freshness::FakeAqGit`]).
mod git {
    use super::*;
    use aq_delivery::git_grant::fake::{FakeGitHttp, git};

    mod freshness;

    struct Git {
        aq_git: freshness::FakeAqGit,
        o: Owner,
        fake: FakeGitHttp,
        /// The repositories bound to `o.project` and `o.other`.
        mine: Uuid,
        other: Uuid,
        _dir: tempfile::TempDir,
    }

    async fn repository(o: &Owner, project: Uuid) -> Uuid {
        let id: String = sqlx::query_scalar(
            "SELECT binding->>'repository_id' FROM project_execution_bindings WHERE project_id=$1",
        )
        .bind(project)
        .fetch_one(&o.f.pool)
        .await
        .unwrap();
        id.parse().unwrap()
    }

    /// `o`'s machine listener with the server serving git through the fake.
    async fn serve(mut o: Owner) -> Git {
        let dir = tempfile::tempdir().unwrap();
        let (mine, other) = (
            repository(&o, o.project).await,
            repository(&o, o.other).await,
        );
        let fake = FakeGitHttp::start(dir.path(), mine, "refs/heads/main").await;
        let bare = dir
            .path()
            .join("git-http-repositories")
            .join(other.to_string());
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare", "-q"]);
        let tree = git(&bare, &["mktree"]);
        let head = git(&bare, &["commit-tree", &tree, "-m", "other"]);
        git(&bare, &["update-ref", "refs/heads/main", &head]);
        let stores = [(mine, fake.repository.clone()), (other, bare)];
        let aq_git = freshness::FakeAqGit::start(dir.path(), &stores, o.f.skew.clone());
        let mut config = (*o.f.state.config).clone();
        config.delivery = Some(aq_delivery::github::DeliveryConfig {
            git_http_socket: Some(fake.socket.clone()),
            ..Default::default()
        });
        o.f.state.config = std::sync::Arc::new(config);
        let retention = aq_server::source_retention::SourceRetentionConfig {
            keep_per_task: 2,
            max_age: 30 * 86400,
            git_socket: aq_git.socket.clone(),
            git_root: dir.path().join("git"),
            staging_root: dir.path().join("stage"),
            bulk_concurrency: 1,
            incomplete_ttl_secs: 60,
            git_deadline_ms: 30_000,
        };
        let retention = aq_server::source_retention::Runtime::new(retention).unwrap();
        o.f.state.source_retention = Some(std::sync::Arc::new(retention));
        o.machine =
            aq_server::build_worker_router_with_owner_app(o.f.state.clone(), o.owner.clone());
        Git {
            aq_git,
            o,
            fake,
            mine,
            other,
            _dir: dir,
        }
    }

    fn refs(repository: impl std::fmt::Display) -> String {
        format!("/v1/supervisor/git/{repository}/info/refs?service=git-upload-pack")
    }

    impl Git {
        async fn get(&self, path: &str) -> StatusCode {
            let who = As::Supervisor(&self.o.token);
            call(&self.o.machine, "GET", path, who, None).await.0
        }
    }

    #[tokio::test]
    async fn global_supervisor_fetches_any_bound_repository() {
        let g = serve(owner().await).await;
        assert_eq!(g.get(&refs(g.mine)).await, StatusCode::OK);
        assert_eq!(g.get(&refs(g.other)).await, StatusCode::OK);
        // An uppercase id names the same repository.
        let upper = g.other.to_string().to_uppercase();
        assert_eq!(g.get(&refs(upper)).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn project_supervisor_fetches_only_its_repository() {
        let g = serve(project_owner().await).await;
        assert_eq!(g.get(&refs(g.mine)).await, StatusCode::OK);
        let path = refs(g.other);
        let who = As::Supervisor(&g.o.token);
        let (status, out) = call(&g.o.machine, "GET", &path, who, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
        let why = "Supervisor can read only its projects' repositories";
        assert_eq!(out["message"], why, "{out}");
    }

    #[tokio::test]
    async fn supervisor_git_refuses_unbound_repositories_and_pushes() {
        let g = serve(owner().await).await;
        let before = git(&g.fake.repository, &["for-each-ref"]);
        assert_eq!(g.get(&refs(Uuid::new_v4())).await, StatusCode::FORBIDDEN);
        assert_eq!(g.get(&refs("not-a-uuid")).await, StatusCode::FORBIDDEN);
        let seen = g.fake.seen.lock().unwrap().len();
        let receive = format!("/v1/supervisor/git/{}/git-receive-pack", g.mine);
        let advertise = format!(
            "/v1/supervisor/git/{}/info/refs?service=git-receive-pack",
            g.mine
        );
        for (method, path) in [("POST", &receive), ("GET", &advertise)] {
            let who = As::Supervisor(&g.o.token);
            let (status, out) = call(&g.o.machine, method, path, who, None).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {out}");
            assert_eq!(out["message"], "Supervisors can only fetch", "{out}");
        }
        // Nothing reached aq-git, and its refs are unchanged.
        assert_eq!(g.fake.seen.lock().unwrap().len(), seen);
        assert_eq!(git(&g.fake.repository, &["for-each-ref"]), before);
    }

    #[tokio::test]
    async fn supervisor_git_requires_a_live_credential() {
        let g = serve(owner().await).await;
        let path = refs(g.mine);
        let who = As::Owner { csrf: true };
        let (status, out) = call(&g.o.machine, "GET", &path, who, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{out}");
        assert_eq!(g.get(&path).await, StatusCode::OK);
        sqlx::query(
            "UPDATE supervisor_session_credentials SET revoked_at_ms=999500 WHERE conversation_id=$1",
        )
        .bind(g.o.f.conversation)
        .execute(&g.o.f.pool)
        .await
        .unwrap();
        assert_eq!(g.get(&path).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn supervisor_git_refreshes_shallow_tips_over_smart_http() {
        let g = serve(project_owner().await).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let machine = g.o.machine.clone();
        let server = tokio::spawn(async move { axum::serve(listener, machine).await });
        let remote = format!("http://{address}/v1/supervisor/git/{}", g.mine);
        let auth = format!("http.extraHeader=Authorization: Bearer {}", g.o.token);
        let repository = g.fake.repository.clone();
        let base = g.fake.base.clone();
        // `main` moves on the remote; each fetch syncs it into aq-git's store.
        let origin = g.aq_git.remotes[&g.mine].to_str().unwrap().to_owned();

        tokio::task::spawn_blocking(move || {
            let checkout = tempfile::tempdir().unwrap();
            let checkout = checkout.path();
            git(checkout, &["init", "--bare", "--template="]);
            let tree = git(&repository, &["mktree"]);
            let advance = |parent| {
                let head = git(
                    &repository,
                    &["commit-tree", &tree, "-p", parent, "-m", "new tip"],
                );
                git(
                    &repository,
                    &["push", "-q", &origin, &format!("{head}:refs/heads/main")],
                );
                head
            };
            let task_ref = format!("refs/heads/aq/{}", Uuid::new_v4());
            let local_task_ref = task_ref.replacen("refs/heads/", "refs/remotes/origin/", 1);
            let main_ref = "refs/remotes/origin/main";
            let fetch = || {
                git(
                    checkout,
                    &[
                        "-c",
                        &auth,
                        "fetch",
                        "--quiet",
                        "--prune",
                        "--depth=1",
                        "--no-tags",
                        "--no-auto-maintenance",
                        "--",
                        &remote,
                        "+refs/heads/main:refs/remotes/origin/main",
                        "+refs/heads/aq/*:refs/remotes/origin/aq/*",
                    ],
                );
            };

            let first = advance(&base);
            git(&repository, &["update-ref", &task_ref, &first]);
            fetch();
            assert_eq!(
                git(checkout, &["rev-parse", "--is-shallow-repository"]),
                "true"
            );
            assert_eq!(git(checkout, &["rev-parse", main_ref]), first);
            assert_eq!(git(checkout, &["rev-parse", &local_task_ref]), first);
            assert_eq!(git(checkout, &["rev-list", "--count", main_ref]), "1");

            let next = advance(&first);
            git(&repository, &["update-ref", "-d", &task_ref]);
            fetch();
            assert_eq!(git(checkout, &["rev-parse", main_ref]), next);
            assert_eq!(git(checkout, &["rev-list", "--count", main_ref]), "1");
            assert!(git(checkout, &["for-each-ref", "refs/remotes/origin/aq"]).is_empty());
        })
        .await
        .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn supervisor_git_passes_gzip_fetch_bodies() {
        use std::io::Write as _;
        let g = serve(owner().await).await;
        let want = format!("want {}\n", g.fake.base);
        let request = format!("{:04x}{want}00000009done\n", want.len() + 4);
        let mut gzip = std::process::Command::new("gzip")
            .arg("-c")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        gzip.stdin
            .take()
            .unwrap()
            .write_all(request.as_bytes())
            .unwrap();
        let body = gzip.wait_with_output().unwrap().stdout;
        let path = format!("/v1/supervisor/git/{}/git-upload-pack", g.mine);
        let request = Request::post(path)
            .header("authorization", format!("Bearer {}", g.o.token))
            .header("content-type", "application/x-git-upload-pack-request")
            .header("content-encoding", "gzip")
            .body(Body::from(body))
            .unwrap();
        let response = g.o.machine.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        // git http-backend inflated the body and answered the want with a pack.
        let pack = response.into_body().collect().await.unwrap().to_bytes();
        assert!(pack.starts_with(b"0008NAK\n"), "{pack:?}");
        let seen = g.fake.seen.lock().unwrap();
        let header = |name: &str| seen[0][name].to_str().unwrap().to_owned();
        assert_eq!(header("content-encoding"), "gzip");
        assert_eq!(header("aq-repository"), g.mine.to_string());
        assert_eq!(header("aq-base"), aq_delivery::git_grant::READ_BASE);
        let task_ref = aq_delivery::git_grant::READ_TASK_REF;
        assert_eq!(header("aq-task-ref"), task_ref);
        assert_eq!(header("aq-max-push-bytes"), "1");
        assert!(!seen[0].contains_key("authorization"));
    }
}

#[tokio::test]
async fn project_supervisor_cannot_attest_or_publish_a_sibling_workspace() {
    let o = project_owner().await;
    let task = Uuid::new_v4();
    let report = Uuid::new_v4();
    let path = format!(
        "/api/projects/{}/tasks/{task}/results/{report}/workspace-delivery",
        o.project
    );
    let head = "a".repeat(40);
    for action in [
        json!({"kind":"integrated_checks","heads":{},"verdict":"passed","evidence":"checks"}),
        json!({"kind":"owner_acceptance","target_project_id":o.other,"head":head,"evidence":"self"}),
        json!({"kind":"external_delivery","target_project_id":o.other,"head":head,"evidence":"self"}),
        json!({"kind":"publish","target_project_id":o.other,"head":head}),
        json!({"kind":"verify_merge","target_project_id":o.other,"head":head,"pull_request":1}),
    ] {
        let command = json!({"operation_id":Uuid::new_v4(),"action":action});
        let (status, body) = o.supervisor("POST", &path, Some(command)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(
            body.to_string().contains("requires the human owner"),
            "{body}"
        );
    }
    let command = json!({"operation_id":Uuid::new_v4(),"action":{
        "kind":"publish","target_project_id":o.other,"head":head
    }});
    let human = || {
        call(
            &o.owner,
            "POST",
            &path,
            As::Owner { csrf: true },
            Some(command.clone()),
        )
    };
    assert_eq!(
        human().await.0,
        StatusCode::NOT_FOUND,
        "the human reaches report lookup"
    );
    sqlx::query("UPDATE users SET role='viewer' WHERE id=$1")
        .bind(o.f.user.id)
        .execute(&o.f.pool)
        .await
        .unwrap();
    assert_eq!(
        human().await.0,
        StatusCode::FORBIDDEN,
        "the same identity lost owner rights"
    );
    let actions: i64 = sqlx::query_scalar("SELECT count(*) FROM task_workspace_target_acceptance")
        .fetch_one(&o.f.pool)
        .await
        .unwrap();
    assert_eq!(actions, 0);
}

mod platform_diagnostics {
    use super::*;
    use aq_role_settings::supervisor::SupervisorLimits;
    use aq_server::platform_diagnostics::{LogLine, LogRing, bounded, collect, scrub};
    use chrono::{TimeZone, Utc};

    // Credential-shaped values are assembled here so no literal in the source
    // looks like one.
    fn provider_key() -> String {
        format!("{}{}", "sk-", "A1b2C3d4E5f6G7h8I9j0K1l2")
    }

    #[test]
    fn credentials_and_connection_strings_are_scrubbed_and_text_is_cut() {
        let (key, password) = (provider_key(), "hunter2-hunter2");
        let text = format!(
            "call with {key} failed; postgres://aq:{password}@db:5432/aq password={password} Bearer 9f8e7d6c5b4a3210"
        );
        let scrubbed = scrub(&text);
        for secret in [key.as_str(), password, "9f8e7d6c5b4a3210"] {
            assert!(!scrubbed.contains(secret), "{secret} in {scrubbed}");
        }
        assert!(scrubbed.contains("db:5432/aq"), "{scrubbed}");
        assert_eq!(bounded("abcdef", 6), "abcdef");
        assert_eq!(bounded("abcdefg", 6), "abcdef…");
        assert_eq!(bounded("ééééééé", 3), "ééé…");
    }

    #[test]
    fn the_ring_keeps_the_newest_lines_and_counts_levels() {
        let ring = LogRing::default();
        for n in 0..5 {
            ring.push(LogLine {
                at_ms: n,
                level: if n == 4 { "ERROR" } else { "WARN" },
                target: "fixture".into(),
                text: format!("line {n}"),
            });
        }
        let (lines, warnings, errors) = ring.recent(2);
        let texts: Vec<_> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!((texts, warnings, errors), (vec!["line 4", "line 3"], 4, 1));
    }

    /// Task b4c5d6e7: the delivery dispatcher's ticks, claims and failures
    /// reach `delivery_dispatch`, whatever their level; ticks are kept apart
    /// so passes do not push out claims; other targets keep the WARN floor.
    #[test]
    fn the_server_layer_keeps_the_dispatchers_ticks_claims_and_failures() {
        use aq_server::platform_diagnostics::{DISPATCH_TARGET, DISPATCH_TICK_TARGET, ring_layer};
        use tracing_subscriber::layer::SubscriberExt;
        let id = Uuid::new_v4();
        let subscriber = tracing_subscriber::registry().with(ring_layer());
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!(target: DISPATCH_TICK_TARGET, %id, "tick");
            tracing::info!(target: DISPATCH_TARGET, %id, "claim");
            tracing::warn!(target: DISPATCH_TARGET, %id, "failure");
            tracing::info!(%id, "other info");
            tracing::debug!(%id, "other debug");
        });
        let ring = LogRing::global();
        let mine = |lines: Vec<LogLine>| -> Vec<(String, String)> {
            let lines = lines
                .into_iter()
                .filter(|l| l.text.contains(&id.to_string()));
            lines.map(|l| (l.level.to_owned(), l.text)).collect()
        };
        let (ticks, lines) = ring.dispatch_recent(10_000);
        let text = |level: &str, message: &str| (level.to_owned(), format!("{message} id={id}"));
        assert_eq!(mine(ticks), [text("DEBUG", "tick")]);
        assert_eq!(
            mine(lines),
            [text("WARN", "failure"), text("INFO", "claim")]
        );
        // Only the failure is also a server warning.
        assert_eq!(mine(ring.recent(10_000).0), [text("WARN", "failure")]);
    }

    #[tokio::test]
    async fn global_supervisor_and_owner_read_diagnostics_and_a_project_supervisor_is_refused() {
        let path = owner_path("platform.diagnostics");
        assert_eq!(path, "/api/platform/diagnostics");
        let command = aq_server::commands::registry()
            .get("platform.diagnostics")
            .unwrap();
        let route = command.supervisor.as_ref().expect("a supervisor route");
        assert_eq!(route.path, format!("{PREFIX}{path}"));
        let (key, password) = (provider_key(), "hunter2-hunter2");
        LogRing::global().push(LogLine {
            at_ms: 1,
            level: "ERROR",
            target: "fixture".into(),
            text: format!("failed with {key} on postgres://aq:{password}@db/aq"),
        });
        let o = owner().await;
        let (status, out) = o.supervisor("GET", path, None).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        assert_eq!(out["bounds"], json!({"rows": 200, "query_chars": 200}));
        for part in [
            "server_log",
            "delivery_dispatch",
            "postgres",
            "owner_loop",
            "event_rate",
        ] {
            assert!(out[part].is_object(), "{part} in {out}");
        }
        let text = out.to_string();
        assert!(text.contains("fixture"), "the fixture line is returned");
        assert!(!text.contains(&key) && !text.contains(password), "{text}");
        let (status, human) = call(&o.owner, "GET", path, As::Owner { csrf: false }, None).await;
        assert_eq!(status, StatusCode::OK, "{human}");
        let scoped = project_owner().await;
        let (status, out) = scoped.supervisor("GET", path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    }

    #[tokio::test]
    async fn diagnostics_rank_proxy_rest_requests_per_supervisor_in_the_window() {
        let o = owner().await;
        let now = Utc::now();
        let limits = SupervisorLimits::default();
        let (heavy, light) = (Uuid::new_v4(), Uuid::new_v4());
        for (caller, requests, at) in [
            (heavy, Some(7), now.timestamp_millis()),
            (heavy, Some(3), now.timestamp_millis()),
            (light, Some(2), now.timestamp_millis()),
            (light, None, now.timestamp_millis()), // audit from before measurement
            (
                light,
                Some(100),
                now.timestamp_millis() - limits.digest_throughput_window_ms as i64 - 1,
            ),
        ] {
            sqlx::query("INSERT INTO command_audit(audit_id,recorded_at_ms,caller_kind,caller_id,command,target,decision,request_id) VALUES($1,$2,'supervisor',$3,'gh',$4,'allow',$1)")
                .bind(Uuid::new_v4()).bind(at).bind(caller)
                .bind(requests.map_or(json!({}), |n| json!({"rest_requests":n})))
                .execute(&o.f.pool).await.unwrap();
        }
        let out = collect(&o.f.pool, &LogRing::default(), &limits, now)
            .await
            .unwrap();
        let consumers = out["github_rest"]["gh_proxy"]["consumers"]
            .as_array()
            .unwrap();
        assert_eq!(
            consumers[0],
            json!({"supervisor_id":heavy,"commands":2,"rest_requests":10})
        );
        assert_eq!(
            consumers[1],
            json!({"supervisor_id":light,"commands":2,"rest_requests":2})
        );
        assert!(out["github_rest"]["forge"].is_array());
    }

    #[tokio::test]
    async fn diagnostics_stay_inside_the_settings_bounds_and_change_nothing() {
        let o = owner().await;
        let pool = &o.f.pool;
        let ring = LogRing::default();
        for n in 0..5 {
            ring.push(LogLine {
                at_ms: n,
                level: "WARN",
                target: "fixture".into(),
                text: format!("line {n}"),
            });
        }
        // One session holds an advisory lock and another waits for it, with a
        // statement longer than the query bound. Both sessions come from a
        // pool of their own: the fixture pool holds two connections, and the
        // reads below need one while these two are held.
        let lock = 7_410_001_i64;
        let sessions = o.f.db.pool().await;
        let mut holder = sessions.acquire().await.unwrap();
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(lock)
            .execute(&mut *holder)
            .await
            .unwrap();
        let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *holder)
            .await
            .unwrap();
        let mut waiter = sessions.acquire().await.unwrap();
        let blocked = tokio::spawn(async move {
            sqlx::query(
                "SELECT pg_advisory_xact_lock($1), 'a statement longer than the bound'::text",
            )
            .bind(lock)
            .execute(&mut *waiter)
            .await
            .unwrap();
        });
        let limits = SupervisorLimits {
            diagnostics_log_lines: 2,
            diagnostics_query_chars: 10,
            ..SupervisorLimits::default()
        };
        let now = Utc.timestamp_millis_opt(1_000_000).unwrap();
        let before: i64 = sqlx::query_scalar("SELECT count(*) FROM playbook_outbox")
            .fetch_one(pool)
            .await
            .unwrap();
        // Wait for the condition itself: the waiter is blocked on the holder.
        let out = loop {
            let out = collect(pool, &ring, &limits, now).await.unwrap();
            let waits = out["postgres"]["lock_waits"].as_array().unwrap();
            if waits.iter().any(|w| w["blocked_by"] == json!([holder_pid])) {
                break out;
            }
            tokio::task::yield_now().await;
        };
        let lines = out["server_log"]["lines"].as_array().unwrap();
        let texts: Vec<_> = lines.iter().map(|l| l["text"].as_str().unwrap()).collect();
        assert_eq!(
            texts,
            ["line 4", "line 3"],
            "newest first, within the bound"
        );
        let waits = out["postgres"]["lock_waits"].as_array().unwrap();
        let statements = out["postgres"]["statements"].as_array().unwrap();
        assert!(waits.len() <= 2 && statements.len() <= 2, "{out}");
        let wait = waits
            .iter()
            .find(|w| w["blocked_by"] == json!([holder_pid]))
            .unwrap();
        assert_eq!(wait["lock_type"], "advisory");
        for row in waits.iter().chain(statements) {
            let query = row["query"].as_str().unwrap();
            assert!(query.chars().count() <= 11, "{query}");
        }
        assert_eq!(wait["query"].as_str().unwrap().chars().last(), Some('…'));
        assert_eq!(out["owner_loop"]["unprocessed_events"], 0);
        assert_eq!(out["owner_loop"]["lag_ms"], Value::Null);
        assert_eq!(out["event_rate"]["recent"]["events"], 0);
        let after: i64 = sqlx::query_scalar("SELECT count(*) FROM playbook_outbox")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(before, after, "it reads and changes nothing");
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(lock)
            .execute(&mut *holder)
            .await
            .unwrap();
        blocked.await.unwrap();
    }
}

mod settings;

mod handoffs;
mod questions;

mod decisions;
mod supervisor_questions;

mod sessions;

mod vetting;
