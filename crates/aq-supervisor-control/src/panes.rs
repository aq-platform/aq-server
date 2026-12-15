//! The owner's reads behind the dashboard supervisor Inbox, Actions and Notes
//! tabs (`supervisor.inbox`, `supervisor.inbox.body`, `supervisor.actions`,
//! `supervisor.notes`), for the global supervisor and each project
//! supervisor. Long-running supervisors P11 put the tabs in the dashboard but
//! named no server read for them; these serve them from the data the server
//! already keeps: the mailbox `message.inbox` pages (typed by
//! `aq_dashboard_contract::supervisor_inbox`), the `supervisor_actions`
//! view (migration 0204) and the notes copy on `supervisor_sessions`.
//!
//! Read-only: an owner read neither acknowledges mail nor moves the
//! supervisor's delivery cursors, so the supervisor still sees its mail as
//! unread. Owner only, as `supervisor.inspect`: a project supervisor's bridge
//! refuses these paths because they name no project.
use crate::Service;
use aq_dashboard_contract::supervisor_inbox as contract;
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
pub use contract::SUBJECT_MAX_BYTES;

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
/// conversation and its internal inbox), as SQL over `m`, `i` and `r`, with
/// the supervisor's session `s` (delivery cursors), the sending supervisor's
/// conversation `who` and the project binding `pb` that names the sender's
/// project.
const MAIL: &str = "FROM supervisor_conversation_ids i JOIN mailbox_messages m ON (m.thread_id=i.conversation_id AND m.recipient->>'kind'='global_supervisor' AND m.sender->>'kind'='owner') OR (m.thread_id=i.inbox_id AND m.recipient->>'kind'='supervisor_inbox') LEFT JOIN supervisor_inbox_receipts r USING(message_id) LEFT JOIN supervisor_sessions s ON s.conversation_id=i.conversation_id LEFT JOIN LATERAL (SELECT sc.conversation_id AS sender_conversation,sc.project_id AS sender_project FROM supervisor_conversation_ids sc WHERE m.sender->>'kind'='central_supervisor' AND sc.conversation_id::text=COALESCE(m.sender->>'conversation_id',(SELECT c.conversation_id::text FROM supervisor_controls c WHERE c.actor_id::text=m.sender->>'actor_id'))) who ON true LEFT JOIN project_execution_bindings pb ON pb.project_id::text=COALESCE(who.sender_project::text,CASE WHEN m.sender->>'kind'='session' THEN m.sender->'binding'->>'project_id' END) WHERE i.conversation_id=$1";
/// The columns [`mail_item`] reads.
const MAIL_COLUMNS: &str = "m.message_id,m.thread_id,m.sender,m.body,m.created_at_ms,m.thread_id=i.conversation_id AS owner,(SELECT COALESCE(jsonb_agg(jsonb_build_object('attachment_id',a.attachment_id,'name',a.name,'media_type',a.media_type,'size_bytes',a.size_bytes) ORDER BY a.ordinal),'[]'::jsonb) FROM global_supervisor_attachments a WHERE a.message_id=m.message_id) AS attachment_list,r.disposition AS receipt,r.acknowledged_at_ms,CASE WHEN s.conversation_id IS NOT NULL THEN m.cursor<=CASE WHEN m.thread_id=i.conversation_id THEN s.delivered_cursor ELSE s.inbox_cursor END END AS delivered,who.sender_conversation,who.sender_project,pb.binding->>'name' AS project_name";

fn uuid_at(value: &Value, key: &str) -> Option<Uuid> {
    value.get(key)?.as_str()?.parse().ok()
}

/// A project binding's name as a sender shows it: trimmed, non-empty and
/// inside 256 bytes.
fn project_name(name: Option<String>) -> Option<String> {
    let name = name?;
    let name = contract::cut(name.trim(), 256);
    (!name.is_empty()).then(|| name.to_owned())
}

