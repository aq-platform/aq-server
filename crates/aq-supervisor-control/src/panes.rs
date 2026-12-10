//! The owner's reads behind the dashboard supervisor Inbox, Actions and Notes
//! tabs (`supervisor.inbox`, `supervisor.inbox.body`, `supervisor.actions`,
//! `supervisor.notes`), for the global supervisor and each project
//! supervisor. Long-running supervisors P11 put the tabs in the dashboard but
//! named no server read for them; these serve them from the data the server
//! already keeps: the mailbox `message.inbox` pages, the `supervisor_actions`
//! view (migration 0204) and the notes copy on `supervisor_sessions`.
//!
//! Read-only: an owner read neither acknowledges mail nor moves the
//! supervisor's delivery cursors, so the supervisor still sees its mail as
//! unread. Owner only, as `supervisor.inspect`: a project supervisor's bridge
//! refuses these paths because they name no project.
use crate::Service;
use aq_manual_sessions::Error;
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Error>;

/// Page size when the caller names none, and the most it may ask for.
pub const DEFAULT_LIMIT: u32 = 25;
pub const MAX_LIMIT: u32 = 100;
/// The bytes of a message's first line shown as its subject.
pub const SUBJECT_MAX_BYTES: usize = 120;

pub(crate) fn routes() -> Router<Service> {
    Router::new()
        .route("/api/supervisors/{id}/inbox", get(inbox))
        .route("/api/supervisors/{id}/inbox/{message_id}", get(body))
        .route("/api/supervisors/{id}/actions", get(actions))
        .route("/api/supervisors/{id}/notes", get(notes))
}

fn invalid() -> Error {
    Error(StatusCode::BAD_REQUEST, "Invalid supervisor pane request")
}
fn missing() -> Error {
    Error(StatusCode::NOT_FOUND, "Supervisor not found")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PageQuery {
    limit: Option<u32>,
    cursor: Option<String>,
}

/// Where a newest-first page ended: a time and the row's ID, as
/// `<millis>:<uuid>`. Opaque to callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub at_ms: i64,
    pub id: Uuid,
}
impl Cursor {
    pub fn encode(self) -> String {
        format!("{}:{}", self.at_ms, self.id)
    }
    /// The cursor `encode` wrote, and nothing else.
    pub fn parse(text: &str) -> Option<Self> {
        let (at, id) = text.split_once(':')?;
        let cursor = Self {
            at_ms: at.parse().ok()?,
            id: id.parse().ok()?,
        };
        (cursor.encode() == text && cursor.at_ms >= 0).then_some(cursor)
    }
}

struct Page {
    limit: u32,
    after: Option<Cursor>,
}
fn page(query: std::result::Result<Query<PageQuery>, QueryRejection>) -> Result<Page> {
    let Query(query) = query.map_err(|_| invalid())?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(invalid());
    }
    let after = match query.cursor {
        None => None,
        Some(text) => Some(Cursor::parse(&text).ok_or_else(invalid)?),
    };
    Ok(Page { limit, after })
}

/// A read-only snapshot, after the owner check and the supervisor lookup.
async fn begin(
    s: &Service,
    headers: HeaderMap,
    id: Uuid,
) -> Result<(Transaction<'static, Postgres>, Option<Uuid>)> {
    (s.owner)(headers).await?;
    let mut tx = s.pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let project: Option<Uuid> = sqlx::query_scalar("SELECT i.project_id FROM supervisor_controls c JOIN supervisor_conversation_ids i USING(conversation_id) WHERE c.conversation_id=$1")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(missing)?;
    Ok((tx, project))
}

/// The first non-blank line, cut to [`SUBJECT_MAX_BYTES`] on a character
/// boundary. Mail has no subject field; this is what a list shows instead.
pub fn subject(body: &str) -> String {
    let line = body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    crate::global_tools::bounded_text(line, SUBJECT_MAX_BYTES).to_owned()
}

/// What an action came to: `refused` when denied, `running` while a
/// completion-tracked command (`gh`) has not exited, `failed` on a non-zero
/// exit, else `ok`.
pub fn outcome(decision: &str, target: &Value) -> &'static str {
    if decision != "allow" {
        return "refused";
    }
    match target.get("exit_code") {
        Some(Value::Null) => "running",
        Some(code) if code.as_i64() != Some(0) => "failed",
        _ => "ok",
    }
}

