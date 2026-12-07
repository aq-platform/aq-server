//! Real database and chat router, with Discord's dispatch envelope as the peer.
use super::Fixture;
use crate::dashboard_task_knowledge::{Graph, graph_runtime, node};
use aq_server::{
    store::Role,
    test_support::{discord_fixture_dispatch, discord_fixture_prompt, owner_gate_fixture_startup},
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use std::io::Write;
use std::{os::unix::fs::OpenOptionsExt, sync::Arc};
use tower::ServiceExt;
use uuid::Uuid;

pub(super) const GUILD: &str = "101";
pub(super) const CHANNEL: &str = "202";
pub(super) const OWNER: &str = "303";
const PROMPT: &str = "404";
const OTHER_PROMPT: &str = "405";

/// The Discord binding of `owner` to the fixture guild, channel and user, with
/// a protected bot token file in `dir`.
pub(super) fn discord_config(
    owner: Uuid,
    dir: &std::path::Path,
) -> Arc<aq_notifications::discord_inbound::Config> {
    #[derive(serde::Deserialize)]
    struct Extra {
        #[serde(deserialize_with = "aq_notifications::discord_inbound::deserialize")]
        discord: Option<Arc<aq_notifications::discord_inbound::Config>>,
    }
    let key = dir.join("bot-token");
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&key)
        .unwrap();
    write!(file, "fixture-{}", Uuid::new_v4().simple()).unwrap();
    let extra: Extra = toml::from_str(&format!(
        "[discord]\nowner_id='{owner}'\nowner_issuer='dev'\nowner_subject='owner@localhost'\nguild_id='{GUILD}'\nchannel_id='{CHANNEL}'\nuser_id='{OWNER}'\ntoken_file='{}'\n",
        key.display()
    ))
    .unwrap();
    extra.discord.unwrap()
}

struct Gates {
    f: Fixture,
    graph: Graph,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
    workspace: Uuid,
    project: Uuid,
    other_project: Uuid,
}

impl Drop for Gates {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Gates {
    async fn new() -> Self {
        let mut f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
        let (graph, server, dir) = graph_runtime(&mut f.state).await;
        let discord = discord_config(f.user.id, dir.path());
        Arc::make_mut(&mut f.state.config).discord_decisions = Some(discord);
        f.app = aq_server::build_admin_router(f.state.clone());
        let (workspace, project, other_project) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for project in [project, other_project] {
            sqlx::query(
                "INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
                 VALUES($1,1,$2,1,'{}')",
            )
            .bind(project)
            .bind(json!({"enabled":true,"name":"Fixture","graph_workspace_id":workspace}))
            .execute(&f.pool)
            .await
            .unwrap();
        }
        Self {
            f,
            graph,
            server,
            _dir: dir,
            workspace,
            project,
            other_project,
        }
    }

    fn task(&self) -> aq_admission::TaskRevision {
        let id = Uuid::new_v4();
        self.graph
            .nodes
            .lock()
            .unwrap()
            .insert(id, node(id, self.workspace, "task", 1));
        aq_admission::TaskRevision {
            task_id: id,
            workspace_id: self.workspace,
            version: 1,
            content_revision: 1,
        }
    }

    async fn open(&self, project: Uuid, text: &str) -> (aq_admission::TaskRevision, Uuid) {
        let task = self.task();
        let decision = self.observe(&task, project, text).await;
        (task, decision)
    }

    async fn observe(&self, task: &aq_admission::TaskRevision, project: Uuid, text: &str) -> Uuid {
        assert!(
            owner_gate_fixture_startup(&self.f.state, task, project, text)
                .await
                .is_err()
        );
        sqlx::query_scalar("SELECT owner_gate_decision FROM task_offer_refusals WHERE task_id=$1")
            .bind(task.task_id)
            .fetch_one(&self.f.pool)
            .await
            .unwrap()
    }

    async fn event(&self, kind: &str, data: &Value) -> Option<Value> {
        discord_fixture_dispatch(&self.f.state, kind, data)
            .await
            .unwrap()
    }

