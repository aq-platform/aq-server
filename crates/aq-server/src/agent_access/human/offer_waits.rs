//! Reconcile prerequisite-specific offer observations against current Graph facts.
//! These are not durable holds: publication still checks the exact source ancestry.
use super::*;
use aq_role_settings::refusals::{DeliveryAncestryWait as Wait, OfferRefusal};

pub(super) async fn refresh(
    state: &AppState,
    binding: &crate::project_bindings::domain::ProjectBinding,
    task: Uuid,
    raw: &Value,
) -> Result<()> {
    let pool = &state.store.pool;
    let row: Option<(Value, i64)> = sqlx::query_as(
        "SELECT refusal,recorded_at_ms FROM task_offer_refusals WHERE task_id=$1 AND project_id=$2",
    )
    .bind(task)
    .bind(binding.project_id)
    .fetch_optional(pool)
    .await
    .map_err(crate::error::db)?;
    let Some((value, recorded)) = row else {
        return Ok(());
    };
    let Ok(OfferRefusal::DeliveryAncestry { wait }) = serde_json::from_value(value.clone()) else {
        return Ok(());
    };
    let prerequisite = match &wait {
        Wait::PrerequisiteIncomplete { prerequisite }
        | Wait::PrerequisiteNotDelivered { prerequisite }
        | Wait::AncestryUnavailable { prerequisite, .. }
        | Wait::MergeMissingFromBase { prerequisite, .. } => Some(*prerequisite),
        // Transient source observations must allow another source evaluation.
        // In particular a failed main sync must not permanently hide a task
        // after the follower recovers. Admission rechecks the exact retained base.
        Wait::GraphContextIncomplete
        | Wait::MergeEvidenceUnavailable
        | Wait::MainSyncUnavailable
        | Wait::MainSyncFailed { .. }
        | Wait::SourceBaseChanged => None,
    };
    if matches!(
        wait,
        Wait::MainSyncUnavailable | Wait::MainSyncFailed { .. }
    ) {
        // A successful sync for another project's ref is not recovery of this
        // task's source. Wait for a fresh observation of its configured ref.
        let source = state.config.profiled_execution.as_ref().and_then(|config| {
            config
                .projects
                .iter()
                .find(|p| p.project_id == binding.project_id)
        });
        let Some(aq_admission::SourceSelection::NamedRef { reference }) = source.map(|p| &p.source)
        else {
            return Ok(());
        };
        let scope = aq_delivery::main_sync::Scope::new(
            binding.project_id,
            binding.repository_id,
            binding.repository_binding_generation,
            reference.as_str(),
        );
        let latest = aq_delivery::main_sync::latest(pool, &scope)
            .await
            .map_err(|_| unavailable())?;
        let limits = aq_delivery::main_sync::limits(pool)
            .await
            .map_err(|_| unavailable())?;
        let now = u64::try_from((state.clock)().timestamp_millis()).map_err(|_| unavailable())?;
        if !latest.is_some_and(|sync| sync.fresh(now, limits.main_freshness_ms)) {
            return Ok(());
        }
        // A successful retain may reuse a still-fresh remote observation. Its
        // receipt time, rather than that observation's age, orders the retry.
        let recovered: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM profiled_main_syncs WHERE project_id=$1
             AND repository_id=$2 AND binding_generation=$3 AND reference=$4 AND recorded_at_ms>=$5)",
        )
        .bind(scope.project_id).bind(scope.repository_id)
        .bind(i64::try_from(scope.binding_generation).map_err(|_| unavailable())?)
        .bind(&scope.reference).bind(recorded).fetch_one(pool).await.map_err(crate::error::db)?;
        if !recovered {
            return Ok(());
        }
    }
    let graph = runtime(state)?;
    let blockers = if raw["truncated"] == false {
        raw["edges"]
            .as_array()
            .ok_or_else(unavailable)?
            .iter()
            .filter(|e| {
                e["edge_type"] == "blocks" && e["deleted"] == false && e["target"] == json!(task)
            })
            .map(|e| {
                e["source"]
                    .as_str()
                    .and_then(|s| s.parse::<Uuid>().ok())
                    .ok_or_else(unavailable)
            })
            .collect::<Result<Vec<_>>>()?
    } else {
        // Absence in a bounded Context is not evidence of edge removal.
        graph
            .block_relationships(
                binding.graph_workspace_id,
                task,
                false,
                state.clock.as_ref(),
            )
            .await
            .map_err(|_| unavailable())?
    };
    let mut resolved = prerequisite.map_or(raw["truncated"] == false, |id| !blockers.contains(&id));
    if raw["truncated"] == false
        && (resolved
            || matches!(
                wait,
                Wait::PrerequisiteIncomplete { .. } | Wait::PrerequisiteNotDelivered { .. }
            ))
    {
        let repository = aq_delivery::commands::GitTarget {
            repository_id: binding.repository_id,
            binding_generation: binding.repository_binding_generation,
        };
        // Delivery can change without changing Graph's task revision. Retry the
        // offer when the prerequisite gate passes; its source fence remains mandatory.
        let checked = async {
            let required =
                aq_delivery::main_sync::OfferAncestry::load(pool, repository, task, raw).await?;
            if let Some(wait) = required.pending_delivery() {
                let source = state
                    .config
                    .profiled_execution
                    .as_ref()
                    .and_then(|config| {
                        config
                            .projects
                            .iter()
                            .find(|p| p.project_id == binding.project_id)
                    })
                    .map(|p| &p.source);
                let Some(runtime) = state.source_retention.as_ref() else {
                    return Err(wait);
                };
                let follower = aq_delivery::main_sync::MainFollower::new(
                    pool,
                    &runtime.config.git_socket,
                    || (state.clock)().timestamp_millis() as u64,
                );
                match source {
                    Some(aq_admission::SourceSelection::NamedRef { reference }) => {
                        let scope = aq_delivery::main_sync::Scope::new(
                            binding.project_id,
                            binding.repository_id,
                            binding.repository_binding_generation,
                            reference.as_str(),
                        );
                        follower.dependent_on(&scope, &required).await?;
                    }
                    Some(aq_admission::SourceSelection::Immutable { object }) => {
                        required
                            .verify_or_refresh(&follower, &object.hex, None)
                            .await?;
                    }
                    None => return Err(wait),
                }
            }
            Ok(())
        }
        .await;
        match checked {
            Ok(()) => resolved = true,
            Err(current) => {
                // A different remaining prerequisite may still prevent an offer.
                // Replace the old observation rather than reporting it as ready.
                if current != wait {
                    let current =
                        serde_json::to_value(OfferRefusal::DeliveryAncestry { wait: current })
                            .map_err(|_| unavailable())?;
                    sqlx::query("UPDATE task_offer_refusals SET refusal=$5,recorded_at_ms=$6 WHERE task_id=$1 AND project_id=$2 AND refusal=$3 AND recorded_at_ms=$4")
                        .bind(task).bind(binding.project_id).bind(value).bind(recorded)
                        .bind(current).bind((state.clock)().timestamp_millis())
                        .execute(pool).await.map_err(crate::error::db)?;
                }
                return Ok(());
            }
        }
    }
    if resolved {
        // A concurrent offer can have recorded a different wait since this read.
        sqlx::query("DELETE FROM task_offer_refusals WHERE task_id=$1 AND project_id=$2 AND refusal=$3 AND recorded_at_ms=$4")
            .bind(task).bind(binding.project_id).bind(value).bind(recorded)
            .execute(pool).await.map_err(crate::error::db)?;
    }
    Ok(())
}