/// The mail `message.inbox` pages for this supervisor (owner mail in its
/// conversation and its internal inbox), as SQL over `m`, `i` and `r`.
const MAIL: &str = "FROM supervisor_conversation_ids i JOIN mailbox_messages m ON (m.thread_id=i.conversation_id AND m.recipient->>'kind'='global_supervisor' AND m.sender->>'kind'='owner') OR (m.thread_id=i.inbox_id AND m.recipient->>'kind'='supervisor_inbox') LEFT JOIN supervisor_inbox_receipts r USING(message_id) WHERE i.conversation_id=$1";

fn mail_item(row: &sqlx::postgres::PgRow) -> Value {
    let body: String = row.get("body");
    let disposition = row
        .get::<Option<String>, _>("receipt")
        .unwrap_or_else(|| "queued".into());
    json!({
        "message_id": row.get::<Uuid, _>("message_id"),
        "thread_id": row.get::<Uuid, _>("thread_id"),
        "stream": if row.get::<bool, _>("owner") { "owner" } else { "internal" },
        "sender": row.get::<Value, _>("sender"),
        "subject": subject(&body),
        "size_bytes": body.len(),
        "attachment_count": row.get::<i64, _>("attachments"),
        "created_at_ms": row.get::<i64, _>("created_at_ms"),
        "read": disposition == "read",
        "disposition": disposition,
    })
}

