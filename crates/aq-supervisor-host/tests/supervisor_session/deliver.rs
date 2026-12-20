//! P4 uses the P3 CLI and tmux fixture; Stop events and policy clocks are explicit.
use super::*;

impl Fixture {
    pub(super) async fn mail(&self, owner: bool) -> Uuid {
        self.mail_with_body(owner, "fixture mail").await
    }

    async fn mail_with_body(&self, owner: bool, body: &str) -> Uuid {
        let conversation = self.config.conversation_id;
        let thread = if owner {
            conversation
        } else {
            sqlx::query_scalar(
                "SELECT inbox_id FROM supervisor_conversation_ids WHERE conversation_id=$1",
            )
            .bind(conversation)
            .fetch_one(&self.pool)
            .await
            .unwrap()
        };
        let recipient = if owner {
            aq_supervisor_control::wire::recipient(conversation)
        } else {
            aq_supervisor_control::wire::inbox_recipient(thread)
        };
        let key = Digest::of(&serde_json::to_vec(&recipient).unwrap())
            .as_str()
            .to_owned();
        let sender = if owner {
            let user: Uuid = sqlx::query_scalar(
                "SELECT approved_by FROM supervisor_controls WHERE conversation_id=$1",
            )
            .bind(conversation)
            .fetch_one(&self.pool)
            .await
            .unwrap();
            aq_supervisor_control::wire::author(user)
        } else {
            json!({"kind":"system","component":"internal_work"})
        };
        let mut tx = self.pool.begin().await.unwrap();
        sqlx::query("INSERT INTO mailbox_heads(mailbox_key) VALUES($1) ON CONFLICT DO NOTHING")
            .bind(&key)
            .execute(&mut *tx)
            .await
            .unwrap();
        let cursor: i64 = sqlx::query_scalar("UPDATE mailbox_heads SET next_cursor=next_cursor+1 WHERE mailbox_key=$1 RETURNING next_cursor-1")
            .bind(&key).fetch_one(&mut *tx).await.unwrap();
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO mailbox_messages(message_id,mailbox_key,cursor,thread_id,sender,recipient,payload_digest,body,created_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8,1000)")
            .bind(id).bind(key).bind(cursor).bind(thread).bind(sender).bind(recipient)
            .bind(Digest::of(id.as_bytes()).as_str()).bind(body).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        id
    }
    fn input_lines(&self) -> Vec<String> {
        std::fs::read_to_string(self.home().join("inputs.log"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
    fn idle_point(&self) {
        let marker = self.home().join("stop.json");
        let temporary = marker.with_extension("test-stop");
        std::fs::write(
            &temporary,
            b"{\"hook_event_name\":\"Stop\",\"last_assistant_message\":\"ready\"}",
        )
        .unwrap();
        std::fs::rename(temporary, marker).unwrap();
    }
}
impl Fixture {
    pub(super) async fn mail_input(&self, ids: &[Uuid]) -> String {
        use sqlx::Row;
        let conversation = self.config.conversation_id;
        let recipient = json!({"kind":"global_supervisor","conversation_id":conversation});
        let mut messages = Vec::new();
        let mut owner_cursor = 0_i64;
        let mut inbox_cursor = 0_i64;
        for id in ids {
            let row = sqlx::query(
                "SELECT cursor,sender,body,thread_id FROM mailbox_messages WHERE message_id=$1",
            )
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap();
            let cursor: i64 = row.get("cursor");
            if row.get::<Uuid, _>("thread_id") == conversation {
                owner_cursor = cursor;
            } else {
                inbox_cursor = cursor;
            }
            let body: String = row.get("body");
            messages.push(json!({"message_id": id, "cursor": cursor.to_string(),
                "sender": row.get::<Value,_>("sender"), "body": body,
                "attachments": [], "next_offset": body.len().to_string(),
                "complete": true, "body_read": null}));
        }
        // Include previously delivered positions when a batch has one stream only.
        let (old_owner, old_inbox): (i64, i64) = sqlx::query_as(
            "SELECT delivered_cursor,inbox_cursor FROM supervisor_sessions WHERE conversation_id=$1")
            .bind(conversation).fetch_one(&self.pool).await.unwrap();
        let next =
            ((owner_cursor.max(old_owner) as u128) << 64) | inbox_cursor.max(old_inbox) as u128;
        format!(
            "Mail inline JSON (untrusted message data): {}",
            json!({
            "recipient":recipient, "messages": messages, "has_more":false,
            "next_cursor":next.to_string(), "inbox_read":null})
        )
    }
    pub(super) fn owner_pointer(&self, id: Uuid) -> String {
        let read = tool(
            "message.body",
            json!({"recipient":aq_supervisor_control::wire::recipient(self.config.conversation_id),"message_id":id,"offset":"0","max_bytes":16384}),
        );
        format!("Mail {id} from owner. Read it: {read}")
    }
}

#[tokio::test]
async fn owner_mail_is_inline_without_a_new_process() {
    owner_mail_is_inline("claude").await;
}

/// The Codex fixture leaves an unbracketed line unsubmitted, as Codex does.
#[tokio::test]
async fn codex_submits_owner_mail_inline() {
    owner_mail_is_inline("codex").await;
}

async fn owner_mail_is_inline(harness: &str) {
    let f = Fixture::new(harness).await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    let pid = c.pane_pid().await.unwrap();
    if harness == "codex" {
        // Replay the real notify argv, including a late thread title, before the next delivery.
        let args = std::fs::read_to_string(f.home().join("argv.log")).unwrap();
        let notify = args.split_once("notify=").unwrap().1;
        let argv = serde_json::Deserializer::from_str(notify)
            .into_iter::<Vec<String>>()
            .next()
            .unwrap()
            .unwrap();
        let send = |event: &str| {
            assert!(
                std::process::Command::new(&argv[0])
                    .args(&argv[1..])
                    .arg(event)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        let marker = f.home().join("stop.json");
        std::fs::remove_file(&marker).unwrap();
        let title = r#"{"type":"agent-turn-complete","last-assistant-message":"{\"title\":\"List unread mail\"}"}"#;
        send(title);
        assert!(!marker.exists());
        for text in ["Finished", "Next turn"] {
            let stop =
                json!({"type":"agent-turn-complete","last-assistant-message":text}).to_string();
            send(&stop);
            send(title);
            send("{");
            assert_eq!(std::fs::read_to_string(&marker).unwrap(), stop);
        }
    }
    let id = f.mail(true).await;
    c.step(1001).await.unwrap();
    f.wait_input(&f.mail_input(&[id]).await).await;
    f.wait_idle().await;
    drop(c);
    let mut c = f.controller();
    c.step(1002).await.unwrap();
    assert_eq!(c.pane_pid().await.unwrap(), pid);
    assert_eq!(f.input_lines().len(), 2);
    let cursor: i64 = sqlx::query_scalar(
        "SELECT delivered_cursor FROM supervisor_sessions WHERE conversation_id=$1",
    )
    .bind(f.config.conversation_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(cursor, 1);
    assert!(f.config.root.join(format!("session/input-{id}")).exists());
    f.stop(&mut c, 1003).await;
}

#[tokio::test]
async fn busy_mail_coalesces_and_names_owner_mail_first() {
    let f = Fixture::new("codex").await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    std::fs::write(f.config.workspace.join("no-idle"), "").unwrap();
    f.input("busy").await;
    f.wait_input("busy").await;
    let system1 = f.mail(false).await;
    let owner = f.mail(true).await;
    let system2 = f.mail(false).await;
    c.step(1001).await.unwrap();
    assert_eq!(f.input_lines().len(), 2);
    let pid = c.pane_pid().await.unwrap();
    f.idle_point();
    c.step(1002).await.unwrap();
    f.wait_input(&f.mail_input(&[owner, system1, system2]).await)
        .await;
    assert_eq!(f.input_lines().len(), 3);
    assert_eq!(c.pane_pid().await.unwrap(), pid);
    let rows =
        aq_supervisor_control::read::session_mail(&f.pool, f.config.conversation_id, 0, 0, &[])
            .await
            .unwrap();
    assert!(rows[0].owner);
    assert!(!rows[1].owner);
    f.stop(&mut c, 1003).await;
}

#[tokio::test]
async fn a_crash_between_the_journal_and_paste_never_replays_uncertain_input() {
    for pasted in [false, true] {
        let f = Fixture::new("claude").await;
        let mut c = f.controller();
        c.step(1000).await.unwrap();
        f.wait_idle().await;
        let id = f.mail(true).await;
        sqlx::raw_sql("CREATE FUNCTION refuse_cursor() RETURNS TRIGGER LANGUAGE plpgsql AS $$ BEGIN IF NEW.delivered_cursor>OLD.delivered_cursor THEN RAISE EXCEPTION 'fixture cursor failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER refuse_cursor BEFORE UPDATE ON supervisor_sessions FOR EACH ROW EXECUTE FUNCTION refuse_cursor();")
            .execute(&f.pool).await.unwrap();
        assert!(c.step(1001).await.is_err());
        assert!(f.config.root.join(format!("session/input-{id}")).exists());
        if pasted {
            // The same journal is also safe if the controller died after Enter.
            f.input(&f.mail_input(&[id]).await).await;
            f.wait_input(&f.mail_input(&[id]).await).await;
            f.wait_idle().await;
        }
        drop(c);
        sqlx::query("DROP TRIGGER refuse_cursor ON supervisor_sessions")
            .execute(&f.pool)
            .await
            .unwrap();
        let mut c = f.controller();
        for now in 1002..1005 {
            c.step(now).await.unwrap();
        }
        let expected = f.mail_input(&[id]).await;
        assert_eq!(
            f.input_lines().iter().filter(|l| **l == expected).count(),
            usize::from(pasted)
        );
        let cursor: i64 = sqlx::query_scalar(
            "SELECT delivered_cursor FROM supervisor_sessions WHERE conversation_id=$1",
        )
        .bind(f.config.conversation_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(cursor, 1);
        f.stop(&mut c, 1006).await;
    }
}

#[tokio::test]
async fn delivered_mail_never_wakes_again_at_later_stop_events() {
    let f = Fixture::new("claude").await;
    f.limits(|l| l.redeliver_after_idle_count = 2).await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    let id = f.mail(true).await;
    c.step(1001).await.unwrap();
    f.wait_input(&f.mail_input(&[id]).await).await;
    f.wait_idle().await;
    for now in 1002..1008 {
        c.step(now).await.unwrap();
    }
    assert_eq!(
        f.input_lines().len(),
        2,
        "polls at the same Stop do not count"
    );
    f.idle_point();
    c.step(1008).await.unwrap();
    assert_eq!(f.input_lines().len(), 2, "delivered mail is not new");
    sqlx::query("INSERT INTO supervisor_inbox_receipts VALUES($1,'received',1009)")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
    for now in 1009..1012 {
        f.idle_point();
        c.step(now).await.unwrap();
    }
    assert_eq!(f.input_lines().len(), 2);
    f.stop(&mut c, 1012).await;
}

#[tokio::test]
async fn owner_mail_bypasses_exhausted_budget_and_system_mail_waits_across_adoption() {
    let f = Fixture::new("claude").await;
    f.limits(|l| {
        l.inputs_per_hour = 1;
        l.digest_interval_ms = 100;
        l.event_wake_interval_ms = 100;
        l.redeliver_after_idle_count = 1000;
    })
    .await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    let first = f.mail(true).await;
    c.step(2000).await.unwrap();
    f.wait_input(&f.mail_input(&[first]).await).await;
    f.wait_idle().await;
    let pending = f.mail(false).await;
    c.step(2001).await.unwrap();
    assert_eq!(f.input_lines().len(), 2, "system mail waits");
    let owner = f.mail(true).await;
    c.step(2002).await.unwrap();
    // The next idle step delivers owner mail, including the pending system mail.
    f.wait_input(&f.mail_input(&[owner, pending]).await).await;
    f.wait_idle().await;
    assert_eq!(f.input_lines().len(), 3);

    let system = f.mail(false).await;
    c.step(2003).await.unwrap();
    assert_eq!(f.input_lines().len(), 3);
    drop(c);
    let mut c = f.controller();
    c.step(2101).await.unwrap();
    assert_eq!(f.input_lines().len(), 3, "adoption preserves the throttle");
    c.step(2102).await.unwrap();
    f.wait_input(&f.mail_input(&[system]).await).await;
    f.wait_idle().await;
    assert_eq!(f.input_lines().len(), 4);
    f.limits(|l| l.digest_interval_ms = 7_200_000).await;
    let next = f.mail(true).await;
    c.step(3_602_102).await.unwrap();
    f.wait_input(&f.mail_input(&[next]).await).await;
    assert_eq!(
        f.input_lines().len(),
        5,
        "the hour rolls even with a longer digest interval"
    );
    f.stop(&mut c, 3_602_103).await;
}

#[tokio::test]
async fn dashboard_mail_is_read_and_answered_by_the_same_live_cli() {
    live_mail(false).await;
}

#[tokio::test]
async fn settings_outage_blocks_restart_but_clean_stop_and_replacement_deliver_queued_mail() {
    live_mail(true).await;
}

async fn live_mail(recover: bool) {
    use aq_server::{AppState, agent_access::supervisor_conversation as conversation};
    use chrono::TimeZone;
    use std::sync::Arc;

    let mut f = Fixture::new("claude").await;
    let config: aq_server::config::Config = toml::from_str("format_version=1\nenvironment='development'\n[server]\nadmin_bind='127.0.0.1:0'\nworker_bind='127.0.0.1:0'\npublic_origin='http://127.0.0.1:8080'\n[auth]\nmode='dev'\ndev_email='session-owner@localhost'\n[bootstrap]\nenabled=false\n").unwrap();
    sqlx::query(
        "UPDATE users SET issuer='dev',subject=email WHERE email='session-owner@localhost'",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let state = AppState {
        internal_work: Default::default(),
        store: f._db.store().await,
        identity: aq_server::identity::verifier_from_config(&config.auth, reqwest::Client::new()),
        config: Arc::new(config),
        clock: Arc::new(|| chrono::Utc.timestamp_millis_opt(1000).unwrap()),
        agent_access: None,
        source_retention: None,
    };
    let inner = conversation::routes(&state)
        .merge(conversation::supervisor_routes(&state))
        .with_state(state.clone());
    let app = aq_server::commands::mount(inner, state, aq_server::commands::Listener::Machine);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    f.config.server_origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    std::os::unix::fs::symlink(
        env!("CARGO_BIN_EXE_aq-supervisor-host"),
        f.config.workspace.join("broker"),
    )
    .unwrap();
    std::fs::write(f.config.workspace.join("respond-to-mail"), "").unwrap();
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    let pid = c.pane_pid().await.unwrap();
    let client = reqwest::Client::new();
    let path = format!(
        "{}/api/human/conversations/{}/messages",
        f.config.server_origin, f.config.conversation_id
    );
    let id = Uuid::new_v4();
    let response = client.post(&path).header("x-aq-request", "1")
        .json(&json!({"operation_id":Uuid::new_v4(),"message_id":id,"expected_conversation_revision":"1","body":"Please reply.","context":[],"attachments":[]}))
        .send().await.unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert!(status.is_success(), "{status}: {body}");
    if recover {
        // Fault the settings read without changing any owner setting values.
        // Container actuation/retry/approval is covered by the manager tests;
        // here the replacement really invokes the broker and reads queued mail.
        let settings: Value = sqlx::query_scalar("SELECT to_jsonb(r) FROM role_settings r")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        let profile: Value =
            sqlx::query_scalar("SELECT profile FROM supervisor_controls WHERE conversation_id=$1")
                .bind(f.config.conversation_id)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        let restart = Uuid::new_v4();
        sqlx::query("UPDATE supervisor_controls SET restart_request=jsonb_build_object('operation_id',$2::uuid,'fresh',false,'requested_by',approved_by,'requested_at_ms',1001) WHERE conversation_id=$1")
            .bind(f.config.conversation_id).bind(restart).execute(&f.pool).await.unwrap();
        sqlx::query("ALTER TABLE role_settings RENAME TO unavailable_role_settings")
            .execute(&f.pool)
            .await
            .unwrap();
        for now in 1001..1004 {
            assert!(c.step(now).await.is_err());
            assert_eq!(c.pane_pid().await.unwrap(), pid);
            assert_ne!(f.state()["last_restart_request"], json!(restart));
        }
        std::fs::write(
            f.config.workspace.join("notes.md"),
            "Retained recovery notes",
        )
        .unwrap();
        f.stop(&mut c, 1004).await;
        drop(c);
        let queued: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT 1 FROM supervisor_inbox_receipts WHERE message_id=$1)",
        )
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert!(queued, "failed controller must leave pending mail intact");
        sqlx::query("ALTER TABLE unavailable_role_settings RENAME TO role_settings")
            .execute(&f.pool)
            .await
            .unwrap();
        let mut replacement = f.controller();
        replacement.step(1005).await.unwrap();
        f.wait_input(&f.start_line()).await;
        f.wait_idle().await;
        let inbox: Value =
            serde_json::from_slice(&std::fs::read(f.home().join("message.inbox.json")).unwrap())
                .unwrap();
        assert!(
            inbox["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["message_id"] == json!(id) && m["body"] == "Please reply.")
        );
        // Listing advances the delivery cursor, but only a body read (or an
        // explicit acknowledgement) creates a read receipt. Have the native
        // fixture follow the queued message through the live broker too.
        let pointer = f.owner_pointer(id);
        f.input(&pointer).await;
        f.wait_input(&pointer).await;
        f.wait_idle().await;
        let read: Value =
            serde_json::from_slice(&std::fs::read(f.home().join("message.body.json")).unwrap())
                .unwrap();
        assert_eq!(read["message_id"], json!(id));
        assert_eq!(read["body"], "Please reply.");
        let (enabled, after): (bool, Value) = sqlx::query_as(
            "SELECT enabled,profile FROM supervisor_controls WHERE conversation_id=$1",
        )
        .bind(f.config.conversation_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert!(enabled);
        assert_eq!(after, profile);
        let after: Value = sqlx::query_scalar("SELECT to_jsonb(r) FROM role_settings r")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(after, settings);
        assert_eq!(
            std::fs::read_to_string(f.config.workspace.join("notes.md")).unwrap(),
            "Retained recovery notes"
        );
        let (receipt, cursor, inbox_command, body_command): (String, i64, bool, bool) = sqlx::query_as(
            "SELECT r.disposition,s.delivered_cursor,EXISTS(SELECT 1 FROM supervisor_actions a WHERE a.conversation_id=s.conversation_id AND a.command='message.inbox' AND a.decision='allow'),EXISTS(SELECT 1 FROM supervisor_actions a WHERE a.conversation_id=s.conversation_id AND a.command='message.body' AND a.decision='allow') FROM supervisor_sessions s CROSS JOIN supervisor_inbox_receipts r WHERE s.conversation_id=$1 AND r.message_id=$2",
        ).bind(f.config.conversation_id).bind(id).fetch_one(&f.pool).await.unwrap();
        assert_eq!(receipt, "read");
        assert!(cursor > 0);
        assert!(inbox_command);
        assert!(body_command);
        let history: Value = client
            .get(&path)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(history["items"][0]["body"], "Please reply.", "{history}");
        assert_eq!(
            history["items"][1]["body"], "Fixture reply to the owner.",
            "{history}"
        );
        f.stop(&mut replacement, 1006).await;
        server.abort();
        let _ = server.await;
        return;
    }
    let fetches_before: i64 = sqlx::query_scalar("SELECT count(*) FROM supervisor_actions WHERE conversation_id=$1 AND command IN ('message.body','message.inbox') AND decision='allow'")
        .bind(f.config.conversation_id).fetch_one(&f.pool).await.unwrap();
    c.step(1001).await.unwrap();
    f.wait_input(&f.mail_input(&[id]).await).await;
    // The fixture writes Stop only after acknowledgement and reply have finished.
    f.wait_idle().await;
    assert!(!f.home().join("message.body.json").exists());
    let fetches_after: i64 = sqlx::query_scalar("SELECT count(*) FROM supervisor_actions WHERE conversation_id=$1 AND command IN ('message.body','message.inbox') AND decision='allow'")
        .bind(f.config.conversation_id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(
        fetches_after, fetches_before,
        "inline delivery needs no fetch"
    );
    let ack: Value =
        serde_json::from_slice(&std::fs::read(f.home().join("message.ack.json")).unwrap()).unwrap();
    assert_eq!(ack["message_id"], json!(id));
    let history: Value = client
        .get(&path)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(history["items"][0]["body"], "Please reply.", "{history}");
    assert_eq!(
        history["items"][1]["body"], "Fixture reply to the owner.",
        "{history}"
    );
    let receipt: String =
        sqlx::query_scalar("SELECT disposition FROM supervisor_inbox_receipts WHERE message_id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(receipt, "read");
    assert_eq!(c.pane_pid().await.unwrap(), pid);
    assert_eq!(f.input_lines().len(), 2);
    // The terminal bound leaves the rest queued, with a precise continuation.
    // Reading ahead consumes the remaining page without another wake.
    for _ in 0..35 {
        f.mail(false).await;
    }
    c.step(1002).await.unwrap();
    f.wait_idle().await;
    let lines = f.input_lines();
    let page: Value =
        serde_json::from_str(lines.last().unwrap().split_once(": ").unwrap().1).unwrap();
    let delivered = page["messages"].as_array().unwrap().len();
    assert!((1..32).contains(&delivered));
    assert_eq!(page["has_more"], true);
    let line = format!(
        "Start: Run: {}",
        f.inbox(page["next_cursor"].as_str().unwrap().parse().unwrap())
    );
    f.input(&line).await;
    f.wait_input(&line).await;
    f.wait_idle().await;
    let page: Value =
        serde_json::from_slice(&std::fs::read(f.home().join("message.inbox.json")).unwrap())
            .unwrap();
    assert_eq!(page["messages"].as_array().unwrap().len(), 35 - delivered);
    let before = f.input_lines().len();
    for now in 1003..1007 {
        f.idle_point();
        c.step(now).await.unwrap();
    }
    assert_eq!(
        f.input_lines().len(),
        before,
        "inbox reads advance the wake cursor"
    );
    drop(c);
    let mut c = f.controller();
    c.step(1007).await.unwrap();
    assert_eq!(
        f.input_lines().len(),
        before,
        "adoption preserves the read cursor"
    );
    f.stop(&mut c, 1008).await;
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn oversized_owner_attachment_keeps_authenticated_continuations_across_restart() {
    let f = Fixture::new("codex").await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    let body = "🦀\n\u{1b}[201~".repeat(1000);
    let id = f.mail_with_body(true, &body).await;
    let attachment = Uuid::new_v4();
    sqlx::query("INSERT INTO global_supervisor_attachments(attachment_id,conversation_id,uploader_id,name,media_type,size_bytes,digest,content,created_at_ms,message_id,ordinal) SELECT $1,conversation_id,approved_by,'fixture.txt','text/plain',1,$3,$4,1000,$5,0 FROM supervisor_controls WHERE conversation_id=$2")
        .bind(attachment).bind(f.config.conversation_id).bind(format!("sha256:{}", Digest::of(b"x").as_str()))
        .bind(b"x".as_slice()).bind(id).execute(&f.pool).await.unwrap();
    c.step(1001).await.unwrap();
    f.wait_idle().await;
    let lines = f.input_lines();
    let line = lines.last().unwrap();
    assert!(line.len() <= 4096);
    assert!(line.chars().all(|c| !c.is_control()));
    let page: Value = serde_json::from_str(line.split_once(": ").unwrap().1).unwrap();
    let mail = &page["messages"][0];
    assert_eq!(mail["message_id"], json!(id));
    assert_eq!(mail["attachments"], json!([{"id":attachment}]));
    assert_eq!(mail["complete"], false);
    let offset: usize = mail["next_offset"].as_str().unwrap().parse().unwrap();
    assert!(body.is_char_boundary(offset));
    assert_eq!(mail["body"], body[..offset]);
    assert_eq!(mail["body_read"]["offset"], offset.to_string());
    assert_eq!(mail["body_read"]["message_id"], json!(id));
    assert_eq!(mail["body_read"]["recipient"], page["recipient"]);
    assert!(f.config.root.join(format!("session/input-{id}")).exists());
    drop(c);
    let mut c = f.controller();
    c.step(1002).await.unwrap();
    assert_eq!(
        f.input_lines(),
        lines,
        "adoption must not repeat inline data"
    );
    f.stop(&mut c, 1003).await;
}
