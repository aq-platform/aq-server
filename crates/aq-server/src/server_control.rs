//! `server.restart` and `server.deploy`: the owner's, and through the owner
//! bridge the global supervisor's, request to restart or deploy this server.
//!
//! The server only records the request and hands it to the host
//! (`aq-host-control`) through the spool of `[host_control]`; the host
//! restarts the service, and for a deploy builds, activates and rolls back.
//! A restart kills this process, so nothing here waits for it: the operation
//! is a row in `server_operations`, and the first server that finds the host's
//! receipt, usually the restarted one, settles it, tells the owner and
//! reports the new boot and deployed commit through `/api/status`.
//!
//! Every invocation is a row (the audit log), including a refused one.
use crate::{AppState, authz::RequireOwner, error::AppError, version_info};
use aq_host_control::{
    ErrorCode, Kind, Request, ancestry,
    guard::{self, Facts, Limits},
    protocol::{REQUEST_SCHEMA, valid_commit},
    rollout::RolloutFailure,
    settle::{self, State},
    spool::Spool,
};
use axum::{
    Json, Router,
    extract::State as AxumState,
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Row, postgres::PgRow};
use std::{sync::OnceLock, time::Duration};
use uuid::Uuid;

mod logs;
mod release_checks;
mod worker_rollout;
pub(crate) use worker_rollout::repair_reserve;

/// One pass of the worker rollout playbook, as [`run`] makes it every few seconds.
#[cfg(feature = "test-support")]
pub(crate) async fn worker_rollout_tick(state: &AppState) -> Result<(), sqlx::Error> {
    worker_rollout::tick(state).await
}

/// Serializes the guard check and the insert of a request.
const LOCK: i64 = 215_001;
const SETTLE_EVERY: Duration = Duration::from_secs(5);
/// Rows kept: the newest operations, including refusals.
pub(crate) const KEEP: i64 = 1000;

/// One run of the server process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Boot {
    pub id: Uuid,
    pub at_ms: i64,
}
/// This process's boot; fixed at the first call, which the server makes at start.
pub fn boot() -> &'static Boot {
    static BOOT: OnceLock<Boot> = OnceLock::new();
    BOOT.get_or_init(|| Boot {
        id: Uuid::new_v4(),
        at_ms: chrono::Utc::now().timestamp_millis(),
    })
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(worker_rollout::routes())
        .route("/api/server/restart", post(restart))
        .route("/api/server/deploy", post(deploy))
        .route("/api/server/operations", get(operations))
        .route("/api/server/logs", get(logs::read))
        .route(
            "/api/server/release-checks/{commit}",
            get(release_checks::read),
        )
}

const COLUMNS: &str = "operation_id,kind,commit_sha,previous_commit,reason,requested_by,requested_via,requested_at_ms,deadline_ms,boot_id,state,error_code,detail,finished_at_ms,settled_boot_id,progress,rollout";

fn view(row: &PgRow) -> Value {
    json!({
        "operation_id": row.get::<Uuid, _>("operation_id"),
        "kind": row.get::<String, _>("kind"),
        "commit": row.get::<Option<String>, _>("commit_sha"),
        "previous_commit": row.get::<Option<String>, _>("previous_commit"),
        "reason": row.get::<String, _>("reason"),
        "requested_by": row.get::<Uuid, _>("requested_by"),
        "requested_via": row.get::<String, _>("requested_via"),
        "requested_at_ms": row.get::<i64, _>("requested_at_ms"),
        "deadline_ms": row.get::<i64, _>("deadline_ms"),
        "boot_id": row.get::<Uuid, _>("boot_id"),
        "state": row.get::<String, _>("state"),
        "error": row.get::<Option<String>, _>("error_code"),
        "detail": row.get::<String, _>("detail"),
        "finished_at_ms": row.get::<Option<i64>, _>("finished_at_ms"),
        "settled_boot_id": row.get::<Option<Uuid>, _>("settled_boot_id"),
        "progress": row.get::<Value, _>("progress"),
        "rollout": row.get::<Option<Value>, _>("rollout"),
    })
}