    async fn replies(&self, disposition: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM owner_gate_replies WHERE disposition=$1")
            .bind(disposition)
            .fetch_one(&self.f.pool)
            .await
            .unwrap()
    }

    async fn notices(&self, project: Uuid) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM mailbox_messages m JOIN supervisor_conversation_ids c
             ON c.inbox_id=m.thread_id WHERE c.project_id=$1 AND m.body LIKE 'Owner decision %'",
        )
        .bind(project)
        .fetch_one(&self.f.pool)
        .await
        .unwrap()
    }

    fn reply_path(&self, decision: Uuid) -> String {
        format!(
            "/api/human/conversations/{}/decisions/{decision}/reply",
            self.f.conversation
        )
    }
}

pub(super) fn button(id: u64, prompt: &str, decision: Uuid, revision: i64, choice: &str) -> Value {
    json!({
        "id":id.to_string(), "guild_id":GUILD, "channel_id":CHANNEL, "type":3,
        "member":{"user":{"id":OWNER}},"message":{"id":prompt},
        "token":format!("test-{}", Uuid::new_v4().simple()),
        "data":{"component_type":2,"custom_id":format!("aq-gate/{decision}/{revision}/{choice}")}
    })
}

pub(super) fn threaded(id: u64, prompt: &str, content: &str) -> Value {
    json!({"id":id.to_string(),"guild_id":GUILD,"channel_id":prompt,
           "author":{"id":OWNER},"type":0,"content":content})
}

