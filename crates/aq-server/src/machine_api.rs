//! Service-machine routes (spec 0007 phase 1), under a node credential.
use aq_machine_control::{self as mc, Error as McError, NewSlot};
use aq_protocol::{
    ControlRequest, ControlResponse, HandoffNotice, MAX_MACHINE_SLOTS, SlotEnrollment,
    SlotsRequest, SlotsResponse, valid_machine_key,
};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::HeaderMap;
use axum::response::AppendHeaders;
use axum::routing::post;
use axum::{Json, Router};

pub(crate) mod harness_inventory;
use crate::AppState;
use crate::admin_api::ApiJson;
use crate::error::AppError;
use crate::tokens::{new_node_credential, verifier};
use crate::worker_api::{authenticate_context, lock_current_node};

pub fn machine_routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/v1/worker/slots", post(slots))
        .with_state(state.clone())
        .merge(
            Router::new()
                .route("/v1/worker/control", post(control))
                .route("/v1/worker/handoffs", post(handoffs))
                .route("/v1/worker/kept-pushes", post(kept_push))
                .route(
                    "/v1/worker/lost-attempts",
                    post(lost_attempts).get(lost_candidate),
                )
                .with_state(state.control_view()),
        )
        .layer(DefaultBodyLimit::max(16 * 1024))
}

pub(crate) fn mapped(e: McError) -> AppError {
    match e {
        McError::KeyInUse => AppError::Conflict("machine key is in use by another machine; revoke it from the Swarm page or choose another key".into()),
        McError::Invalid(m) => AppError::BadRequest(m.into()),
        McError::Refused(m) => AppError::Conflict(m.into()),
        e @ McError::MachineNode(_) => AppError::Conflict(e.to_string()),
        McError::Conflict { .. } => AppError::Conflict("generation".into()),
        McError::NotFound => AppError::Internal,
        // Contention is a retryable 503 (`Busy`, `Retry-After`); other database errors stay 500.
        McError::Db(e) => crate::error::db(e),
    }
}

async fn slots(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<SlotsRequest>,
) -> Result<Json<SlotsResponse>, AppError> {
    let auth = authenticate_context(&state, &headers).await?;
    if req.schema_version != 1 {
        return Err(AppError::BadRequest("schema_version".into()));
    }
    if !valid_machine_key(&req.machine_key) {
        return Err(AppError::BadRequest(
            "machine_key must be 1-63 characters of [a-z0-9-], not starting with -".into(),
        ));
    }
    if !(1..=MAX_MACHINE_SLOTS).contains(&req.slots) {
        return Err(AppError::BadRequest("slots must be 1-8".into()));
    }
    let mut tx = state
        .store
        .pool
        .begin()
        .await
        .map_err(|_| AppError::Internal)?;
    let key = &req.machine_key;
    mc::lock_machine(&mut tx, key).await.map_err(mapped)?;
    lock_current_node(&mut tx, &auth).await?;
    let caller = mc::claim_key(&mut tx, auth.id(), key)
        .await
        .map_err(mapped)?;
    let credentials: Vec<String> = (1..req.slots).map(|_| new_node_credential()).collect();
    let hashes: Vec<String> = credentials.iter().map(|c| verifier(c)).collect();
    let node = auth.node();
    let new = NewSlot {
        base_name: &node.name,
        worker_version: &node.worker_version,
        protocol_version: node.protocol_version,
    };
    let minted = mc::mint_slots(
        &mut tx,
        &caller,
        mc::SlotRequest {
            wanted: req.slots,
            template: &new,
            hashes: &hashes,
        },
        (state.clock)(),
    )
    .await
    .map_err(mapped)?;
    tx.commit().await.map_err(|_| AppError::Internal)?;
    let slots = minted
        .into_iter()
        .map(|m| SlotEnrollment {
            slot: m.slot,
            node_id: m.node_id,
            credential: m.created.then(|| credentials[m.slot as usize - 2].clone()),
        })
        .collect();
    Ok(Json(SlotsResponse {
        schema_version: 1,
        machine_key: req.machine_key,
        slots,
    }))
}

