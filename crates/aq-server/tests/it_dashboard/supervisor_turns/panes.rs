//! The owner's reads behind the dashboard supervisor Inbox, Actions and Notes
//! tabs (`supervisor.inbox`, `supervisor.inbox.body`, `supervisor.actions`,
//! `supervisor.notes`), for the global supervisor and a project supervisor.
use super::{
    Fixture,
    global_tools::{call, project, routes, session_token},
    inbox::{inbox_mail, inbox_mail_from},
};
use aq_server::dashboard_api::contract::supervisor_inbox::{
    SupervisorInboxBody, SupervisorInboxPage,
};
use aq_supervisor_control::owner;
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

const PANES: [&str; 3] = ["inbox", "actions", "notes"];

async fn actor(f: &Fixture, conversation: Uuid) -> Uuid {
    sqlx::query_scalar("SELECT actor_id FROM supervisor_controls WHERE conversation_id=$1")
        .bind(conversation)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

async fn audit(f: &Fixture, actor: Uuid, at: i64, command: &str, decision: &str, target: Value) {
    let reason = (decision == "deny").then_some("not_granted");
    sqlx::query("INSERT INTO command_audit(audit_id,recorded_at_ms,caller_kind,caller_id,command,target,decision,reason_code,request_id) VALUES($1,$2,'supervisor',$3,$4,$5,$6,$7,$8)")
        .bind(Uuid::new_v4()).bind(at).bind(actor).bind(command).bind(target).bind(decision).bind(reason).bind(Uuid::new_v4())
        .execute(&f.pool).await.unwrap();
}

#[tokio::test]
async fn owner_pages_inbox_actions_and_notes_of_global_and_project_supervisors() {
    let f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    let global = f.conversation;
    let target = project(&f, "Museum").await;
    let (app, machine) = routes(&f);
    let owner_header = f.user.id.to_string();
    let as_owner = ("x-test-owner", owner_header.as_str());
    let get = |path: String| {
        let app = app.clone();
        async move { call(&app, "GET", &path, as_owner, None).await }
    };

    // Nothing yet: each pane answers an empty page, not a missing route.
    for conversation in [global, target] {
        for pane in PANES {
            let (status, out) = get(format!("/api/supervisors/{conversation}/{pane}")).await;
            assert_eq!(status, StatusCode::OK, "{pane}: {out}");
            assert_eq!(out["items"], json!([]), "{pane}");
            assert_eq!(out["next_cursor"], Value::Null, "{pane}");
            assert_eq!(out["conversation_id"], json!(conversation));
        }
    }
    let (_, out) = get(format!("/api/supervisors/{target}/inbox")).await;
    assert!(out["project_id"].is_string(), "{out}");
    let target_project = out["project_id"].clone();

    let global_token = session_token(&f, global).await;
    let project_token = session_token(&f, target).await;
    for (conversation, label) in [(global, "global"), (target, "museum")] {
        let first = inbox_mail(
            &f,
            conversation,
            &format!("Digest {label}\nthree findings"),
            100,
        )
        .await;
        let read = inbox_mail(&f, conversation, "Nudge: check the queue", 101).await;
        inbox_mail(&f, conversation, "Newest notice", 102).await;
        sqlx::query("INSERT INTO supervisor_inbox_receipts(message_id,disposition,acknowledged_at_ms) VALUES($1,'read',103)")
            .bind(read).execute(&f.pool).await.unwrap();
        // The session was handed the mail up to `read`; `newest` is pending.
        sqlx::query("UPDATE supervisor_sessions SET inbox_cursor=(SELECT cursor FROM mailbox_messages WHERE message_id=$2) WHERE conversation_id=$1")
            .bind(conversation).bind(read).execute(&f.pool).await.unwrap();
        let actor = actor(&f, conversation).await;
        audit(&f, actor, 10, "task.list", "allow", json!({})).await;
        audit(&f, actor, 11, "task.claim", "deny", json!({})).await;
        audit(&f, actor, 12, "gh", "allow", json!({"exit_code":1})).await;
        sqlx::query(
            "UPDATE supervisor_sessions SET notes=$2,notes_at_ms=104 WHERE conversation_id=$1",
        )
        .bind(conversation)
        .bind(format!("{label} notes"))
        .execute(&f.pool)
        .await
        .unwrap();

        // Inbox: newest first, paged, with the published contract's fields:
        // sender, time, thread, read state, and delivery and acknowledgment
        // as separate facts.
        let base = format!("/api/supervisors/{conversation}/inbox");
        let (status, page) = get(format!("{base}?limit=2")).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        serde_json::from_value::<SupervisorInboxPage>(page.clone()).expect("supervisor-inbox-1");
        assert_eq!(page["api_version"], "supervisor-inbox-1");
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["subject"], "Newest notice");
        assert_eq!(items[0]["read"], false);
        assert_eq!(items[0]["delivery"], json!({"state":"pending"}));
        assert_eq!(
            items[0]["acknowledgment"],
            json!({"state":"unacknowledged","at_ms":null})
        );
        assert_eq!(items[0]["stream"], "internal");
        assert_eq!(items[1]["message_id"], json!(read));
        assert_eq!(items[1]["read"], true);
        assert_eq!(items[1]["created_at_ms"], 101);
        assert_eq!(items[1]["delivery"], json!({"state":"delivered"}));
        assert_eq!(
            items[1]["acknowledgment"],
            json!({"state":"read","at_ms":103})
        );
        assert_eq!(
            items[1]["sender"],
            json!({"kind":"system","component":"internal_work"})
        );
        assert_eq!(items[1]["thread_id"], items[0]["thread_id"]);
        assert_eq!(items[1]["attachments"], json!([]));
        assert_eq!(items[0]["body"], "Newest notice", "short bodies are whole");
        assert_eq!(items[0]["body_truncated"], false);
        assert_eq!(items[0]["body_next_offset"], Value::Null);
        let cursor = page["next_cursor"].as_str().unwrap().to_owned();
        let (_, rest) = get(format!("{base}?limit=2&cursor={cursor}")).await;
        assert_eq!(rest["items"].as_array().unwrap().len(), 1);
        assert_eq!(rest["items"][0]["message_id"], json!(first));
        assert_eq!(rest["items"][0]["subject"], format!("Digest {label}"));
        assert_eq!(rest["items"][0]["delivery"], json!({"state":"delivered"}));
        assert_eq!(
            rest["items"][0]["acknowledgment"]["state"],
            "unacknowledged"
        );
        assert_eq!(rest["next_cursor"], Value::Null);

        // A body on request, and reading it marks nothing read.
        let (status, body) = get(format!("{base}/{first}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_value::<SupervisorInboxBody>(body.clone()).expect("supervisor-inbox-1");
        assert_eq!(body["body"], format!("Digest {label}\nthree findings"));
        assert_eq!(body["offset"], 0);
        assert_eq!(body["next_offset"], Value::Null);
        let receipts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM supervisor_inbox_receipts WHERE message_id=$1",
        )
        .bind(first)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(receipts, 0, "an owner read is not the supervisor's");

        // Actions: newest first, with outcomes.
        let (status, page) = get(format!("/api/supervisors/{conversation}/actions?limit=2")).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let outcomes = |page: &Value| {
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| {
                    (
                        i["command"].as_str().unwrap().to_owned(),
                        i["outcome"].clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            outcomes(&page),
            [
                ("gh".into(), json!("failed")),
                ("task.claim".into(), json!("refused"))
            ]
        );
        assert_eq!(page["items"][0]["recorded_at_ms"], 12);
        let cursor = page["next_cursor"].as_str().unwrap().to_owned();
        let (_, rest) = get(format!(
            "/api/supervisors/{conversation}/actions?limit=2&cursor={cursor}"
        ))
        .await;
        assert_eq!(outcomes(&rest), [("task.list".into(), json!("ok"))]);
        assert_eq!(rest["next_cursor"], Value::Null);

        // Notes: the latest copy, as one item.
        let (status, notes) = get(format!("/api/supervisors/{conversation}/notes")).await;
        assert_eq!(status, StatusCode::OK, "{notes}");
        assert_eq!(notes["items"][0]["text"], format!("{label} notes"));
        assert_eq!(notes["items"][0]["updated_at_ms"], 104);
        assert_eq!(notes["next_cursor"], Value::Null);
    }

    // A long body from the project supervisor: cut and flagged in the list,
    // its sender resolved to the project and its name, and the rest read in
    // bounded chunks of this supervisor's message only.
    let long = format!("Escalation\n{}", "é".repeat(1500));
    let sender = json!({"kind":"central_supervisor","actor_id":actor(&f, target).await,"generation":1,"session_id":Uuid::new_v4(),"conversation_id":target});
    let escalation = inbox_mail_from(&f, global, sender, &long, 200).await;
    let base = format!("/api/supervisors/{global}/inbox");
    let (_, page) = get(format!("{base}?limit=1")).await;
    serde_json::from_value::<SupervisorInboxPage>(page.clone()).expect("supervisor-inbox-1");
    let item = &page["items"][0];
    assert_eq!(item["message_id"], json!(escalation));
    assert_eq!(
        item["sender"],
        json!({"kind":"project_supervisor","conversation_id":target,"project_id":target_project,"project_name":"Museum"})
    );
    assert_eq!(item["body_truncated"], true);
    assert_eq!(item["body_bytes"], long.len());
    let head = item["body"].as_str().unwrap().to_owned();
    assert!(head.len() <= 2048 && long.starts_with(&head));
    assert_eq!(item["body_next_offset"], head.len());
    let mut whole = head.clone();
    let mut offset = head.len();
    loop {
        let (status, chunk) = get(format!(
            "{base}/{escalation}?offset={offset}&max_bytes=1024"
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{chunk}");
        serde_json::from_value::<SupervisorInboxBody>(chunk.clone()).expect("supervisor-inbox-1");
        assert_eq!(chunk["offset"], offset);
        let part = chunk["body"].as_str().unwrap();
        assert!(!part.is_empty() && part.len() <= 1024);
        whole.push_str(part);
        match chunk["next_offset"].as_u64() {
            Some(next) => offset = next as usize,
            None => break,
        }
    }
    assert_eq!(whole, long);
    for query in [
        "offset=12",
        &format!("offset={}", long.len() + 1),
        "max_bytes=1023",
        "max_bytes=16385",
        "offset=-1",
        "start=0",
    ] {
        let (status, _) = get(format!("{base}/{escalation}?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
    }
    let (status, _) = get(format!("/api/supervisors/{target}/inbox/{escalation}")).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "another supervisor's message"
    );

    // Malformed paging is refused; an unknown supervisor or message is 404.
    for query in ["limit=0", "limit=101", "cursor=x", "after=1"] {
        let (status, _) = get(format!("/api/supervisors/{global}/inbox?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
    }
    for pane in PANES {
        let (status, _) = get(format!("/api/supervisors/{}/{pane}", Uuid::new_v4())).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{pane}");
    }
    let (status, _) = get(format!(
        "/api/supervisors/{global}/inbox/{}",
        Uuid::new_v4()
    ))
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Access: no owner is refused, and so is a project supervisor through
    // its bridge, even for its own conversation; the global supervisor reads.
    let project_bearer = format!("Bearer {project_token}");
    let global_bearer = format!("Bearer {global_token}");
    for conversation in [global, target] {
        for pane in PANES {
            let path = format!("/api/supervisors/{conversation}/{pane}");
            let (status, _) = call(&app, "GET", &path, ("x-test-owner", "nobody"), None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
            let bridged = format!("{}{path}", owner::PREFIX);
            let (status, _) = call(
                &machine,
                "GET",
                &bridged,
                ("authorization", &project_bearer),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "project supervisor: {path}");
            let (status, out) = call(
                &machine,
                "GET",
                &bridged,
                ("authorization", &global_bearer),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "global supervisor: {path}: {out}");
            assert!(out["items"].is_array());
        }
    }
}