/// An operation as `/api/status` shows it to a viewer and `server.deployment`
/// to an agent: no reason, requester or detail. A failed supervisor rollout's
/// probe (and scope and canary) is kept, so it says why a deploy rolled back;
/// the rollout log tail is the owner's only.
fn brief(full: &Value) -> Value {
    let keep = [
        "operation_id",
        "kind",
        "commit",
        "state",
        "error",
        "requested_via",
        "requested_at_ms",
        "finished_at_ms",
        "progress",
    ];
    let mut brief: serde_json::Map<String, Value> = keep
        .iter()
        .map(|k| ((*k).to_string(), full[*k].clone()))
        .collect();
    let mut rollout = full["rollout"].clone();
    if let Some(r) = rollout.as_object_mut() {
        r.remove("log_tail");
    }
    brief.insert("rollout".into(), rollout);
    Value::Object(brief)
}

enum Failure {
    Refused {
        code: ErrorCode,
        message: String,
        retry_after_ms: Option<u64>,
        operation_id: Uuid,
    },
    App(AppError),
}
fn db(error: sqlx::Error) -> Failure {
    tracing::error!(%error, "server operations");
    Failure::App(AppError::Internal)
}
impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        match self {
            Failure::App(error) => error.into_response(),
            Failure::Refused {
                code,
                message,
                retry_after_ms,
                operation_id,
            } => (
                StatusCode::from_u16(code.status()).unwrap_or(StatusCode::CONFLICT),
                Json(json!({
                    "error": code.as_str(),
                    "message": message,
                    "operation_id": operation_id,
                    "retry_after_ms": retry_after_ms,
                })),
            )
                .into_response(),
        }
    }
}

struct Call {
    kind: Kind,
    operation_id: Uuid,
    commit: Option<String>,
    reason: String,
    actor: Uuid,
    via: &'static str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RestartBody {
    operation_id: Uuid,
    reason: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployBody {
    operation_id: Uuid,
    commit: String,
    reason: String,
}

async fn restart(
    AxumState(state): AxumState<AppState>,
    RequireOwner(user): RequireOwner,
    parts: Parts,
    crate::admin_api::ApiJson(body): crate::admin_api::ApiJson<RestartBody>,
) -> Result<(StatusCode, Json<Value>), Failure> {
    let call = Call {
        kind: Kind::Restart,
        operation_id: body.operation_id,
        commit: None,
        reason: body.reason,
        actor: user.id,
        via: via(&parts),
    };
    submit(&state, call).await
}
async fn deploy(
    AxumState(state): AxumState<AppState>,
    RequireOwner(user): RequireOwner,
    parts: Parts,
    crate::admin_api::ApiJson(body): crate::admin_api::ApiJson<DeployBody>,
) -> Result<(StatusCode, Json<Value>), Failure> {
    let call = Call {
        kind: Kind::Deploy,
        operation_id: body.operation_id,
        commit: Some(body.commit),
        reason: body.reason,
        actor: user.id,
        via: via(&parts),
    };
    submit(&state, call).await
}
/// The owner bridge adds the approving owner as an extension.
fn via(parts: &Parts) -> &'static str {
    aq_supervisor_control::read::delegated(&parts.extensions).map_or("owner", |_| "supervisor")
}

async fn operations(
    AxumState(state): AxumState<AppState>,
    RequireOwner(_): RequireOwner,
) -> Result<Json<Value>, AppError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM server_operations ORDER BY requested_at_ms DESC, operation_id LIMIT 50"
    );
    let rows = sqlx::query(&sql)
        .fetch_all(&state.store.pool)
        .await
        .map_err(|_| AppError::Internal)?;
    Ok(Json(
        json!({"operations": rows.iter().map(view).collect::<Vec<_>>()}),
    ))
}

async fn facts(db: impl sqlx::PgExecutor<'_>) -> Result<Facts, sqlx::Error> {
    let (open, last): (Option<Uuid>, Option<i64>) = sqlx::query_as(
        "SELECT COALESCE((SELECT operation_id FROM server_operations WHERE state='requested'),\
                         (SELECT operation_id FROM worker_rollouts WHERE finished_at_ms IS NULL)),\
                (SELECT max(requested_at_ms) FROM server_operations WHERE state<>'refused')",
    )
    .fetch_one(db)
    .await?;
    Ok(Facts {
        open,
        last_requested_at_ms: last,
    })
}