/// Who sent a message, from the stored sender and what the server resolved
/// for it: the sending supervisor's conversation and project, and the name of
/// the sender's project binding. Anything else is `unknown`.
pub fn sender(
    raw: &Value,
    conversation: Option<Uuid>,
    project: Option<Uuid>,
    name: Option<String>,
) -> contract::InboxSender {
    use contract::InboxSender as S;
    match raw.get("kind").and_then(Value::as_str) {
        Some("owner") => S::Owner,
        Some("central_supervisor") => match (conversation, project) {
            (Some(conversation_id), None) => S::GlobalSupervisor { conversation_id },
            (Some(conversation_id), Some(project_id)) => S::ProjectSupervisor {
                conversation_id,
                project_id,
                project_name: project_name(name),
            },
            (None, _) => S::Unknown,
        },
        Some("session") => {
            let binding = raw.get("binding").unwrap_or(&Value::Null);
            S::TaskSession {
                project_id: uuid_at(binding, "project_id"),
                task_id: uuid_at(binding, "task_id"),
                project_name: project_name(name),
            }
        }
        Some("system") => match raw.get("component").and_then(Value::as_str) {
            Some(c) if component(c) => S::System {
                component: c.to_owned(),
            },
            _ => S::Unknown,
        },
        _ => S::Unknown,
    }
}

/// `^[a-z][a-z0-9_.]{0,63}$`, the published component pattern.
fn component(c: &str) -> bool {
    let mut bytes = c.bytes();
    c.len() <= 64
        && bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.')
}

/// Delivery from the session's recorded cursor: none without a session.
pub fn delivery(delivered: Option<bool>) -> contract::InboxDelivery {
    contract::InboxDelivery {
        state: match delivered {
            Some(true) => contract::DeliveryState::Delivered,
            Some(false) => contract::DeliveryState::Pending,
            None => contract::DeliveryState::Unknown,
        },
    }
}

/// The supervisor's receipt, if any, as an acknowledgment.
pub fn acknowledgment(receipt: Option<&str>, at_ms: Option<i64>) -> contract::InboxAcknowledgment {
    use contract::AcknowledgmentState as A;
    let state = match receipt {
        Some("read") => A::Read,
        Some("received") => A::Received,
        _ => A::Unacknowledged,
    };
    contract::InboxAcknowledgment {
        state,
        at_ms: (state != A::Unacknowledged)
            .then(|| at_ms.and_then(|at| u64::try_from(at).ok()))
            .flatten(),
    }
}

fn mail_item(row: &sqlx::postgres::PgRow) -> Result<contract::SupervisorInboxMessage> {
    let body: String = row.get("body");
    let (inline, next) = contract::inline_body(&body);
    let acknowledgment = acknowledgment(
        row.get::<Option<String>, _>("receipt").as_deref(),
        row.get("acknowledged_at_ms"),
    );
    let attachments =
        serde_json::from_value(row.get::<Value, _>("attachment_list")).map_err(|_| {
            Error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Invalid stored attachment",
            )
        })?;
    Ok(contract::SupervisorInboxMessage {
        message_id: row.get("message_id"),
        thread_id: row.get("thread_id"),
        stream: if row.get::<bool, _>("owner") {
            contract::InboxStream::Owner
        } else {
            contract::InboxStream::Internal
        },
        sender: sender(
            &row.get::<Value, _>("sender"),
            row.get("sender_conversation"),
            row.get("sender_project"),
            row.get("project_name"),
        ),
        created_at_ms: row.get::<i64, _>("created_at_ms").max(0) as u64,
        subject: subject(&body),
        body: inline.to_owned(),
        body_bytes: body.len() as u64,
        body_truncated: next.is_some(),
        body_next_offset: next,
        read: acknowledgment.state == contract::AcknowledgmentState::Read,
        delivery: delivery(row.get("delivered")),
        acknowledgment,
        attachments,
    })
}

