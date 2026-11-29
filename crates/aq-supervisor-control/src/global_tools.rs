//! Global supervisor and owner tools. Project supervisors cannot reach these
//! owner paths through the bridge: none names their project.
use crate::{Service, api::replay_control};
use aq_manual_sessions::Error;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::Row;
use uuid::Uuid;

type Result<T> = std::result::Result<T, Error>;
fn missing() -> Error {
    Error(StatusCode::NOT_FOUND, "Supervisor not found")
}
fn invalid() -> Error {
    Error(StatusCode::BAD_REQUEST, "Invalid supervisor tool request")
}

pub(crate) fn routes() -> Router<Service> {
    Router::new()
        .route("/api/supervisors/{id}/inspect", get(inspect))
        .route(
            "/api/supervisors/{id}/nudge",
            // The mailbox body can occupy 16 KiB before JSON escaping and
            // envelope fields, as on the existing supervisor mail routes.
            post(nudge).layer(DefaultBodyLimit::max(131072)),
        )
        .route("/api/supervisors/{id}/restart", post(restart))
}

async fn inspect(
    State(s): State<Service>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    (s.owner)(headers).await?;
    let (limits, _) = aq_role_settings::supervisor_limits(&s.pool)
        .await
        .map_err(|_| {
            Error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Supervisor Settings unavailable",
            )
        })?;
    let now = chrono::Utc::now().timestamp_millis();
    let mut tx = s.pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let mut out: Value = sqlx::query_scalar("SELECT jsonb_build_object('conversation_id',c.conversation_id,'project_id',i.project_id,'enabled',c.enabled,'profile',c.profile,'restart_request',c.restart_request,'session',to_jsonb(s)-'notes'-'terminal_tail','notes',COALESCE(s.notes,''),'terminal_tail',COALESCE(s.terminal_tail,''),'terminal_at_ms',s.terminal_at_ms) FROM supervisor_controls c JOIN supervisor_conversation_ids i USING(conversation_id) LEFT JOIN supervisor_sessions s USING(conversation_id) WHERE c.conversation_id=$1")
        .bind(id).fetch_optional(&mut *tx).await?.ok_or_else(missing)?;
    let (count, oldest): (i64, Option<i64>) = sqlx::query_as("SELECT count(*),min(m.created_at_ms) FROM supervisor_conversation_ids i JOIN mailbox_messages m ON m.thread_id=i.inbox_id LEFT JOIN supervisor_inbox_receipts r USING(message_id) WHERE i.conversation_id=$1 AND r.disposition IS DISTINCT FROM 'read'")
        .bind(id).fetch_one(&mut *tx).await?;
    let actions: Vec<Value> = sqlx::query_scalar("SELECT to_jsonb(a) FROM supervisor_actions a WHERE conversation_id=$1 ORDER BY recorded_at_ms DESC,audit_id DESC LIMIT $2")
        .bind(id).bind(limits.inspect_actions as i64).fetch_all(&mut *tx).await?;
    let last: Option<i64> = sqlx::query_scalar(
        "SELECT max(recorded_at_ms) FROM supervisor_actions WHERE conversation_id=$1",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    tx.rollback().await?;
    out["unread_inbox"] = json!({"count":count,"oldest_at_ms":oldest,"oldest_age_ms":oldest.map(|at|now.saturating_sub(at).max(0))});
    out["actions"] = json!(actions);
    out["last_command_at_ms"] = json!(last);
    // Reapply current Settings if the owner reduced a bound since publication.
    out["notes"] = json!(bounded_text(
        out["notes"].as_str().unwrap_or_default(),
        limits.notes_max_bytes as usize
    ));
    out["terminal_tail"] = json!(terminal_tail(
        out["terminal_tail"].as_str().unwrap_or_default(),
        limits.inspect_terminal_lines,
        limits.inspect_terminal_max_bytes
    ));
    Ok(Json(out))
}