/// The commit that runs now: the build's own revision when it is a commit,
/// otherwise the newest deploy this server recorded as succeeded.
pub async fn deployed_commit(pool: &PgPool) -> Result<Option<String>, sqlx::Error> {
    let built = version_info().source_revision;
    if valid_commit(&built) {
        return Ok(Some(built));
    }
    sqlx::query_scalar("SELECT commit_sha FROM server_operations WHERE kind='deploy' AND state='succeeded' ORDER BY finished_at_ms DESC, operation_id LIMIT 1")
        .fetch_optional(pool)
        .await
}

/// Records a refused invocation. The caller's operation id may later be used
/// for an accepted request, which replaces this row.
async fn refuse(
    pool: &PgPool,
    call: &Call,
    now_ms: i64,
    code: ErrorCode,
    message: String,
    retry_after_ms: Option<u64>,
) -> Failure {
    let commit = call.commit.clone().filter(|c| valid_commit(c));
    let detail = aq_host_control::protocol::bounded(&message);
    let recorded = sqlx::query("INSERT INTO server_operations(operation_id,kind,commit_sha,reason,requested_by,requested_via,requested_at_ms,deadline_ms,boot_id,state,error_code,detail,finished_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$7,$8,'refused',$9,$10,$7) ON CONFLICT (operation_id) DO NOTHING")
        .bind(call.operation_id)
        .bind(call.kind.as_str())
        .bind(commit)
        .bind(&call.reason)
        .bind(call.actor)
        .bind(call.via)
        .bind(now_ms)
        .bind(boot().id)
        .bind(code.as_str())
        .bind(detail)
        .execute(pool)
        .await;
    if let Err(error) = recorded {
        tracing::error!(%error, "cannot record a refused server operation");
    }
    tracing::warn!(
        kind = call.kind.as_str(),
        via = call.via,
        error = code.as_str(),
        "server operation refused"
    );
    Failure::Refused {
        code,
        message,
        retry_after_ms,
        operation_id: call.operation_id,
    }
}

