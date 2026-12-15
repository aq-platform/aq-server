//! Page the independent owner and internal streams identically for reads and wakes.
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

pub struct Page {
    pub messages: Vec<Value>,
    pub owner_cursor: i64,
    pub inbox_cursor: i64,
    pub has_more: bool,
}

pub struct Query {
    pub conversation: Uuid,
    pub owner_after: i64,
    pub inbox_after: i64,
    pub thread: Option<Uuid>,
    pub limit: u32,
    pub unread_only: bool,
}

pub async fn page(tx: &mut Transaction<'_, Postgres>, query: Query) -> sqlx::Result<Page> {
    read_page(tx, query, false).await
}

/// Owner mail and escalation replies only. This independent cursor lets a
/// reply bypass an event backlog without marking intervening events delivered.
pub async fn immediate_page(
    tx: &mut Transaction<'_, Postgres>,
    query: Query,
) -> sqlx::Result<Page> {
    read_page(tx, query, true).await
}

async fn read_page(
    tx: &mut Transaction<'_, Postgres>,
    query: Query,
    immediate: bool,
) -> sqlx::Result<Page> {
    let rows = sqlx::query("SELECT m.*,m.thread_id=i.conversation_id AS owner,(SELECT COALESCE(jsonb_agg(jsonb_build_object('id',a.attachment_id,'name',a.name,'media_type',a.media_type,'size_bytes',a.size_bytes,'digest',a.digest) ORDER BY a.ordinal),'[]'::jsonb) FROM global_supervisor_attachments a WHERE a.message_id=m.message_id) AS attachments,r.disposition AS receipt FROM supervisor_conversation_ids i JOIN mailbox_messages m ON (m.thread_id=i.conversation_id AND m.recipient->>'kind'='global_supervisor' AND m.sender->>'kind'='owner') OR (m.thread_id=i.inbox_id AND m.recipient->>'kind'='supervisor_inbox') LEFT JOIN supervisor_inbox_receipts r USING(message_id) WHERE i.conversation_id=$1 AND m.cursor>CASE WHEN m.thread_id=i.conversation_id THEN $2 ELSE $3 END AND ($4::uuid IS NULL OR m.thread_id=$4) AND (NOT $6 OR r.message_id IS NULL) AND (NOT $7 OR m.sender->>'kind' IN ('owner','central_supervisor') OR m.sender @> '{\"kind\":\"system\",\"component\":\"supervisor_question_answer\"}'::jsonb) ORDER BY owner DESC,m.cursor LIMIT $5")
        .bind(query.conversation).bind(query.owner_after).bind(query.inbox_after)
        .bind(query.thread).bind(i64::from(query.limit) + 1).bind(query.unread_only).bind(immediate)
        .fetch_all(&mut **tx).await?;
    let mut page = Page {
        has_more: rows.len() > query.limit as usize,
        messages: Vec::new(),
        owner_cursor: query.owner_after,
        inbox_cursor: query.inbox_after,
    };
    let mut bytes = 1024;
    for row in rows.into_iter().take(query.limit as usize) {
        let item = json!({"message_id":row.get::<Uuid,_>("message_id"),"thread_id":row.get::<Uuid,_>("thread_id"),"cursor":row.get::<i64,_>("cursor").to_string(),"sender":row.get::<Value,_>("sender"),"recipient":row.get::<Value,_>("recipient"),"body":row.get::<String,_>("body"),"attachments":row.get::<Value,_>("attachments"),"payload_digest":row.get::<String,_>("payload_digest"),"created_at_ms":row.get::<i64,_>("created_at_ms"),"disposition":row.get::<Option<String>,_>("receipt").unwrap_or_else(||"queued".into()),"delivery":Value::Null});
        bytes += item.to_string().len();
        if !page.messages.is_empty() && bytes > 262144 {
            page.has_more = true;
            break;
        }
        if row.get::<bool, _>("owner") {
            page.owner_cursor = row.get("cursor");
        } else {
            page.inbox_cursor = row.get("cursor");
        }
        page.messages.push(item);
    }
    Ok(page)
}
