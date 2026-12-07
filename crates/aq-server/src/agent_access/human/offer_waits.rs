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
        | Wait::MergeMissingFromBase { prerequisite, .. } => *prerequisite,
        _ => return Ok(()),
    };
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
    let mut resolved = !blockers.contains(&prerequisite);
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
        match aq_delivery::main_sync::OfferAncestry::load(pool, repository, task, raw).await {
            Ok(_) => resolved = true,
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
        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT task_id,project_id FROM task_offer_refusals
             WHERE refusal->>'code'='delivery_ancestry_wait' AND ($1::uuid IS NULL OR task_id>$1)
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
