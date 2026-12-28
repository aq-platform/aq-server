//! `worker.capabilities.refresh`: the owner or the global supervisor asks for
//! a fresh capability inventory of one worker node on its current boot,
//! without stopping, draining or handing off the attempts running on it.
//!
//! The node is checked first: it must be online, on the boot the caller
//! names (if any), and its observation quota must not be exhausted. Each of
//! these is a specific refusal. The command then waits, bounded by `wait_ms`,
//! for the node's next inventory commit on that boot and reports the newer
//! inventory revision. The worker re-sends its inventory on its own schedule
//! (about every half of its TTL while idle, at most 30 s), and every commit
//! re-derives what the node lists, including admitted environments, from the
//! current server state. The server never writes the node's inventory itself:
//! running attempts' presence reports are bound to the worker's own report.
//! No new commit within the bound is the outcome `no_new_inventory`.
//!
//! Before it waits, the command queues a `capabilities_refresh_v1` receiver
//! job (`{kind, operation_id}`, the refresh's operation ID) when one of the
//! node's receivers advertises that kind in `X-AQ-Receiver-Features`: the
//! receiver leaves the order in each polling slot, whose next idle poll
//! reprobes the environment requirements and commits a fresh inventory at
//! once. A receiver without the feature is sent nothing new. The receipt's
//! `receiver_job` says whether the job was queued, and why not.
//!
//! Every outcome after validation is kept in `worker_capability_refreshes`
//! (the audit receipt), readable with `worker.capabilities.refresh.show`. A
//! retry with the same operation ID and content replays the receipt; other
//! content under that ID is a conflict.
use crate::{AppState, authz::RequireOwner, error::AppError, error::db};
use aq_manual_sessions::CapabilitiesRefreshJob;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Json, Router, routing::get, routing::post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use std::time::Duration;
use uuid::Uuid;

/// The receiver job kind a refresh queues (aq-worker's receiver helper, `CAPABILITIES_REFRESH`).
const RECEIVER_JOB: &str = "capabilities_refresh_v1";

const REASON_CHARS: usize = 2048;
/// The longest a request waits for the node's next inventory commit: one
/// inventory TTL (at most 30 s) and some margin.
pub const MAX_WAIT_MS: u64 = 35_000;
const POLL_EVERY: Duration = Duration::from_millis(200);

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/worker-nodes/capabilities/refresh", post(refresh))
        .route(
            "/api/worker-nodes/capabilities/refreshes/{operation_id}",
            get(show),
        )
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    operation_id: Uuid,
    node_id: Uuid,
    /// The boot the caller expects the node to be on; omitted: its current one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot_id: Option<Uuid>,
    /// Why; kept in the receipt.
    reason: String,
    /// How long to wait for the next inventory commit (default and maximum
    /// [`MAX_WAIT_MS`]). Not part of the operation's content.
    #[serde(default, skip_serializing)]
    wait_ms: Option<u64>,
}

/// What a refresh ended with: `refreshed` with the new revision, or a refusal code.
struct Ended {
    status: StatusCode,
    code: Option<&'static str>,
    message: String,
    boot: Option<Uuid>,
    previous: Option<i64>,
    revision: Option<i64>,
    extra: Value,
    /// The `capabilities_refresh_v1` job; `None`: refused before it was ordered.
    job: Option<CapabilitiesRefreshJob>,
}
impl Ended {
    fn refused(status: StatusCode, code: &'static str, message: String) -> Self {
        Self {
            status,
            code: Some(code),
            message,
            boot: None,
            previous: None,
            revision: None,
            extra: json!({}),
            job: None,
        }
    }
}

