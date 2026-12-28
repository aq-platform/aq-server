use super::*;
use aq_supervisor_control::wire::{Discovery, Limits};
pub(super) async fn discovery(
    Extension(service): Extension<Arc<Service>>,
    RequireOwner(user): RequireOwner,
) -> Result<Json<Discovery>> {
    discover(service, user, None).await
}
pub(super) async fn project_discovery(
    Extension(service): Extension<Arc<Service>>,
    RequireOwner(user): RequireOwner,
    Path(project): Path<Uuid>,
) -> Result<Json<Discovery>> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT conversation_id FROM supervisor_conversation_ids WHERE project_id=$1",
    )
    .bind(project)
    .fetch_optional(&service.pool)
    .await
    .map_err(db)?;
    discover(service, user, Some(id.ok_or_else(missing)?)).await
}
async fn discover(service: Arc<Service>, user: User, id: Option<Uuid>) -> Result<Json<Discovery>> {
    let mut tx = service.tx().await?;
    owner(&mut tx, &user).await?;
    let conversation = definition(&mut tx, id, false).await?;
    tx.commit().await.map_err(db)?;
    Ok(Json(Discovery {
        contract: CONTRACT,
        runtime: live_runtime(&service.pool, conversation.id).await,
        conversation,
        limits: Limits {
            body_bytes: 16384,
            context_refs: writes::MAX_CONTEXT_REFS as u8,
            attachments: service.limits.max_files_per_message as u8,
            history_page: 16,
        },
        attachments: aq_supervisor_control::attachments::capability(&service.limits),
    }))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Page {
    before: Option<String>,
    after: Option<String>,
    limit: Option<u8>,
    /// Opt-in: owner items report the supervisor's acknowledgement in
    /// `agent_receipt` and `host_delivery`. Without it they keep the original
    /// fixed `not_attempted`/null values that earlier dashboards validate.
    #[serde(default)]
    agent_receipts: bool,
}
#[derive(Serialize)]
struct Human {
    kind: &'static str,
    user_id: Uuid,
}
#[derive(Serialize)]
struct Message {
    message_id: Uuid,
    thread_id: Uuid,
    conversation_id: Uuid,
    cursor: String,
    author: Human,
    body: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    task_references: Vec<aq_human_work::task_references::Reference>,
    body_digest: String,
    created_at_ms: u64,
    /// X5: pinned context refs; omitted when the message has none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    context: Vec<writes::ContextRef>,
    /// agile-vault-27: owner files bound to this message, in Create order;
    /// omitted when the message has none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<attachments::Descriptor>,
    logical_admission: &'static str,
    host_delivery: &'static str,
    agent_receipt: Option<AgentReceipt>,
}
/// The supervisor's acknowledgement of an owner message (`message.ack`, or a
/// body read, which acknowledges as `read`).
#[derive(Serialize)]
struct AgentReceipt {
    disposition: String,
    acknowledged_at_ms: u64,
}
#[derive(Serialize)]
struct SupervisorAuthor {
    kind: &'static str,
    actor_id: Uuid,
    generation: u64,
    session_id: Uuid,
}

/// `supervisor.post`: a message the supervisor posted on its own, with no
/// dispatch behind it. Its cursor is `"anchor.r"` like a reply's.
#[derive(Serialize)]
struct Post {
    message_id: Uuid,
    thread_id: Uuid,
    conversation_id: Uuid,
    cursor: String,
    author: SupervisorAuthor,
    body: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    task_references: Vec<aq_human_work::task_references::Reference>,
    body_digest: String,
    created_at_ms: u64,
    attachments: Vec<Value>,
    logical_admission: &'static str,
    host_delivery: &'static str,
    agent_receipt: Option<Value>,
}
#[derive(Serialize)]
#[serde(untagged)]
enum Item {
    Human(Message),

    Posted(Post),
}
#[derive(Serialize)]
pub(super) struct History {
    contract: &'static str,
    conversation: Conversation,
    runtime: Runtime,
    direction: &'static str,
    through_cursor: String,
    items: Vec<Item>,
    next_cursor: Option<String>,
    has_more: bool,
}
fn message(row: sqlx::postgres::PgRow, id: Uuid, receipts: bool) -> Result<Message> {
    let sender: Value = row.get("sender");
    let recipient_value: Value = row.get("recipient");
    let thread: Uuid = row.get("thread_id");
    let message_id: Uuid = row.get("message_id");
    let body: String = row.get("body");
    let cursor: i64 = row.get("cursor");
    let at: i64 = row.get("created_at_ms");
    let payload: String = row.get("payload_digest");
    let context = writes::stored_context(row.get("context_refs"))?;
    let attachments = attachments::stored(row.get("attachment_items"))?;
    let user = sender
        .get("user_id")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<Uuid>().ok())
        .filter(|u| !u.is_nil())
        .ok_or_else(unavailable)?;
    if sender != author(user)
        || recipient_value != recipient(id)
        || thread != id
        || message_id.is_nil()
        || body.trim().is_empty()
        || body.len() > 16384
        || body.contains('\0')
        || cursor <= 0
        || at <= 0
        || payload.len() != 64
        || !payload
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(unavailable());
    }
    let (host_delivery, agent_receipt) = if receipts {
        delivery(&row)?
    } else {
        ("not_attempted", None)
    };
    Ok(Message {
        message_id,
        thread_id: thread,
        conversation_id: id,
        cursor: cursor.to_string(),
        author: Human {
            kind: "human",
            user_id: user,
        },
        body_digest: hash(body.as_bytes()),
        body,
        task_references: vec![],
        created_at_ms: at as u64,
        context,
        attachments,
        logical_admission: "queued",
        host_delivery,
        agent_receipt,
    })
}
/// What the owner sees of an owner message after admission: `delivered` once
/// the supervisor's inbox page returned it or the supervisor acknowledged it,
/// with the acknowledgement itself as the agent receipt.
fn delivery(row: &sqlx::postgres::PgRow) -> Result<(&'static str, Option<AgentReceipt>)> {
    let disposition: Option<String> = row.get("receipt_disposition");
    let at: Option<i64> = row.get("receipt_at_ms");
    let receipt = match (disposition, at) {
        (Some(disposition), Some(at)) if matches!(disposition.as_str(), "received" | "read") => {
            Some(AgentReceipt {
                disposition,
                acknowledged_at_ms: u64::try_from(at).map_err(|_| unavailable())?,
            })
        }
        (None, None) => None,
        _ => return Err(unavailable()),
    };
    let delivered = receipt.is_some() || row.get::<bool, _>("delivered");
    Ok((
        if delivered {
            "delivered"
        } else {
            "not_attempted"
        },
        receipt,
    ))
}
/// A position in the merged conversation order. An owner message at mailbox
/// cursor `c` is `(c, 0)`, rendered `"c"`. A supervisor reply is
/// `(anchor, r)`, rendered `"anchor.r"`: `anchor` is the max cursor of the
/// batch it answers and `r` (>= 1) its own reply-mailbox cursor. Replies sort
/// after the owner message they answer and before the next one.
pub(super) type Position = (i64, i64);
pub(super) fn position(s: &str, zero: bool) -> Result<Position> {
    match s.split_once('.') {
        Some((anchor, reply)) => Ok((positive(anchor)?, positive(reply)?)),
        None if zero => Ok((cursor(s)?, 0)),
        None => Ok((positive(s)?, 0)),
    }
}
pub(super) fn render((at, reply): Position) -> String {
    if reply == 0 {
        at.to_string()
    } else {
        format!("{at}.{reply}")
    }
}
impl Page {
    fn bounds(&self, id: Uuid) -> Result<(u8, bool, Position)> {
        if id.is_nil() || self.before.is_some() && self.after.is_some() {
            return Err(invalid());
        }
        let limit = self.limit.unwrap_or(16);
        if !(1..=16).contains(&limit) {
            return Err(invalid());
        }
        let before = self
            .before
            .as_deref()
            .map(|s| position(s, false))
            .transpose()?;
        let after = self
            .after
            .as_deref()
            .map(|s| position(s, true))
            .transpose()?;
        let bound = after.or(before).unwrap_or((i64::MAX, i64::MAX));
        Ok((limit, after.is_some(), bound))
    }
}
async fn history_items(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    bound: Position,
    through: i64,
    limit: u8,
    forward: bool,
    receipts: bool,
) -> Result<Vec<(Position, Item)>> {
    let mailbox = key(id)?;
    // Exclusive bound in the merged order; both streams are filtered by the
    // same row comparison so a page boundary may fall between any two items.
    let (anchor, at) = bound;
    // Owner mail only: agent-sent supervisor mail (bold-stone-51) is not yet
    // rendered to humans; it reaches the supervisor through dispatch.
    let human_sql = if forward {
        "SELECT m.*,c.refs AS context_refs,{descriptors} AS attachment_items,r.disposition AS receipt_disposition,r.acknowledged_at_ms AS receipt_at_ms,COALESCE(m.cursor<=s.delivered_cursor,false) AS delivered FROM mailbox_messages m LEFT JOIN global_supervisor_message_context c ON c.message_id=m.message_id LEFT JOIN supervisor_inbox_receipts r ON r.message_id=m.message_id LEFT JOIN supervisor_sessions s ON s.conversation_id=m.thread_id WHERE m.mailbox_key=$1 AND m.sender->>'kind'='owner' AND (m.cursor,0::bigint)>($2,$3) AND m.cursor<=$4 ORDER BY m.cursor LIMIT $5"
    } else {
        "SELECT m.*,c.refs AS context_refs,{descriptors} AS attachment_items,r.disposition AS receipt_disposition,r.acknowledged_at_ms AS receipt_at_ms,COALESCE(m.cursor<=s.delivered_cursor,false) AS delivered FROM mailbox_messages m LEFT JOIN global_supervisor_message_context c ON c.message_id=m.message_id LEFT JOIN supervisor_inbox_receipts r ON r.message_id=m.message_id LEFT JOIN supervisor_sessions s ON s.conversation_id=m.thread_id WHERE m.mailbox_key=$1 AND m.sender->>'kind'='owner' AND (m.cursor,0::bigint)<($2,$3) AND m.cursor<=$4 ORDER BY m.cursor DESC LIMIT $5"
    };
    let fetch = i64::from(limit) + 1;
    let human_sql = human_sql.replace("{descriptors}", attachments::DESCRIPTORS);
    let humans = sqlx::query(&human_sql)
        .bind(&mailbox)
        .bind(anchor)
        .bind(at)
        .bind(through)
        .bind(fetch)
        .fetch_all(&mut **tx)
        .await
        .map_err(db)?
        .into_iter()
        .map(|row| {
            let position = (row.get("cursor"), 0);
            message(row, id, receipts).map(|m| (position, m))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut humans = humans
        .into_iter()
        .map(|(p, m)| (p, Item::Human(m)))
        .peekable();
    let mut replies = posts(tx, id, bound, through, fetch, forward)
        .await?
        .into_iter()
        .peekable();
    let mut merged = Vec::new();
    while merged.len() <= usize::from(limit) {
        let next = match (humans.peek(), replies.peek()) {
            (None, None) => break,
            (Some(_), None) => humans.next(),
            (None, Some(_)) => replies.next(),
            (Some(h), Some(r)) if (h.0 < r.0) == forward => humans.next(),
            _ => replies.next(),
        };
        merged.push(next.ok_or_else(unavailable)?);
    }
    Ok(merged)
}
/// The supervisor's own posts in the same exclusive bound as the other
/// streams, in page order.
async fn posts(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    bound: Position,
    through: i64,
    fetch: i64,
    forward: bool,
) -> Result<Vec<(Position, Item)>> {
    let (anchor, at) = bound;
    let sql = if forward {
        "SELECT m.*,p.anchor,p.attachments AS post_attachments FROM supervisor_posts p JOIN mailbox_messages m ON m.message_id=p.message_id WHERE p.conversation_id=$1 AND (p.anchor,m.cursor)>($2,$3) AND p.anchor<=$4 ORDER BY p.anchor,m.cursor LIMIT $5"
    } else {
        "SELECT m.*,p.anchor,p.attachments AS post_attachments FROM supervisor_posts p JOIN mailbox_messages m ON m.message_id=p.message_id WHERE p.conversation_id=$1 AND (p.anchor,m.cursor)<($2,$3) AND p.anchor<=$4 ORDER BY p.anchor DESC,m.cursor DESC LIMIT $5"
    };
    sqlx::query(sql)
        .bind(id)
        .bind(anchor)
        .bind(at)
        .bind(through)
        .bind(fetch)
        .fetch_all(&mut **tx)
        .await
        .map_err(db)?
        .into_iter()
        .map(|row| post(row, id).map(|(position, post)| (position, Item::Posted(post))))
        .collect()
}

fn post(row: sqlx::postgres::PgRow, id: Uuid) -> Result<(Position, Post)> {
    let sender: Value = row.get("sender");
    let author = |field: &str| {
        sender
            .get(field)
            .and_then(Value::as_str)?
            .parse::<Uuid>()
            .ok()
    };
    let (actor_id, session_id) = (author("actor_id"), author("session_id"));
    let generation = sender.get("generation").and_then(Value::as_u64);
    let (Some(actor_id), Some(session_id), Some(generation)) = (actor_id, session_id, generation)
    else {
        return Err(unavailable());
    };
    let body: String = row.get("body");
    let (cursor, at, anchor): (i64, i64, i64) = (
        row.get("cursor"),
        row.get("created_at_ms"),
        row.get("anchor"),
    );
    let message_id: Uuid = row.get("message_id");
    let attachments = row
        .get::<Value, _>("post_attachments")
        .as_array()
        .cloned()
        .filter(|items| {
            items.len() <= 4
                && items
                    .iter()
                    .all(|item| item["message_id"] == json!(message_id))
        })
        .ok_or_else(unavailable)?;

    if sender["kind"] != "central_supervisor"
        || row.get::<Value, _>("recipient") != reply::reply_recipient(id)
        || row.get::<Uuid, _>("thread_id") != id
        || body.trim().is_empty()
        || body.len() > 16384
        || cursor <= 0
        || at <= 0
        || anchor <= 0
    {
        return Err(unavailable());
    }
    Ok((
        (anchor, cursor),
        Post {
            message_id,
            thread_id: id,
            conversation_id: id,
            cursor: render((anchor, cursor)),
            author: SupervisorAuthor {
                kind: "supervisor",
                actor_id,
                generation,
                session_id,
            },
            body_digest: hash(body.as_bytes()),
            body,
            task_references: vec![],
            created_at_ms: at as u64,
            attachments,
            logical_admission: "queued",
            host_delivery: "not_attempted",
            agent_receipt: None,
        },
    ))
}
impl History {
    fn page(
        &mut self,
        merged: Vec<(Position, Item)>,
        limit: u8,
        forward: bool,
    ) -> Result<Vec<(Position, Item)>> {
        let mut bytes = serde_json::to_vec(self).map_err(|_| unavailable())?.len() + 256;
        let mut page = Vec::new();
        for (at, mut item) in merged {
            if page.len() >= usize::from(limit) {
                self.has_more = true;
                break;
            }
            let mut size = serde_json::to_vec(&item).map_err(|_| unavailable())?.len() + 1;
            if page.is_empty() && bytes.checked_add(size).is_none_or(|n| n > PAGE_BYTES) {
                // Optional links must not make an otherwise readable message
                // too large for even a one-item page.
                match &mut item {
                    Item::Human(m) => m.task_references.clear(),
                    Item::Posted(m) => m.task_references.clear(),
                }
                size = serde_json::to_vec(&item).map_err(|_| unavailable())?.len() + 1;
            }
            if bytes.checked_add(size).is_none_or(|n| n > PAGE_BYTES) {
                self.has_more = true;
                break;
            }
            bytes += size;
            page.push((at, item));
        }
        if self.has_more {
            self.next_cursor = Some(render(page.last().ok_or_else(unavailable)?.0));
        }
        if !forward {
            page.reverse();
        }
        Ok(page)
    }
}
pub(super) async fn history(
    State(state): State<AppState>,
    Extension(service): Extension<Arc<Service>>,
    RequireOwner(user): RequireOwner,
    Path(id): Path<Uuid>,
    Query(page): Query<Page>,
) -> Result<Json<History>> {
    let (limit, forward, bound) = page.bounds(id)?;
    // Before the transaction: the pool is two connections wide.
    let runtime = live_runtime(&service.pool, id).await;
    let mut tx = service.tx().await?;
    owner(&mut tx, &user).await?;
    let conversation = definition(&mut tx, Some(id), false).await?;
    let next: Option<i64> =
        sqlx::query_scalar("SELECT next_cursor FROM mailbox_heads WHERE mailbox_key=$1")
            .bind(key(id)?)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    let through = next
        .unwrap_or(1)
        .checked_sub(1)
        .filter(|v| *v >= 0)
        .ok_or_else(unavailable)?;
    // A post made before any owner message is anchored at 1.

    let through = {
        let anchored: Option<i64> =
            sqlx::query_scalar("SELECT max(anchor) FROM supervisor_posts WHERE conversation_id=$1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        through.max(anchored.unwrap_or(0))
    };
    let mut merged = history_items(
        &mut tx,
        id,
        bound,
        through,
        limit,
        forward,
        page.agent_receipts,
    )
    .await?;
    tx.commit().await.map_err(db)?;
    // Enrichment is optional. Never make durable history depend on Graph,
    // and never resolve against a partial catalog after a failed read.
    let has_candidates = merged.iter().any(|(_, item)| {
        let body = match item {
            Item::Human(m) => &m.body,
            Item::Posted(m) => &m.body,
        };
        // The resolver accepts only IDs/prefixes with at least eight hex digits.
        body.as_bytes()
            .windows(8)
            .any(|w| w.iter().all(u8::is_ascii_hexdigit))
    });
    if has_candidates
        && let Ok(Ok(tasks)) = tokio::time::timeout(
            Duration::from_millis(1500),
            crate::agent_access::human::task_references::catalog(
                &state,
                &user,
                service.pool.clone(),
            ),
        )
        .await
    {
        for (_, item) in &mut merged {
            match item {
                Item::Human(m) => {
                    m.task_references = aq_human_work::task_references::resolve(&m.body, &tasks)
                }
                Item::Posted(m) => {
                    m.task_references = aq_human_work::task_references::resolve(&m.body, &tasks)
                }
            }
        }
    }
    let mut result = History {
        contract: CONTRACT,
        conversation,
        runtime,
        direction: if forward { "forward" } else { "backward" },
        through_cursor: through.to_string(),
        items: vec![],
        next_cursor: None,
        has_more: false,
    };
    let page = result.page(merged, limit, forward)?;
    result.items = page.into_iter().map(|(_, item)| item).collect();
    if serde_json::to_vec(&result)
        .map_err(|_| unavailable())?
        .len()
        > PAGE_BYTES
    {
        return Err(unavailable());
    }
    Ok(Json(result))
}
