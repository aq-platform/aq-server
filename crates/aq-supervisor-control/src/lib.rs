//! Central supervisor scopes and operator controls, separate from worker sessions.
pub mod activity;
pub mod admin;
mod api;
mod settings;
pub use settings::ProjectSupervisor;
pub mod attachments;
pub mod authority;
pub mod delivery;
mod diagnostics;
pub mod extract;
#[cfg(feature = "supervisor_full_access")]
pub mod git;
#[cfg(feature = "supervisor_full_access")]
pub mod owner;
pub mod panes;
pub mod read;
pub mod settings_backend;
pub mod telemetry;
pub mod wire;
mod zip;
pub use api::{Auth, Service, resolve_stored, supports_profile, supports_settings};
use sqlx::{Postgres, Row, Transaction};
use std::sync::Arc;
use uuid::Uuid;
pub use wire::Conversation;
/// Both supervisor modes use the project discovery and scoped read routes.
/// The listener supplies the settings nest or owner bridge for its mode.
pub fn machine_routes<S: Clone + Send + Sync + 'static>(
    human: axum::Router<S>,
    settings: Option<axum::Router<S>>,
    owner_app: Option<axum::Router>,
    pool: sqlx::PgPool,
    clock: Arc<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync>,
) -> axum::Router<S> {
    let clock: read::Clock = Arc::new(move || clock().timestamp_millis() as u64);
    let supervisor = read::projects(pool.clone(), clock.clone())
        .merge(read::routes(human, pool.clone(), clock.clone()))
        .merge(diagnostics::routes(pool.clone(), clock.clone()));
    let supervisor = match settings {
        Some(settings) => supervisor.merge(admin::routes(settings, pool.clone(), clock.clone())),
        None => supervisor,
    };
    #[cfg(feature = "supervisor_full_access")]
    if let Some(app) = owner_app {
        return supervisor.merge(owner::routes(app, pool, clock));
    }
    #[cfg(not(feature = "supervisor_full_access"))]
    let _ = owner_app;
    supervisor
}
/// The supervisor git route `/v1/supervisor/git` on the machine listener,
/// forwarding fetches to aq-git's git `socket` once aq-git's operation socket
/// `operations` has synced `main`: mounted only with supervisor_full_access
/// and a configured git socket.
pub fn git_routes<S: Clone + Send + Sync + 'static>(
    pool: &sqlx::PgPool,
    clock: &Arc<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync>,
    socket: Option<&std::path::Path>,
    operations: Option<&std::path::Path>,
) -> axum::Router<S> {
    #[cfg(feature = "supervisor_full_access")]
    if let Some(socket) = socket {
        let clock = clock.clone();
        let clock: read::Clock = Arc::new(move || clock().timestamp_millis() as u64);
        let operations = operations.map(std::path::Path::to_owned);
        return git::routes(pool.clone(), clock, socket.to_owned(), operations);
    }
    let _ = (pool, clock, socket, operations);
    axum::Router::new()
}
/// Scope identity is immutable; the caller supplies owner authorization. These
/// are the original global locks/counters, or the project's distinct locks.
pub async fn definition(
    tx: &mut Transaction<'_, Postgres>,
    id: Option<Uuid>,
    write: bool,
) -> Result<Conversation, sqlx::Error> {
    let global: Uuid = sqlx::query_scalar(
        "SELECT conversation_id FROM global_supervisor_conversation WHERE singleton",
    )
    .fetch_one(&mut **tx)
    .await?;
    let actual = id.unwrap_or(global);
    let sql = if actual == global {
        if write {
            "SELECT conversation_id,revision,'Global supervisor'::text AS label FROM global_supervisor_conversation WHERE conversation_id=$1 FOR UPDATE"
        } else {
            "SELECT conversation_id,revision,'Global supervisor'::text AS label FROM global_supervisor_conversation WHERE conversation_id=$1 FOR SHARE"
        }
    } else if write {
        "SELECT conversation_id,revision,label FROM project_supervisor_conversations WHERE conversation_id=$1 FOR UPDATE"
    } else {
        "SELECT conversation_id,revision,label FROM project_supervisor_conversations WHERE conversation_id=$1 FOR SHARE"
    };
    let row = sqlx::query(sql).bind(actual).fetch_one(&mut **tx).await?;
    Ok(Conversation {
        id: row.get("conversation_id"),
        revision: row.get::<i64, _>("revision").to_string(),
        label: row.get("label"),
    })
}

/// Counts one retained operation against the conversation, and never
/// refuses: retention is rolling (the newest `mail_retained_messages` of a
/// thread are kept), so mail is not refused for want of room. The counters
/// are statistics only. `false` means the conversation does not exist.
pub async fn charge(
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
    bytes: i64,
    _max_ops: i64,
    _max_bytes: i64,
) -> Result<bool, sqlx::Error> {
    let global: Uuid = sqlx::query_scalar(
        "SELECT conversation_id FROM global_supervisor_conversation WHERE singleton",
    )
    .fetch_one(&mut **tx)
    .await?;
    let sql = if global == conversation {
        "UPDATE global_supervisor_conversation SET retained_operations=retained_operations+1,retained_bytes=retained_bytes+$2 WHERE conversation_id=$1"
    } else {
        "UPDATE project_supervisor_conversations SET retained_operations=retained_operations+1,retained_bytes=retained_bytes+$2 WHERE conversation_id=$1"
    };
    Ok(sqlx::query(sql)
        .bind(conversation)
        .bind(bytes)
        .execute(&mut **tx)
        .await?
        .rows_affected()
        == 1)
}
/// The mailbox thread of a supervisor's inbox: digests, notices, escalations
/// and mail from workers, apart from the conversation the owner reads.
pub async fn inbox_id(
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar("SELECT inbox_id FROM supervisor_conversation_ids WHERE conversation_id=$1")
        .bind(conversation)
        .fetch_one(&mut **tx)
        .await
}
pub async fn project(
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT project_id FROM supervisor_conversation_ids WHERE conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(&mut **tx)
    .await
}

/// The controller is alive and accepting mail, including between physical turns.
pub async fn connected(pool: &sqlx::PgPool, conversation: Uuid) -> bool {
    {
        let Ok((limits, _)) = aq_role_settings::supervisor_limits(pool).await else {
            return false;
        };
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM supervisor_controls c JOIN supervisor_sessions s USING(conversation_id) WHERE c.conversation_id=$1 AND c.enabled AND s.heartbeat_at_ms>$2 AND s.phase IN ('starting','running','restarting'))")
            .bind(conversation).bind(chrono::Utc::now().timestamp_millis().saturating_sub(limits.heartbeat_stale_ms as i64)).fetch_one(pool).await.unwrap_or(false)
    }
}

/// Agent completion/blocker mail may target Global or the sending project.
pub async fn admit_mail(
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
    sender_project: Uuid,
    bytes: i64,
) -> Result<Option<bool>, sqlx::Error> {
    definition(tx, Some(conversation), true).await?;
    let managed: bool =
        sqlx::query_scalar("SELECT to_regclass('supervisor_conversation_ids') IS NOT NULL")
            .fetch_one(&mut **tx)
            .await?;
    if managed
        && project(tx, conversation)
            .await?
            .is_some_and(|p| p != sender_project)
    {
        return Ok(None);
    }
    charge(tx, conversation, bytes, 4096, 64 * 1024 * 1024)
        .await
        .map(Some)
}

pub mod login;

pub mod session;

pub mod global_tools;