async fn refresh(
    State(state): State<AppState>,
    RequireOwner(owner): RequireOwner,
    Json(request): Json<Request>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let (caller, supervisor) = match aq_supervisor_control::read::acting_supervisor() {
        // The owner bridge refuses a project supervisor first; this keeps the rule.
        Some(s) if s.project_id.is_some() => {
            return Err(AppError::Forbidden(
                "only the owner or the global supervisor can refresh a worker node's capabilities"
                    .into(),
            ));
        }
        Some(s) => (("global_supervisor", s.actor_id), Some(s.actor_id)),
        None => (("owner", owner.id), None),
    };
    let reason = request.reason.trim();
    if request.operation_id.is_nil()
        || request.node_id.is_nil()
        || request.boot_id.is_some_and(|b| b.is_nil())
        || reason.is_empty()
        || reason.chars().count() > REASON_CHARS
        || request.wait_ms.is_some_and(|w| w > MAX_WAIT_MS)
    {
        return Err(AppError::BadRequest(format!(
            "invalid capability refresh: operation_id and node_id are required, reason is 1-{REASON_CHARS} characters, wait_ms at most {MAX_WAIT_MS}"
        )));
    }
    let digest =
        aq_profiles::digest(&json!({"kind":"worker.capabilities.refresh","request":request}))
            .map_err(|_| AppError::BadRequest("invalid capability refresh".into()))?;
    if let Some(replay) = replay(&state, request.operation_id, &digest).await? {
        return Ok(replay);
    }
    let requested = now_ms(&state);
    let wait = Duration::from_millis(request.wait_ms.unwrap_or(MAX_WAIT_MS));
    let ended = run(&state, &request, wait, (owner.id, supervisor)).await?;
    let completed = now_ms(&state).max(requested);
    let outcome = if ended.code.is_none() {
        "refreshed"
    } else {
        "refused"
    };
    let mut response = json!({
        "operation_id": request.operation_id,
        "node_id": request.node_id,
        "boot_id": ended.boot.or(request.boot_id),
        "outcome": outcome,
        "reason_code": ended.code,
        "message": ended.message,
        "previous_inventory_revision": ended.previous,
        "inventory_revision": ended.revision,
        "reason": reason,
        "caller_kind": caller.0,
        "requested_at_ms": requested,
        "completed_at_ms": completed,
        "attempts_affected": false,
        "receiver_job": receiver_job(ended.job),
    });
    if let (Some(response), Value::Object(extra)) = (response.as_object_mut(), ended.extra) {
        response.extend(extra);
    }
    let inserted = sqlx::query(
        "INSERT INTO worker_capability_refreshes(operation_id,actor_id,caller_kind,node_id,boot_id,reason,payload_digest,outcome,reason_code,previous_inventory_revision,inventory_revision,http_status,response,requested_at_ms,completed_at_ms) \
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15) ON CONFLICT(operation_id) DO NOTHING",
    )
    .bind(request.operation_id)
    .bind(caller.1)
    .bind(caller.0)
    .bind(request.node_id)
    .bind(ended.boot.or(request.boot_id))
    .bind(reason)
    .bind(&digest)
    .bind(outcome)
    .bind(ended.code)
    .bind(ended.previous)
    .bind(ended.revision)
    .bind(i32::from(ended.status.as_u16()))
    .bind(&response)
    .bind(requested)
    .bind(completed)
    .execute(&state.store.pool)
    .await
    .map_err(db)?;
    if inserted.rows_affected() == 0 {
        // A concurrent request with this operation ID recorded first.
        return replay(&state, request.operation_id, &digest)
            .await?
            .ok_or(AppError::Internal);
    }
    tracing::info!(
        node_id = %request.node_id, operation_id = %request.operation_id, outcome,
        reason_code = ?ended.code, inventory_revision = ?ended.revision, caller = caller.0,
        "worker capability refresh"
    );
    Ok((ended.status, Json(response)))
}

async fn replay(
    state: &AppState,
    operation: Uuid,
    digest: &str,
) -> Result<Option<(StatusCode, Json<Value>)>, AppError> {
    let row = sqlx::query(
        "SELECT payload_digest,http_status,response FROM worker_capability_refreshes WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(db)?;
    let Some(row) = row else { return Ok(None) };
    if row.get::<String, _>("payload_digest") != digest {
        return Err(AppError::Conflict(
            "operation ID reused with changed content".into(),
        ));
    }
    let status = StatusCode::from_u16(row.get::<i32, _>("http_status") as u16)
        .map_err(|_| AppError::Internal)?;
    Ok(Some((status, Json(row.get("response")))))
}

/// `worker.capabilities.refresh.show`: the recorded receipt of one refresh.
async fn show(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path(operation): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let response: Option<Value> = sqlx::query_scalar(
        "SELECT response FROM worker_capability_refreshes WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(db)?;
    response
        .map(Json)
        .ok_or_else(|| AppError::NotFound("no capability refresh with this operation ID".into()))
}

/// Whether the refresh queued its `capabilities_refresh_v1` receiver job, and why not.
fn receiver_job(job: Option<CapabilitiesRefreshJob>) -> Value {
    let code = match job {
        None => Some("not_attempted"),
        Some(job) => job.reason_code(),
    };
    json!({"kind": RECEIVER_JOB, "queued": code.is_none(), "reason_code": code})
}

/// Queues the node's `capabilities_refresh_v1` job; a storage failure leaves it unqueued.
async fn order_job(
    state: &AppState,
    request: &Request,
    (owner, supervisor): (Uuid, Option<Uuid>),
) -> CapabilitiesRefreshJob {
    let (node, operation) = (request.node_id, request.operation_id);
    aq_manual_sessions::order_capabilities_refresh(
        &state.store.pool,
        owner,
        supervisor,
        node,
        operation,
    )
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(node_id = %node, operation_id = %operation, error = error.1,
            "could not queue the capabilities refresh job");
        CapabilitiesRefreshJob::NotQueued
    })
}

fn now_ms(state: &AppState) -> i64 {
    (state.clock)().timestamp_millis().max(1)
}

