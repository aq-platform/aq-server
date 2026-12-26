//! Disk reclaim (self-repair plan R34): at the Setting
//! `health_disk_free_bytes` AQ deletes what is safe and reports what is left.
//!
//! - **The server's host.** [`tick`] runs beside the settlement of
//!   `server.restart` and `server.deploy`. When the server's own disk sample
//!   is under the Setting it writes an order into the host spool
//!   ([`aq_host_control::reclaim`]) with the policy from the Settings
//!   (`reclaim_dumps_kept`, `reclaim_old_ms`), at most one every
//!   `reclaim_interval_ms` (0, the default, orders none), and stores the
//!   host's answer in `disk_reclaims`.
//!   The standing health check prints that answer with the disk finding.
//!   With a fresh host home-disk sample, also orders periodic pre-deploy
//!   retention above disk thresholds. Images, build folders and generic dumps
//!   still require Docker disk pressure.
//! - **A worker machine.** A worker holds the stopped sandbox containers and
//!   the server knows which attempts still hold their task, so the worker
//!   asks: `POST /v1/worker/storage/reclaimable` with the attempts of its
//!   stopped containers, answered with the ones it may delete and the
//!   Setting. The worker's half (asking, and deleting) is not built yet.
use crate::{AppState, error::AppError};
use aq_host_control::reclaim::{self, Request};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::path::Path;
use uuid::Uuid;

/// Settles the open order from the host's answer, then orders a reclaim when
/// the Docker disk is low or host pre-deploy retention is due.
pub async fn tick(pool: &PgPool, spool_dir: &Path, now_ms: i64) -> Result<(), sqlx::Error> {
    let ms = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
    // The sample comes from the host, not the container's /home filesystem.
    let home = reclaim::home_disk(spool_dir).ok().filter(|sample| {
        sample.observed_at_ms <= now_ms && now_ms.saturating_sub(sample.observed_at_ms) <= 120_000
    });
    sqlx::query("UPDATE node_storage_reports SET report = CASE WHEN $1::bigint IS NULL THEN report - 'home_disk_free_bytes' - 'home_disk_observed_at_ms' ELSE report || jsonb_build_object('home_disk_free_bytes', $1::bigint, 'home_disk_observed_at_ms', $2::bigint) END WHERE subject='central'")
        .bind(home.as_ref().map(|s| ms(s.free_bytes)))
        .bind(home.as_ref().map(|s| s.observed_at_ms))
        .execute(pool).await?;
    let open: Option<(Uuid, i64)> = sqlx::query_as(
        "SELECT operation_id,expires_at_ms FROM disk_reclaims WHERE receipt IS NULL",
    )
    .fetch_optional(pool)
    .await?;
    if let Some((operation, expires_at_ms)) = open {
        let answer = match reclaim::receipt(spool_dir, operation) {
            Ok(Some(receipt)) => serde_json::to_value(receipt).ok(),
            Ok(None) if now_ms < expires_at_ms => return Ok(()),
            Ok(None) => Some(serde_json::json!({"error": "host_timeout"})),
            Err(error) => {
                tracing::warn!(%operation, %error, "unreadable disk reclaim answer");
                Some(serde_json::json!({"error": "unreadable_answer"}))
            }
        };
        sqlx::query("UPDATE disk_reclaims SET receipt=$2,finished_at_ms=$3 WHERE operation_id=$1 AND receipt IS NULL")
            .bind(operation)
            .bind(answer)
            .bind(now_ms)
            .execute(pool)
            .await?;
    }
    let (limits, _) = aq_role_settings::supervisor_limits(pool)
        .await
        .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
    if limits.reclaim_interval_ms == 0 {
        return Ok(());
    }
    let free: Option<i64> = sqlx::query_scalar(
        "SELECT (report->>'disk_free_bytes')::bigint FROM node_storage_reports WHERE subject=$1",
    )
    .bind(crate::node_storage::CENTRAL)
    .fetch_optional(pool)
    .await?
    .flatten();
    let docker_low = limits.health_disk_free_bytes > 0
        && free.is_some_and(|free| free < ms(limits.health_disk_free_bytes));
    if !docker_low && home.is_none() {
        return Ok(());
    }
    let free = free.unwrap_or(0);
    let expires_at_ms = now_ms.saturating_add(ms(limits.reclaim_interval_ms));
    let request = Request {
        operation_id: Uuid::new_v4(),
        expires: u64::try_from(expires_at_ms / 1000).unwrap_or(0),
        dumps_kept: if docker_low {
            limits.reclaim_dumps_kept
        } else {
            0
        },
        predeploy_dumps_kept: limits.reclaim_predeploy_dumps_kept,
        old_secs: if docker_low {
            limits.reclaim_old_ms / 1000
        } else {
            0
        },
    };
    // The unique index on the open order makes a second server's insert a no-op.
    let ordered = sqlx::query(
        "INSERT INTO disk_reclaims(operation_id,requested_at_ms,expires_at_ms,free_bytes,request)
         SELECT $1,$2,$3,$4,$5 WHERE NOT EXISTS(SELECT 1 FROM disk_reclaims WHERE requested_at_ms>$6)
         ON CONFLICT DO NOTHING",
    )
    .bind(request.operation_id)
    .bind(now_ms)
    .bind(expires_at_ms)
    .bind(free)
    .bind(sqlx::types::Json(&request))
    .bind(now_ms.saturating_sub(ms(limits.reclaim_interval_ms)))
    .execute(pool)
    .await?;
    if ordered.rows_affected() == 1 {
        tracing::info!(operation = %request.operation_id, free, "disk reclaim ordered");
        if let Err(error) = reclaim::order(spool_dir, &request) {
            tracing::warn!(operation = %request.operation_id, %error, "cannot hand the disk reclaim to the host");
        }
    }
    sqlx::query("DELETE FROM disk_reclaims WHERE receipt IS NOT NULL AND operation_id NOT IN (SELECT operation_id FROM disk_reclaims ORDER BY requested_at_ms DESC LIMIT $1)")
        .bind(crate::server_control::KEEP)
        .execute(pool)
        .await?;
    Ok(())
}

