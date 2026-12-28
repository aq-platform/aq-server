//! Real PostgreSQL and mounted agent/worker routes; synthetic Git and host peers.
use super::*;
use axum::{body::Body, http::Request};
use http_body_util::BodyExt;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tower::ServiceExt;

#[path = "workspace_requests/binding_edit.rs"]
mod binding_edit;
#[path = "workspace_requests/dependency.rs"]
mod dependency;
#[path = "workspace_requests/refresh.rs"]
mod refresh;

pub(super) async fn call(c: &Case, path: &str, token: &str, body: Option<Value>) -> (u16, Value) {
    let request = if body.is_some() {
        Request::post(path)
    } else {
        Request::get(path)
    };
    let response = aq_server::build_worker_router(c.env.env.state.clone())
        .oneshot(
            request
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .header("X-AQ-Request", "1")
                .header("X-AQ-Refusal-Version", "1")
                .body(Body::from(body.map_or_else(String::new, |b| b.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

struct Fixture {
    c: Case,
    first: NativeOffer,
    grant: InitialGrantDelivery,
    token: String,
    target: Uuid,
    repository: Uuid,
    git_binding: Arc<std::sync::Mutex<(Uuid, i64)>>,
    /// The sibling's current configured head; the peer retains it as well as
    /// the original pin, so a test can advance the target past a stored pin.
    head: Arc<std::sync::Mutex<String>>,
    git: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.git.abort();
    }
}

async fn setup(share: Option<&str>) -> Fixture {
    setup_target(share, false).await
}

/// `remote` makes the sibling the project the synthetic Graph names for the
/// task's cross-project prerequisites ([`Case::cross_edges`]).
async fn setup_target(share: Option<&str>, remote: bool) -> Fixture {
    let mut c = native_offer::setup().await;
    // Seal only the attempt-scoped workspace grant, without project-wide authority.
    let config = Arc::make_mut(&mut c.env.env.state.config);
    Arc::make_mut(config.profiled_execution.as_mut().unwrap()).projects[0].agent_grants =
        Some(aq_agent_grants::resolve::ProjectGrants {
            ceiling: Some(vec![aq_agent_grants::Grant::new(
                aq_agent_grants::op::WORKSPACE_REQUEST,
                aq_agent_grants::Scope::AttemptSelf,
            )]),
            ..Default::default()
        });

    let target = if remote {
        Uuid::new_v5(&c.env.lineage.task_id, b"aq.test.remote-project")
    } else {
        Uuid::new_v4()
    };
    let repository = Uuid::new_v4();
    let mut target_binding = c.env.env.body.clone();
    target_binding["project_id"] = json!(target);
    target_binding["name"] = json!("Shared source");
    target_binding["repository_id"] = json!(repository);
    // The Graph peer serves the home task only. This sibling supplies source,
    // so it must not offer that task under a different project's policy.
    target_binding["allowed_node_ids"] = json!([]);
    target_binding["allowed_worker_groups"] = json!([]);
    target_binding["allow_enrolled_nodes"] = json!(false);
    target_binding["ceilings"]["permissions"] = json!(share.map(|operation| {
        json!({"operation":operation,"scope_reference":format!("project:{}", c.env.lineage.project_id)})
    }).into_iter().collect::<Vec<_>>());
    serde_json::from_value::<aq_project_policy::ProjectBinding>(target_binding.clone()).unwrap();
    let mut observation: Value = sqlx::query_scalar(
        "SELECT binding_observation FROM project_execution_bindings WHERE project_id=$1",
    )
    .bind(c.env.lineage.project_id)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    observation["repository_id"] = json!(repository);
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,$3)")
        .bind(target).bind(target_binding).bind(observation).execute(&c.env.env.pool).await.unwrap();
    let policy = c
        .env
        .env
        .state
        .config
        .profiled_execution
        .as_ref()
        .unwrap()
        .projects[0]
        .clone();
    Arc::make_mut(
        Arc::make_mut(&mut c.env.env.state.config)
            .profiled_execution
            .as_mut()
            .unwrap(),
    )
    .projects
    .push(aq_server::profiled_execution::config::ProjectPolicy {
        project_id: target,
        ..policy
    });

    // Route source verification to a Git peer that also knows the sibling repository.
    let old_runtime = c.env.env.state.source_retention.as_ref().unwrap();
    let original_socket = old_runtime.config.git_socket.clone();
    let mut retention = old_runtime.config.clone();
    retention.git_socket = c.env.env._dir.path().join("workspace-git.sock");
    let listener = tokio::net::UnixListener::bind(&retention.git_socket).unwrap();
    let head = Arc::new(std::sync::Mutex::new("a".repeat(40)));
    let current = head.clone();
    let git_binding = Arc::new(std::sync::Mutex::new((repository, 1)));
    let git_current = git_binding.clone();
    let git = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut stream)
                .read_line(&mut line)
                .await
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let (repository, generation) = *git_current.lock().unwrap();
            if request["repository_id"] != json!(repository) {
                let mut upstream = tokio::net::UnixStream::connect(&original_socket)
                    .await
                    .unwrap();
                upstream.write_all(line.as_bytes()).await.unwrap();
                let mut reply = String::new();
                BufReader::new(upstream)
                    .read_line(&mut reply)
                    .await
                    .unwrap();
                stream.write_all(reply.as_bytes()).await.unwrap();
                continue;
            }
            let result = match request["operation"].as_str().unwrap() {
                // A binding edit of the sibling verifies its repository again.
                "repo.show" => json!({"repository_id":repository,"binding_generation":generation,
                    "mode":"central","object_format":"sha1"}),
                "inspect" => json!({"oid":request["params"]["oid"],
                    "tree":{"algorithm":"sha1","hex":"b".repeat(40)}}),
                "retention.inspect" => {
                    let mut refs = vec![
                        json!({"name":"refs/aq-git/checkpoints/sibling","oid":"a".repeat(40)}),
                    ];
                    let head = current.lock().unwrap().clone();
                    if head != "a".repeat(40) {
                        refs.push(
                            json!({"name":"refs/aq-git/checkpoints/sibling-head","oid":head}),
                        );
                    }
                    json!({"version":1,"id":request["params"]["handle_id"],
                    "repository_id":repository,"binding_generation":generation,"generation":1,"state":"active",
                    "refs":refs,"release_operation":null,"release_reason":null})
                }
                other => panic!("unexpected sibling Git operation {other}"),
            };
            let reply = json!({"protocol_version":1,"request_id":request["request_id"],"ok":true,"result":result});
            stream
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
    });
    c.env.env.state.source_retention = Some(Arc::new(
        aq_server::source_retention::Runtime::new(retention).unwrap(),
    ));
    let config = Arc::make_mut(&mut c.env.env.state.config);
    Arc::make_mut(config.profiled_execution.as_mut().unwrap()).revision += 1;
    aq_server::profiled_execution::policies::install(&c.env.env.state)
        .await
        .unwrap();
    let (status, body) = native_offer::poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let first = sole_offer(&body);
    let grant = granted(&mut c, &first).await;
    let binding = &first.offered.offer.binding;
    let aq_session_protocol::SessionIdentity::Remote { session_id, .. } = binding.session else {
        panic!("expected remote session")
    };
    let (status, issued) = call(
        &c,
        "/v2/worker/agent-session",
        &c.env.env.credential,
        Some(json!({"identity":c.request.identity,
            "attempt":{"attempt_id":binding.attempt_id,"session_id":session_id,
                       "generation":binding.assignment_generation},
            "expected_credential_version":0})),
    )
    .await;
    assert_eq!(status, 200, "agent credential issuance");
    let token = issued["token"].as_str().unwrap().to_owned();
    let sealed: Value =
        sqlx::query_scalar("SELECT grants FROM agent_launch_grants WHERE attempt_id=$1")
            .bind(binding.attempt_id)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(
        sealed,
        json!([{"operation":"task.workspace.request","scope":"attempt:self"}])
    );

    Fixture {
        c,
        first,
        grant,
        token,
        target,
        repository,
        git_binding,
        head,
        git,
    }
}