/// The node's inventory as placement reads it: `(boot, revision)`.
async fn inventory(state: &AppState, node: Uuid) -> Result<Option<(Uuid, i64)>, AppError> {
    sqlx::query_as("SELECT boot_id,revision FROM intelligence_node_snapshots WHERE node_id=$1")
        .bind(node)
        .fetch_optional(&state.store.pool)
        .await
        .map_err(db)
}

async fn run(
    state: &AppState,
    request: &Request,
    wait: Duration,
    actor: (Uuid, Option<Uuid>),
) -> Result<Ended, AppError> {
    let node = request.node_id;
    let Some(found) = state.store.find_node_by_id(node).await? else {
        return Ok(Ended::refused(
            StatusCode::NOT_FOUND,
            "node_not_found",
            "no worker node with this ID".into(),
        ));
    };
    let offline_after = Duration::from_secs(state.config.workers.offline_after_secs);
    let status = crate::admin_api::worker_status(&found, (state.clock)(), offline_after);
    if status != "online" {
        return Ok(Ended::refused(
            StatusCode::CONFLICT,
            "node_offline",
            format!("the node is {status}: only an online node can re-poll its capabilities"),
        ));
    }
    let current: Option<Option<Uuid>> = sqlx::query_scalar(
        "SELECT COALESCE(b.boot_id,(e.state#>>'{identity,boot_id}')::uuid)
         FROM nodes n LEFT JOIN execution_nodes e ON e.node_id=n.id
         LEFT JOIN delegated_node_boots b ON b.node_id=n.id WHERE n.id=$1",
    )
    .bind(node)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(db)?;
    let Some(boot) = current.flatten() else {
        return Ok(Ended::refused(
            StatusCode::CONFLICT,
            "node_not_registered",
            "the node has not registered a boot; it reports capabilities only once registered"
                .into(),
        ));
    };
    if let Some(expected) = request.boot_id
        && expected != boot
    {
        let mut ended = Ended::refused(
            StatusCode::CONFLICT,
            "boot_mismatch",
            "the node is on another boot than the one named; check worker.list and retry with a new operation_id".into(),
        );
        ended.boot = Some(expected);
        ended.extra = json!({"current_boot_id": boot});
        return Ok(ended);
    }
    let mut conn = state.store.pool.acquire().await.map_err(db)?;
    let pressure = aq_row_retention::observation_quota::pressure(&mut conn, &[node])
        .await
        .map_err(db)?;
    drop(conn);
    if let Some(p) = pressure.get(&node).filter(|p| p.exhausted()) {
        let mut ended = Ended::refused(
            StatusCode::CONFLICT,
            "observation_quota_full",
            format!(
                "the node's observation quota is exhausted ({} {} of {}); free it before refreshing capabilities",
                p.used, p.resource, p.limit
            ),
        );
        ended.boot = Some(boot);
        ended.extra = json!({"observation_quota": {"resource": p.resource, "used": p.used, "limit": p.limit}});
        return Ok(ended);
    }
    let previous = inventory(state, node)
        .await?
        .filter(|(b, _)| *b == boot)
        .map(|(_, r)| r);
    let job = Some(order_job(state, request, actor).await);
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let inventories = aq_swarm::template_inventory::load(
            &mut *state.store.pool.acquire().await.map_err(db)?,
            &[node],
        )
        .await
        .map_err(db)?;
        let current = inventories.get(&node);
        if let Some(b) = current.and_then(|i| i.boot_id)
            && b != boot
        {
            let mut ended = Ended::refused(
                StatusCode::CONFLICT,
                "boot_mismatch",
                "the node restarted on a new boot while the refresh waited".into(),
            );
            ended.boot = Some(boot);
            ended.previous = previous;
            ended.extra = json!({"current_boot_id": b});
            ended.job = job;
            return Ok(ended);
        }
        if let Some((b, revision)) = current.and_then(|i| i.boot_id.zip(i.inventory_revision))
            && b == boot
            && previous.is_none_or(|p| revision > p)
        {
            return Ok(Ended {
                status: StatusCode::OK,
                code: None,
                message: "the node committed a fresh capability inventory on its current boot"
                    .into(),
                boot: Some(boot),
                previous,
                revision: Some(revision),
                extra: json!({"sandbox_template_inventory": current}),
                job,
            });
        }
        if tokio::time::Instant::now() >= deadline {
            let mut ended = Ended::refused(
                StatusCode::CONFLICT,
                "no_new_inventory",
                format!(
                    "the node committed no new capability inventory within {} ms; see the node's inventory diagnostics in worker.list",
                    wait.as_millis()
                ),
            );
            ended.boot = Some(boot);
            ended.previous = previous;
            ended.job = job;
            return Ok(ended);
        }
        tokio::time::sleep(POLL_EVERY.min(deadline - tokio::time::Instant::now())).await;
    }
}