/// A worker's question: which of these attempts' sandboxes may go.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reclaimable {
    /// The attempts of the node's stopped sandbox containers (their
    /// `aq.attempt` labels); at most 1024.
    attempts: Vec<Uuid>,
}

#[derive(Serialize)]
struct ReclaimableAnswer {
    /// The Setting `health_disk_free_bytes`: reclaim below this; 0 is off.
    reclaim_below_bytes: u64,
    /// Attempts of this machine that no longer hold their task. An attempt the
    /// server does not know is not listed. Not a statement that the work is
    /// kept: the worker still keeps the sandbox of a slot it holds itself
    /// (`result_source_retention_failed`) and of a source it still owes.
    released: Vec<Uuid>,
}

pub fn routes(state: AppState) -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/v1/worker/storage/reclaimable",
            axum::routing::post(reclaimable),
        )
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024))
        .with_state(state)
}

async fn reclaimable(
    axum::extract::State(state): axum::extract::State<AppState>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<Reclaimable>,
) -> Result<axum::Json<ReclaimableAnswer>, AppError> {
    let auth = crate::worker_api::authenticate_context(&state, &headers).await?;
    if body.attempts.len() > 1024 {
        return Err(AppError::BadRequest("at most 1024 attempts".into()));
    }
    let pool = &state.store.pool;
    let (limits, _) = aq_role_settings::supervisor_limits(pool)
        .await
        .map_err(crate::role_settings::error)?;
    // The slots of one machine are nodes that share its sandbox daemon.
    let released = sqlx::query_scalar(
        "SELECT a.attempt_id FROM execution_attempts a JOIN nodes n ON n.id=a.node_id JOIN nodes me ON me.id=$2
         WHERE a.attempt_id=ANY($1) AND NOT a.holds_task
          AND (n.id=me.id OR n.machine_key=me.machine_key)
         ORDER BY a.attempt_id",
    )
    .bind(&body.attempts)
    .bind(auth.node().id)
    .fetch_all(pool)
    .await
    .map_err(crate::error::db)?;
    Ok(axum::Json(ReclaimableAnswer {
        reclaim_below_bytes: limits.health_disk_free_bytes,
        released,
    }))
}