#[tokio::test]
async fn discord_button_binds_owner_origin_revision_and_subject_and_releases_only_its_gate() {
    let g = Gates::new().await;
    let text = "a".repeat(5000);
    let (task, decision) = g.open(g.project, &text).await;
    let (_, other) = g.open(g.other_project, &text).await;
    discord_fixture_prompt(&g.f.state, decision, PROMPT).await;
    discord_fixture_prompt(&g.f.state, other, OTHER_PROMPT).await;
    let click = button(500, PROMPT, decision, 1, "allow");
    for (pointer, wrong) in [
        ("/guild_id", json!("777")),
        ("/channel_id", json!("777")),
        ("/member/user/id", json!("777")),
        ("/message/id", json!(OTHER_PROMPT)),
    ] {
        let mut forged = click.clone();
        *forged.pointer_mut(pointer).unwrap() = wrong;
        assert!(g.event("INTERACTION_CREATE", &forged).await.is_none());
    }
    assert_eq!(g.replies("stale").await, 0);
    let stale = button(501, PROMPT, decision, 2, "allow");
    assert_eq!(
        g.event("INTERACTION_CREATE", &stale).await.unwrap()["disposition"],
        "stale"
    );

    // The authorization is pinned to the current AQ account binding, in
    // addition to the Discord identity checked above.
    sqlx::query("UPDATE users SET subject='rebound-owner' WHERE id=$1")
        .bind(g.f.user.id)
        .execute(&g.f.pool)
        .await
        .unwrap();
    let error = discord_fixture_dispatch(&g.f.state, "INTERACTION_CREATE", &click)
        .await
        .unwrap_err();
    assert_eq!(error.status(), StatusCode::FORBIDDEN);
    sqlx::query("UPDATE users SET subject='owner@localhost' WHERE id=$1")
        .bind(g.f.user.id)
        .execute(&g.f.pool)
        .await
        .unwrap();

    sqlx::query("UPDATE project_execution_bindings SET paused='{}' WHERE project_id=$1")
        .bind(g.project)
        .execute(&g.f.pool)
        .await
        .unwrap();
    let (first, repeat) = tokio::join!(
        g.event("INTERACTION_CREATE", &click),
        g.event("INTERACTION_CREATE", &click)
    );
    let receipt = first.unwrap();
    assert_eq!(Some(receipt.clone()), repeat);
    assert_eq!(receipt["disposition"], "released");
    assert!(
        receipt["acknowledgment"]
            .as_str()
            .unwrap()
            .contains("project execution is paused")
    );
    assert_eq!(g.replies("released").await, 1);
    assert_eq!(g.notices(g.project).await, 1);
    assert_eq!(g.notices(g.other_project).await, 0);
    let changed = button(500, PROMPT, decision, 1, "keep_blocked");
    let error = discord_fixture_dispatch(&g.f.state, "INTERACTION_CREATE", &changed)
        .await
        .unwrap_err();
    assert_eq!(error.status(), StatusCode::CONFLICT);
    assert_eq!(
        g.event(
            "INTERACTION_CREATE",
            &button(502, PROMPT, decision, 1, "allow")
        )
        .await
        .unwrap()["disposition"],
        "stale"
    );

    assert!(
        owner_gate_fixture_startup(&g.f.state, &task, g.project, &text)
            .await
            .unwrap()
            > 4096
    );
    // An unrelated refusal and the pause are still present. Equal-sized
    // changed input also needs its own exception.
    assert!(
        owner_gate_fixture_startup(&g.f.state, &task, g.project, &"b".repeat(5000))
            .await
            .is_err()
    );
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task_offer_refusals WHERE owner_gate_decision=$1")
            .bind(other)
            .fetch_one(&g.f.pool)
            .await
            .unwrap();
    assert_eq!(remaining, 1);
    let audited: Value = sqlx::query_scalar(
        "SELECT origin FROM owner_gate_replies WHERE source='discord_button' AND event_id='500' AND owner_id=$1",
    ).bind(g.f.user.id).fetch_one(&g.f.pool).await.unwrap();
    assert_eq!(audited["prompt_message_id"], PROMPT);
    assert_eq!(audited["discord_user"], OWNER);
    assert!(
        sqlx::query("UPDATE owner_gate_replies SET choice='keep_blocked' WHERE event_id='500'")
            .execute(&g.f.pool)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn discord_thread_and_supervisor_chat_share_the_revision_checked_action() {
    let g = Gates::new().await;
    let text = "t".repeat(5000);
    let (task, decision) = g.open(g.project, &text).await;
    let (mut other_task, other) = g.open(g.other_project, &text).await;
    discord_fixture_prompt(&g.f.state, decision, PROMPT).await;
    assert!(
        g.event("MESSAGE_CREATE", &threaded(601, CHANNEL, "go ahead"))
            .await
            .is_none()
    );
    assert!(
        g.event("MESSAGE_CREATE", &threaded(602, "999", "go ahead"))
            .await
            .is_none()
    );
    for (id, text) in [
        (603, "go ahead or keep blocked"),
        (604, "go ahead if the checks pass"),
    ] {
        let receipt = g
            .event("MESSAGE_CREATE", &threaded(id, PROMPT, text))
            .await
            .unwrap();
        assert_eq!(receipt["disposition"], "clarify");
    }
    let thread = threaded(605, PROMPT, "Yes, go ahead!");
    let receipt = g.event("MESSAGE_CREATE", &thread).await.unwrap();
    assert_eq!(receipt["disposition"], "released");
    assert_eq!(g.event("MESSAGE_CREATE", &thread).await.unwrap(), receipt);
    assert_eq!(g.notices(g.project).await, 1);
    assert!(
        owner_gate_fixture_startup(&g.f.state, &task, g.project, &text)
            .await
            .is_ok()
    );

    let list = format!("/api/human/conversations/{}/decisions", g.f.conversation);
    let (status, data) = g.f.human("GET", &list, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["items"].as_array().unwrap().len(), 1);
    assert_eq!(data["items"][0]["decision_id"], json!(other));
    assert_eq!(data["items"][0]["choices"].as_array().unwrap().len(), 2);

    let operation = Uuid::new_v4();
    let reply = json!({"operation_id":operation,"expected_revision":1,"text":"Go ahead"});
    let wrong_conversation: Uuid = sqlx::query_scalar(
        "SELECT conversation_id FROM supervisor_conversation_ids WHERE project_id=$1",
    )
    .bind(g.project)
    .fetch_one(&g.f.pool)
    .await
    .unwrap();
    let wrong = format!("/api/human/conversations/{wrong_conversation}/decisions/{other}/reply");
    assert_eq!(
        g.f.human("POST", &wrong, Some(reply.clone())).await.0,
        StatusCode::NOT_FOUND
    );

    let viewer = "viewer@localhost";
    g.f.state
        .store
        .invite_user(viewer, Role::Viewer, (g.f.state.clock)())
        .await
        .unwrap();
    let response =
        g.f.app
            .clone()
            .oneshot(
                Request::post(g.reply_path(other))
                    .header("content-type", "application/json")
                    .header("x-aq-dev-email", viewer)
                    .header("x-aq-request", "1")
                    .body(Body::from(reply.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let mut delegated = Request::post(g.reply_path(other))
        .header("content-type", "application/json")
        .header("x-aq-request", "1")
        .body(Body::from(reply.to_string()))
        .unwrap();
    delegated
        .extensions_mut()
        .insert(aq_supervisor_control::read::ReadOwner {
            id: g.f.user.id,
            email: g.f.user.email.clone(),
            issuer: g.f.user.issuer.clone(),
            subject: g.f.user.subject.clone(),
        });
    assert_eq!(
        g.f.app.clone().oneshot(delegated).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    // The task can change in Graph before the scheduler sees a new refusal.
    g.graph.nodes.lock().unwrap().insert(
        other_task.task_id,
        node(other_task.task_id, g.workspace, "task", 2),
    );
    let (status, stale) = g.f.human("POST", &g.reply_path(other), Some(reply)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stale["disposition"], "stale");
    assert_eq!(g.notices(g.other_project).await, 0);
    other_task.version = 2;
    other_task.content_revision = 2;
    let current = g.observe(&other_task, g.other_project, &text).await;
    assert_ne!(current, other);
    let reply =
        json!({"operation_id":Uuid::new_v4(),"expected_revision":1,"text":"Please go ahead"});
    let (status, receipt) =
        g.f.human("POST", &g.reply_path(current), Some(reply.clone()))
            .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(receipt["disposition"], "released");
    assert_eq!(
        g.f.human("POST", &g.reply_path(current), Some(reply))
            .await
            .1,
        receipt
    );
    assert_eq!(g.notices(g.other_project).await, 1);
    assert_eq!(g.replies("released").await, 2);
}

#[tokio::test]
async fn non_waivable_refusal_invalidates_the_prompt_and_hard_cap_has_no_decision() {
    let g = Gates::new().await;
    let text = "t".repeat(5000);
    let (task, decision) = g.open(g.project, &text).await;
    discord_fixture_prompt(&g.f.state, decision, PROMPT).await;
    let approvals = g.replies("released").await;
    assert!(
        owner_gate_fixture_startup(&g.f.state, &task, g.project, &"x".repeat(1024 * 1024))
            .await
            .is_err()
    );
    let attached: Option<Uuid> =
        sqlx::query_scalar("SELECT owner_gate_decision FROM task_offer_refusals WHERE task_id=$1")
            .bind(task.task_id)
            .fetch_one(&g.f.pool)
            .await
            .unwrap();
    assert!(attached.is_none());
    let click = button(600, PROMPT, decision, 1, "allow");
    assert_eq!(
        g.event("INTERACTION_CREATE", &click).await.unwrap()["disposition"],
        "stale"
    );
    assert_eq!(g.replies("released").await, approvals);
    assert_eq!(g.notices(g.project).await, 0);

    let (task, decision) = g.open(g.project, &text).await;
    discord_fixture_prompt(&g.f.state, decision, OTHER_PROMPT).await;
    let keep = button(601, OTHER_PROMPT, decision, 1, "keep_blocked");
    assert_eq!(
        g.event("INTERACTION_CREATE", &keep).await.unwrap()["disposition"],
        "kept"
    );
    assert_eq!(
        g.event(
            "INTERACTION_CREATE",
            &button(602, OTHER_PROMPT, decision, 1, "allow")
        )
        .await
        .unwrap()["disposition"],
        "stale"
    );
    assert_eq!(g.observe(&task, g.project, &text).await, decision);
    assert_eq!(g.notices(g.project).await, 0);
}
