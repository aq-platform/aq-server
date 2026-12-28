//! Long-running supervisors P2: a supervisor reads and acknowledges its own
//! owner and internal mail (`message.inbox`, `message.body`, `message.ack`) and posts to the
//! conversation the owner reads (`supervisor.post`). The credential names the
//! supervisor, so it can reach its own inbox and no other.
use super::super::Recipient;
use super::reply::{
    SupervisorPrincipal, authenticate_in_transaction, author, bearer, reply_recipient,
};
use super::*;
use axum::http::HeaderMap;

const POST_CONTRACT: &str = "supervisor-post-1";
/// A page of inbox mail stays under the history page bound.
const PAGE_LIMIT: u32 = 32;

fn parse<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    if bytes.is_empty() || bytes.len() > 131072 {
        return Err(invalid());
    }
    let raw = aq_agent_api::parse(bytes).map_err(|_| invalid())?;
    serde_json::from_value(raw).map_err(|_| invalid())
}

/// The supervisor of this request and its conversation, authenticated in `tx`.
async fn caller(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    service: &Service,
    headers: &HeaderMap,
) -> Result<(SupervisorPrincipal, Uuid)> {
    let at = stamp(state)?;
    let principal =
        authenticate_in_transaction(&service.pool, tx, bearer(headers)?, "messaging", at).await?;
    let identity = "SELECT conversation_id FROM supervisor_controls WHERE actor_id=$1";
    let conversation: Uuid = sqlx::query_scalar(identity)
        .bind(principal.actor_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?;
    Ok((principal, conversation))
}

/// [`caller`] for a request that updates its own `supervisor_sessions` row
/// (delivery cursors, input consumption). The row is write-locked before
/// authentication share-locks it, so concurrent inbox reads, body reads and
/// acknowledgements of one supervisor queue instead of deadlocking on the
/// lock upgrade and failing after `lock_timeout`.
async fn session_writer(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    service: &Service,
    headers: &HeaderMap,
) -> Result<(SupervisorPrincipal, Uuid)> {
    aq_supervisor_control::session::lock_for_update(tx, bearer(headers)?, stamp(state)?)
        .await
        .map_err(db)?;
    caller(state, tx, service, headers).await
}

/// Owner and internal mailbox keys, only when `recipient` names this supervisor.
async fn own_keys(
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
    recipient: &Recipient,
) -> Result<(String, String)> {
    match recipient {
        Recipient::GlobalSupervisor { conversation_id } if *conversation_id == conversation => {
            Ok((
                key(conversation)?,
                super::inbox_of(tx, conversation).await?.2,
            ))
        }
        _ => Err(missing()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListRequest {
    recipient: Recipient,
    /// Opaque cursor covering the independent owner and internal mail streams.
    after: String,
    thread_id: Option<Uuid>,
    #[serde(default)]
    unread_only: bool,
    limit: u32,
}

/// `message.inbox`: owner mail first, then internal mail, each oldest first.
pub(super) async fn list(
    State(state): State<AppState>,
    Extension(service): Extension<Arc<Service>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>> {
    let request: ListRequest = parse(&bytes)?;
    // A decimal cursor packs both independent mailbox positions. The low
    // half remains the original inbox cursor; owner mail is paged first.
    let after: u128 = request.after.parse().map_err(|_| invalid())?;
    let owner_after = i64::try_from(after >> 64).map_err(|_| invalid())?;
    let inbox_after = i64::try_from(after & u64::MAX as u128).map_err(|_| invalid())?;
    if request.after != after.to_string()
        || !(1..=PAGE_LIMIT).contains(&request.limit)
        || request.thread_id.is_some_and(|t| t.is_nil())
    {
        return Err(invalid());
    }
    let mut tx = service.tx().await?;
    let (_, conversation) = session_writer(&state, &mut tx, &service, &headers).await?;
    own_keys(&mut tx, conversation, &request.recipient).await?;
    let page = aq_supervisor_control::read::inbox::page(
        &mut tx,
        aq_supervisor_control::read::inbox::Query {
            conversation,
            owner_after,
            inbox_after,
            thread: request.thread_id,
            limit: request.limit,
            unread_only: request.unread_only,
        },
    )
    .await
    .map_err(db)?;
    // Inbox reads are delivery too. Advance only streams with returned mail,
    // never a caller-supplied cursor for an empty or unselected stream.
    if !page.messages.is_empty() {
        observed_input(&mut tx, conversation, stamp(&state)?).await?;
        let owner = page
            .messages
            .iter()
            .any(|m| m["recipient"]["kind"] == "global_supervisor");
        let internal = page
            .messages
            .iter()
            .any(|m| m["recipient"]["kind"] != "global_supervisor");
        sqlx::query("UPDATE supervisor_sessions SET delivered_cursor=GREATEST(delivered_cursor,$2),inbox_cursor=GREATEST(inbox_cursor,$3) WHERE conversation_id=$1")
            .bind(conversation).bind(if owner { page.owner_cursor } else { 0 }).bind(if internal { page.inbox_cursor } else { 0 })
            .execute(&mut *tx).await.map_err(db)?;
    }
    tx.commit().await.map_err(db)?;
    Ok(Json(
        json!({"api_version":1,"recipient":request.recipient,"after":request.after,"next_cursor":((page.owner_cursor as u128) << 64 | page.inbox_cursor as u128).to_string(),"has_more":page.has_more,"messages":page.messages}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BodyRequest {
    recipient: Recipient,
    message_id: Uuid,
    offset: String,
    max_bytes: u32,
}

/// `message.body`: one message of the caller's inbox, in bounded chunks.
pub(super) async fn body(
    State(state): State<AppState>,
    Extension(service): Extension<Arc<Service>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>> {
    let request: BodyRequest = parse(&bytes)?;
    let offset: usize = request.offset.parse().map_err(|_| invalid())?;
    if offset.to_string() != request.offset || !(1..=16384).contains(&request.max_bytes) {
        return Err(invalid());
    }
    let mut tx = service.tx().await?;
    let (_, conversation) = session_writer(&state, &mut tx, &service, &headers).await?;
    let (owner_mailbox, mailbox) = own_keys(&mut tx, conversation, &request.recipient).await?;
    let row = sqlx::query(
        "SELECT body,payload_digest,cursor FROM mailbox_messages WHERE message_id=$1 AND (mailbox_key=$2 OR (mailbox_key=$3 AND sender->>'kind'='owner'))",
    )
    .bind(request.message_id)
    .bind(&mailbox)
    .bind(&owner_mailbox)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .ok_or_else(missing)?;
    let text: String = row.get("body");
    if offset > text.len() || !text.is_char_boundary(offset) {
        return Err(invalid());
    }
    let mut end = offset
        .saturating_add(request.max_bytes as usize)
        .min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if end == offset && offset < text.len() {
        return Err(invalid());
    }
    // Only a valid, authorized body read acknowledges mail. This shares the
    // transaction with the read, including partial UTF-8 body chunks.
    let at = stamp(&state)?;
    acknowledge(&mut tx, request.message_id, "read", at).await?;
    if end > offset {
        observed_input(&mut tx, conversation, at).await?;
    }
    tx.commit().await.map_err(db)?;
    Ok(Json(
        json!({"api_version":1,"message_id":request.message_id,"cursor":row.get::<i64,_>("cursor").to_string(),"payload_digest":row.get::<String,_>("payload_digest"),"offset":request.offset,"next_offset":end.to_string(),"complete":end==text.len(),"body":&text[offset..end]}),
    ))
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Disposition {
    Received,
    Read,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AckRequest {
    operation_id: Uuid,
    recipient: Recipient,
    message_id: Uuid,
    disposition: Disposition,
}

/// `message.ack`: the caller acknowledges one message of its inbox.
pub(super) async fn ack(
    State(state): State<AppState>,
    Extension(service): Extension<Arc<Service>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>> {
    let request: AckRequest = parse(&bytes)?;
    if request.operation_id.is_nil() || request.message_id.is_nil() {
        return Err(invalid());
    }
    let at = i64::try_from(stamp(&state)?).map_err(|_| unavailable())?;
    let mut tx = service.tx().await?;
    let (principal, conversation) = session_writer(&state, &mut tx, &service, &headers).await?;
    let (owner_mailbox, mailbox) = own_keys(&mut tx, conversation, &request.recipient).await?;
    let sender = author(&principal);
    let actor = sender_key(&sender).map_err(|_| unavailable())?;
    let payload =
        digest(&json!({"kind":"supervisor_inbox_ack","request":&request,"sender":&sender}))
            .map_err(|_| unavailable())?;
    if let Some(old) = replay(&mut tx, &actor, request.operation_id, &payload)
        .await
        .map_err(|e| {
            if e.0 == "id_conflict" {
                conflict()
            } else {
                unavailable()
            }
        })?
    {
        tx.commit().await.map_err(db)?;
        return Ok(Json(old));
    }
    let cursor: i64 = sqlx::query_scalar(
        "SELECT cursor FROM mailbox_messages WHERE message_id=$1 AND (mailbox_key=$2 OR (mailbox_key=$3 AND sender->>'kind'='owner'))",
    )
    .bind(request.message_id)
    .bind(&mailbox)
    .bind(&owner_mailbox)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .ok_or_else(missing)?;
    let disposition = match request.disposition {
        Disposition::Received => "received",
        Disposition::Read => "read",
    };
    let kept = acknowledge(&mut tx, request.message_id, disposition, at as u64).await?;
    if disposition == "read" {
        observed_input(&mut tx, conversation, at as u64).await?;
    }
    let response = json!({"api_version":1,"operation_id":request.operation_id,"message_id":request.message_id,"recipient":request.recipient,"cursor":cursor.to_string(),"disposition":kept});
    receipt(&mut tx, &actor, request.operation_id, &payload, &response)
        .await
        .map_err(|_| unavailable())?;
    tx.commit().await.map_err(db)?;
    Ok(Json(response))
}

/// Record successful input consumption in the same transaction as the read.
/// Delivery-only acknowledgements must not refresh this observation.
async fn observed_input(
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
    at: u64,
) -> Result<()> {
    sqlx::query("UPDATE supervisor_sessions SET input_consumed_at_ms=GREATEST(input_consumed_at_ms,$2) WHERE conversation_id=$1")
        .bind(conversation).bind(i64::try_from(at).map_err(|_| unavailable())?)
        .execute(&mut **tx).await.map_err(db)?;
    Ok(())
}

/// Reading never regresses to `received`, and either acknowledgement stops
/// controller redelivery. Ownership is checked by the caller before this write.
async fn acknowledge(
    tx: &mut Transaction<'_, Postgres>,
    message: Uuid,
    disposition: &str,
    at: u64,
) -> Result<String> {
    sqlx::query_scalar("INSERT INTO supervisor_inbox_receipts(message_id,disposition,acknowledged_at_ms) VALUES($1,$2,$3) ON CONFLICT(message_id) DO UPDATE SET disposition=CASE WHEN supervisor_inbox_receipts.disposition='read' THEN 'read' ELSE EXCLUDED.disposition END,acknowledged_at_ms=EXCLUDED.acknowledged_at_ms RETURNING disposition")
        .bind(message).bind(disposition).bind(i64::try_from(at).map_err(|_| unavailable())?)
        .fetch_one(&mut **tx).await.map_err(db)
}

/// What a caller states. A post without an operation ID is not idempotent; a
/// post without a message ID takes one derived from its operation ID.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stated {
    operation_id: Option<Uuid>,
    message_id: Option<Uuid>,
    body: String,
}
#[derive(Serialize)]
struct PostRequest {
    operation_id: Uuid,
    message_id: Uuid,
    body: String,
}
impl From<Stated> for PostRequest {
    fn from(stated: Stated) -> Self {
        let operation_id = stated.operation_id.unwrap_or_else(Uuid::new_v4);
        let message_id = stated.message_id.unwrap_or_else(|| {
            let digest = sha2::Sha256::digest(operation_id.as_bytes());
            Uuid::from_slice(&digest[..16]).unwrap_or_else(|_| Uuid::new_v4())
        });
        Self {
            operation_id,
            message_id,
            body: stated.body,
        }
    }
}

/// A reused operation or message identity with other request bytes is a
/// conflict (409): the original send is durable and a retry must not change
/// it. Every other failure keeps the caller's own mapping.
fn send_error(e: crate::agent_access::Error, other: fn() -> AppError) -> AppError {
    if e.0 == "id_conflict" {
        conflict()
    } else {
        other()
    }
}

/// `supervisor.post`: the caller appends a message to its own conversation,
/// where the owner reads it. Nothing else a supervisor does reaches the owner
/// chat: there is no automatic final answer.
pub(super) async fn post(
    State(state): State<AppState>,
    Extension(service): Extension<Arc<Service>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>> {
    let request = PostRequest::from(parse::<Stated>(&bytes)?);
    if request.operation_id == request.message_id
        || request.operation_id.is_nil()
        || request.message_id.is_nil()
        || request.body.trim().is_empty()
        || request.body.len() > 16384
        || request.body.contains('\0')
    {
        return Err(invalid());
    }
    let at = stamp(&state)?;
    let mut tx = service.tx().await?;
    let (principal, conversation) = caller(&state, &mut tx, &service, &headers).await?;
    definition(&mut tx, Some(conversation), true).await?;
    let sender = author(&principal);
    let sender_key = sender_key(&sender).map_err(|_| unavailable())?;
    let payload = digest(&json!({"kind":"supervisor_post","conversation_id":conversation,"request":&request,"sender":&sender}))
        .map_err(|_| unavailable())?;
    if let Some(old) = replay(&mut tx, &sender_key, request.operation_id, &payload)
        .await
        .map_err(|e| send_error(e, unavailable))?
    {
        if old["contract"] != POST_CONTRACT {
            return Err(conflict());
        }
        tx.commit().await.map_err(db)?;
        return Ok(Json(old));
    }
    // Where the post sits among the owner messages: after the newest.
    let anchor: i64 = sqlx::query_scalar(
        "SELECT GREATEST(COALESCE((SELECT next_cursor-1 FROM mailbox_heads WHERE mailbox_key=$1),0),1)",
    )
    .bind(key(conversation)?)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let to = reply_recipient(conversation);
    let mailbox_key = digest(&to).map_err(|_| unavailable())?;
    let cursor = append(
        &mut tx,
        Mail {
            message_id: request.message_id,
            thread_id: conversation,
            recipient: to,
            mailbox_key,
            body: &request.body,
        },
        &sender,
        &payload,
        at,
    )
    .await
    .map_err(|e| send_error(e, unavailable))?;
    sqlx::query("INSERT INTO supervisor_posts(message_id,conversation_id,anchor) VALUES($1,$2,$3)")
        .bind(request.message_id)
        .bind(conversation)
        .bind(anchor)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let response = json!({"contract":POST_CONTRACT,"operation_id":request.operation_id,"message_id":request.message_id,"conversation_id":conversation,"cursor":cursor.to_string(),"disposition":"queued"});
    receipt(
        &mut tx,
        &sender_key,
        request.operation_id,
        &payload,
        &response,
    )
    .await
    .map_err(|_| unavailable())?;
    tx.commit().await.map_err(db)?;
    Ok(Json(response))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenewRequest {
    operation_id: Uuid,
}

/// `supervisor.renew`: the caller asks for its own fresh start at its next idle
/// point. The request names no supervisor; the credential names the caller.
/// The controller reads the control row's request as it does `supervisor.restart`.
pub(super) async fn renew(
    State(state): State<AppState>,
    Extension(service): Extension<Arc<Service>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>> {
    let request: RenewRequest = parse(&bytes)?;
    if request.operation_id.is_nil() {
        return Err(invalid());
    }
    let at = i64::try_from(stamp(&state)?).map_err(|_| unavailable())?;
    let mut tx = service.tx().await?;
    let (principal, conversation) = caller(&state, &mut tx, &service, &headers).await?;
    let sender = author(&principal);
    let actor = sender_key(&sender).map_err(|_| unavailable())?;
    let payload = digest(&json!({"kind":"supervisor_renew","conversation_id":conversation,"request":&request,"sender":&sender}))
        .map_err(|_| unavailable())?;
    if let Some(old) = replay(&mut tx, &actor, request.operation_id, &payload)
        .await
        .map_err(|e| {
            if e.0 == "id_conflict" {
                conflict()
            } else {
                unavailable()
            }
        })?
    {
        tx.commit().await.map_err(db)?;
        return Ok(Json(old));
    }
    let (enabled, pending): (bool, Option<Value>) = sqlx::query_as(
        "SELECT enabled,restart_request FROM supervisor_controls WHERE conversation_id=$1 FOR UPDATE",
    )
    .bind(conversation)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .ok_or_else(missing)?;
    // One restart or renewal at a time, as for supervisor.restart.
    if !enabled || pending.is_some() {
        return Err(conflict());
    }
    let restart = aq_supervisor_control::global_tools::RestartRequest {
        operation_id: request.operation_id,
        fresh: true,
        renew: true,
        requested_by: principal.actor_id,
        requested_at_ms: at,
    };
    sqlx::query("UPDATE supervisor_controls SET restart_request=$2 WHERE conversation_id=$1")
        .bind(conversation)
        .bind(json!(restart))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let response = json!({"api_version":1,"operation_id":request.operation_id,"conversation_id":conversation,"restart_request":restart});
    receipt(&mut tx, &actor, request.operation_id, &payload, &response)
        .await
        .map_err(|_| unavailable())?;
    tx.commit().await.map_err(db)?;
    Ok(Json(response))
}

/// Supervisor coordination stays in the target's inbox. A global supervisor
/// delegates across projects; a project supervisor replies to global or itself.
pub(super) async fn send(
    State(state): State<AppState>,
    Extension(service): Extension<Arc<Service>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>> {
    let request: super::super::Send = parse(&bytes).map_err(|_| AppError::BadRequest(
        "message.send requires operation_id, message_id, thread_id, recipient and body; supervisor recipient is {kind: global_supervisor, conversation_id: TARGET}; thread_id must equal TARGET".into(),
    ))?;
    if request.message_id.is_nil()
        || request.thread_id.is_nil()
        || request.body.trim().is_empty()
        || request.body.len() > 16384
        || request.body.contains('\0')
    {
        return Err(AppError::BadRequest(
            "message.send requires non-nil message_id and thread_id, and a nonblank body of at most 16384 bytes without NUL".into(),
        ));
    }
    let at = stamp(&state)?;
    let mut tx = service.tx().await?;
    let (principal, conversation) = caller(&state, &mut tx, &service, &headers).await?;
    let mut sender = author(&principal);
    sender["conversation_id"] = json!(conversation);
    let Recipient::GlobalSupervisor { conversation_id } = request.recipient else {
        if principal
            .project_id
            .is_some_and(|id| !request.recipient.scope().is_ok_and(|(_, p, _)| p == id))
        {
            return Err(missing());
        }
        // A reused message_id is an identity conflict, not a bad request.
        let response = super::super::send(&mut tx, request, sender, at)
            .await
            .map_err(|e| send_error(e, invalid))?;
        tx.commit().await.map_err(db)?;
        return Ok(Json(response));
    };
    if request.thread_id != conversation_id {
        return Err(AppError::BadRequest(
            "supervisor message.send requires thread_id to equal recipient.conversation_id; use recipient {kind: global_supervisor, conversation_id: TARGET} and thread_id TARGET, including for replies".into(),
        ));
    }
    let target = aq_supervisor_control::project(&mut tx, conversation_id)
        .await
        .map_err(db)?;
    if principal
        .project_id
        .is_some_and(|project| target.is_some_and(|id| id != project))
    {
        return Err(missing());
    }
    let payload = digest(&json!({"kind":"supervisor_mail","request":&request,"sender":&sender}))
        .map_err(|_| unavailable())?;
    let actor = sender_key(&sender).map_err(|_| unavailable())?;
    if let Some(old) = replay(&mut tx, &actor, request.operation_id, &payload)
        .await
        .map_err(|e| send_error(e, unavailable))?
    {
        tx.commit().await.map_err(db)?;
        return Ok(Json(old));
    }
    let (thread, recipient, mailbox_key) = super::inbox_of(&mut tx, conversation_id).await?;
    let cursor = append(
        &mut tx,
        Mail {
            message_id: request.message_id,
            thread_id: thread,
            recipient,
            mailbox_key,
            body: &request.body,
        },
        &sender,
        &payload,
        at,
    )
    .await
    .map_err(|e| send_error(e, unavailable))?;
    let response = json!({"api_version":1,"operation_id":request.operation_id,"message_id":request.message_id,"thread_id":thread,"recipient":request.recipient,"cursor":cursor.to_string(),"disposition":"queued"});
    receipt(&mut tx, &actor, request.operation_id, &payload, &response)
        .await
        .map_err(|_| unavailable())?;
    tx.commit().await.map_err(db)?;
    Ok(Json(response))
}
