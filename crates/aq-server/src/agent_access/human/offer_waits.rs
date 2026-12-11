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
        let rows: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
            "SELECT task_id,project_id,refusal->>'code' FROM task_offer_refusals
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
        for (task, project, code) in rows {
            self.after = Some(task);
            let checked = async {
                let record = crate::project_bindings::current(state, project).await?;
                if code == "source_observation" {
                    return super::source_waits::refresh(state, &record.binding, task, false)
                        .await
                        .map(|_| ());
                }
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

/// Recheck every outgoing dependency as soon as Graph confirms completion.
pub(crate) async fn after_completion(state: &AppState, workspace: Uuid, task: Uuid) -> Result<()> {
    let graph = runtime(state)?;
    let dependents = graph
        .block_relationships(workspace, task, true, state.clock.as_ref())
        .await
        .map_err(|_| unavailable())?;
    let mut result = Ok(());
    for dependent in dependents {
        if let Err(error) = recheck_dependent(state, graph, workspace, dependent).await {
            tracing::debug!(%dependent, ?error, "dependent readiness check deferred");
            result = Err(error);
        }
    }
    result
}

async fn recheck_dependent(
    state: &AppState,
    graph: &Runtime,
    workspace: Uuid,
    task: Uuid,
) -> Result<()> {
    let Some(node) = crate::agent_access::settlement_node(graph, workspace, task).await? else {
        return Ok(());
    };
    if node["task_state"] != "active" || node["retired"] != false || node["deleted"] != false {
        return Ok(());
    }
    let revision = aq_profiled_state::native_offer::graph_task_revision(&node, workspace)
        .map_err(|_| unavailable())?;
    let ready = graph
        .scheduling_task_ready_current(&revision, state.clock.as_ref())
        .await
        .map_err(|_| unavailable())?;
    if ready.items.iter().all(|item| item.revision != revision) {
        return Ok(());
    }
    let pool = &state.store.pool;
    // Refresh any remembered prerequisite wait through the same owner the
    // offer path uses, scoped by the refusal's recorded project.
    let project: Option<Uuid> = sqlx::query_scalar(
        "SELECT project_id FROM task_offer_refusals WHERE task_id=$1 AND refusal->>'code'='delivery_ancestry_wait'",
    ).bind(task).fetch_optional(pool).await.map_err(crate::error::db)?;
    if let Some(project) = project {
        let record = crate::project_bindings::current(state, project).await?;
        if record.binding.graph_workspace_id == workspace {
            let raw = context(state, workspace, task).await?;
            refresh(state, &record.binding, task, &raw).await?;
        }
    }
    aq_machine_control::hold_memo::forget(task);
    Ok(())
}