async fn listing(f: &Fixture, access: Value) {
    let (status, body) = call(
        &f.c,
        "/api/v1/commands/task.workspace.targets",
        &f.token,
        Some(json!({"params":{}})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let items = body["items"].as_array().unwrap();
    if access == json!([]) {
        assert!(items.is_empty(), "{body}");
    } else {
        assert_eq!(items.len(), 1, "{body}");
        assert_eq!(items[0]["project_id"], json!(f.target));
        assert_eq!(items[0]["access"], access);
    }
}

async fn request(f: &Fixture, access: &str) -> (u16, Value) {
    call(
        &f.c,
        "/api/v1/commands/task.workspace.request",
        &f.token,
        Some(json!({"params":{"target_project_id":f.target,"access":access}})),
    )
    .await
}

#[tokio::test]
async fn attempt_scoped_read_with_standing_share_reaches_next_attempt_workspace() {
    let mut f = setup(Some("workspace.share.read")).await;
    listing(&f, json!(["read"])).await;
    let (status, body) = request(&f, "read").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sources"][0]["state"], "approved");
    assert_eq!(
        body["sources"][0]["requested_attempt_id"],
        json!(f.first.offered.offer.binding.attempt_id)
    );
    Arc::make_mut(&mut f.c.env.env.state.config).delivery =
        Some(aq_delivery::github::DeliveryConfig {
            git_http_socket: Some(f.c.env.env._dir.path().join("git-http.sock")),
            ..Default::default()
        });
    let first = f.first.offered.offer.binding.attempt_id;
    let (status, before) = call(
        &f.c,
        &format!("/v1/git/grants/{first}/workspaces"),
        &f.c.env.env.credential,
        None,
    )
    .await;
    assert_eq!(status, 200, "{before}");
    assert_eq!(
        before["workspaces"],
        json!([]),
        "expansion is for the next attempt"
    );
    run_and_hand_off(&f.c, &f.grant, &"5".repeat(40), false).await;
    let mut reply = workspace_poll(&f.c).await;
    native_offer::assembled(&f.c).await;
    if reply["body"]["offers"] == json!([]) {
        reply = workspace_poll(&f.c).await;
    }
    let decoded = aq_profiled_state::git_author::decode_poll_reply(
        &serde_json::to_vec(&reply).unwrap(),
        &f.c.request,
    )
    .unwrap();
    assert_eq!(decoded.offers.len(), 1, "{reply}");
    assert!(decoded.offers[0].workspace_required);
    let offer = &decoded.offers[0].native;
    let next = offer.offered.offer.binding.attempt_id;
    assert_ne!(first, next);
    let grant = granted(&mut f.c, offer).await;
    assert_eq!(grant.original.grant.binding.attempt_id, next);
    let (status, checkout) = call(
        &f.c,
        &format!("/v1/git/grants/{next}/workspaces"),
        &f.c.env.env.credential,
        None,
    )
    .await;
    assert_eq!(status, 200, "{checkout}");
    assert_eq!(checkout["workspaces"].as_array().unwrap().len(), 1);
    let source = &checkout["workspaces"][0];
    assert_eq!(source["project_id"], json!(f.target));
    assert_eq!(source["repository_id"], json!(f.repository));
    assert_eq!(source["access"], "read");
    assert_eq!(source["checkout_head"], "a".repeat(40));
    assert_eq!(
        source["endpoint"],
        format!("/v1/git/workspaces/{}/{}", f.target, f.repository)
    );
}

#[tokio::test]
async fn attempt_scoped_read_with_request_share_creates_owner_review_item() {
    let f = setup(Some("workspace.share.request")).await;
    listing(&f, json!(["read", "write"])).await;
    let (status, body) = request(&f, "read").await;
    assert_eq!(status, 200, "{body}");
    let source = &body["sources"][0];
    assert_eq!(source["state"], "pending");
    assert_eq!(source["access"], "read");
    assert_eq!(
        source["requested_attempt_id"],
        json!(f.first.offered.offer.binding.attempt_id)
    );
    let (status, inbox) = crate::common::selection::call(
        &aq_server::build_admin_router(f.c.env.env.state.clone()),
        &format!("/api/projects/{}/workspace-requests", f.target),
        None,
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{inbox}");
    assert_eq!(inbox["sources"], json!([source]));
    assert_eq!(source["task_id"], json!(f.c.env.lineage.task_id));
}

#[tokio::test]
async fn home_binding_grants_list_target_and_open_owner_review() {
    let f = setup(None).await;
    let home = f.c.env.lineage.project_id;
    for (grant, access) in [
        ("workspace.share.read", json!(["read"])),
        ("workspace.share.request", json!(["read", "write"])),
    ] {
        let rules = json!([{"operation":grant,"scope_reference":format!("project:{}", f.target)}]);
        sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{ceilings,permissions}',$2), revision=revision+1 WHERE project_id=$1")
            .bind(home).bind(rules).execute(&f.c.env.env.pool).await.unwrap();
        listing(&f, access).await;
    }

    let operation_id = Uuid::new_v4();
    let params = json!({"operation_id":operation_id,"params":{"target_project_id":f.target,"access":"read"}});
    let route = "/api/v1/commands/task.workspace.request";
    let (status, body) = call(&f.c, route, &f.token, Some(params.clone())).await;
    assert_eq!(status, 200, "{body}");
    let source = &body["sources"][0];
    let request_id: Uuid = serde_json::from_value(source["request_id"].clone()).unwrap();
    assert_eq!(source["state"], "pending");
    assert_eq!(source["access"], "read");
    let owner = aq_server::build_admin_router(f.c.env.env.state.clone());
    let (status, review) = crate::common::selection::call(
        &owner,
        &format!("/api/projects/{}/workspace-requests/{request_id}", f.target),
        None,
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{review}");
    assert_eq!(&review, source);
    let (status, _) = crate::common::selection::call(
        &owner,
        &format!("/api/projects/{home}/workspace-requests/{request_id}"),
        None,
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(
        call(&f.c, route, &f.token, Some(params)).await,
        (200, body.clone())
    );
    let (status, receipt) = call(
        &f.c,
        "/api/v1/commands/operation.show",
        &f.token,
        Some(json!({"params":{"operation_id":operation_id}})),
    )
    .await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(
        receipt,
        json!({"operation_id":operation_id,"state":"confirmed","result":body})
    );
}

async fn refused(f: &Fixture, access: &str, missing: &str) {
    let operation_id = Uuid::new_v4();
    let (status, body) = call(
        &f.c,
        "/api/v1/commands/task.workspace.request",
        &f.token,
        Some(json!({"operation_id":operation_id,"params":{"target_project_id":f.target,"access":access}})),
    ).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"], "target_share_not_granted", "{body}");
    let message = body["message"].as_str().unwrap();
    assert!(message.contains(missing), "{body}");
    assert!(message.contains("workspace.share.request"), "{body}");
    assert!(
        message.contains(&format!("project:{}", f.c.env.lineage.project_id)),
        "{body}"
    );
    let (status, receipt) = call(
        &f.c,
        "/api/v1/commands/operation.show",
        &f.token,
        Some(json!({"params":{"operation_id":operation_id}})),
    )
    .await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(
        receipt,
        json!({"operation_id":operation_id,"state":"rejected","http_status":403,"refusal":body})
    );
    let counts: (i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM task_workspace_sources), (SELECT count(*) FROM attempt_handoffs)")
        .fetch_one(&f.c.env.env.pool).await.unwrap();
    assert_eq!(
        counts,
        (0, 0),
        "refusal must not persist a request or stop the attempt"
    );
}

#[tokio::test]
async fn attempt_scoped_read_without_target_share_names_missing_grant() {
    let f = setup(None).await;
    listing(&f, json!([])).await;
    refused(&f, "read", "workspace.share.read").await;
}

#[tokio::test]
async fn attempt_scoped_write_without_target_write_share_is_refused() {
    let f = setup(Some("workspace.share.read")).await;
    listing(&f, json!(["read"])).await;
    refused(&f, "write", "workspace.share.write").await;
}

#[cfg(feature = "project_environments")]
#[tokio::test]
async fn unavailable_service_request_is_refused_without_recording_or_checkpointing() {
    let f = setup(Some("workspace.share.read")).await;
    for params in [
        json!({"service":"postgres"}),
        json!({"workspace":[
            {"target_project_id":f.target,"access":"read"}, {"service":"postgres"}
        ]}),
    ] {
        let (status, body) = call(
            &f.c,
            "/api/v1/commands/task.workspace.request",
            &f.token,
            Some(json!({"params":params})),
        )
        .await;
        assert_eq!(status, 409, "{body}");
        assert!(body.to_string().contains("no live worker"), "{body}");
    }
    let counts: (i64, i64, i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM task_workspace_services), (SELECT count(*) FROM attempt_handoffs), (SELECT count(*) FROM task_workspace_sources), (SELECT count(*) FROM task_workspace_retained_bases)")
        .fetch_one(&f.c.env.env.pool).await.unwrap();
    assert_eq!(counts, (0, 0, 0, 0));
}

#[tokio::test]
async fn own_agent_withdraws_source_and_service_and_next_tick_offers_task() {
    let mut f = setup(Some("workspace.share.request")).await;
    assert_eq!(request(&f, "read").await.0, 200);
    let (status, body) = call(
        &f.c,
        "/api/v1/commands/task.workspace.withdraw",
        &f.token,
        Some(json!({"params":{"target_project_id":f.target}})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sources"], json!([]));
    sqlx::query("INSERT INTO task_workspace_services(home_project_id,task_id,service,requested_attempt_id) VALUES($1,$2,'postgres',$3)")
        .bind(f.c.env.lineage.project_id).bind(f.c.env.lineage.task_id)
        .bind(f.first.offered.offer.binding.attempt_id).execute(&f.c.env.env.pool).await.unwrap();
    let node = f.c.request.identity.node_id;
    let task = f.c.env.lineage.task_id;
    let now = (f.c.env.env.state.clock)().timestamp_millis() as u64;
    aq_machine_control::skip_memo::remember(node, task, "composition_refused", now);
    let (status, body) = call(
        &f.c,
        "/api/v1/commands/task.workspace.withdraw",
        &f.token,
        Some(json!({"params":{"service":"postgres"}})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["services"], json!([]));
    assert_eq!(aq_machine_control::skip_memo::recall(node, task, now), None);
    run_and_hand_off(&f.c, &f.grant, &"5".repeat(40), false).await;
    let (status, body) = native_offer::poll_offered(&f.c).await;
    assert_eq!(status, 200, "{body}");
    let next = sole_offer(&body);
    assert_ne!(
        next.offered.offer.binding.attempt_id,
        f.first.offered.offer.binding.attempt_id
    );
    let grant = granted(&mut f.c, &next).await;
    start(&f.c, &grant).await;
}

struct ReapprovalFixture {
    fixture: Fixture,
    machine: axum::Router,
    token: String,
    params: Value,
    approval: Value,
    owner: Uuid,
    revision: i64,
}

impl ReapprovalFixture {
    async fn new() -> Self {
        Self::with("workspace.share.read", true).await
    }

    /// `stale` moves the target binding to revision 2 after the request; a
    /// `workspace.share.request` share leaves the request pending owner review.
    async fn with(share: &str, stale: bool) -> Self {
        Self::with_access(share, stale, "read").await
    }

    async fn with_access(share: &str, stale: bool, access: &str) -> Self {
        Self::with_target(share, stale, access, false).await
    }

    async fn with_target(share: &str, stale: bool, access: &str, remote: bool) -> Self {
        let fixture = setup_target(Some(share), remote).await;
        fixture.c.metadata.lock().unwrap()["aq:project_id"] =
            json!(fixture.c.env.lineage.project_id);
        let (status, body) = request(&fixture, access).await;
        assert_eq!(status, 200, "{body}");
        let state = &fixture.c.env.env.state;
        let pool = &fixture.c.env.env.pool;
        let home = fixture.c.env.lineage.project_id;
        let task = fixture.c.env.lineage.task_id;
        let workspace: Uuid = sqlx::query_scalar("SELECT (binding->>'graph_workspace_id')::uuid FROM project_execution_bindings WHERE project_id=$1")
            .bind(home).fetch_one(pool).await.unwrap();
        let revision = if stale { 2 } else { 1 };
        sqlx::query("UPDATE project_execution_bindings SET revision=$2 WHERE project_id=$1")
            .bind(fixture.target)
            .bind(revision)
            .execute(pool)
            .await
            .unwrap();
        let owner: Uuid =
            sqlx::query_scalar("SELECT id FROM users WHERE role='owner' ORDER BY id LIMIT 1")
                .fetch_one(pool)
                .await
                .unwrap();
        let decision = Uuid::new_v4();
        sqlx::query(r#"INSERT INTO question_decisions(decision_id,operation_id,project_id,workspace_id,task_id,question,question_digest,subject_revision,decision_revision,state,expires_at_ms,created_at_ms,asked_by,options,recommended_option_id) VALUES($1,$2,$3,$4,$5,'Approve binding reapproval?','fixture','1',1,'pending',2000000000000,1,'global_supervisor','[{"id":"approve","label":"Approve"},{"id":"deny","label":"Deny"}]','deny')"#)
            .bind(decision).bind(Uuid::new_v4()).bind(home).bind(workspace).bind(task)
            .execute(pool).await.unwrap();
        let token = crate::common::supervisor::supervisor_token(state, pool, None).await;
        let machine = aq_server::build_worker_router_with_owner_app(
            state.clone(),
            aq_server::build_admin_router(state.clone()),
        );
        let params = json!({"decision_id":decision,"decision_revision":2,
            "home_project_id":home,"task_id":task,"workspace_id":workspace,
            "target_project_id":fixture.target,"access":"read"});
        let approval = json!({"action":"workspace.binding.reapprove",
            "home_project_id":home,"task_id":task,"workspace_id":workspace,
            "target_project_id":fixture.target,"access":"read"});
        Self {
            fixture,
            machine,
            token,
            params,
            approval,
            owner,
            revision,
        }
    }

    async fn answer(&self, answer: &Value) {
        sqlx::query("UPDATE question_decisions SET state='answered',decision_revision=2,answer=$2,answered_by=$3,answer_operation_id=$4,receipt_digest='fixture',answered_at_ms=2,delivery='{}' WHERE decision_id=$1")
            .bind(self.params["decision_id"].as_str().unwrap().parse::<Uuid>().unwrap())
            .bind(answer.to_string()).bind(self.owner).bind(Uuid::new_v4())
            .execute(&self.fixture.c.env.env.pool).await.unwrap();
    }

    async fn apply(&self, params: Value) -> (u16, Value) {
        let (status, response) = crate::common::supervisor::supervised(
            &self.machine,
            &self.token,
            "workspace.binding.reapprove",
            params,
        )
        .await;
        (status.as_u16(), response)
    }

    async fn unchanged(&self) {
        let (revision, audits): (i64, i64) = sqlx::query_as("SELECT (SELECT project_revision FROM task_workspace_sources WHERE target_project_id=$1), (SELECT count(*) FROM command_audit WHERE command='workspace.binding.reapprove' AND decision='allow' AND target ? 'decision_id')")
            .bind(self.fixture.target).fetch_one(&self.fixture.c.env.env.pool).await.unwrap();
        assert_eq!((revision, audits), (1, 0));
    }
}

#[tokio::test]
async fn binding_reapproval_applies_exact_owner_answer_and_audits_revision() {
    let f = ReapprovalFixture::new().await;
    f.answer(&f.approval).await;
    let (status, response) = f.apply(f.params.clone()).await;
    assert_eq!(status, 200, "{response}");
    let source = &response["sources"][0];
    assert_eq!(source["project_revision"], 2);
    assert_eq!(source["access"], "read");
    assert_eq!(source["commit_oid"], "a".repeat(40));
    assert_eq!(source["repository_id"], json!(f.fixture.repository));
    assert_eq!(source["state"], "approved");
    let audit: Value = sqlx::query_scalar("SELECT target FROM command_audit WHERE command='workspace.binding.reapprove' AND decision='allow' AND target ? 'decision_id'")
        .fetch_one(&f.fixture.c.env.env.pool).await.unwrap();
    assert_eq!(audit["decision_id"], f.params["decision_id"]);
    assert_eq!(audit["decision_revision"], 2);
    assert_eq!(audit["scope"], f.approval);
    let mut conn = f.fixture.c.env.env.pool.acquire().await.unwrap();
    let scope = aq_playbook_domain::workspace_scope::scope(
        &mut conn,
        f.fixture.c.env.lineage.project_id,
        f.fixture.c.env.lineage.task_id,
    )
    .await
    .unwrap();
    assert_ne!(
        scope.blocker(true),
        Some("workspace_expansion_binding_stale")
    );
}

#[tokio::test]
async fn binding_reapproval_refuses_scope_mismatch() {
    let f = ReapprovalFixture::new().await;
    for field in [
        "home_project_id",
        "task_id",
        "workspace_id",
        "target_project_id",
        "access",
        "action",
    ] {
        let mut answer = f.approval.clone();
        answer[field] = match field {
            "access" => json!("write"),
            "action" => json!("withdraw"),
            _ => json!(Uuid::new_v4()),
        };
        f.answer(&answer).await;
        let (status, response) = f.apply(f.params.clone()).await;
        assert_eq!(status, 403, "{field}: {response}");
        assert!(
            response["message"]
                .as_str()
                .unwrap()
                .contains("matching answered owner decision required"),
            "{response}"
        );
        f.unchanged().await;
    }
    f.answer(&f.approval).await;
    let mut wrong_revision = f.params.clone();
    wrong_revision["decision_revision"] = json!(1);
    assert_eq!(f.apply(wrong_revision).await.0, 403);
    f.unchanged().await;
}

#[tokio::test]
async fn binding_reapproval_refuses_missing_answer() {
    let f = ReapprovalFixture::new().await;
    for revision in [1, 2] {
        let mut params = f.params.clone();
        params["decision_revision"] = json!(revision);
        let (status, response) = f.apply(params).await;
        assert_eq!(status, 403, "{response}");
        assert!(
            response["message"]
                .as_str()
                .unwrap()
                .contains("matching answered owner decision required"),
            "{response}"
        );
        f.unchanged().await;
    }
    let mut missing = f.params.clone();
    missing["decision_id"] = json!(Uuid::new_v4());
    assert_eq!(f.apply(missing).await.0, 403);
    f.answer(&json!("Yes, approved")).await;
    assert_eq!(f.apply(f.params.clone()).await.0, 403);
    f.unchanged().await;
}

#[tokio::test]
async fn binding_reapproval_refuses_replacement_repository_and_project_supervisor() {
    let f = ReapprovalFixture::new().await;
    f.answer(&f.approval).await;
    let token = crate::common::supervisor::supervisor_token(
        &f.fixture.c.env.env.state,
        &f.fixture.c.env.env.pool,
        Some(f.fixture.c.env.lineage.project_id),
    )
    .await;
    let (status, response) = crate::common::supervisor::supervised(
        &f.machine,
        &token,
        "workspace.binding.reapprove",
        f.params.clone(),
    )
    .await;
    assert_eq!(status.as_u16(), 403, "{response}");
    f.unchanged().await;
    sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{repository_id}',to_jsonb($2::text)) WHERE project_id=$1")
        .bind(f.fixture.target).bind(Uuid::new_v4().to_string())
        .execute(&f.fixture.c.env.env.pool).await.unwrap();
    let (status, response) = f.apply(f.params.clone()).await;
    assert_eq!(status, 409, "{response}");
    f.unchanged().await;
}

impl ReapprovalFixture {
    fn question(&self) -> Value {
        let mut scope = self.approval.clone();
        scope.as_object_mut().unwrap().remove("action");
        scope["target_project_revision"] = json!(self.revision);
        json!({"project_id":self.params["home_project_id"],
            "task_id":self.params["task_id"],"operation_id":Uuid::new_v4(),
            "question":"Re-pin this task's read-only source?",
            "choices":["Approve read-only re-pin", "Keep blocked"],
            "recommended_choice":"Approve read-only re-pin",
            "workspace_approval":{"option_id":"c1","scope":scope}})
    }

    async fn ask(&mut self, question: Value) -> Value {
        let (status, out) = crate::common::supervisor::supervised(
            &self.machine,
            &self.token,
            "question.ask",
            question,
        )
        .await;
        assert_eq!(status.as_u16(), 200, "{out}");
        self.params["decision_id"] = out["decision_id"].clone();
        out
    }

    // A synthetic owner's authenticated browser, through the same command
    // and action adapter as the ordinary owner UI. No answer is seeded by SQL.
    async fn choose(&self, revision: &str, reply: Value) -> (u16, Value) {
        let mut params = json!({"decision_id":self.params["decision_id"],
            "expected_revision":revision});
        params
            .as_object_mut()
            .unwrap()
            .extend(reply.as_object().unwrap().clone());
        let response = aq_server::build_admin_router(self.fixture.c.env.env.state.clone())
            .oneshot(
                Request::post("/api/v1/commands/question.answer")
                    .header("x-aq-dev-email", "owner@localhost")
                    .header("x-aq-request", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"operation_id":Uuid::new_v4(),"params":params}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
}

#[tokio::test]
async fn binding_reapproval_normal_owner_choice_is_scoped_revision_bound_and_idempotent() {
    let mut f = ReapprovalFixture::new().await;
    let question_text = "q".repeat(600);
    let mut question = f.question();
    question["question"] = json!(format!("{question_text}?"));
    let (status, out) = crate::common::supervisor::supervised(
        &f.machine,
        &f.token,
        "question.ask",
        question.clone(),
    )
    .await;
    assert_eq!(status.as_u16(), 400, "{out}");
    question["question"] = json!(question_text);
    let scope = question["workspace_approval"]["scope"].clone();
    let asked = f.ask(question.clone()).await;
    assert_eq!(asked["decision_revision"], "1");
    let (status, shown) = crate::common::supervisor::supervised(
        &f.machine,
        &f.token,
        "question.show",
        json!({"decision_id":f.params["decision_id"]}),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{shown}");
    assert_eq!(shown["item"]["options"][0]["workspace_approval"], scope);
    let (shown_question, shown_scope) = shown["item"]["question"]
        .as_str()
        .unwrap()
        .split_once(" Choice c1 authorizes workspace.binding.reapprove: ")
        .unwrap();
    assert_eq!(shown_question, question_text);
    assert_eq!(serde_json::from_str::<Value>(shown_scope).unwrap(), scope);
    f.ask(question.clone()).await;
    // Changing an option's scope under the same operation cannot replace the
    // authorization the owner was shown.
    let mut changed = question.clone();
    changed["workspace_approval"]["option_id"] = json!("c2");
    let mut removed = question.clone();
    removed
        .as_object_mut()
        .unwrap()
        .remove("workspace_approval");
    for retry in [changed, removed] {
        let (status, out) =
            crate::common::supervisor::supervised(&f.machine, &f.token, "question.ask", retry)
                .await;
        assert_eq!(status.as_u16(), 409, "{out}");
    }
    assert_eq!(f.apply(f.params.clone()).await.0, 403);
    let (_, stale_answer) = f.choose("2", json!({"option_id":"c1"})).await;
    assert_ne!(
        stale_answer["data"]["disposition"], "confirmed",
        "{stale_answer}"
    );
    assert_ne!(f.choose("1", json!({"option_id":"unknown"})).await.0, 200);
    let (status, answer) = f.choose("1", json!({"option_id":"c1"})).await;
    assert_eq!(status, 200, "{answer}");
    let episode_open: bool = sqlx::query_scalar(
        "SELECT open FROM notification_episodes WHERE kind='supervisor.owner_escalation' AND subject=$1",
    )
    .bind(format!("{}@1", f.params["decision_id"].as_str().unwrap()))
    .fetch_one(&f.fixture.c.env.env.pool)
    .await
    .unwrap();
    assert!(!episode_open);
    let stored: (String, String, i64, Value, Option<Uuid>) = sqlx::query_as(
        "SELECT answer,selected_option_id,decision_revision,options,task_id FROM question_decisions WHERE decision_id=$1",
    ).bind(f.params["decision_id"].as_str().unwrap().parse::<Uuid>().unwrap())
        .fetch_one(&f.fixture.c.env.env.pool).await.unwrap();
    assert_eq!(stored.0, "Approve read-only re-pin");
    assert_eq!(stored.1, "c1");
    assert_eq!(stored.2, 2);
    assert_eq!(stored.3[0]["workspace_approval"], scope);
    assert_eq!(json!(stored.4), f.params["task_id"]);
    let mut stale = f.params.clone();
    stale["decision_revision"] = json!(1);
    assert_eq!(f.apply(stale).await.0, 403);
    let mut widened = f.params.clone();
    widened["access"] = json!("write");
    assert_ne!(f.apply(widened).await.0, 200);
    let (status, out) = f.apply(f.params.clone()).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["approval"]["decision_id"], f.params["decision_id"]);
    assert_eq!(out["approval"]["decision_revision"], 2);
    assert_eq!(out["approval"]["scope"], f.approval);
    assert_eq!(out["sources"][0]["project_revision"], 2);
    assert_eq!(out["sources"][0]["access"], "read");
    assert_eq!(out["sources"][0]["commit_oid"], "a".repeat(40));
    let (status, replay) = f.apply(f.params.clone()).await;
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay, out);
    let audits: Vec<Value> = sqlx::query_scalar(
        "SELECT target FROM command_audit WHERE command='workspace.binding.reapprove' AND decision='allow' AND target ? 'decision_id'",
    ).fetch_all(&f.fixture.c.env.env.pool).await.unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0]["decision_id"], f.params["decision_id"]);
    assert_eq!(audits[0]["decision_revision"], 2);
    assert_eq!(audits[0]["answered_by"], json!(f.owner));
    // A later target revision needs a new owner question, even with the same
    // repository and read access.
    sqlx::query("UPDATE project_execution_bindings SET revision=3 WHERE project_id=$1")
        .bind(f.fixture.target)
        .execute(&f.fixture.c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(f.apply(f.params.clone()).await.0, 403);
}

#[tokio::test]
async fn binding_reapproval_normal_owner_path_refuses_deny_and_prose() {
    let mut f = ReapprovalFixture::new().await;
    let question = f.question();
    f.ask(question).await;
    let (status, out) = f.choose("1", json!({"option_id":"c2"})).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(f.apply(f.params.clone()).await.0, 403);
    f.unchanged().await;
    let question = f.question();
    f.ask(question).await;
    let (status, out) = f
        .choose("1", json!({"answer":"Yes, read-only is fine"}))
        .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(f.apply(f.params.clone()).await.0, 403);
    f.unchanged().await;
    // Reproduce the historical shape: a selected display string on a
    // supervisor decision with no task or pre-bound structured authorization.
    let mut question = f.question();
    question
        .as_object_mut()
        .unwrap()
        .remove("workspace_approval");
    question.as_object_mut().unwrap().remove("task_id");
    f.ask(question).await;
    let (status, out) = f.choose("1", json!({"option_id":"c1"})).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(f.apply(f.params.clone()).await.0, 403);
    f.unchanged().await;
}

#[tokio::test]
async fn binding_reapproval_question_refuses_mismatched_and_stale_scope() {
    let f = ReapprovalFixture::new().await;
    for field in [
        "home_project_id",
        "task_id",
        "workspace_id",
        "target_project_id",
        "target_project_revision",
        "access",
    ] {
        let mut question = f.question();
        question["workspace_approval"]["scope"][field] = match field {
            "access" => json!("write"),
            "target_project_revision" => json!(1),
            _ => json!(Uuid::new_v4()),
        };
        let (status, out) =
            crate::common::supervisor::supervised(&f.machine, &f.token, "question.ask", question)
                .await;
        assert_eq!(status.as_u16(), 400, "{field}: {out}");
        f.unchanged().await;
    }
    let mut question = f.question();
    question.as_object_mut().unwrap().remove("task_id");
    let (status, out) =
        crate::common::supervisor::supervised(&f.machine, &f.token, "question.ask", question).await;
    assert_eq!(status.as_u16(), 400, "{out}");
    f.unchanged().await;
}

#[tokio::test]
async fn binding_reapproval_escalation_shows_stored_scope_even_with_other_display_text() {
    let f = ReapprovalFixture::new().await;
    let scope = f.question()["workspace_approval"]["scope"].clone();
    // An existing scoped decision, before any escalation has been presented.
    // This also covers an unscoped ask racing the scoped question's insert.
    let options = json!([
        {"option_id":"c1","label":"Approve", "workspace_approval":scope},
        {"option_id":"c2","label":"Deny"}
    ]);
    sqlx::query(
        "UPDATE question_decisions SET options=$2,recommended_option_id='c1' WHERE decision_id=$1",
    )
    .bind(
        f.params["decision_id"]
            .as_str()
            .unwrap()
            .parse::<Uuid>()
            .unwrap(),
    )
    .bind(options)
    .execute(&f.fixture.c.env.env.pool)
    .await
    .unwrap();
    let decision_text = "d".repeat(600);
    let mut escalation = json!({
        "project_id":f.params["home_project_id"],"task_id":f.params["task_id"],
        "decision_id":f.params["decision_id"],"revision":1,
        "decision":format!("{decision_text}?"), "choices":["Approve","Deny"],
        "recommended_choice":"Approve"
    });
    let (status, out) = crate::common::supervisor::supervised(
        &f.machine,
        &f.token,
        "supervisor.owner_escalate",
        escalation.clone(),
    )
    .await;
    assert_eq!(status.as_u16(), 400, "{out}");
    escalation["decision"] = json!(decision_text);
    for _ in 0..2 {
        let (status, out) = crate::common::supervisor::supervised(
            &f.machine,
            &f.token,
            "supervisor.owner_escalate",
            escalation.clone(),
        )
        .await;
        assert_eq!(status.as_u16(), 200, "{out}");
    }
    let content: String = sqlx::query_scalar(
        "SELECT content FROM owner_decision_escalations WHERE decision_id=$1 AND revision=1",
    )
    .bind(
        f.params["decision_id"]
            .as_str()
            .unwrap()
            .parse::<Uuid>()
            .unwrap(),
    )
    .fetch_one(&f.fixture.c.env.env.pool)
    .await
    .unwrap();
    assert!(content.contains(&decision_text), "{content}");
    let shown_scope = content
        .lines()
        .find_map(|line| line.strip_prefix("Choice c1 authorizes workspace.binding.reapprove: "))
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(shown_scope).unwrap(), scope);
    let (status, out) = f.choose("1", json!({"option_id":"c1"})).await;
    assert_eq!(status, 200, "{out}");
    let (status, out) = f.apply(f.params.clone()).await;
    assert_eq!(status, 200, "{out}");
}

impl ReapprovalFixture {
    async fn pending() -> Self {
        let f = Self::with("workspace.share.request", false).await;
        assert_eq!(f.source().await["state"], "pending");
        assert_eq!(
            f.blocker().await.as_deref(),
            Some("workspace_expansion_approval_pending")
        );
        f
    }

    async fn source(&self) -> Value {
        sqlx::query_scalar(
            "SELECT to_jsonb(w) FROM task_workspace_sources w WHERE target_project_id=$1",
        )
        .bind(self.fixture.target)
        .fetch_one(&self.fixture.c.env.env.pool)
        .await
        .unwrap()
    }

    async fn blocker(&self) -> Option<String> {
        let mut conn = self.fixture.c.env.env.pool.acquire().await.unwrap();
        let scope = aq_playbook_domain::workspace_scope::scope(
            &mut conn,
            self.fixture.c.env.lineage.project_id,
            self.fixture.c.env.lineage.task_id,
        )
        .await
        .unwrap();
        scope.blocker(true).map(str::to_owned)
    }

    async fn still_pending(&self) {
        let source = self.source().await;
        assert_eq!(source["state"], "pending", "{source}");
        assert_eq!(source["approved_by"], Value::Null, "{source}");
        self.unchanged().await;
    }
}

#[tokio::test]
async fn owner_choice_approves_exact_pending_workspace_request_and_wakes_task() {
    let mut f = ReapprovalFixture::pending().await;
    let before = f.source().await;
    let question = f.question();
    f.ask(question).await;
    // An unanswered decision does not approve the pending request.
    assert_eq!(f.apply(f.params.clone()).await.0, 403);
    f.still_pending().await;
    let (status, answer) = f.choose("1", json!({"option_id":"c1"})).await;
    assert_eq!(status, 200, "{answer}");
    let (status, out) = f.apply(f.params.clone()).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["approval"]["decision_id"], f.params["decision_id"]);
    assert_eq!(out["approval"]["decision_revision"], 2);
    assert_eq!(out["approval"]["scope"], f.approval);
    let source = &out["sources"][0];
    assert_eq!(source["state"], "approved");
    assert_eq!(source["access"], "read");
    assert_eq!(source["project_revision"], 1);
    assert_eq!(source["commit_oid"], before["commit_oid"]);
    assert_eq!(source["repository_id"], json!(f.fixture.repository));
    assert_eq!(source["approved_by"], json!(f.owner));
    // The held task's wake condition, workspace_request_approved, is satisfied.
    assert_eq!(f.blocker().await, None);
    let audits: Vec<Value> = sqlx::query_scalar(
        "SELECT target FROM command_audit WHERE command='workspace.binding.reapprove' AND decision='allow' AND target ? 'decision_id'",
    ).fetch_all(&f.fixture.c.env.env.pool).await.unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0]["decision_id"], f.params["decision_id"]);
    assert_eq!(audits[0]["decision_revision"], 2);
    assert_eq!(audits[0]["answered_by"], json!(f.owner));
    assert_eq!(audits[0]["scope"], f.approval);
    assert_eq!(audits[0]["previous"]["state"], "pending");
    // An identical retry replays the result without another audit.
    let (status, replay) = f.apply(f.params.clone()).await;
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay, out);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM command_audit WHERE command='workspace.binding.reapprove' AND target ? 'decision_id'",
    ).fetch_one(&f.fixture.c.env.env.pool).await.unwrap();
    assert_eq!(count, 1);
}

/// Self-repair R10: with the Setting on, the global supervisor grants a pending read-only
/// request itself, with no owner decision; write access still needs one.
#[tokio::test]
async fn a_supervisor_grants_a_read_only_request_when_the_setting_allows() {
    let f = ReapprovalFixture::pending().await;
    let before = f.source().await;
    let mut own = f.params.clone();
    for key in ["decision_id", "decision_revision"] {
        own.as_object_mut().unwrap().remove(key);
    }
    let (status, out) = f.apply(own.clone()).await;
    assert_eq!(status, 403, "off until the owner turns it on: {out}");
    f.still_pending().await;
    sqlx::query("UPDATE role_settings SET supervisor=jsonb_build_object('read_grants_enabled',1)")
        .execute(&f.fixture.c.env.env.pool)
        .await
        .unwrap();
    let mut write = own.clone();
    write["access"] = json!("write");
    let (status, out) = f.apply(write).await;
    assert!((400..500).contains(&status), "{status} {out}");
    f.still_pending().await;

    let (status, out) = f.apply(own.clone()).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["approval"]["decision_id"], Value::Null);
    let source = &out["sources"][0];
    assert_eq!(source["state"], "approved");
    assert_eq!(source["access"], "read");
    assert_eq!(source["commit_oid"], before["commit_oid"]);
    assert_eq!(f.blocker().await, None, "the held task wakes");
    let audits: Vec<Value> = sqlx::query_scalar(
        "SELECT target FROM command_audit WHERE command='workspace.binding.reapprove' AND decision='allow' AND target ? 'decision_id'",
    ).fetch_all(&f.fixture.c.env.env.pool).await.unwrap();
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0]["decision_id"], Value::Null);
    assert_eq!(audits[0]["previous"]["state"], "pending");
    // An identical retry replays the grant without another audit.
    let (status, replay) = f.apply(own).await;
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay, out);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM command_audit WHERE command='workspace.binding.reapprove' AND decision='allow' AND target ? 'decision_id'",
    ).fetch_one(&f.fixture.c.env.env.pool).await.unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn owner_choice_refuses_mismatched_pending_workspace_request() {
    let mut f = ReapprovalFixture::pending().await;
    let question = f.question();
    f.ask(question).await;
    let (status, answer) = f.choose("1", json!({"option_id":"c1"})).await;
    assert_eq!(status, 200, "{answer}");
    // Another task, workspace or target than the answered decision names.
    for field in ["task_id", "workspace_id", "target_project_id"] {
        let mut params = f.params.clone();
        params[field] = json!(Uuid::new_v4());
        let (status, out) = f.apply(params).await;
        // The decision lookup is bound to the exact task, workspace and
        // target; the fixture's Graph peer serves only the home task.
        assert_ne!(status, 200, "{field}: {out}");
        f.still_pending().await;
    }
    // Wider access than the read-only answer.
    let mut widened = f.params.clone();
    widened["access"] = json!("write");
    let (status, out) = f.apply(widened).await;
    assert_eq!(status, 403, "{out}");
    f.still_pending().await;
    // A pending write request is wider than the approved read scope.
    let pool = &f.fixture.c.env.env.pool;
    sqlx::query("UPDATE task_workspace_sources SET access='write' WHERE target_project_id=$1")
        .bind(f.fixture.target)
        .execute(pool)
        .await
        .unwrap();
    let (status, out) = f.apply(f.params.clone()).await;
    assert_eq!(status, 409, "{out}");
    assert!(
        out["message"]
            .as_str()
            .unwrap()
            .contains("pending workspace request does not match the approved scope"),
        "{out}"
    );
    let source = f.source().await;
    assert_eq!(source["state"], "pending", "{source}");
    assert_eq!(
        f.blocker().await.as_deref(),
        Some("workspace_expansion_approval_pending")
    );
}