/// `supervisor.inbox`: the supervisor's mail, newest first, without bodies.
async fn inbox(
    State(s): State<Service>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    query: std::result::Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Value>> {
    let page = page(query)?;
    let (mut tx, project) = begin(&s, headers, id).await?;
    let rows = sqlx::query(&format!("SELECT m.message_id,m.thread_id,m.sender,m.body,m.created_at_ms,m.thread_id=i.conversation_id AS owner,(SELECT count(*) FROM global_supervisor_attachments a WHERE a.message_id=m.message_id) AS attachments,r.disposition AS receipt {MAIL} AND ($2::bigint IS NULL OR (m.created_at_ms,m.message_id)<($2,$3)) ORDER BY m.created_at_ms DESC,m.message_id DESC LIMIT $4"))
        .bind(id)
        .bind(page.after.map(|c| c.at_ms))
        .bind(page.after.map(|c| c.id))
        .bind(i64::from(page.limit) + 1)
        .fetch_all(&mut *tx)
        .await?;
    tx.rollback().await?;
    let more = rows.len() > page.limit as usize;
    let rows = &rows[..rows.len().min(page.limit as usize)];
    let next = more.then(|| {
        let last = rows.last().expect("a full page");
        Cursor {
            at_ms: last.get("created_at_ms"),
            id: last.get("message_id"),
        }
        .encode()
    });
    Ok(Json(json!({
        "api_version": 1,
        "conversation_id": id,
        "project_id": project,
        "items": rows.iter().map(mail_item).collect::<Vec<_>>(),
        "next_cursor": next,
    })))
}

/// `supervisor.inbox.body`: one message of the supervisor's mail, whole
/// (a mailbox body is at most 16 KiB). It does not mark the message read.
async fn body(
    State(s): State<Service>,
    headers: HeaderMap,
    Path((id, message)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>> {
    let (mut tx, _) = begin(&s, headers, id).await?;
    let row = sqlx::query(&format!("SELECT m.message_id,m.thread_id,m.sender,m.body,m.created_at_ms,m.thread_id=i.conversation_id AS owner,(SELECT COALESCE(jsonb_agg(jsonb_build_object('id',a.attachment_id,'name',a.name,'media_type',a.media_type,'size_bytes',a.size_bytes,'digest',a.digest) ORDER BY a.ordinal),'[]'::jsonb) FROM global_supervisor_attachments a WHERE a.message_id=m.message_id) AS attachment_list,(SELECT count(*) FROM global_supervisor_attachments a WHERE a.message_id=m.message_id) AS attachments,r.disposition AS receipt {MAIL} AND m.message_id=$2"))
        .bind(id)
        .bind(message)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error(StatusCode::NOT_FOUND, "Message not found"))?;
    tx.rollback().await?;
    let mut out = mail_item(&row);
    out["api_version"] = json!(1);
    out["conversation_id"] = json!(id);
    out["body"] = json!(row.get::<String, _>("body"));
    out["attachments"] = row.get::<Value, _>("attachment_list");
    Ok(Json(out))
}

/// `supervisor.actions`: the commands the supervisor issued, newest first,
/// with their outcome.
async fn actions(
    State(s): State<Service>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    query: std::result::Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Value>> {
    let page = page(query)?;
    let (mut tx, project) = begin(&s, headers, id).await?;
    let rows = sqlx::query("SELECT audit_id,recorded_at_ms,command,target,decision,reason_code,operation_id,task_id,project_id FROM supervisor_actions WHERE conversation_id=$1 AND ($2::bigint IS NULL OR (recorded_at_ms,audit_id)<($2,$3)) ORDER BY recorded_at_ms DESC,audit_id DESC LIMIT $4")
        .bind(id)
        .bind(page.after.map(|c| c.at_ms))
        .bind(page.after.map(|c| c.id))
        .bind(i64::from(page.limit) + 1)
        .fetch_all(&mut *tx)
        .await?;
    tx.rollback().await?;
    let more = rows.len() > page.limit as usize;
    let rows = &rows[..rows.len().min(page.limit as usize)];
    let next = more.then(|| {
        let last = rows.last().expect("a full page");
        Cursor {
            at_ms: last.get("recorded_at_ms"),
            id: last.get("audit_id"),
        }
        .encode()
    });
    let items = rows
        .iter()
        .map(|row| {
            let decision: String = row.get("decision");
            let target: Value = row.get("target");
            json!({
                "audit_id": row.get::<Uuid, _>("audit_id"),
                "recorded_at_ms": row.get::<i64, _>("recorded_at_ms"),
                "command": row.get::<String, _>("command"),
                "outcome": outcome(&decision, &target),
                "decision": decision,
                "reason_code": row.get::<Option<String>, _>("reason_code"),
                "target": target,
                "operation_id": row.get::<Option<Uuid>, _>("operation_id"),
                "task_id": row.get::<Option<Uuid>, _>("task_id"),
                "project_id": row.get::<Option<Uuid>, _>("project_id"),
            })
        })
        .collect::<Vec<_>>();
    Ok(Json(json!({
        "api_version": 1,
        "conversation_id": id,
        "project_id": project,
        "items": items,
        "next_cursor": next,
    })))
}

/// `supervisor.notes`: the latest copy of the supervisor's `notes.md`, the
/// only one the server keeps. One item, or none before the controller copied
/// any; `next_cursor` is always null.
async fn notes(
    State(s): State<Service>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    let (limits, _) = aq_role_settings::supervisor_limits(&s.pool)
        .await
        .map_err(|_| {
            Error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Supervisor Settings unavailable",
            )
        })?;
    let (mut tx, project) = begin(&s, headers, id).await?;
    let row = sqlx::query(
        "SELECT instance_id,notes,notes_at_ms FROM supervisor_sessions WHERE conversation_id=$1",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.rollback().await?;
    let items = row
        .filter(|row| !row.get::<String, _>("notes").is_empty())
        .map(|row| {
            let text: String = row.get("notes");
            // Reapply current Settings if the owner reduced the bound since.
            let bounded = crate::global_tools::bounded_text(&text, limits.notes_max_bytes as usize);
            json!({
                "session_instance_id": row.get::<Uuid, _>("instance_id"),
                "updated_at_ms": row.get::<Option<i64>, _>("notes_at_ms"),
                "truncated": bounded.len() < text.len(),
                "text": bounded,
            })
        })
        .into_iter()
        .collect::<Vec<_>>();
    Ok(Json(json!({
        "api_version": 1,
        "conversation_id": id,
        "project_id": project,
        "items": items,
        "next_cursor": Value::Null,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip_and_refuse_anything_else() {
        let c = Cursor {
            at_ms: 42,
            id: Uuid::from_u128(7),
        };
        assert_eq!(Cursor::parse(&c.encode()), Some(c));
        for bad in [
            "",
            "42",
            "-1:00000000-0000-0000-0000-000000000007",
            "042:00000000-0000-0000-0000-000000000007",
            "42:00000000000000000000000000000007",
            "42:x",
        ] {
            assert_eq!(Cursor::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn subject_is_the_first_line_within_its_bound() {
        assert_eq!(
            subject("\n  Digest: 3 findings \nbody"),
            "Digest: 3 findings"
        );
        let long = "é".repeat(100);
        let s = subject(&long);
        assert!(s.len() <= SUBJECT_MAX_BYTES && long.starts_with(&s));
    }

    #[test]
    fn outcomes() {
        assert_eq!(outcome("deny", &json!({})), "refused");
        assert_eq!(outcome("allow", &json!({})), "ok");
        assert_eq!(outcome("allow", &json!({"exit_code":null})), "running");
        assert_eq!(outcome("allow", &json!({"exit_code":0})), "ok");
        assert_eq!(outcome("allow", &json!({"exit_code":2})), "failed");
    }
}