async fn submit(state: &AppState, call: Call) -> Result<(StatusCode, Json<Value>), Failure> {
    let pool = &state.store.pool;
    let now_ms = (state.clock)().timestamp_millis();
    let reason = call.reason.trim();
    if call.operation_id.is_nil()
        || reason.is_empty()
        || call.reason.len() > 1024
        || call.reason.contains('\0')
    {
        return Err(Failure::App(AppError::BadRequest(
            "an operation_id and a reason of at most 1024 bytes are required".into(),
        )));
    }
    // A retry of an accepted request answers as the first call did, before any guard.
    let sql = format!(
        "SELECT {COLUMNS} FROM server_operations WHERE operation_id=$1 AND state<>'refused'"
    );
    if let Some(row) = sqlx::query(&sql)
        .bind(call.operation_id)
        .fetch_optional(pool)
        .await
        .map_err(db)?
    {
        let same = row.get::<String, _>("kind") == call.kind.as_str()
            && row.get::<Option<String>, _>("commit_sha") == call.commit
            && row.get::<Uuid, _>("requested_by") == call.actor;
        return if same {
            Ok((StatusCode::OK, Json(view(&row))))
        } else {
            Err(Failure::App(AppError::Conflict(
                "the operation_id was used for another request".into(),
            )))
        };
    }
    if call.kind == Kind::Deploy && !call.commit.as_deref().is_some_and(valid_commit) {
        let message = "commit must be a full 40-digit lowercase hexadecimal commit".to_string();
        return Err(refuse(pool, &call, now_ms, ErrorCode::InvalidCommit, message, None).await);
    }
    let Some(host) = state.config.host_control.as_ref() else {
        let message = "this server has no [host_control] section".to_string();
        return Err(refuse(pool, &call, now_ms, ErrorCode::NotConfigured, message, None).await);
    };
    let (settings, _) = aq_role_settings::supervisor_limits(pool)
        .await
        .map_err(|_| Failure::App(AppError::Internal))?;
    let limits = Limits {
        restart_enabled: settings.server_restart_enabled == 1,
        deploy_enabled: settings.server_deploy_enabled == 1,
        cooldown_ms: settings.server_control_cooldown_ms,
    };
    let admit = |facts: Facts| guard::admit(call.kind, limits, facts, now_ms);
    if let Err(r) = admit(facts(pool).await.map_err(db)?) {
        return Err(refuse(pool, &call, now_ms, r.code, r.message, r.retry_after_ms).await);
    }
    // R5: an operation that keeps failing the same way is not repeated until
    // its fix task lands.
    if crate::recovery_repairs::supported(state)
        && let Some(stop) = crate::recovery_repairs::stop(pool, call.kind.as_str(), now_ms)
            .await
            .map_err(Failure::App)?
    {
        let message = stop.message(call.kind.as_str());
        let code = ErrorCode::RepeatedFailure;
        return Err(refuse(pool, &call, now_ms, code, message, None).await);
    }
    if let (Kind::Deploy, Some(commit)) = (call.kind, call.commit.as_deref()) {
        let Some(repository) = host.repository.as_deref() else {
            let message =
                "[host_control] names no repository to check the commit against".to_string();
            return Err(refuse(pool, &call, now_ms, ErrorCode::NotConfigured, message, None).await);
        };
        let main_ref = &host.main_ref;
        if let Err(code) = ancestry::is_on_main(repository, main_ref, commit).await {
            let message = if code == ErrorCode::FetchFailed {
                format!("could not refresh {main_ref} from origin")
            } else {
                format!("{commit} is not an ancestor of {main_ref}")
            };
            return Err(refuse(pool, &call, now_ms, code, message, None).await);
        }
    }
    let previous = deployed_commit(pool).await.map_err(db)?;

    let mut tx = pool.begin().await.map_err(db)?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LOCK)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    // Again under the lock: another request may have been admitted since.
    if let Err(r) = admit(facts(&mut *tx).await.map_err(db)?) {
        tx.rollback().await.map_err(db)?;
        return Err(refuse(pool, &call, now_ms, r.code, r.message, r.retry_after_ms).await);
    }
    let deadline = now_ms
        .saturating_add(i64::try_from(settings.server_control_timeout_ms).unwrap_or(i64::MAX));
    let inserted = sqlx::query("INSERT INTO server_operations(operation_id,kind,commit_sha,previous_commit,reason,requested_by,requested_via,requested_at_ms,deadline_ms,boot_id,state) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,'requested') ON CONFLICT (operation_id) DO UPDATE SET kind=EXCLUDED.kind,commit_sha=EXCLUDED.commit_sha,previous_commit=EXCLUDED.previous_commit,reason=EXCLUDED.reason,requested_by=EXCLUDED.requested_by,requested_via=EXCLUDED.requested_via,requested_at_ms=EXCLUDED.requested_at_ms,deadline_ms=EXCLUDED.deadline_ms,boot_id=EXCLUDED.boot_id,state='requested',error_code=NULL,detail='',finished_at_ms=NULL,settled_boot_id=NULL,progress='[]' WHERE server_operations.state='refused'")
        .bind(call.operation_id)
        .bind(call.kind.as_str())
        .bind(call.commit.as_deref())
        .bind(previous.as_deref())
        .bind(reason)
        .bind(call.actor)
        .bind(call.via)
        .bind(now_ms)
        .bind(deadline)
        .bind(boot().id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    if inserted.rows_affected() != 1 {
        return Err(Failure::App(AppError::Conflict(
            "the operation_id was used for another request".into(),
        )));
    }
    tx.commit().await.map_err(db)?;

    let request = Request {
        schema: REQUEST_SCHEMA.into(),
        operation_id: call.operation_id,
        kind: call.kind,
        commit: call.commit.clone(),
        previous_commit: previous,
        health_timeout_secs: settings.server_control_health_timeout_ms.div_ceil(1000),
        requested_at_ms: now_ms,
        expires_at_ms: deadline,
        reason: reason.to_string(),
        worker: None,
    };
    tracing::info!(operation = %call.operation_id, kind = call.kind.as_str(), via = call.via, "server operation requested");
    if let Err(error) = Spool::new(&host.spool_dir).write_request(&request) {
        tracing::error!(%error, "cannot write the host request");
        let message = "the host spool is not writable".to_string();
        let ended = end(
            pool,
            call.operation_id,
            settle::Settlement {
                state: State::Failed,
                error: Some(ErrorCode::HostUnavailable),
                detail: message.clone(),
                rollout: None,
            },
            now_ms,
            boot().id,
        )
        .await;
        if matches!(ended, Ok(true)) {
            notify(state, pool, call.operation_id).await;
        }
        return Err(Failure::Refused {
            code: ErrorCode::HostUnavailable,
            message,
            retry_after_ms: None,
            operation_id: call.operation_id,
        });
    }
    let row = sqlx::query(&sql)
        .bind(call.operation_id)
        .fetch_one(pool)
        .await
        .map_err(db)?;
    Ok((StatusCode::ACCEPTED, Json(view(&row))))
}