/// Refresh one pre-attempt source refusal, including for an explicit owner retry.
/// The compare-and-swap preserves any newer refusal recorded by an offer.
pub(super) async fn refresh_source(
    state: &AppState,
    project: Uuid,
    task: Uuid,
    operation: Option<Uuid>,
) -> Result<bool> {
    use aq_role_settings::refusals::SourceFailure;
    if !crate::role_settings::tables(state) {
        return Ok(false);
    }
    let pool = &state.store.pool;
    let now = (state.clock)().timestamp_millis();
    let row: Option<(Value, i64)> = sqlx::query_as(
        "SELECT refusal,recorded_at_ms FROM task_offer_refusals r
         WHERE task_id=$1 AND project_id=$2 AND refusal->>'code'='source_observation'
         AND ($3 OR recorded_at_ms<=$4-30000)
         AND NOT EXISTS(SELECT 1 FROM execution_attempts a WHERE a.task_id=r.task_id AND a.holds_task)",
    )
    .bind(task)
    .bind(project)
    .bind(operation.is_some())
    .bind(now)
    .fetch_optional(pool)
    .await
    .map_err(crate::error::db)?;
    let Some((previous, recorded)) = row else {
        return Ok(false);
    };
    let probe = crate::profiled_execution::source::reobserve::check(state, project);
    let checked = tokio::time::timeout(Duration::from_secs(3), Box::pin(probe)).await;
    let reason = match checked {
        Ok(Ok(())) => None,
        Ok(Err(AppError::SourceObservation(reason))) => Some(reason),
        Ok(Err(_)) => Some(SourceFailure::SourceDatabase),
        Err(_) => Some(SourceFailure::GitReadBusy),
    };
    let mut tx = pool.begin().await.map_err(crate::error::db)?;
    // Save an explicit retry's receipt with the observation change. If the
    // process stops before actions::finish, replay must not check source again
    // or turn a successful refresh into task_has_no_attempt.
    use crate::dashboard_api::actions;
    let receipt = if let Some(operation) = operation {
        let original: sqlx::types::Json<actions::Operation> = sqlx::query_scalar(
            "SELECT response FROM dashboard_operations WHERE operation_id=$1 FOR UPDATE",
        )
        .bind(operation)
        .fetch_one(&mut *tx)
        .await
        .map_err(crate::error::db)?;
        if !original.disposition.unresolved() {
            return Ok(true);
        }
        let outcome = actions::Outcome::confirmed(
            vec![],
            vec![actions::existing::entity("task", task, None)],
        );
        Some(
            original
                .with_outcome(
                    outcome,
                    (state.clock)().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    aq_machine_control::holds::valid_code,
                )
                .ok_or(AppError::Internal)?,
        )
    } else {
        None
    };
    if let Some(reason) = reason {
        let next = json!(OfferRefusal::SourceObservation { reason });
        sqlx::query("UPDATE task_offer_refusals SET refusal=$5,recorded_at_ms=$6 WHERE task_id=$1 AND project_id=$2 AND refusal=$3 AND recorded_at_ms=$4")
            .bind(task).bind(project).bind(previous).bind(recorded).bind(next).bind(now)
            .execute(&mut *tx).await.map_err(crate::error::db)?;
    } else {
        sqlx::query("DELETE FROM task_offer_refusals WHERE task_id=$1 AND project_id=$2 AND refusal=$3 AND recorded_at_ms=$4")
            .bind(task).bind(project).bind(previous).bind(recorded)
            .execute(&mut *tx).await.map_err(crate::error::db)?;
    }
    if let Some(receipt) = receipt {
        sqlx::query("UPDATE dashboard_operations SET response=$2,disposition='confirmed',updated_at=GREATEST(updated_at,$3) WHERE operation_id=$1")
            .bind(receipt.operation_id).bind(json!(receipt)).bind((state.clock)())
            .execute(&mut *tx).await.map_err(crate::error::db)?;
    }
    tx.commit().await.map_err(crate::error::db)?;
    Ok(true)
}

