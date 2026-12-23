//! Human global-conversation admission over AQ-11 mail, never runtime delivery.
mod attachments;

mod inbox;
mod marker;
mod reads;
pub mod reply;
mod telemetry;
mod writes;
use super::{Envelope as Mail, append, digest, receipt, replay, sender_key};
use crate::{AppState, authz::RequireOwner, error::AppError, store::User};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest as _;
use sqlx::{PgPool, Postgres, Row, Transaction, postgres::PgPoolOptions};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use uuid::Uuid;
pub(crate) use writes::action::SendMessage;

pub use writes::digest_in;
pub(crate) use writes::system_message;
pub(crate) use writes::{
    supervisor_answer_with_operation, system_message_in, system_message_with_operation,
    system_wait_in,
};
type Result<T> = std::result::Result<T, AppError>;
const CONTRACT: &str = "human-supervisor-conversation-1";
pub(super) const MAX_OPERATIONS: i64 = 4096;
pub(super) const MAX_BYTES: i64 = 64 * 1024 * 1024;
const PAGE_BYTES: usize = 262144;
fn invalid() -> AppError {
    AppError::BadRequest("invalid bounded supervisor conversation request".into())
}
fn unavailable() -> AppError {
    AppError::IdentityUnavailable("supervisor conversation unavailable".into())
}
fn conflict() -> AppError {
    AppError::Conflict("operation identity conflicts; inspect original operation".into())
}
fn missing() -> AppError {
    AppError::NotFound("conversation or operation not found".into())
}
/// Row-lock contention (a lock timeout or deadlock) and a saturated pool are
/// transient: the caller may retry the same operation (`overloaded`, 503 with
/// `Retry-After`). Neither says anything about the conversation's identity.
fn db(error: sqlx::Error) -> AppError {
    if aq_machine_control::is_contention(&error) || crate::error::is_saturation(&error) {
        AppError::Busy
    } else {
        unavailable()
    }
}
fn hash(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}
fn positive(s: &str) -> Result<i64> {
    if s.starts_with('0') || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    s.parse::<i64>().ok().filter(|n| *n > 0).ok_or_else(invalid)
}
fn cursor(s: &str) -> Result<i64> {
    if s == "0" { Ok(0) } else { positive(s) }
}
fn stamp(state: &AppState) -> Result<u64> {
    u64::try_from((state.clock)().timestamp_millis())
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(unavailable)
}
use aq_supervisor_control::wire::{Conversation, Runtime, author, recipient};
fn runtime() -> Runtime {
    Runtime::unavailable()
}
/// X4: owner reads report the active central session bound to this
/// conversation. Admission receipts keep the admission-time [`runtime`].
async fn live_runtime(pool: &PgPool, conversation: Uuid) -> Runtime {
    let binding = sqlx::query_scalar::<_, Value>("SELECT jsonb_build_object('session_id',c.session_id,'instance_id',s.instance_id,'phase',s.phase) FROM supervisor_controls c JOIN supervisor_sessions s USING(conversation_id) WHERE c.conversation_id=$1 AND c.enabled AND s.phase IN ('starting','running','restarting')")
        .bind(conversation).fetch_optional(pool).await.ok().flatten();
    let ready = binding.is_none() && aq_supervisor_control::connected(pool, conversation).await;
    Runtime::live(binding, ready)
}
pub(crate) struct Service {
    pool: PgPool,
    gate: Semaphore,
    /// The effective owner attachment limits (`[supervisor_attachments]`).
    limits: aq_supervisor_control::attachments::Limits,
}
impl Service {
    pub(crate) fn new(state: &AppState) -> Self {
        Self {
            pool: PgPoolOptions::new()
                .max_connections(2)
                .acquire_timeout(Duration::from_millis(500))
                .idle_timeout(aq_machine_control::connections::SECONDARY_IDLE)
                .connect_lazy_with(
                    state
                        .store
                        .pool
                        .connect_options()
                        .as_ref()
                        .clone()
                        .application_name("aq-supervisor-conversation"),
                ),
            gate: Semaphore::new(2),
            limits: state.config.supervisor_attachments,
        }
    }
    async fn tx(&self) -> Result<Transaction<'_, Postgres>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        sqlx::query("SELECT set_config('statement_timeout','1000ms',true),set_config('lock_timeout','500ms',true)").execute(&mut *tx).await.map_err(db)?;
        Ok(tx)
    }
}
pub fn routes(state: &AppState) -> Router<AppState> {
    let service = Arc::new(Service::new(state));
    let max_file_bytes = service.limits.max_file_bytes;
    Router::new()
        .route("/api/human/conversations/global", get(reads::discovery))
        .route(
            "/api/human/conversations/projects/{project}",
            get(reads::project_discovery),
        )
        .route(
            "/api/human/conversations/{conversation}/messages",
            get(reads::history).post(writes::enqueue),
        )
        .route(
            "/api/human/conversations/{conversation}/operations/{operation}",
            get(writes::lookup),
        )
        .route(
            "/api/human/conversations/{conversation}/read-marker",
            get(marker::read).put(marker::write),
        )
        .route(
            "/api/human/conversations/{conversation}/attachments/{attachment}",
            get(attachments::download)
                .put(attachments::upload)
                .delete(attachments::unstage)
                .layer(DefaultBodyLimit::max(max_file_bytes)),
        )
        .route(
            "/api/human/conversations/{conversation}/attachments/{attachment}/metadata",
            get(attachments::metadata),
        )
        .route(
            "/api/human/conversations/{conversation}/telemetry",
            get(telemetry::for_owner),
        )
        .merge(crate::owner_gates::routes())
        .layer(DefaultBodyLimit::max(131072))
        .layer(Extension(service.clone()))
        .layer(middleware::from_fn_with_state(service, gate))
}
/// F1b: supervisor machine routes, authenticated by the generation-bound
/// supervisor credential only (never a worker or owner session).
pub fn supervisor_routes(state: &AppState) -> Router<AppState> {
    let service = Arc::new(Service::new(state));
    let router = Router::new()
        .route(
            "/v1/supervisor/conversation/attachments/{attachment}",
            get(attachments::supervisor_download),
        )
        .route(
            "/v1/supervisor/conversation/attachments/{attachment}/text",
            get(attachments::supervisor_download),
        );

    let router = router
        .route(
            "/v1/supervisor/conversations/{conversation}/telemetry",
            get(telemetry::for_supervisor),
        )
        .route("/v1/supervisor/messages/send", post(inbox::send))
        .route("/v1/supervisor/inbox", post(inbox::list))
        .route("/v1/supervisor/inbox/body", post(inbox::body))
        .route("/v1/supervisor/inbox/ack", post(inbox::ack))
        .route("/v1/supervisor/post", post(inbox::post))
        .route("/v1/supervisor/renew", post(inbox::renew));
    router
        .layer(DefaultBodyLimit::max(131072))
        .layer(Extension(service.clone()))
        .layer(middleware::from_fn_with_state(service, gate))
}
async fn gate(State(service): State<Arc<Service>>, request: Request, next: Next) -> Response {
    // Every request in flight holds a permit: a refusal is load shedding, so
    // the caller may retry rather than treat the conversation as unavailable.
    let Ok(_permit) = service.gate.try_acquire() else {
        return AppError::Busy.into_response();
    };
    let mut response = match tokio::time::timeout(Duration::from_secs(4), next.run(request)).await {
        Ok(r) => r,
        Err(_) => unavailable().into_response(),
    };
    response
        .headers_mut()
        .insert("cache-control", "no-store".parse().unwrap());
    response
}
async fn owner(tx: &mut Transaction<'_, Postgres>, user: &User) -> Result<()> {
    let row = sqlx::query("SELECT role,email,issuer,subject FROM users WHERE id=$1 FOR SHARE")
        .bind(user.id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?
        .ok_or_else(missing)?;
    if row.get::<String, _>("role") != "owner"
        || row.get::<String, _>("email") != user.email
        || row.get::<Option<String>, _>("issuer") != user.issuer
        || row.get::<Option<String>, _>("subject") != user.subject
    {
        return Err(AppError::Forbidden(
            "current owner identity required".into(),
        ));
    }
    Ok(())
}
async fn definition(
    tx: &mut Transaction<'_, Postgres>,
    id: Option<Uuid>,
    write: bool,
) -> Result<Conversation> {
    aq_supervisor_control::definition(tx, id, write)
        .await
        .map_err(|error| match error {
            sqlx::Error::RowNotFound if id.is_some() => missing(),
            _ => unavailable(),
        })
}
fn key(conversation: Uuid) -> Result<String> {
    digest(&recipient(conversation)).map_err(|_| unavailable())
}
/// A supervisor's inbox: its thread, the recipient stored with its mail and
/// the mailbox key. Notices, escalations and worker mail go here, not to the
/// conversation the owner reads.
pub(super) async fn inbox_of(
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
) -> Result<(Uuid, Value, String)> {
    let thread = aq_supervisor_control::inbox_id(tx, conversation)
        .await
        .map_err(db)?;
    let to = aq_supervisor_control::wire::inbox_recipient(thread);
    let mailbox_key = digest(&to).map_err(|_| unavailable())?;
    Ok((thread, to, mailbox_key))
}