/// `supervisor.inbox`: the supervisor's mail, newest first, each body whole
/// or cut at [`contract::BODY_INLINE_MAX_BYTES`] and flagged.
async fn inbox(
    State(s): State<Service>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    query: std::result::Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<contract::SupervisorInboxPage>> {
    let page = page(query)?;
    let (mut tx, project) = begin(&s, headers, id).await?;
    let rows = sqlx::query(&format!("SELECT {MAIL_COLUMNS} {MAIL} AND ($2::bigint IS NULL OR (m.created_at_ms,m.message_id)<($2,$3)) ORDER BY m.created_at_ms DESC,m.message_id DESC LIMIT $4"))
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
    Ok(Json(contract::SupervisorInboxPage {
        api_version: contract::SupervisorInboxVersion::V1,
        conversation_id: id,
        project_id: project,
        items: rows.iter().map(mail_item).collect::<Result<_>>()?,
        next_cursor: next,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BodyQuery {
    offset: Option<u64>,
    max_bytes: Option<u32>,
}

/// `supervisor.inbox.body`: bytes `offset..` of one message of this
/// supervisor's mail, at most `max_bytes` (default and most
/// [`contract::BODY_CHUNK_MAX_BYTES`], at least [`contract::BODY_CHUNK_MIN_BYTES`]),
/// cut on a character boundary. Without parameters it is the whole body (a
/// mailbox body is at most 16 KiB). 400 for a bound outside these or an
/// offset past the body or inside a character, 404 for a message that is
/// not this supervisor's mail. It does not mark the message read.
async fn body(
    State(s): State<Service>,
    headers: HeaderMap,
    Path((id, message)): Path<(Uuid, Uuid)>,
    query: std::result::Result<Query<BodyQuery>, QueryRejection>,
) -> Result<Json<contract::SupervisorInboxBody>> {
    let Query(query) = query.map_err(|_| invalid())?;
    let max = query.max_bytes.unwrap_or(contract::BODY_CHUNK_MAX_BYTES);
    if !(contract::BODY_CHUNK_MIN_BYTES..=contract::BODY_CHUNK_MAX_BYTES).contains(&max) {
        return Err(invalid());
    }
    let offset = usize::try_from(query.offset.unwrap_or(0)).map_err(|_| invalid())?;
    let (mut tx, _) = begin(&s, headers, id).await?;
    let text: String = sqlx::query_scalar(&format!("SELECT m.body {MAIL} AND m.message_id=$2"))
        .bind(id)
        .bind(message)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error(StatusCode::NOT_FOUND, "Message not found"))?;
    tx.rollback().await?;
    let (part, next) = contract::chunk(&text, offset, max as usize).ok_or_else(invalid)?;
    Ok(Json(contract::SupervisorInboxBody {
        api_version: contract::SupervisorInboxVersion::V1,
        conversation_id: id,
        message_id: message,
        body_bytes: text.len() as u64,
        offset: offset as u64,
        body: part.to_owned(),
        next_offset: next,
    }))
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
    fn senders_are_resolved_or_unknown() {
        use contract::InboxSender as S;
        let (c, p) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let name = || Some("  Museum ".to_owned());
        let owner = json!({"kind":"owner","user_id":c});
        assert_eq!(sender(&owner, None, None, None), S::Owner);
        let sup = json!({"kind":"central_supervisor","actor_id":c,"conversation_id":c});
        assert_eq!(
            sender(&sup, Some(c), None, None),
            S::GlobalSupervisor { conversation_id: c }
        );
        assert_eq!(
            sender(&sup, Some(c), Some(p), name()),
            S::ProjectSupervisor {
                conversation_id: c,
                project_id: p,
                project_name: Some("Museum".into())
            }
        );
        assert_eq!(sender(&sup, None, None, name()), S::Unknown);
        let session = json!({"kind":"session","binding":{"project_id":p,"task_id":c}});
        assert_eq!(
            sender(&session, None, None, Some(" ".into())),
            S::TaskSession {
                project_id: Some(p),
                task_id: Some(c),
                project_name: None
            }
        );
        assert_eq!(
            sender(
                &json!({"kind":"system","component":"supervisor.nudge"}),
                None,
                None,
                None
            ),
            S::System {
                component: "supervisor.nudge".into()
            }
        );
        for raw in [
            json!({"kind":"system","component":"Not A Component"}),
            json!({"kind":"system"}),
            json!({"kind":"robot"}),
            json!(null),
        ] {
            assert_eq!(sender(&raw, None, None, None), S::Unknown, "{raw}");
        }
    }

    #[test]
    fn delivery_and_acknowledgment_are_separate_facts() {
        use contract::{AcknowledgmentState as A, DeliveryState as D};
        assert_eq!(delivery(Some(true)).state, D::Delivered);
        assert_eq!(delivery(Some(false)).state, D::Pending);
        assert_eq!(delivery(None).state, D::Unknown);
        assert_eq!(acknowledgment(None, None).state, A::Unacknowledged);
        assert_eq!(acknowledgment(None, None).at_ms, None);
        let read = acknowledgment(Some("read"), Some(7));
        assert_eq!((read.state, read.at_ms), (A::Read, Some(7)));
        let received = acknowledgment(Some("received"), Some(5));
        assert_eq!((received.state, received.at_ms), (A::Received, Some(5)));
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
