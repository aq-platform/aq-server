//! Global tools and two-channel delegation, with database fixtures and no CLI.
use super::{
    Fixture,
    inbox::{inbox_mail, inbox_thread, running},
};
use aq_supervisor_control::{
    Auth, Service,
    owner::{self, DELEGATED_OWNER},
};
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

pub(super) fn routes(f: &Fixture) -> (Router, Router) {
    let owner_id = f.user.id;
    let auth: Auth = Arc::new(move |headers| {
        Box::pin(async move {
            let delegated = DELEGATED_OWNER.try_with(|o| o.id).ok();
            if delegated == Some(owner_id)
                || headers
                    .get("x-test-owner")
                    .is_some_and(|v| v == owner_id.to_string().as_str())
            {
                Ok(owner_id)
            } else {
                Err(aq_manual_sessions::Error(
                    StatusCode::UNAUTHORIZED,
                    "Owner required",
                ))
            }
        })
    });
    let owner = Service::new(f.pool.clone(), auth).routes();
    let machine = owner::routes(owner.clone(), f.pool.clone(), Arc::new(|| 1_000_000));
    (owner, machine)
}
pub(super) async fn call(
    app: &Router,
    method: &str,
    path: &str,
    auth: (&str, &str),
    value: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(auth.0, auth.1)
        .header("content-type", "application/json")
        .body(Body::from(value.map(|v| v.to_string()).unwrap_or_default()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
pub(super) async fn project(f: &Fixture, label: &str) -> Uuid {
    let project = Uuid::new_v4();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')")
        .bind(project).bind(json!({"name":label})).execute(&f.pool).await.unwrap();
    sqlx::query_scalar(
        "SELECT conversation_id FROM supervisor_conversation_ids WHERE project_id=$1",
    )
    .bind(project)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

pub(super) async fn session_token(f: &Fixture, conversation: Uuid) -> String {
    sqlx::query("UPDATE supervisor_controls SET enabled=true,approved_by=$2,profile='{}' WHERE conversation_id=$1")
        .bind(conversation).bind(f.user.id).execute(&f.pool).await.unwrap();
    let instance = Uuid::new_v4();
    sqlx::query("INSERT INTO supervisor_sessions(conversation_id,instance_id,phase,harness,provider,model,reasoning,cli_session_id,started_at_ms,heartbeat_at_ms) VALUES($1,$2,'running','claude','anthropic','fixture','default','fixture',999000,1000000)")
        .bind(conversation).bind(instance).execute(&f.pool).await.unwrap();
    aq_supervisor_control::session::issue_credential(&f.pool, conversation, instance, 60000, 999000)
        .await
        .map_err(|error| error.1)
        .unwrap()
}

#[tokio::test]
async fn global_and_owner_inspect_bounded_state_nudge_and_request_restart() {
    let f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    let token = session_token(&f, f.conversation).await;
    let target = project(&f, "Museum").await;
    let actor: Uuid =
        sqlx::query_scalar("SELECT actor_id FROM supervisor_controls WHERE conversation_id=$1")
            .bind(target)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("UPDATE supervisor_controls SET enabled=true,approved_by=$2,profile='{}' WHERE conversation_id=$1")
        .bind(target).bind(f.user.id).execute(&f.pool).await.unwrap();
    sqlx::query("INSERT INTO supervisor_sessions(conversation_id,instance_id,phase,harness,provider,model,reasoning,cli_session_id,started_at_ms,heartbeat_at_ms,notes,terminal_tail) VALUES($1,$2,'running','claude','anthropic','fixture','default','fixture',100,200,'Checking museum merge queue','working on museum')")
        .bind(target).bind(Uuid::new_v4()).execute(&f.pool).await.unwrap();
    let first = inbox_mail(&f, target, "unread", 100).await;
    let read = inbox_mail(&f, target, "read", 101).await;
    sqlx::query("INSERT INTO supervisor_inbox_receipts(message_id,disposition,acknowledged_at_ms) VALUES($1,'read',102)")
        .bind(read).execute(&f.pool).await.unwrap();
    for at in 1..=3 {
        sqlx::query("INSERT INTO command_audit(audit_id,recorded_at_ms,caller_kind,caller_id,command,decision,request_id) VALUES($1,$2,'supervisor',$3,'task.list','allow',$4)")
            .bind(Uuid::new_v4()).bind(at).bind(actor).bind(Uuid::new_v4()).execute(&f.pool).await.unwrap();
    }
    let (mut limits, revision) = aq_role_settings::supervisor_limits(&f.pool).await.unwrap();
    limits.inspect_actions = 2;
    aq_role_settings::save_supervisor_limits(
        aq_role_settings::Writer::new(&f.pool, f.user.id, 1000).edit(revision, Uuid::new_v4()),
        &limits,
    )
    .await
    .unwrap();
    let (owner, machine) = routes(&f);
    let path = format!("/api/supervisors/{target}/inspect");
    let bearer = format!("Bearer {token}");
    let (status, out) = call(
        &machine,
        "GET",
        &format!("{}{path}", owner::PREFIX),
        ("authorization", &bearer),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["session"]["phase"], "running");
    assert_eq!(out["notes"], "Checking museum merge queue");
    assert_eq!(out["terminal_tail"], "working on museum");
    assert_eq!(out["unread_inbox"]["count"], 1);
    assert_eq!(out["unread_inbox"]["oldest_at_ms"], 100);
    assert_eq!(out["actions"].as_array().unwrap().len(), 2);
    assert_eq!(out["actions"][0]["recorded_at_ms"], 3);
    assert_eq!(out["last_command_at_ms"], 3);
    assert_eq!(
        call(
            &owner,
            "GET",
            &path,
            ("x-test-owner", &f.user.id.to_string()),
            None
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(&owner, "GET", &path, ("authorization", &bearer), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    for (verb, body) in [
        (
            "nudge",
            json!({"operation_id":Uuid::new_v4(),"body":"Check stuck work"}),
        ),
        (
            "restart",
            json!({"operation_id":Uuid::new_v4(),"fresh":true}),
        ),
    ] {
        let path = format!("{}/api/supervisors/{target}/{verb}", owner::PREFIX);
        let result = call(
            &machine,
            "POST",
            &path,
            ("authorization", &bearer),
            Some(body.clone()),
        )
        .await;
        assert_eq!(result.0, StatusCode::OK, "{}", result.1);
        assert_eq!(
            call(
                &machine,
                "POST",
                &path,
                ("authorization", &bearer),
                Some(body)
            )
            .await,
            result,
            "replay is exact"
        );
    }
    let inbox = inbox_thread(&f, target).await;
    let (thread, sender): (Uuid, Value) = sqlx::query_as(
        "SELECT thread_id,sender FROM mailbox_messages WHERE body='Check stuck work'",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(thread, inbox);
    assert_eq!(sender["component"], "supervisor.nudge");
    let request: Value = sqlx::query_scalar(
        "SELECT restart_request FROM supervisor_controls WHERE conversation_id=$1",
    )
    .bind(target)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(request["fresh"], true);
    assert_eq!(request["requested_by"], json!(f.user.id));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM mailbox_messages WHERE thread_id=$1")
        .bind(target)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "internal tools do not post to owner chat");
    assert!(!first.is_nil());
}

#[tokio::test]
async fn project_supervisor_is_refused_all_global_tools() {
    let (f, token) = running(Some(Uuid::new_v4())).await;
    let (_, machine) = routes(&f);
    let bearer = format!("Bearer {token}");
    for (verb, method, body) in [
        ("inspect", "GET", None),
        (
            "nudge",
            "POST",
            Some(json!({"operation_id":Uuid::new_v4(),"body":"no"})),
        ),
        (
            "restart",
            "POST",
            Some(json!({"operation_id":Uuid::new_v4(),"fresh":false})),
        ),
    ] {
        let path = format!(
            "{}/api/supervisors/{}/{verb}",
            owner::PREFIX,
            f.conversation
        );
        assert_eq!(
            call(&machine, method, &path, ("authorization", &bearer), body)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
    }
}

#[tokio::test]
async fn global_delegates_to_each_project_and_posts_one_combined_report() {
    let f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    let machine = aq_server::commands::mount(
        f.app.clone(),
        f.state.clone(),
        aq_server::commands::Listener::Machine,
    );
    let global = f.conversation;
    let token = session_token(&f, global).await;
    let targets = [project(&f, "Museum").await, project(&f, "Archive").await];
    for target in targets {
        let body = json!({"operation_id":Uuid::new_v4(),"message_id":Uuid::new_v4(),"thread_id":target,"recipient":{"kind":"global_supervisor","conversation_id":target},"body":"Check for stuck work; reply by mail."});
        let send_request = json!({"operation_id":body["operation_id"],"params":{
            "message_id":body["message_id"],"thread_id":body["thread_id"],
            "recipient":body["recipient"],"body":body["body"]
        }});
        let sent = call(
            &machine,
            "POST",
            "/api/v1/commands/message.send",
            ("authorization", &format!("Bearer {token}")),
            Some(send_request.clone()),
        )
        .await;
        assert_eq!(sent.0, StatusCode::OK, "{}", sent.1);
        assert_eq!(
            call(
                &machine,
                "POST",
                "/api/v1/commands/message.send",
                ("authorization", &format!("Bearer {token}")),
                Some(send_request)
            )
            .await,
            sent
        );
        let inbox = inbox_thread(&f, target).await;
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM mailbox_messages WHERE thread_id=$1")
                .bind(inbox)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(count, 1);
    }
    for target in targets {
        let project_id: Uuid = sqlx::query_scalar(
            "SELECT project_id FROM supervisor_conversation_ids WHERE conversation_id=$1",
        )
        .bind(target)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        let scoped = session_token(&f, target).await;
        let reply = |to| json!({"operation_id":Uuid::new_v4(),"message_id":Uuid::new_v4(),"thread_id":to,"recipient":{"kind":"global_supervisor","conversation_id":to},"body":format!("Checked {project_id}: no stuck work.")});
        let mut reply_request = reply(global);
        let operation = reply_request
            .as_object_mut()
            .unwrap()
            .remove("operation_id")
            .unwrap();
        let result = call(
            &machine,
            "POST",
            "/api/v1/commands/message.send",
            ("authorization", &format!("Bearer {scoped}")),
            Some(json!({"operation_id":operation,"params":reply_request})),
        )
        .await;
        assert_eq!(result.0, StatusCode::OK, "{}", result.1);
        // Both directions explain rejected correlation threads and incomplete
        // send payloads on the public command surface, before admitting mail.
        for (sender, destination) in [(&token, target), (&scoped, global)] {
            let mut invalid = reply(destination);
            invalid["thread_id"] = json!(Uuid::new_v4());
            let (status, error) =
                crate::common::supervisor::supervised(&machine, sender, "message.send", invalid)
                    .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
            assert!(
                error
                    .to_string()
                    .contains("thread_id to equal recipient.conversation_id"),
                "{error}"
            );
            let mut incomplete = reply(destination);
            incomplete.as_object_mut().unwrap().remove("message_id");
            let (status, error) =
                crate::common::supervisor::supervised(&machine, sender, "message.send", incomplete)
                    .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
            assert!(
                error
                    .to_string()
                    .contains("message_id, thread_id, recipient and body"),
                "{error}"
            );
            assert!(
                error.to_string().contains("kind: global_supervisor"),
                "{error}"
            );
        }
        let other = targets.into_iter().find(|id| *id != target).unwrap();
        assert_eq!(
            f.post("/v1/supervisor/messages/send", Some(&scoped), reply(other))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }
    let (status,page)=f.post("/v1/supervisor/inbox",Some(&token),json!({"recipient":{"kind":"global_supervisor","conversation_id":global},"after":"0","limit":10})).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let replies = page["messages"].as_array().unwrap();
    assert_eq!(replies.len(), 2);
    assert!(
        replies
            .iter()
            .all(|r| r["body"].as_str().unwrap().contains("no stuck work"))
    );
    let senders: Vec<Uuid> = replies
        .iter()
        .map(|r| serde_json::from_value(r["sender"]["conversation_id"].clone()).unwrap())
        .collect();
    assert!(
        targets.iter().all(|target| senders.contains(target)),
        "reply addresses identify each project"
    );
    let before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM supervisor_posts WHERE conversation_id=$1")
            .bind(global)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(before, 0);
    assert_eq!(
        f.post(
            "/v1/supervisor/post",
            Some(&token),
            json!({"body":"Museum: checked. Archive: checked. No stuck work."})
        )
        .await
        .0,
        StatusCode::OK
    );
    let after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM supervisor_posts WHERE conversation_id=$1")
            .bind(global)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(after, 1);
}

#[test]
fn inspect_text_bounds_preserve_utf8_and_the_newest_terminal_lines() {
    use aq_supervisor_control::global_tools::{bounded_text, terminal_tail};
    assert_eq!(bounded_text("ééé", 5), "éé");
    assert_eq!(
        terminal_tail("old\nsecond\nnewest", 2, 100),
        "second\nnewest"
    );
    assert_eq!(terminal_tail("old\nééé", 2, 5), "éé");
}

#[tokio::test]
async fn nudge_accepts_a_mailbox_sized_body_with_json_escaping() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://unused/test")
        .unwrap();
    let auth: Auth = Arc::new(|_| {
        Box::pin(async {
            Err(aq_manual_sessions::Error(
                StatusCode::UNAUTHORIZED,
                "Owner required",
            ))
        })
    });
    let routes = Service::new(pool, auth).routes();
    let path = format!("/api/supervisors/{}/nudge", Uuid::new_v4());
    // No database is needed: reaching owner authorization proves that JSON
    // extraction accepted the whole protocol-sized body and its envelope.
    let result = call(
        &routes,
        "POST",
        &path,
        ("authorization", "fixture"),
        Some(json!({
            "operation_id": Uuid::new_v4(), "body": "\"".repeat(16384),
        })),
    )
    .await;
    assert_eq!(result.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_supervisor_renews_itself_and_no_other() {
    let (f, token) = running(None).await;
    let other = project(&f, "Other").await;
    sqlx::query("UPDATE supervisor_controls SET enabled=true,approved_by=$2,profile='{}' WHERE conversation_id=ANY($1)")
        .bind(vec![f.conversation, other])
        .bind(f.user.id)
        .execute(&f.pool)
        .await
        .unwrap();
    let pending = |conversation: Uuid| {
        sqlx::query_scalar::<_, Option<Value>>(
            "SELECT restart_request FROM supervisor_controls WHERE conversation_id=$1",
        )
        .bind(conversation)
        .fetch_one(&f.pool)
    };
    // The request cannot name another supervisor; the credential names the caller.
    let (status, _) = f
        .post(
            "/v1/supervisor/renew",
            Some(&token),
            json!({"operation_id":Uuid::new_v4(),"conversation_id":other}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let renew = json!({"operation_id":Uuid::new_v4()});
    let result = f
        .post("/v1/supervisor/renew", Some(&token), renew.clone())
        .await;
    assert_eq!(result.0, StatusCode::OK, "{}", result.1);
    assert_eq!(
        f.post("/v1/supervisor/renew", Some(&token), renew.clone())
            .await,
        result,
        "replay is exact"
    );
    let own = pending(f.conversation).await.unwrap().unwrap();
    assert_eq!(own["operation_id"], renew["operation_id"]);
    assert_eq!((&own["renew"], &own["fresh"]), (&json!(true), &json!(true)));
    assert!(pending(other).await.unwrap().is_none());
    // A second request waits until the controller has taken the first.
    let (status, _) = f
        .post(
            "/v1/supervisor/renew",
            Some(&token),
            json!({"operation_id":Uuid::new_v4()}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
}