/// How a sealed playbook's request is recorded: `requested_via` `playbook`,
/// beside `owner` and `supervisor` (migration `self_healing_commands`).
const PLAYBOOK: &str = "playbook";

/// What a sealed playbook's `server.deploy` or `worker.rollout.start` (host
/// catalog 2.15.0) did: the operation it recorded, or the refusal's code and
/// the server's message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlaybookAnswer {
    Requested(Uuid),
    Refused(&'static str, String),
}

/// `server.deploy` for a sealed playbook, through the same admission as the
/// owner's request: the owner Setting `server_deploy_enabled`, host control,
/// the cool-down, one open operation and the commit's ancestry on main all
/// still apply. Runs as `actor` (the playbook namespace's owner) and records
/// `requested_via` `playbook`. `Err` is an internal failure: retry with the
/// same `operation_id`.
pub(crate) async fn playbook_deploy(
    state: &AppState,
    actor: Uuid,
    operation_id: Uuid,
    commit: String,
    reason: String,
) -> Result<PlaybookAnswer, AppError> {
    let call = Call {
        kind: Kind::Deploy,
        operation_id,
        commit: Some(commit),
        reason,
        actor,
        via: PLAYBOOK,
    };
    match submit(state, call).await {
        Ok(_) => Ok(PlaybookAnswer::Requested(operation_id)),
        Err(Failure::Refused { code, message, .. }) => {
            let reason = match code {
                ErrorCode::Disabled
                | ErrorCode::NotConfigured
                | ErrorCode::InProgress
                | ErrorCode::CoolingDown
                | ErrorCode::InvalidCommit
                | ErrorCode::NotOnMain
                | ErrorCode::FetchFailed => code.as_str(),
                _ => ErrorCode::HostUnavailable.as_str(),
            };
            Ok(PlaybookAnswer::Refused(reason, message))
        }
        Err(Failure::App(error)) => app_refusal(error),
    }
}

/// `worker.rollout.start` for a sealed playbook, as [`playbook_deploy`].
pub(crate) async fn playbook_rollout(
    state: &AppState,
    actor: Uuid,
    operation_id: Uuid,
    canary_node_id: Uuid,
    revision: String,
    reason: String,
) -> Result<PlaybookAnswer, AppError> {
    let start = worker_rollout::Start {
        operation_id,
        canary_node_id,
        revision,
        reason,
    };
    match worker_rollout::begin(state, actor, PLAYBOOK, start).await {
        Ok((_, rollout)) => Ok(PlaybookAnswer::Requested(rollout.operation_id)),
        Err(AppError::Forbidden(message)) => Ok(PlaybookAnswer::Refused("disabled", message)),
        Err(AppError::Maintenance(message)) => {
            Ok(PlaybookAnswer::Refused("not_configured", message))
        }
        Err(error) => app_refusal(error),
    }
}

fn app_refusal(error: AppError) -> Result<PlaybookAnswer, AppError> {
    match error {
        AppError::BadRequest(message) => Ok(PlaybookAnswer::Refused("invalid_request", message)),
        AppError::Conflict(message) => Ok(PlaybookAnswer::Refused("conflict", message)),
        error => Err(error),
    }
}

