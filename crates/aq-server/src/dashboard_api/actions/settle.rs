//! Uncertain operations: settled by observation, or acknowledged by the owner.
//!
//! An operation left `pending` or `unknown` stays in "Needs your attention"
//! until it settles. Kinds whose domain owner can observe that the request can
//! no longer apply settle on a timer, through the same adapter reconciliation
//! a lookup runs. An operation nothing can settle is acknowledged by its
//! owner after looking it up: it leaves attention, and the journal keeps its
//! uncertain disposition with who acknowledged it and when.
use super::*;
use serde::Serialize;

/// Kinds whose adapter settles an uncertain operation once its subject moved
/// past the revision or generation the request expected.
pub const OBSERVED_KINDS: [&str; 2] = ["swarm.availability.set", "task.retry"];
const BATCH: usize = 8;

/// Walks the uncertain operations of [`OBSERVED_KINDS`] a batch per tick.
#[derive(Default)]
pub struct Sweep {
    after: Option<Uuid>,
    registry: Option<Arc<Registry>>,
}
impl Sweep {
    /// Returns how many operations settled.
    pub async fn tick(&mut self, state: &AppState) -> Result<usize, ApiError> {
        let registry = self
            .registry
            .get_or_insert_with(|| Arc::new(existing::registry(state, None, None)))
            .clone();
        let rows: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
            "SELECT operation_id,owner_id,kind FROM dashboard_operations
             WHERE kind=ANY($1) AND disposition IN ('pending','unknown') AND retired_at IS NULL
               AND owner_id IS NOT NULL AND ($2::uuid IS NULL OR operation_id>$2)
             ORDER BY operation_id LIMIT $3",
        )
        .bind(&OBSERVED_KINDS[..])
        .bind(self.after)
        .bind(BATCH as i64)
        .fetch_all(&state.store.pool)
        .await?;
        self.after = (rows.len() == BATCH).then(|| rows[BATCH - 1].0);
        let mut settled = 0;
        for (operation, principal, kind) in rows {
            let Some(user) = state.store.find_user(principal).await.ok().flatten() else {
                continue;
            };
            match settle(state, &registry, &user, &kind, operation).await {
                Ok(true) => settled += 1,
                Ok(false) => {}
                Err(error) => tracing::debug!(%operation, ?error, "uncertain operation unsettled"),
            }
        }
        Ok(settled)
    }
}

async fn settle(
    state: &AppState,
    registry: &Registry,
    user: &User,
    kind: &str,
    id: Uuid,
) -> Result<bool, ApiError> {
    let adapter = registry.get(kind)?;
    let operation = journal::lookup(&state.store.pool, user.id, id).await?;
    if !operation.disposition.unresolved() {
        return Ok(false);
    }
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        adapter.reconcile(state, user, &operation),
    )
    .await
    .map_err(|_| ApiError::unavailable())??;
    let Some(outcome) = outcome else {
        return Ok(false);
    };
    let completed = finish(state, user, operation, outcome).await?;
    Ok(!completed.disposition.unresolved())
}

/// The response of `POST /api/v1/operations/{id}/acknowledge`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Acknowledgement {
    pub operation_id: Uuid,
    /// Still the uncertain disposition: an acknowledgement invents no outcome.
    pub disposition: Disposition,
    pub acknowledged_by: Uuid,
    pub acknowledged_at: String,
}

/// Owner only, on the owner's own uncertain operation, after the same lookup
/// authority `GET /api/v1/operations/{id}` requires. A lookup's settlement
/// runs first, so an operation that can settle settles instead. Repeating it
/// returns the original acknowledgement; a settled operation is a conflict.
pub(super) async fn acknowledge(
    (State(state), DashboardUser(user), Extension(registry)): ActionRoute,
    path: Result<Path<Uuid>, axum::extract::rejection::PathRejection>,
) -> Result<Json<Acknowledgement>, ApiError> {
    let Path(id) = path.map_err(|_| ApiError::invalid())?;
    existing::owner(&state, &user).await?;
    let lookup = journal::lookup_for_authorization(&state.store.pool, user.id, id)
        .await?
        .ok_or_else(|| ApiError::for_status(StatusCode::NOT_FOUND))?;
    let adapter = registry
        .get(&lookup.kind)
        .map_err(|_| ApiError::for_status(StatusCode::NOT_FOUND))?;
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        adapter.authorize_lookup(&state, &user, lookup.target()),
    )
    .await
    .map_err(|_| ApiError::unavailable())?
    .map_err(neutral_lookup)?;
    let operation = lookup.operation.ok_or_else(|| journal::retired(id))?;
    let operation = reconcile(&state, &user, adapter.as_ref(), operation)
        .await
        .map_err(neutral_lookup)?;
    if !operation.disposition.unresolved() {
        return Err(settled(id));
    }
    let (by, at, disposition) =
        journal::acknowledge(&state.store.pool, user.id, id, (state.clock)())
            .await?
            .ok_or_else(|| settled(id))?;
    Ok(Json(Acknowledgement {
        operation_id: id,
        disposition,
        acknowledged_by: by,
        acknowledged_at: at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    }))
}
fn settled(id: Uuid) -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "operation_settled",
        "This operation has settled; look it up instead",
    )
    .operation(id)
}
