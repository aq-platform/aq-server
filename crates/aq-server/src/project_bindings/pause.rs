//! Project pause and resume (long-running supervisors P8): `project.pause` and
//! `project.resume`. A pause is a mechanism kept beside the binding, not a
//! revision of it. A paused project admits no new attempt and runs no delivery
//! merge; the refusals live where those operations are decided (the admission
//! eligibility and offer fences here, the merge step in `aq-delivery`), not in
//! playbook policy. Running attempts continue, and a binding replacement leaves
//! the pause alone.
use super::*;

/// The longest reason a pause records.
const REASON_BYTES: usize = 4096;
/// The reason admission and merge refusals carry.
pub(crate) const PAUSED: &str = "project_paused";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PauseRequest {
    operation_id: Uuid,
    reason: String,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ResumeRequest {
    operation_id: Uuid,
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/projects/{id}/pause", post(pause))
        .route("/api/projects/{id}/resume", post(resume))
}

/// Who paused the project, why and when; `None` when it is not paused.
pub(crate) async fn current_pause(pool: &sqlx::PgPool, id: Uuid) -> sqlx::Result<Option<Value>> {
    let row: Option<Option<Value>> =
        sqlx::query_scalar("SELECT paused FROM project_execution_bindings WHERE project_id=$1")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(row.flatten())
}

/// The projects among `ids` that are paused: one primary-key predicate, so a
/// paused project costs no per-task work.
pub(crate) async fn paused_among(state: &AppState, ids: &[Uuid]) -> Result<Vec<Uuid>> {
    if !stored(state) {
        return Ok(Vec::new());
    }
    sqlx::query_scalar(
        "SELECT project_id FROM project_execution_bindings WHERE project_id=ANY($1) AND paused IS NOT NULL",
    )
    .bind(ids)
    .fetch_all(&state.store.pool)
    .await
    .map_err(db)
}

/// Adds the pause to the reasons a new admission is refused for. Pinned
/// executions (`execution_read`) are running attempts and continue.
pub(super) async fn with_reason(
    state: &AppState,
    id: Uuid,
    mut reasons: Vec<String>,
    execution_read: bool,
) -> Result<Vec<String>> {
    if !execution_read
        && stored(state)
        && current_pause(&state.store.pool, id)
            .await
            .map_err(db)?
            .is_some()
    {
        reasons.push(PAUSED.into());
    }
    Ok(reasons)
}

/// False only for a historical test store older than migration 0199 (no
/// pause column); its projects are never paused.
#[allow(clippy::needless_return)]
fn stored(_state: &AppState) -> bool {
    #[cfg(feature = "test-support")]
    return _state.store.fixture_profile.is_none_or(|v| v >= 199);
    #[cfg(not(feature = "test-support"))]
    true
}

/// The fence of a new offer, inside its transaction: the binding row is held
/// shared to commit, so a pause waits for the offer or sees it refused.
pub(crate) async fn fence_not_paused(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
) -> Result<()> {
    if !stored(state) {
        return Ok(());
    }
    let paused: Option<Option<Value>> = sqlx::query_scalar(
        "SELECT paused FROM project_execution_bindings WHERE project_id=$1 FOR SHARE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    match paused {
        Some(Some(_)) => Err(conflict(PAUSED)),
        _ => Ok(()),
    }
}

async fn pause(
    State(state): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Path(id): Path<Uuid>,
    Json(request): Json<PauseRequest>,
) -> Result<Json<Value>> {
    let reason = request.reason.trim();
    if reason.is_empty() || reason.len() > REASON_BYTES {
        return Err(bad("invalid pause reason"));
    }
    let digest = aq_profiles::digest(&json!({"kind":"pause","project_id":id,"request":request}))
        .map_err(|_| bad("invalid project mutation"))?;
    let at_ms = (state.clock)().timestamp_millis().max(1);
    let by = actor.id.to_string();
    let pause = json!({"by":by,"reason":reason,"at_ms":at_ms});
    set(
        &state,
        (actor.id, id, request.operation_id),
        &digest,
        Some(pause),
    )
    .await
    .map(Json)
}

async fn resume(
    State(state): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Path(id): Path<Uuid>,
    Json(request): Json<ResumeRequest>,
) -> Result<Json<Value>> {
    let digest = aq_profiles::digest(&json!({"kind":"resume","project_id":id,"request":request}))
        .map_err(|_| bad("invalid project mutation"))?;
    set(&state, (actor.id, id, request.operation_id), &digest, None)
        .await
        .map(Json)
}

/// Sets or clears the pause under the binding write lock, with the receipt of
/// the operation in the same transaction. Pausing a paused project keeps the
/// first pause (who, why, since when); resuming a project that is not paused
/// changes nothing.
async fn set(
    state: &AppState,
    (actor, id, op): (Uuid, Uuid, Uuid),
    digest: &str,
    pause: Option<Value>,
) -> Result<Value> {
    if id.is_nil() || op.is_nil() {
        return Err(bad("invalid project mutation identity"));
    }
    if let Some(receipt) = existing_receipt(&state.store.pool, actor, op, digest).await? {
        return Ok(receipt);
    }
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('aq-project-binding-write-v1',0))")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    if let Some(row) = sqlx::query(
        "SELECT payload_digest,response FROM project_execution_operations WHERE actor_id=$1 AND operation_id=$2",
    )
    .bind(actor)
    .bind(op)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    {
        if row.get::<String, _>("payload_digest") != digest {
            return Err(conflict("operation ID reused with changed content"));
        }
        return Ok(row.get("response"));
    }
    let old: Option<(Option<Value>, bool)> = sqlx::query_as(&format!(
        "SELECT paused,NOT ({}) FROM project_execution_bindings b WHERE project_id=$1 FOR UPDATE",
        super::delete::NOT_DELETED
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let (old, deleted) = old.ok_or_else(|| AppError::NotFound("project not found".into()))?;
    if deleted {
        return Err(conflict(super::delete::DELETED));
    }
    let operations: i64 = sqlx::query_scalar("SELECT count(*) FROM project_execution_operations")
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
    if operations >= 100_000 {
        return Err(conflict("project policy retention quota reached"));
    }
    let (now, disposition) = match (&old, &pause) {
        (Some(_), Some(_)) => (old.clone(), "already_paused"),
        (None, Some(_)) => (pause.clone(), "paused"),
        (Some(_), None) => (None, "resumed"),
        (None, None) => (None, "not_paused"),
    };
    if now != old {
        sqlx::query("UPDATE project_execution_bindings SET paused=$2 WHERE project_id=$1")
            .bind(id)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    let response =
        json!({"operation_id":op,"project_id":id,"paused":now,"disposition":disposition});
    sqlx::query("INSERT INTO project_execution_operations(actor_id,operation_id,payload_digest,response) VALUES($1,$2,$3,$4)")
        .bind(actor)
        .bind(op)
        .bind(digest)
        .bind(&response)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(response)
}