#[tokio::test]
async fn owner_choice_refuses_stale_pending_workspace_request() {
    let mut f = ReapprovalFixture::pending().await;
    // The target binding moved after the request was pinned. An answer for
    // the current revision cannot approve the request's older pin.
    sqlx::query("UPDATE project_execution_bindings SET revision=2 WHERE project_id=$1")
        .bind(f.fixture.target)
        .execute(&f.fixture.c.env.env.pool)
        .await
        .unwrap();
    f.revision = 2;
    let question = f.question();
    f.ask(question).await;
    let (status, answer) = f.choose("1", json!({"option_id":"c1"})).await;
    assert_eq!(status, 200, "{answer}");
    let (status, out) = f.apply(f.params.clone()).await;
    assert_eq!(status, 409, "{out}");
    assert!(
        out["message"]
            .as_str()
            .unwrap()
            .contains("pending workspace request does not match the approved scope"),
        "{out}"
    );
    f.still_pending().await;
    // A decision answered for an earlier target revision does not apply
    // after the target moves again.
    sqlx::query("UPDATE project_execution_bindings SET revision=3 WHERE project_id=$1")
        .bind(f.fixture.target)
        .execute(&f.fixture.c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(f.apply(f.params.clone()).await.0, 403);
    f.still_pending().await;
}