/// Bounded startup and recurring backfill, independent of worker availability.
#[derive(Default)]
pub struct Sweep {
    after: Option<Uuid>,
}
impl Sweep {
    pub async fn tick(&mut self, state: &AppState) -> Result<()> {
        if state.agent_access.is_none() || !crate::role_settings::tables(state) {
            return Ok(());
        }
        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT task_id,project_id FROM task_offer_refusals
             WHERE refusal->>'code' IN ('delivery_ancestry_wait','source_observation') AND ($1::uuid IS NULL OR task_id>$1)
             ORDER BY task_id LIMIT 8",
        )
        .bind(self.after)
        .fetch_all(&state.store.pool)
        .await
        .map_err(crate::error::db)?;
        if rows.is_empty() {
            self.after = None;
        }
        for (task, project) in rows {
            self.after = Some(task);
            let checked = async {
                if refresh_source(state, project, task, None).await? {
                    return Ok(());
                }
                let record = crate::project_bindings::current(state, project).await?;
                let raw = context(state, record.binding.graph_workspace_id, task).await?;
                refresh(state, &record.binding, task, &raw).await
            }
            .await;
            if let Err(error) = checked {
                tracing::debug!(%task, ?error, "offer prerequisite wait refresh deferred");
            }
        }
        Ok(())
    }
}