/// A UTF-8 prefix inside a byte bound.
pub fn bounded_text(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
/// The newest lines, with a UTF-8 suffix if the byte bound is smaller.
pub fn terminal_tail(text: &str, lines: u64, bytes: u64) -> String {
    let kept = text.lines().rev().take(lines as usize).collect::<Vec<_>>();
    let text = kept.into_iter().rev().collect::<Vec<_>>().join("\n");
    let mut start = text.len().saturating_sub(bytes as usize);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Nudge {
    operation_id: Uuid,
    body: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Restart {
    operation_id: Uuid,
    fresh: bool,
}
/// Retained on the control row until the controller proves stop and launches.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartRequest {
    pub operation_id: Uuid,
    pub fresh: bool,
    /// `supervisor.renew`: a fresh start at the next idle point, not a stop now.
    #[serde(default)]
    pub renew: bool,
    pub requested_by: Uuid,
    pub requested_at_ms: i64,
}

async fn nudge(
    State(s): State<Service>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(v): Json<Nudge>,
) -> Result<Json<Value>> {
    if v.body.trim().is_empty() || v.body.len() > 16384 || v.body.contains('\0') {
        return Err(invalid());
    }
    mutate(
        &s,
        headers,
        id,
        v.operation_id,
        json!({"kind":"nudge","body":v.body}),
    )
    .await
}
async fn restart(
    State(s): State<Service>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(v): Json<Restart>,
) -> Result<Json<Value>> {
    mutate(
        &s,
        headers,
        id,
        v.operation_id,
        json!({"kind":"restart","fresh":v.fresh}),
    )
    .await
}
async fn mutate(
    s: &Service,
    headers: HeaderMap,
    id: Uuid,
    op: Uuid,
    mut request: Value,
) -> Result<Json<Value>> {
    let actor = (s.owner)(headers).await?;
    if id.is_nil() || op.is_nil() {
        return Err(invalid());
    }
    request["conversation_id"] = json!(id);
    let mut tx = s.pool.begin().await?;
    // Same operation namespace and lock as supervisor.set.
    sqlx::query("SELECT pg_advisory_xact_lock(109109)")
        .execute(&mut *tx)
        .await?;
    if let Some(receipt) = replay_control(&mut tx, op, actor, &request).await? {
        return Ok(Json(receipt));
    }
    let row = sqlx::query("SELECT enabled,restart_request FROM supervisor_controls WHERE conversation_id=$1 FOR UPDATE")
        .bind(id).fetch_optional(&mut *tx).await?.ok_or_else(missing)?;
    let at = chrono::Utc::now().timestamp_millis();
    let receipt = if request["kind"] == "restart" {
        if !row.get::<bool, _>("enabled")
            || row.get::<Option<Value>, _>("restart_request").is_some()
        {
            return Err(Error(
                StatusCode::CONFLICT,
                "Supervisor is disabled or a restart is pending",
            ));
        }
        let restart = RestartRequest {
            operation_id: op,
            fresh: request["fresh"].as_bool().unwrap_or(false),
            renew: false,
            requested_by: actor,
            requested_at_ms: at,
        };
        sqlx::query("UPDATE supervisor_controls SET restart_request=$2 WHERE conversation_id=$1")
            .bind(id)
            .bind(json!(restart))
            .execute(&mut *tx)
            .await?;
        json!({"operation_id":op,"conversation_id":id,"restart_request":restart})
    } else {
        let inbox = crate::inbox_id(&mut tx, id).await?;
        let recipient = json!({"kind":"supervisor_inbox","inbox_id":inbox});
        let key = hex::encode(Sha256::digest(recipient.to_string().as_bytes()));
        sqlx::query("INSERT INTO mailbox_heads(mailbox_key) VALUES($1) ON CONFLICT DO NOTHING")
            .bind(&key)
            .execute(&mut *tx)
            .await?;
        let cursor: i64 = sqlx::query_scalar("UPDATE mailbox_heads SET next_cursor=next_cursor+1 WHERE mailbox_key=$1 RETURNING next_cursor-1")
            .bind(&key).fetch_one(&mut *tx).await?;
        let message = Uuid::new_v4();
        let sender = json!({"kind":"system","component":"supervisor.nudge","requested_by":actor});
        let payload = hex::encode(Sha256::digest(request.to_string().as_bytes()));
        sqlx::query("INSERT INTO mailbox_messages(message_id,mailbox_key,cursor,thread_id,sender,recipient,payload_digest,body,created_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)")
            .bind(message).bind(key).bind(cursor).bind(inbox).bind(sender).bind(recipient).bind(payload).bind(request["body"].as_str().unwrap_or_default()).bind(at).execute(&mut *tx).await?;
        json!({"operation_id":op,"conversation_id":id,"message_id":message,"kind":"nudge"})
    };
    sqlx::query("INSERT INTO supervisor_control_operations(operation_id,actor_id,request,receipt,created_at_ms) VALUES($1,$2,$3,$4,$5)")
        .bind(op).bind(actor).bind(request).bind(&receipt).bind(at).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(receipt))
}