/// Names this server's build on the control reply: a worker starts its held slots' failure
/// counts again when it changes. A header, since a worker refuses unknown reply fields.
const SERVER_BUILD_HEADER: &str = "x-aq-server-build";

fn server_build() -> Option<(&'static str, &'static str)> {
    option_env!("AQ_SOURCE_REVISION")
        .filter(|build| !build.is_empty() && *build != "unknown")
        .map(|build| (SERVER_BUILD_HEADER, build))
}

async fn control(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<ControlRequest>,
) -> Result<
    (
        AppendHeaders<Option<(&'static str, &'static str)>>,
        Json<ControlResponse>,
    ),
    AppError,
> {
    let auth = authenticate_context(&state, &headers).await?;
    let schemas = [
        1,
        aq_protocol::NODE_SLOTS_SCHEMA_VERSION,
        aq_protocol::NODE_HARNESSES_SCHEMA_VERSION,
    ];
    if !schemas.contains(&req.schema_version) {
        return Err(AppError::BadRequest("schema_version".into()));
    }
    // Spec 0022: validate before retaining the authenticated bundle report.
    if !req.harnesses.is_empty() && req.schema_version < aq_protocol::NODE_HARNESSES_SCHEMA_VERSION
    {
        return Err(AppError::BadRequest(
            "harnesses requires schema_version 3".into(),
        ));
    }
    mc::harness_bundles::validate_report(&req.harnesses).map_err(mapped)?;
    let node = auth.node();
    let now = (state.clock)();
    let mut tx = state
        .store
        .pool
        .begin()
        .await
        .map_err(|_| AppError::Internal)?;
    lock_current_node(&mut tx, &auth).await?;
    let me = mc::machine_of(&mut tx, node.id).await.map_err(mapped)?;
    let Some(key) = me.machine_key else {
        return Err(AppError::Conflict(
            "this node is not a service machine; enroll it with aq-worker service enroll".into(),
        ));
    };
    let c = mc::control(&mut tx, &key).await.map_err(mapped)?;
    let handoff = mc::pending_handoffs(&mut tx, &key).await.map_err(mapped)?;
    let (slots, limits, mut harnesses) = if req.schema_version >= 2 {
        let limits = aq_role_settings::node_limits(&mut tx)
            .await
            .map_err(crate::error::db)?
            .0;
        #[cfg(feature = "provider_records")]
        let harnesses = if req.schema_version == aq_protocol::NODE_HARNESSES_SCHEMA_VERSION {
            // Read stored scope on every reply, including changes made by another
            // server process. Never use this desired set as placement evidence.
            let records = aq_provider_records::store::load(&mut tx)
                .await
                .map_err(crate::error::db)?;
            Some(aq_protocol::DesiredHarnessSet {
                harnesses: crate::provider_records::desired_harnesses(&records, node.id),
                fetch_timeout_ms: limits.harness_fetch_timeout_ms,
                max_bundle_bytes: limits.harness_max_bundle_bytes,
            })
        } else {
            None
        };
        #[cfg(not(feature = "provider_records"))]
        let harnesses = None;
        let limits = aq_protocol::NodeLimits {
            sandbox_headroom_bytes: limits.sandbox_headroom_bytes,
            build_cache_keys_kept: u32::try_from(limits.build_cache_keys_kept).unwrap_or(u32::MAX),
            recovery_pass_limit: limits.recovery_pass_limit,
        };
        let count = mc::slots::count(&mut tx, node.id).await.map_err(mapped)?;
        (Some(count), Some(limits), harnesses)
    } else {
        (None, None, None)
    };
    if req.schema_version == aq_protocol::NODE_HARNESSES_SCHEMA_VERSION {
        crate::machine_cli::acknowledge(&mut tx, &key, now.timestamp_millis(), &req.harnesses)
            .await?;
        crate::machine_cli::desired(&mut tx, &key, &mut harnesses).await?;
    }
    // Legacy requests carry an empty report and invalidate earlier bundle evidence.
    harness_inventory::record(&mut tx, node.id, now.timestamp_millis(), &req.harnesses).await?;
    // Share the report with sibling slots for the provider-record placement diagnostics.
    #[cfg(feature = "provider_records")]
    let bundle_nodes: Vec<uuid::Uuid> =
        sqlx::query_scalar("SELECT id FROM nodes WHERE machine_key=$1 AND revoked_at IS NULL")
            .bind(&key)
            .fetch_all(&mut *tx)
            .await
            .map_err(crate::error::db)?;
    tx.commit().await.map_err(crate::error::db)?;
    state
        .store
        .record_heartbeat(node.id, &node.worker_version, node.protocol_version, now)
        .await?;
    #[cfg(feature = "provider_records")]
    for bundle_node in bundle_nodes {
        if req.schema_version == aq_protocol::NODE_HARNESSES_SCHEMA_VERSION {
            state.config.provider_records.report_bundles(
                bundle_node,
                key.clone(),
                req.harnesses.clone(),
            );
        } else {
            state.config.provider_records.forget_bundles(bundle_node);
        }
    }
    let reply = Json(ControlResponse {
        schema_version: req.schema_version,
        machine_key: key,
        desired: c.desired,
        generation: c.generation,
        handoff,
        qualification: None,
        slots,
        limits,
        harnesses,
    });
    Ok((AppendHeaders(server_build()), reply))
}

