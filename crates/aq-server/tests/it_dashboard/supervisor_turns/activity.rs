//! `supervisor.activity` over the database: scope authorization through the
//! owner bridge, the heartbeat projection and names-only recent actions.
use super::{
    Fixture,
    global_tools::{call, project, routes, session_token},
};
use aq_supervisor_control::owner;
use axum::http::StatusCode;
use serde_json::Value;
use uuid::Uuid;

const SECRET: &str = "owner-wrote-this-private-text";

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
async fn beat(f: &Fixture, conversation: Uuid, at: i64, idle: Option<i64>) {
    sqlx::query("UPDATE supervisor_sessions SET heartbeat_at_ms=$2,idle_since_ms=$3,terminal_tail=$4,notes=$4 WHERE conversation_id=$1")
        .bind(conversation).bind(at).bind(idle).bind(SECRET).execute(&f.pool).await.unwrap();
}
async fn audit(
    f: &Fixture,
    conversation: Uuid,
    command: &str,
    at: i64,
    decision: &str,
    target: Value,
) {
    let actor: Uuid =
        sqlx::query_scalar("SELECT actor_id FROM supervisor_controls WHERE conversation_id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let reason = (decision == "deny").then_some("owner_only");
    sqlx::query("INSERT INTO command_audit(audit_id,recorded_at_ms,caller_kind,caller_id,command,target,decision,reason_code,request_id) VALUES($1,$2,'supervisor',$3,$4,$5,$6,$7,$1)")
        .bind(Uuid::new_v4()).bind(at).bind(actor).bind(command).bind(target).bind(decision).bind(reason)
        .execute(&f.pool).await.unwrap();
}
fn path(conversation: Uuid) -> String {
    format!("/api/supervisors/{conversation}/activity")
}

#[tokio::test]
async fn each_scope_reads_its_own_activity_and_the_global_scope_needs_global_permission() {
    let f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    let global = f.conversation;
    let global_token = session_token(&f, global).await;
    let museum = project(&f, "Museum").await;
    let archive = project(&f, "Archive").await;
    let museum_token = session_token(&f, museum).await;
    let at = now();
    for conversation in [global, museum] {
        beat(&f, conversation, at, None).await;
    }
    let (owner_app, machine) = routes(&f);
    let bridged = |token: &str, conversation: Uuid| {
        let (machine, token) = (machine.clone(), format!("Bearer {token}"));
        async move {
            call(
                &machine,
                "GET",
                &format!("{}{}", owner::PREFIX, path(conversation)),
                ("authorization", &token),
                None,
            )
            .await
        }
    };
    // A project supervisor reads its own conversation, not the global one or
    // another project's.
    let (status, own) = bridged(&museum_token, museum).await;
    assert_eq!(status, StatusCode::OK, "{own}");
    assert_eq!(own["scope"]["kind"], "project_supervisor");
    assert_eq!(own["scope"]["conversation_id"], museum.to_string());
    for other in [global, archive] {
        assert_eq!(
            bridged(&museum_token, other).await.0,
            StatusCode::FORBIDDEN,
            "{other}"
        );
    }
    assert_eq!(
        bridged(&museum_token, Uuid::new_v4()).await.0,
        StatusCode::NOT_FOUND
    );
    // The global supervisor and the owner read every scope.
    for conversation in [global, museum, archive] {
        let (status, out) = bridged(&global_token, conversation).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        let owner_id = f.user.id.to_string();
        let (status, direct) = call(
            &owner_app,
            "GET",
            &path(conversation),
            ("x-test-owner", &owner_id),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{direct}");
        assert_eq!(direct["scope"], out["scope"]);
    }
    let (_, global_read) = bridged(&global_token, global).await;
    assert_eq!(global_read["scope"]["kind"], "global_supervisor");
    assert!(global_read["scope"]["project_id"].is_null());
    // The owner app itself needs the owner: a supervisor bearer is refused.
    assert_eq!(
        call(
            &owner_app,
            "GET",
            &path(global),
            ("authorization", &format!("Bearer {global_token}")),
            None
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    // No session yet: disconnected, with no instance.
    let (_, archive_read) = bridged(&global_token, archive).await;
    assert_eq!(archive_read["activity"], "disconnected");
    assert!(archive_read["session_instance_id"].is_null());
}

#[tokio::test]
async fn activity_follows_heartbeats_and_commands_and_names_only_actions() {
    let f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    let museum = project(&f, "Museum").await;
    let token = session_token(&f, museum).await;
    let (_, machine) = routes(&f);
    let read = || {
        let (machine, token) = (machine.clone(), format!("Bearer {token}"));
        async move {
            let (status, out) = call(
                &machine,
                "GET",
                &format!("{}{}", owner::PREFIX, path(museum)),
                ("authorization", &token),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{out}");
            out
        }
    };
    let at = now();
    beat(&f, museum, at - 1_000, None).await;
    let out = read().await;
    assert_eq!(out["activity"], "working");
    assert_eq!(out["source"], "heartbeat");
    assert_eq!(out["freshness"], "fresh");
    assert_eq!(out["phase"], "running");
    assert!(out["session_instance_id"].is_string());
    // Observed input consumption.
    audit(
        &f,
        museum,
        "message.inbox",
        now(),
        "allow",
        serde_json::json!({}),
    )
    .await;
    // Admission alone is not evidence: no receipt, so no reading label.
    assert_eq!(read().await["activity"], "working");
    let message = super::inbox::inbox_mail(&f, museum, SECRET, now()).await;
    sqlx::query("INSERT INTO supervisor_inbox_receipts(message_id,disposition,acknowledged_at_ms) VALUES($1,'received',$2)")
        .bind(message).bind(now()).execute(&f.pool).await.unwrap();
    assert_eq!(read().await["activity"], "working");
    sqlx::query("UPDATE supervisor_inbox_receipts SET disposition='read',acknowledged_at_ms=$2 WHERE message_id=$1")
        .bind(message).bind(now()).execute(&f.pool).await.unwrap();
    // A receipt alone is not used: its timestamp can also reflect a later
    // delivery-only acknowledgement. Only the successful read records input.
    assert_eq!(read().await["activity"], "working");
    sqlx::query("UPDATE supervisor_sessions SET input_consumed_at_ms=$2 WHERE conversation_id=$1")
        .bind(museum)
        .bind(now())
        .execute(&f.pool)
        .await
        .unwrap();
    let out = read().await;
    assert_eq!(out["activity"], "reading");
    assert_eq!(out["source"], "inferred");
    // An in-flight gh call names its allowlisted tool, never its arguments.
    audit(
        &f,
        museum,
        "gh",
        now() + 1,
        "allow",
        serde_json::json!({"argv":["pr","comment","--body",SECRET],"exit_code":null}),
    )
    .await;
    let out = read().await;
    assert_eq!(out["activity"], "running_tool");
    assert_eq!(out["tool_name"], "gh");
    // A refused command and a post: the post answers the owner.
    audit(
        &f,
        museum,
        "task.show",
        now() + 2,
        "deny",
        serde_json::json!({"kind":"task"}),
    )
    .await;
    audit(
        &f,
        museum,
        "supervisor.post",
        now() + 3,
        "allow",
        serde_json::json!({}),
    )
    .await;
    assert_ne!(read().await["activity"], "idle");
    let reply = super::inbox::inbox_mail(&f, museum, SECRET, now() + 4).await;
    sqlx::query("UPDATE mailbox_messages SET thread_id=$2 WHERE message_id=$1")
        .bind(reply)
        .bind(museum)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO supervisor_posts(message_id,conversation_id,anchor) VALUES($1,$2,1)")
        .bind(reply)
        .bind(museum)
        .execute(&f.pool)
        .await
        .unwrap();
    let out = read().await;
    assert_eq!(out["activity"], "idle");
    let names: Vec<(&str, &str)> = out["recent_actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            (
                a["command_name"].as_str().unwrap(),
                a["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        names,
        [
            ("supervisor.post", "ok"),
            ("task.show", "refused"),
            ("gh", "ok"),
            ("message.inbox", "ok")
        ]
    );
    let text = out.to_string();
    for leak in [SECRET, "argv", "target", "request_id"] {
        assert!(!text.contains(leak), "{leak} in {text}");
    }
    // Bounded: twelve more commands, ten returned.
    for i in 0..12 {
        audit(
            &f,
            museum,
            "task.list",
            now() + 10 + i,
            "allow",
            serde_json::json!({}),
        )
        .await;
    }
    assert_eq!(read().await["recent_actions"].as_array().unwrap().len(), 10);
    // The controller observed the CLI idle after all of it.
    beat(&f, museum, now() + 100, Some(now())).await;
    let out = read().await;
    assert_eq!(
        (out["activity"].as_str(), out["source"].as_str()),
        (Some("idle"), Some("heartbeat"))
    );
    // Heartbeats lapse: stale, then disconnected.
    let stale_ms = 120_000;
    beat(&f, museum, now() - stale_ms - 5_000, None).await;
    let out = read().await;
    assert_eq!(
        (out["activity"].as_str(), out["freshness"].as_str()),
        (Some("unknown"), Some("stale"))
    );
    beat(&f, museum, now() - 2 * stale_ms - 5_000, None).await;
    let out = read().await;
    assert_eq!(
        (out["activity"].as_str(), out["freshness"].as_str()),
        (Some("disconnected"), Some("disconnected"))
    );
}

#[tokio::test]
async fn only_successful_input_reads_refresh_consumption() {
    let (f, token) = super::inbox::running(None).await;
    let conversation = f.conversation;
    let inbox = super::inbox::inbox_thread(&f, conversation).await;
    let recipient = serde_json::json!({"kind":"global_supervisor","conversation_id":conversation});
    let observed = || async {
        sqlx::query_scalar::<_, Option<i64>>(
            "SELECT input_consumed_at_ms FROM supervisor_sessions WHERE conversation_id=$1",
        )
        .bind(conversation)
        .fetch_one(&f.pool)
        .await
        .unwrap()
    };
    assert_eq!(observed().await, None);
    let list = serde_json::json!({"recipient":recipient,"after":"0","limit":10,"thread_id":inbox});
    let (status, page) = f
        .post("/v1/supervisor/inbox", Some(&token), list.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page["messages"].as_array().unwrap().is_empty());
    assert_eq!(observed().await, None);
    let message = super::inbox::inbox_mail(&f, conversation, SECRET, now()).await;
    let (status, _) = f.post("/v1/supervisor/inbox", Some(&token), list).await;
    assert_eq!(status, StatusCode::OK);
    assert!(observed().await.is_some());
    sqlx::query(
        "UPDATE supervisor_sessions SET input_consumed_at_ms=NULL WHERE conversation_id=$1",
    )
    .bind(conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    let body = serde_json::json!({"recipient":recipient,"message_id":message,"offset":"9999","max_bytes":10});
    let (status, _) = f
        .post("/v1/supervisor/inbox/body", Some(&token), body.clone())
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(observed().await, None);
    let mut empty = body.clone();
    empty["offset"] = serde_json::json!(SECRET.len().to_string());
    let (status, _) = f
        .post("/v1/supervisor/inbox/body", Some(&token), empty)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(observed().await, None);
    let mut valid = body;
    valid["offset"] = serde_json::json!("0");
    let (status, _) = f
        .post("/v1/supervisor/inbox/body", Some(&token), valid)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(observed().await.is_some());
    // A later delivery acknowledgement retains the read disposition, but
    // must not masquerade as a new consumption observation.
    sqlx::query(
        "UPDATE supervisor_sessions SET input_consumed_at_ms=NULL WHERE conversation_id=$1",
    )
    .bind(conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    for (disposition, consumes) in [("received", false), ("read", true)] {
        let ack = serde_json::json!({"operation_id":Uuid::new_v4(),"recipient":recipient,"message_id":message,"disposition":disposition});
        let (status, _) = f.post("/v1/supervisor/inbox/ack", Some(&token), ack).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(observed().await.is_some(), consumes);
    }
}
