//! Long-running supervisors P2: the inbox is a thread of its own, a supervisor
//! reads and acknowledges it with its own credential, `supervisor.post` is the
//! only thing besides the owner's messages that the owner chat shows, and
//! retention rolls instead of refusing mail.
use super::Fixture;
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

/// A supervisor with a running session and a credential: the global one, or
/// the project supervisor of `project`.
pub(super) async fn running(project: Option<Uuid>) -> (Fixture, String) {
    let mut f = Fixture::new(aq_server::STATE_FORMAT_VERSION).await;
    if let Some(project) = project {
        sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')")
            .bind(project)
            .bind(json!({"name": "Inbox"}))
            .execute(&f.pool)
            .await
            .unwrap();
        f.scope_to(project).await;
    }
    f.send().await;
    let token = f.token().await;
    (f, token)
}

pub(super) async fn inbox_thread(f: &Fixture, conversation: Uuid) -> Uuid {
    sqlx::query_scalar("SELECT inbox_id FROM supervisor_conversation_ids WHERE conversation_id=$1")
        .bind(conversation)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

/// Mail in a supervisor's inbox, as the server stores it, created at `at`.
pub(super) async fn inbox_mail(f: &Fixture, conversation: Uuid, body: &str, at: i64) -> Uuid {
    let sender = json!({"kind":"system","component":"internal_work"});
    inbox_mail_from(f, conversation, sender, body, at).await
}

/// [`inbox_mail`] from a given stored sender.
pub(super) async fn inbox_mail_from(
    f: &Fixture,
    conversation: Uuid,
    sender: Value,
    body: &str,
    at: i64,
) -> Uuid {
    let inbox = inbox_thread(f, conversation).await;
    let key: String = sqlx::query_scalar("SELECT encode(sha256(convert_to('{\"inbox_id\":\"'||$1::text||'\",\"kind\":\"supervisor_inbox\"}','UTF8')),'hex')")
        .bind(inbox)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO mailbox_heads(mailbox_key) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(&key)
        .execute(&f.pool)
        .await
        .unwrap();
    let cursor: i64 = sqlx::query_scalar(
        "UPDATE mailbox_heads SET next_cursor=next_cursor+1 WHERE mailbox_key=$1 RETURNING next_cursor-1",
    )
    .bind(&key)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO mailbox_messages(message_id,mailbox_key,cursor,thread_id,sender,recipient,payload_digest,body,created_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)")
        .bind(id)
        .bind(&key)
        .bind(cursor)
        .bind(inbox)
        .bind(sender)
        .bind(json!({"kind":"supervisor_inbox","inbox_id":inbox}))
        .bind("a".repeat(64))
        .bind(body)
        .bind(at)
        .execute(&f.pool)
        .await
        .unwrap();
    id
}

fn mailbox(conversation: Uuid) -> Value {
    json!({"kind":"global_supervisor","conversation_id":conversation})
}

async fn count(f: &Fixture, thread: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mailbox_messages WHERE thread_id=$1")
        .bind(thread)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_supervisor_reads_and_acknowledges_its_inbox() {
    let (f, token) = running(None).await;
    let first = inbox_mail(&f, f.conversation, "first notice, a little long", 10).await;
    let second = inbox_mail(&f, f.conversation, "second notice", 11).await;
    let list = json!({"recipient":mailbox(f.conversation),"after":"0","limit":10,"thread_id":inbox_thread(&f, f.conversation).await});
    let (status, page) = f
        .post("/v1/supervisor/inbox", Some(&token), list.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let ids: Vec<&str> = page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["message_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [first.to_string(), second.to_string()]);
    assert_eq!(page["messages"][0]["disposition"], "queued");
    assert_eq!(page["has_more"], false);
    // The body comes in bounded chunks.
    let chunk =
        json!({"recipient":mailbox(f.conversation),"message_id":first,"offset":"0","max_bytes":5});
    let (status, body) = f
        .post("/v1/supervisor/inbox/body", Some(&token), chunk)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["body"], "first");
    assert_eq!(body["next_offset"], "5");
    assert_eq!(body["complete"], false);
    let disposition: String =
        sqlx::query_scalar("SELECT disposition FROM supervisor_inbox_receipts WHERE message_id=$1")
            .bind(first)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        disposition, "read",
        "reading even one valid body chunk acknowledges mail"
    );
    // An acknowledgement is recorded once and replays byte for byte.
    let ack = json!({"operation_id":Uuid::new_v4(),"recipient":mailbox(f.conversation),"message_id":first,"disposition":"read"});
    let (status, done) = f
        .post("/v1/supervisor/inbox/ack", Some(&token), ack.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["disposition"], "read");
    let (status, again) = f
        .post("/v1/supervisor/inbox/ack", Some(&token), ack.clone())
        .await;
    assert_eq!((status, &again), (StatusCode::OK, &done));
    let changed = json!({"operation_id":ack["operation_id"],"recipient":mailbox(f.conversation),"message_id":second,"disposition":"read"});
    let (status, _) = f
        .post("/v1/supervisor/inbox/ack", Some(&token), changed)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, page) = f.post("/v1/supervisor/inbox", Some(&token), list).await;
    assert_eq!(page["messages"][0]["disposition"], "read");
    assert_eq!(page["messages"][1]["disposition"], "queued");
    // A message read stays read when it is later acknowledged as received.
    let later = json!({"operation_id":Uuid::new_v4(),"recipient":mailbox(f.conversation),"message_id":first,"disposition":"received"});
    let (_, kept) = f
        .post("/v1/supervisor/inbox/ack", Some(&token), later)
        .await;
    assert_eq!(kept["disposition"], "read");
    // Without the credential nothing is read.
    let list = json!({"recipient":mailbox(f.conversation),"after":"0","limit":10});
    let (status, _) = f.post("/v1/supervisor/inbox", None, list).await;
    assert_ne!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_project_supervisor_cannot_read_the_global_inbox() {
    let (f, token) = running(Some(Uuid::new_v4())).await;
    let global: Uuid = sqlx::query_scalar(
        "SELECT conversation_id FROM supervisor_conversation_ids WHERE project_id IS NULL",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_ne!(global, f.conversation);
    let secret = inbox_mail(&f, global, "for the global supervisor only", 10).await;
    let own = inbox_mail(&f, f.conversation, "for the project supervisor", 11).await;
    let list = json!({"recipient":mailbox(global),"after":"0","limit":10});
    let (status, _) = f.post("/v1/supervisor/inbox", Some(&token), list).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let chunk =
        json!({"recipient":mailbox(global),"message_id":secret,"offset":"0","max_bytes":100});
    let (status, _) = f
        .post("/v1/supervisor/inbox/body", Some(&token), chunk)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let ack = json!({"operation_id":Uuid::new_v4(),"recipient":mailbox(global),"message_id":secret,"disposition":"read"});
    let (status, _) = f.post("/v1/supervisor/inbox/ack", Some(&token), ack).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Naming its own inbox, it still cannot reach a message of the other one.
    let ack = json!({"operation_id":Uuid::new_v4(),"recipient":mailbox(f.conversation),"message_id":secret,"disposition":"read"});
    let (status, _) = f.post("/v1/supervisor/inbox/ack", Some(&token), ack).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let received: i64 = sqlx::query_scalar("SELECT count(*) FROM supervisor_inbox_receipts")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(received, 0);
    // Its own inbox holds its own mail.
    let list = json!({"recipient":mailbox(f.conversation),"after":"0","limit":10,"thread_id":inbox_thread(&f, f.conversation).await});
    let (status, page) = f.post("/v1/supervisor/inbox", Some(&token), list).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["messages"].as_array().unwrap().len(), 1);
    assert_eq!(page["messages"][0]["message_id"], json!(own));
}

#[tokio::test]
async fn the_owner_chat_shows_owner_messages_and_posts_only() {
    let (f, token) = running(None).await;
    inbox_mail(&f, f.conversation, "a digest the owner does not read", 10).await;
    let request =
        json!({"operation_id":Uuid::new_v4(),"body":"A decision is needed on the release."});
    let (status, receipt) = f
        .post("/v1/supervisor/post", Some(&token), request.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["disposition"], "queued");
    // A retry with the same operation ID posts once.
    let (status, again) = f.post("/v1/supervisor/post", Some(&token), request).await;
    assert_eq!((status, &again), (StatusCode::OK, &receipt));
    let (status, history) = f.human("GET", &f.history_path(), None).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    let items = history["items"].as_array().unwrap();
    let kinds: Vec<(&str, &str)> = items
        .iter()
        .map(|i| {
            (
                i["author"]["kind"].as_str().unwrap(),
                i["body"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        kinds,
        [
            ("human", "next owner message"),
            ("supervisor", "A decision is needed on the release."),
        ]
    );
    assert_eq!(items[1]["message_id"], receipt["message_id"]);
    // The post is a supervisor message of the conversation; the inbox stays apart.
    let thread: Uuid =
        sqlx::query_scalar("SELECT thread_id FROM mailbox_messages WHERE message_id=$1")
            .bind(
                receipt["message_id"]
                    .as_str()
                    .unwrap()
                    .parse::<Uuid>()
                    .unwrap(),
            )
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(thread, f.conversation);
}

#[tokio::test]
async fn retention_rolls_and_never_refuses_mail() {
    let (f, token) = running(None).await;
    let inbox = inbox_thread(&f, f.conversation).await;
    // The limit is the Setting: the newest N of each thread stay.
    sqlx::query("UPDATE role_settings SET supervisor='{\"mail_retained_messages\":3}'::jsonb WHERE singleton")
        .execute(&f.pool)
        .await
        .unwrap();
    let (limits, _) = aq_role_settings::supervisor_limits(&f.pool).await.unwrap();
    assert_eq!(limits.mail_retained_messages, 3);
    let mut mail = Vec::new();
    for at in 10..16 {
        mail.push(inbox_mail(&f, f.conversation, &format!("notice {at}"), at).await);
    }
    let deleted =
        aq_server::row_retention::roll_supervisor_mail(&f.pool, limits.mail_retained_messages, 512)
            .await
            .unwrap();
    assert!(deleted >= 3);
    let kept: Vec<Uuid> = sqlx::query_scalar(
        "SELECT message_id FROM mailbox_messages WHERE thread_id=$1 ORDER BY created_at_ms",
    )
    .bind(inbox)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(kept, mail[3..], "the newest three stay");
    // The conversation rolls too: the owner's original messages may go.
    let conversation_before = count(&f, f.conversation).await;
    assert!(conversation_before >= 1);
    for _ in 0..4 {
        f.send().await;
    }
    aq_server::row_retention::roll_supervisor_mail(&f.pool, 3, 512)
        .await
        .unwrap();
    assert!(
        count(&f, f.conversation).await <= 3 + 1,
        "reserved mail stays"
    );
    // A conversation at the old capacity still takes mail.
    sqlx::query("UPDATE global_supervisor_conversation SET retained_operations=4096,retained_bytes=67108864 WHERE singleton")
        .execute(&f.pool)
        .await
        .unwrap();
    f.send().await;
    let (status, receipt) = f
        .post(
            "/v1/supervisor/post",
            Some(&token),
            json!({"body":"Still room."}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    // Retention must also survive a server restart before more mail arrives.
    let reopened = f.db.store().await;
    drop(reopened);
    // With no mail retained, the cursor still advances past any reserved
    // message left behind. That is valid at startup too.
    aq_server::row_retention::roll_supervisor_mail(&f.pool, 0, 512)
        .await
        .unwrap();
    let _reopened = f.db.store().await;
    f.send().await;
}

#[tokio::test]
async fn owner_mail_is_read_and_acknowledged_through_the_same_scoped_api() {
    let (f, token) = running(None).await;
    let owner = f.send().await;
    let notice = inbox_mail(&f, f.conversation, "internal notice", 10).await;
    let mut after = "0".to_owned();
    let mut messages = Vec::new();
    loop {
        let (status, page) = f
            .post(
                "/v1/supervisor/inbox",
                Some(&token),
                json!({"recipient":mailbox(f.conversation),"after":after,"limit":1}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        messages.extend(page["messages"].as_array().unwrap().iter().cloned());
        after = page["next_cursor"].as_str().unwrap().to_owned();
        if page["has_more"] == false {
            break;
        }
    }
    assert_eq!(messages.len(), 3);
    assert!(messages[..2].iter().all(|m| m["sender"]["kind"] == "owner"));
    assert_eq!(messages[1]["message_id"], json!(owner));
    assert_eq!(messages[2]["message_id"], json!(notice));
    // A later message with a smaller cursor in the other stream is not lost.
    let later = inbox_mail(&f, f.conversation, "later notice", 11).await;
    let (status, page) = f
        .post(
            "/v1/supervisor/inbox",
            Some(&token),
            json!({"recipient":mailbox(f.conversation),"after":after,"limit":10}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["messages"].as_array().unwrap().len(), 1);
    assert_eq!(page["messages"][0]["message_id"], json!(later));
    // Invalid body chunks must leave the message unacknowledged.
    let invalid = json!({"recipient":mailbox(f.conversation),"message_id":owner,"offset":"99999","max_bytes":10});
    assert_eq!(
        f.post("/v1/supervisor/inbox/body", Some(&token), invalid)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let read: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_inbox_receipts WHERE message_id=$1)",
    )
    .bind(owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(!read);
    let chunk = json!({"recipient":mailbox(f.conversation),"message_id":owner,"offset":"0","max_bytes":16384});
    let (status, body) = f
        .post("/v1/supervisor/inbox/body", Some(&token), chunk)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["body"], "next owner message");
    let disposition: String =
        sqlx::query_scalar("SELECT disposition FROM supervisor_inbox_receipts WHERE message_id=$1")
            .bind(owner)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(disposition, "read");
}

/// Owner chat state follows the supervisor: an owner message is queued until
/// the supervisor's inbox returns it, then delivered, and once acknowledged
/// (`message.ack` read) History reports the receipt. Without `agent_receipts`
/// History keeps the fixed values earlier dashboards validate.
#[tokio::test]
async fn owner_chat_shows_a_queued_message_as_read_once_the_supervisor_acknowledges_it() {
    let (f, token) = running(None).await;
    let owner = f.send().await;
    let receipts = format!("{}?agent_receipts=true", f.history_path());
    let item = |history: &Value| {
        history["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["message_id"] == json!(owner))
            .cloned()
            .unwrap()
    };
    let state = |item: &Value| {
        (
            item["logical_admission"].clone(),
            item["host_delivery"].clone(),
            item["agent_receipt"].clone(),
        )
    };
    // Queued: the supervisor has not seen it yet.
    let (status, history) = f.human("GET", &receipts, None).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    super::conversation_schema(&history);
    assert_eq!(
        state(&item(&history)),
        (json!("queued"), json!("not_attempted"), Value::Null)
    );
    // Delivered by an inbox page but not acknowledged: no receipt yet.
    let (status, page) = f
        .post(
            "/v1/supervisor/inbox",
            Some(&token),
            json!({"recipient":mailbox(f.conversation),"after":"0","limit":10}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let (_, history) = f.human("GET", &receipts, None).await;
    super::conversation_schema(&history);
    assert_eq!(
        state(&item(&history)),
        (json!("queued"), json!("delivered"), Value::Null)
    );
    // Acknowledged as read: the next History read reports it.
    let ack = json!({"operation_id":Uuid::new_v4(),"recipient":mailbox(f.conversation),"message_id":owner,"disposition":"read"});
    let (status, receipt) = f.post("/v1/supervisor/inbox/ack", Some(&token), ack).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let (status, history) = f.human("GET", &receipts, None).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    super::conversation_schema(&history);
    let acknowledged = item(&history);
    assert_eq!(acknowledged["host_delivery"], "delivered");
    assert_eq!(acknowledged["agent_receipt"]["disposition"], "read");
    assert!(
        acknowledged["agent_receipt"]["acknowledged_at_ms"]
            .as_u64()
            .unwrap()
            > 0
    );
    // The default History is unchanged for clients that do not opt in.
    let (status, plain) = f.human("GET", &f.history_path(), None).await;
    assert_eq!(status, StatusCode::OK, "{plain}");
    assert_eq!(
        state(&item(&plain)),
        (json!("queued"), json!("not_attempted"), Value::Null)
    );
}

/// The cutover migration (0208) turns each per-turn supervisor reply into a
/// post, so the owner chat keeps it in order with its attachments.
#[tokio::test]
async fn per_turn_replies_stay_in_the_owner_chat_after_the_cutover() {
    // The store as it was just before 0208, the cutover migration.
    let f = Fixture::new(207).await;
    let first = f.send().await;
    let second = f.send().await;
    let (actor, session) = (Uuid::new_v4(), Uuid::new_v4());
    let history: Value = serde_json::from_str(include_str!(
        "../../../../../protocol/human-supervisor-conversation/v1/history-attachments.example.json"
    ))
    .unwrap();
    let mut draft = history["items"][1]["attachments"][0].clone();
    let mut tx = f.pool.begin().await.unwrap();
    // The per-turn rows as the deleted writer left them; their guards and
    // keys belong to that writer, so the fixture skips them.
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let mut replies = Vec::new();
    for (generation, answered, body) in [(1_i64, first, "first reply"), (2, second, "second reply")]
    {
        let (reply, dispatch, reservation) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let attachments = if generation == 1 {
            draft["message_id"] = json!(reply);
            json!([draft])
        } else {
            json!([])
        };
        sqlx::query("INSERT INTO mailbox_messages(message_id,mailbox_key,cursor,thread_id,sender,recipient,payload_digest,body,created_at_ms) VALUES($1,repeat('e',64),$2,$3,$4,$5,repeat('f',64),$6,1000+$2)")
            .bind(reply).bind(generation).bind(f.conversation)
            .bind(json!({"kind":"central_supervisor","actor_id":actor,"generation":generation,"session_id":session}))
            .bind(json!({"kind":"global_supervisor_reply","conversation_id":f.conversation}))
            .bind(body).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO central_supervisor_mail_members(actor_id,reservation_id,ordinal,message_id,mailbox_key,cursor,payload_digest) SELECT $1,$2,0,message_id,mailbox_key,cursor,payload_digest FROM mailbox_messages WHERE message_id=$3")
            .bind(actor).bind(reservation).bind(answered).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO central_supervisor_dispatches(dispatch_id,host_operation_id,actor_id,reservation_id,generation,session_id,batch_digest,input_digest,input_bytes,created_at_ms) VALUES($1,$2,$3,$4,$5,$6,repeat('a',64),encode(sha256('turn'::bytea),'hex'),'turn'::bytea,1000)")
            .bind(dispatch).bind(Uuid::new_v4()).bind(actor).bind(reservation).bind(generation).bind(session)
            .execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO central_supervisor_replies(reply_message_id,reply_operation_id,dispatch_id,body_digest,association,attachments) VALUES($1,$2,$3,repeat('b',64),$4,$5)")
            .bind(reply).bind(Uuid::new_v4()).bind(dispatch)
            .bind(json!({"reply_message_id":reply})).bind(attachments)
            .execute(&mut *tx).await.unwrap();
        replies.push(reply);
    }
    tx.commit().await.unwrap();
    f.db.store().await;
    let (status, history) = f.human("GET", &f.history_path(), None).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    let items = history["items"].as_array().unwrap();
    let order: Vec<_> = items.iter().map(|i| i["message_id"].clone()).collect();
    assert_eq!(
        order,
        [
            json!(first),
            json!(replies[0]),
            json!(second),
            json!(replies[1])
        ],
        "each reply follows the owner message it answered"
    );
    assert_eq!(
        items[1]["author"],
        json!({"kind":"supervisor","actor_id":actor,"generation":1,"session_id":session})
    );
    assert_eq!(items[1]["body"], "first reply");
    assert_eq!(items[1]["attachments"], json!([draft]));
    assert_eq!(items[3]["attachments"], json!([]));
}

/// Exercise the same command envelope the native supervisor host sends, for
/// global and project credentials, without an operation ID inside params.
#[tokio::test]
async fn host_ack_marks_global_and_project_mail_read_and_excludes_it_from_new_mail() {
    for project in [None, Some(Uuid::new_v4())] {
        let (mut f, token) = running(project).await;
        f.app = aq_server::commands::mount(
            f.app.clone(),
            f.state.clone(),
            aq_server::commands::Listener::Machine,
        );
        let message = inbox_mail(&f, f.conversation, "handle once", 10).await;
        let operation = Uuid::new_v4();
        let ack = json!({"operation_id":operation,"params":{
            "recipient":mailbox(f.conversation),"message_id":message,"disposition":"read"
        }});
        let (status, response) = f
            .post("/api/v1/commands/message.ack", Some(&token), ack.clone())
            .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["disposition"], "read", "{response}");
        let (status, replay) = f
            .post("/api/v1/commands/message.ack", Some(&token), ack)
            .await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay, response);
        let (_, page) = f
            .post(
                "/v1/supervisor/inbox",
                Some(&token),
                json!({
                    "recipient":mailbox(f.conversation),"after":"0","limit":32,"unread_only":true
                }),
            )
            .await;
        assert!(
            page["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["message_id"] != json!(message))
        );
        let disposition: String = sqlx::query_scalar(
            "SELECT disposition FROM supervisor_inbox_receipts WHERE message_id=$1",
        )
        .bind(message)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(disposition, "read");
    }
}

#[tokio::test]
async fn notice_page_uses_the_inbox_byte_bound_and_skips_acknowledged_mail() {
    let (f, token) = running(None).await;
    let acknowledged = inbox_mail(&f, f.conversation, "already handled", 10).await;
    sqlx::query("INSERT INTO supervisor_inbox_receipts VALUES($1,'read',10)")
        .bind(acknowledged)
        .execute(&f.pool)
        .await
        .unwrap();
    for _ in 0..20 {
        inbox_mail(&f, f.conversation, &"x".repeat(16384), 11).await;
    }
    let mut tx = f.pool.begin().await.unwrap();
    let expected = aq_supervisor_control::read::inbox::page(
        &mut tx,
        aq_supervisor_control::read::inbox::Query {
            conversation: f.conversation,
            owner_after: 0,
            inbox_after: 0,
            thread: None,
            limit: 32,
            unread_only: true,
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let (status, actual) = f
        .post(
            "/v1/supervisor/inbox",
            Some(&token),
            json!({
                "recipient":mailbox(f.conversation),"after":"0","limit":32,"unread_only":true
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{actual}");
    assert!(expected.has_more);
    assert!(expected.messages.len() < 21);
    assert_eq!(actual["messages"], json!(expected.messages));
    assert_eq!(
        actual["next_cursor"],
        ((expected.owner_cursor as u128) << 64 | expected.inbox_cursor as u128).to_string()
    );
}

/// Durable messages with `message_id` in the store.
async fn stored(f: &Fixture, message: &Value) -> i64 {
    let id: Uuid = message.as_str().unwrap().parse().unwrap();
    sqlx::query_scalar("SELECT count(*) FROM mailbox_messages WHERE message_id=$1")
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

/// c4da946d: an accepted send whose answer is lost, followed by a restart
/// with a fresh credential, is resolved by resubmitting the exact retained
/// request. Exactly one durable message remains, and a retained identity
/// reused with other bytes is refused, for global and project supervisors.
#[tokio::test]
async fn a_send_whose_answer_was_lost_is_recorded_once_when_resubmitted() {
    for project in [None, Some(Uuid::new_v4())] {
        let (f, token) = running(project).await;
        // supervisor.post: the answer is lost (dropped), then the session restarts.
        let operation = Uuid::new_v4();
        let post = json!({"operation_id":operation,"body":"The release is green."});
        let (status, lost) = f
            .post("/v1/supervisor/post", Some(&token), post.clone())
            .await;
        assert_eq!(status, StatusCode::OK, "{lost}");
        let restarted = f.token().await;
        let (status, receipt) = f
            .post("/v1/supervisor/post", Some(&restarted), post.clone())
            .await;
        assert_eq!(
            (status, &receipt),
            (StatusCode::OK, &lost),
            "the original receipt"
        );
        let message = &receipt["message_id"];
        assert_eq!(stored(&f, message).await, 1);
        let posts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM supervisor_posts WHERE conversation_id=$1 AND message_id=$2",
        )
        .bind(f.conversation)
        .bind(message.as_str().unwrap().parse::<Uuid>().unwrap())
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(posts, 1);
        // Changed bytes under the retained identity are refused.
        let changed = json!({"operation_id":operation,"body":"The release is red."});
        let (status, _) = f
            .post("/v1/supervisor/post", Some(&restarted), changed)
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let renamed = json!({"operation_id":Uuid::new_v4(),"message_id":message,"body":"The release is green."});
        let (status, _) = f
            .post("/v1/supervisor/post", Some(&restarted), renamed)
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(stored(&f, message).await, 1);

        // message.send to the supervisor's own inbox, the same way.
        let inbox = inbox_thread(&f, f.conversation).await;
        let before = count(&f, inbox).await;
        let operation = Uuid::new_v4();
        let message = json!(Uuid::new_v4());
        let mail = json!({"operation_id":operation,"message_id":message,"thread_id":f.conversation,"recipient":mailbox(f.conversation),"body":"Checked: no stuck work."});
        let (status, lost) = f
            .post(
                "/v1/supervisor/messages/send",
                Some(&restarted),
                mail.clone(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{lost}");
        let again = f.token().await;
        let (status, receipt) = f
            .post("/v1/supervisor/messages/send", Some(&again), mail.clone())
            .await;
        assert_eq!((status, &receipt), (StatusCode::OK, &lost));
        assert_eq!(stored(&f, &message).await, 1);
        let mut changed = mail.clone();
        changed["body"] = json!("Checked: one stuck task.");
        let (status, _) = f
            .post("/v1/supervisor/messages/send", Some(&again), changed)
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let mut renamed = mail.clone();
        renamed["operation_id"] = json!(Uuid::new_v4());
        let (status, _) = f
            .post("/v1/supervisor/messages/send", Some(&again), renamed)
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(stored(&f, &message).await, 1);
        assert_eq!(count(&f, inbox).await, before + 1);
    }
}

/// Another authenticated request of the supervisor (its credential fence)
/// share-locks the session row until it commits, as authentication does.
async fn fence(f: &Fixture) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut fence = f.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM supervisor_sessions WHERE conversation_id=$1 FOR SHARE")
        .bind(f.conversation)
        .execute(&mut *fence)
        .await
        .unwrap();
    fence
}

/// Regression: two acknowledgements of one live supervisor that overlap each
/// held the session row `FOR SHARE` from authentication and then updated it,
/// so each waited for the other until `lock_timeout` refused both as
/// `identity_unavailable` ("supervisor conversation unavailable"). Both succeed.
#[tokio::test]
async fn overlapping_acknowledgements_of_one_supervisor_both_succeed() {
    let (f, token) = running(None).await;
    let first = inbox_mail(&f, f.conversation, "first", 10).await;
    let second = inbox_mail(&f, f.conversation, "second", 11).await;
    let ack = |message: Uuid| json!({"operation_id":Uuid::new_v4(),"recipient":mailbox(f.conversation),"message_id":message,"disposition":"read"});
    // Hold both acknowledgements on the session row until they overlap.
    let held = fence(&f).await;
    let release = async {
        for _ in 0..80 {
            let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND application_name='aq-supervisor-conversation' AND wait_event_type='Lock'")
                .fetch_one(&f.pool)
                .await
                .unwrap();
            if waiting == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        held.commit().await.unwrap();
    };
    let (one, two, ()) = tokio::join!(
        f.post("/v1/supervisor/inbox/ack", Some(&token), ack(first)),
        f.post("/v1/supervisor/inbox/ack", Some(&token), ack(second)),
        release,
    );
    for (status, body) in [one, two] {
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["disposition"], "read", "{body}");
    }
}

/// An acknowledgement that cannot lock its session row in time is refused as
/// retryable contention, not as an unavailable identity, and the same
/// operation succeeds once retried.
#[tokio::test]
async fn a_contended_acknowledgement_is_retryable_and_its_retry_succeeds() {
    let (f, token) = running(None).await;
    let message = inbox_mail(&f, f.conversation, "contended", 10).await;
    let ack = json!({"operation_id":Uuid::new_v4(),"recipient":mailbox(f.conversation),"message_id":message,"disposition":"read"});
    let held = fence(&f).await;
    let (status, refused) = f
        .post("/v1/supervisor/inbox/ack", Some(&token), ack.clone())
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{refused}");
    assert_eq!(refused["error"], "overloaded", "{refused}");
    held.rollback().await.unwrap();
    let (status, done) = f
        .post("/v1/supervisor/inbox/ack", Some(&token), ack.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["disposition"], "read");
    let (status, replay) = f.post("/v1/supervisor/inbox/ack", Some(&token), ack).await;
    assert_eq!((status, &replay), (StatusCode::OK, &done));
}