/// Gives an open operation its outcome. True when this call did, so exactly
/// one caller tells the owner.
async fn end(
    pool: &PgPool,
    operation: Uuid,
    outcome: settle::Settlement,
    now_ms: i64,
    boot_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let rollout = outcome.rollout.as_ref().map(|r| json!(r));
    let done = sqlx::query("UPDATE server_operations SET state=$2,error_code=$3,detail=$4,finished_at_ms=$5,settled_boot_id=$6,rollout=$7 WHERE operation_id=$1 AND state='requested'")
        .bind(operation)
        .bind(outcome.state.as_str())
        .bind(outcome.error.map(ErrorCode::as_str))
        .bind(aq_host_control::protocol::bounded(&outcome.detail))
        .bind(now_ms)
        .bind(boot_id)
        .bind(rollout)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// Settles the open operation from the host's receipt, or by its deadline.
/// Returns the settled operation's id.
pub async fn settle_open(state: &AppState, boot: &Boot) -> Result<Option<Uuid>, sqlx::Error> {
    let pool = &state.store.pool;
    let now_ms = (state.clock)().timestamp_millis();
    let row = sqlx::query("SELECT operation_id,kind,commit_sha,deadline_ms FROM server_operations WHERE state='requested'")
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else { return Ok(None) };
    let operation: Uuid = row.get("operation_id");
    let kind = Kind::parse(&row.get::<String, _>("kind")).unwrap_or(Kind::Restart);
    let commit: Option<String> = row.get("commit_sha");
    let late = now_ms > row.get::<i64, _>("deadline_ms");
    let spool = state
        .config
        .host_control
        .as_ref()
        .map(|h| Spool::new(&h.spool_dir));
    let receipt = match &spool {
        Some(spool) => spool.receipt(operation),
        None => Ok(None),
    };
    // An expired but claimed operation can still activate or restore a release.
    // Keep the deployment lock until the host has left a receipt.
    if late
        && !matches!(receipt, Ok(Some(_)))
        && let Some(spool) = &spool
    {
        spool.withdraw(operation);
        if spool.is_claimed(operation)? {
            return Ok(None);
        }
    }
    // After the receipt: the host writes its last phase before the receipt,
    // so a receipt seen here comes with its complete progress.
    if let Some(spool) = &spool {
        record_progress(pool, spool, operation).await?;
    }
    let outcome = match receipt {
        Ok(Some(receipt)) => settle::from_receipt(kind, commit.as_deref(), &receipt),
        Ok(None) if late => timeout(spool.as_ref(), operation),
        Err(error) => {
            tracing::warn!(%operation, %error, "unreadable host receipt");
            if !late {
                return Ok(None);
            }
            timeout(spool.as_ref(), operation)
        }
        Ok(None) => return Ok(None),
    };
    let (settled, error, detail) = (outcome.state, outcome.error, outcome.detail.clone());
    if !end(pool, operation, outcome, now_ms, boot.id).await? {
        return Ok(None);
    }
    // The receipt detail (for a failed step: the command, its exit and the
    // redacted tail of its output) also goes to the server log.
    let error = error.map(ErrorCode::as_str);
    match settled {
        State::Succeeded => tracing::info!(%operation, %detail, "server operation succeeded"),
        _ => {
            tracing::warn!(%operation, state = settled.as_str(), error, %detail, "server operation did not succeed")
        }
    }
    notify(state, pool, operation).await;
    Ok(Some(operation))
}

/// Corrects the newest deploy when the commit it reports as not deployed is the
/// one this boot runs, and this boot started after the deploy was requested.
/// The host's receipt says what its own steps did. Another path on the host can
/// still start the commit, for example a deploy timer that follows `:main`
/// (docs/operations/automated-deploy.md). When it does, the record follows what
/// runs: the operation becomes `succeeded`, this boot becomes its
/// `settled_boot_id`, and the detail keeps what the host reported. Returns the
/// corrected operation's id. `revision` is this build's source revision.
pub async fn reconcile_live(
    state: &AppState,
    boot: &Boot,
    revision: &str,
) -> Result<Option<Uuid>, sqlx::Error> {
    if !valid_commit(revision) {
        return Ok(None);
    }
    let pool = &state.store.pool;
    let row = sqlx::query("SELECT operation_id,commit_sha,requested_at_ms,state,error_code,detail FROM server_operations WHERE kind='deploy' AND state<>'refused' ORDER BY requested_at_ms DESC, operation_id LIMIT 1")
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else { return Ok(None) };
    let reported: String = row.get("state");
    let commit: Option<String> = row.get("commit_sha");
    let mismatched = matches!(
        State::parse(&reported),
        Some(State::Failed | State::RolledBack | State::TimedOut)
    );
    if !mismatched
        || commit.as_deref() != Some(revision)
        || row.get::<i64, _>("requested_at_ms") >= boot.at_ms
    {
        return Ok(None);
    }
    let operation: Uuid = row.get("operation_id");
    let error = row
        .get::<Option<String>, _>("error_code")
        .unwrap_or_default();
    let detail = format!(
        "{revision} booted live as boot {} although the host reported {reported} ({error}): {}",
        boot.id,
        row.get::<String, _>("detail"),
    );
    let done = sqlx::query("UPDATE server_operations SET state='succeeded',error_code=NULL,detail=$3,settled_boot_id=$4,rollout=NULL WHERE operation_id=$1 AND state=$2")
        .bind(operation)
        .bind(&reported)
        .bind(aq_host_control::protocol::bounded(&detail))
        .bind(boot.id)
        .execute(pool)
        .await?;
    if done.rows_affected() != 1 {
        return Ok(None);
    }
    tracing::warn!(%operation, reported, error, boot = %boot.id, "the deploy's commit runs although the host reported otherwise; recorded as succeeded");
    notify(state, pool, operation).await;
    Ok(Some(operation))
}

/// Copies the host's phases to the open operation.
async fn record_progress(pool: &PgPool, spool: &Spool, operation: Uuid) -> Result<(), sqlx::Error> {
    let phases = match spool.progress(operation) {
        Ok(Some(progress)) => progress.phases,
        Ok(None) => return Ok(()),
        Err(error) => {
            tracing::warn!(%operation, %error, "unreadable host progress");
            return Ok(());
        }
    };
    sqlx::query("UPDATE server_operations SET progress=$2 WHERE operation_id=$1 AND state='requested' AND progress<>$2")
        .bind(operation)
        .bind(sqlx::types::Json(phases))
        .execute(pool)
        .await?;
    Ok(())
}
fn timeout(spool: Option<&Spool>, operation: Uuid) -> settle::Settlement {
    // A request the host never claimed must not run later.
    if let Some(spool) = spool {
        spool.withdraw(operation);
    }
    settle::timed_out()
}

/// Tells the global supervisor, which relays it in the owner chat. A failure
/// to tell is logged: the operation's outcome is already recorded.
async fn notify(state: &AppState, pool: &PgPool, operation: Uuid) {
    let sql = format!("SELECT {COLUMNS} FROM server_operations WHERE operation_id=$1");
    let Ok(row) = sqlx::query(&sql).bind(operation).fetch_one(pool).await else {
        return;
    };
    let v = view(&row);
    let text = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    let subject = match v["commit"].as_str() {
        Some(commit) => format!("server.deploy of {commit}"),
        None => "server.restart".to_string(),
    };
    let how = match text("state").as_str() {
        "succeeded" => "succeeded".to_string(),
        "rolled_back" => format!(
            "failed and was rolled back to the previous build ({})",
            text("error")
        ),
        other => format!("{} ({})", other.replace('_', " "), text("error")),
    };
    let mut body = format!(
        "Tell the owner in the owner chat: {subject} {how}. Operation {operation}, asked by {} for: {}. {}",
        text("requested_via"),
        text("reason"),
        text("detail"),
    );
    body.push_str(&rollout_notice(&v["rollout"]));
    let at = (state.clock)().timestamp_millis().max(1) as u64;
    if let Err(error) =
        crate::agent_access::supervisor_conversation::system_message(pool, None, &body, at).await
    {
        tracing::error!(%operation, "cannot notify the owner of a server operation: {error:?}");
    }
}

/// The notice's account of a failed supervisor rollout: the failing probe
/// (or that none was identified) and the redacted rollout log tail.
fn rollout_notice(rollout: &Value) -> String {
    let Ok(rollout) = serde_json::from_value::<RolloutFailure>(rollout.clone()) else {
        return String::new();
    };
    let cause = rollout.cause().map_or_else(
        || {
            "The supervisor rollout failed; no failing prove_delivery probe was identified."
                .to_string()
        },
        |cause| format!("Cause: {cause}."),
    );
    let tail = match rollout.log_tail.is_empty() {
        true => String::new(),
        false => format!(
            "\nSupervisor rollout log (last lines, redacted):\n{}",
            rollout.log_tail
        ),
    };
    format!("\n{cause}{tail}")
}

/// `/api/status`'s `control` member: this boot, the deployed commit, the
/// Settings and the newest operations. `full` (the owner) shows the whole
/// row, with the reason and the detail; otherwise [`brief`].
pub async fn status(state: &AppState, boot: &Boot, full: bool) -> Value {
    let show = |row: &PgRow| match full {
        true => view(row),
        false => brief(&view(row)),
    };
    let pool = &state.store.pool;
    let built = version_info().source_revision;
    let run = async {
        let (settings, _) = aq_role_settings::supervisor_limits(pool)
            .await
            .map_err(|_| ())?;
        let deployed = deployed_commit(pool).await.map_err(|_| ())?;
        let open = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM server_operations WHERE state='requested'"
        ))
        .fetch_optional(pool)
        .await
        .map_err(|_| ())?;
        let last = sqlx::query(&format!("SELECT {COLUMNS} FROM server_operations WHERE state<>'refused' ORDER BY requested_at_ms DESC, operation_id LIMIT 1"))
            .fetch_optional(pool)
            .await
            .map_err(|_| ())?;
        Ok::<_, ()>(json!({
            "deployed_commit": deployed,
            "restart_enabled": settings.server_restart_enabled == 1,
            "deploy_enabled": settings.server_deploy_enabled == 1,
            "cooldown_ms": settings.server_control_cooldown_ms,
            "open_operation": open.as_ref().map(show),
            "last_operation": last.as_ref().map(show),
        }))
    };
    let mut out = run.await.unwrap_or_else(|()| json!({"unavailable": true}));
    out["boot_id"] = json!(boot.id);
    out["booted_at_ms"] = json!(boot.at_ms);
    out["source_revision"] = json!(built);
    out["configured"] = json!(state.config.host_control.is_some());
    out
}