async fn handoffs(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(mut req): ApiJson<HandoffNotice>,
) -> Result<Json<HandoffNotice>, AppError> {
    let auth = authenticate_context(&state, &headers).await?;
    if req.schema_version != 1 {
        return Err(AppError::BadRequest("schema_version".into()));
    }
    let mut conn = state
        .store
        .pool
        .acquire()
        .await
        .map_err(|_| AppError::Internal)?;
    let now = (state.clock)();
    req.reason = mc::record_handoff(&mut conn, auth.id(), &req, now)
        .await
        .map_err(mapped)?;
    Ok(Json(req))
}

/// Work of a finished attempt that never reached its task branch, kept on its node: `commit`
/// under `reference` in the node's repository, or (both absent) only in the slot's archive.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct KeptPush {
    schema_version: u32,
    attempt_id: uuid::Uuid,
    reference: Option<String>,
    commit: Option<String>,
    reason: String,
}

/// Shows a kept commit on its task: one system comment per attempt, so a replay adds nothing.
/// An unknown attempt is a 400, since a worker keeps the report on a 404 (an older server).
async fn kept_push(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<KeptPush>,
) -> Result<Json<serde_json::Value>, AppError> {
    let auth = authenticate_context(&state, &headers).await?;
    let named = |text: &Option<String>, max: usize| {
        text.as_ref().is_none_or(|text| {
            (1..=max).contains(&text.len())
                && text.bytes().all(|b| b.is_ascii_graphic() && b != b'`')
        })
    };
    if req.schema_version != 1
        || !named(&req.reference, 255)
        || !named(&req.commit, 64)
        || req.reason.len() > 4096
    {
        return Err(AppError::BadRequest("kept push".into()));
    }
    let task: Option<(uuid::Uuid, uuid::Uuid, String)> = sqlx::query_as(
        "SELECT o.project_id,a.task_id,n.name
         FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
         JOIN admission_source_observations o ON o.observation_id=l.source_observation_id
         JOIN nodes n ON n.id=a.node_id WHERE a.attempt_id=$1 AND a.node_id=$2",
    )
    .bind(req.attempt_id)
    .bind(auth.id())
    .fetch_optional(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    let Some((project_id, task_id, node)) = task else {
        return Err(AppError::BadRequest("not an attempt of this node".into()));
    };
    let attempt = req.attempt_id;
    let place = match (&req.commit, &req.reference) {
        (Some(commit), Some(reference)) => format!(
            "Commit `{commit}` is kept as `{reference}` in this task's repository on node {node}. Its work is not on the task branch; push that commit from there if it is still needed."
        ),
        _ => format!(
            "No commit could be kept, so its whole workspace is in the slot's archive on node {node}."
        ),
    };
    let reason: String = (req.reason.chars())
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let body = format!(
        "AQ: attempt {attempt} ended before its last push landed. {place} Reason: {reason}"
    );
    let author = aq_task_comments::Author::System {
        component: "aq.worker".into(),
    };
    let thread = aq_task_comments::Thread {
        project_id,
        task_id,
    };
    let id = uuid::Uuid::new_v5(&attempt, b"aq.kept-push");
    let pool = &state.store.pool;
    match aq_task_comments::add(pool, id, thread, &author, &body, (state.clock)()).await {
        // A second report of the attempt in other words: the first one stands.
        Ok(_) | Err(aq_task_comments::Error::IdConflict) => {}
        Err(aq_task_comments::Error::Unavailable) => {
            return Err(AppError::UpdatesUnavailable(
                "task comments unavailable".into(),
            ));
        }
        Err(error) => {
            tracing::error!(%attempt, ?error, "kept push not shown on its task");
            return Err(AppError::BadRequest("kept push".into()));
        }
    }
    tracing::warn!(%attempt, %task_id, commit = ?req.commit, "a worker kept an unpushed commit");
    Ok(Json(
        serde_json::json!({"schema_version": 1, "comment_id": id}),
    ))
}

async fn lost_candidate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(receiver): Query<mc::lost::Receiver>,
) -> Result<Json<serde_json::Value>, AppError> {
    let auth = authenticate_context(&state, &headers).await?;
    let boot = receiver
        .boot_id
        .ok_or_else(|| AppError::BadRequest("boot_id".into()))?;
    let mut tx = state
        .store
        .pool
        .begin()
        .await
        .map_err(|_| AppError::Internal)?;
    lock_current_node(&mut tx, &auth).await?;
    let candidate = mc::lost::candidate(&mut tx, auth.id(), boot)
        .await
        .map_err(mapped)?;
    Ok(Json(
        serde_json::json!({"schema_version":1,"candidate":candidate}),
    ))
}