/// Settles operations as receipts arrive, until `stop`.
pub async fn run(state: AppState, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(SETTLE_EVERY);
    loop {
        tokio::select! {
            _ = stop.wait_for(|stopped| *stopped) => return,
            _ = tick.tick() => {}
        }
        if let Err(error) = settle_open(&state, boot()).await {
            tracing::warn!(%error, "cannot settle a server operation");
        }
        if let Err(error) = worker_rollout::tick(&state).await {
            tracing::warn!(%error, "cannot advance the worker deployment playbook");
        }
        let revision = version_info().source_revision;
        if let Err(error) = reconcile_live(&state, boot(), &revision).await {
            tracing::warn!(%error, "cannot reconcile the last deploy with this boot");
        }
        if let Some(host) = &state.config.host_control
            && let Err(error) = crate::disk_reclaim::tick(
                &state.store.pool,
                &host.spool_dir,
                (state.clock)().timestamp_millis(),
            )
            .await
        {
            tracing::warn!(%error, "cannot order or settle a disk reclaim");
        }
        if state
            .config
            .host_control
            .as_ref()
            .is_some_and(|c| c.exec_socket.is_some())
            && let Err(error) = crate::host_exec::settle_expired(&state.store.pool).await
        {
            tracing::warn!(%error, "cannot settle expired host.exec calls");
        }
        let trimmed = sqlx::query("DELETE FROM server_operations WHERE state<>'requested' AND operation_id NOT IN (SELECT operation_id FROM server_operations ORDER BY requested_at_ms DESC LIMIT $1)")
            .bind(KEEP)
            .execute(&state.store.pool)
            .await;
        if let Err(error) = trimmed {
            tracing::warn!(%error, "cannot trim the server operations");
        }
    }
}