async fn lost_attempts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(receiver): Query<mc::lost::Receiver>,
    ApiJson(req): ApiJson<aq_protocol::LostAttemptRelease>,
) -> Result<Json<aq_protocol::LostAttemptReleased>, AppError> {
    let auth = authenticate_context(&state, &headers).await?;
    Ok(Json(
        crate::profiled_execution::lost::release_from(&state, &auth, &req, receiver.boot_id)
            .await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    /// M1 residual: contention on a machine route is a retryable 503 (`Busy`, `Retry-After`);
    /// any other database error stays a 500.
    #[tokio::test]
    async fn a_contended_database_error_is_busy_and_any_other_is_internal() {
        let db = crate::test_support::TestDb::create().await;
        let pool = db.pool().await;
        let mut held = pool.begin().await.unwrap();
        let lock = "SELECT pg_advisory_xact_lock(57)";
        sqlx::query(lock).execute(&mut *held).await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL lock_timeout='20ms'")
            .execute(&mut *tx)
            .await
            .unwrap();
        let timeout = sqlx::query(lock).execute(&mut *tx).await.unwrap_err();
        assert!(matches!(mapped(McError::Db(timeout)), AppError::Busy));
        let other = McError::Db(sqlx::Error::RowNotFound);
        assert!(matches!(mapped(other), AppError::Internal));
    }
}
