//! Inspect one task without running selection or reserving an offer.
use super::*;
use crate::{
    error::db,
    profiled_execution::{config::effective, replacement},
};
use aq_admission::TaskRevision;
use aq_profiled_state::native_offer::graph_task_revision;
use aq_routing::{BalancingPolicy, CompactRoute, Placement};
use aq_swarm_settings::admission::{parked_harnesses, same_harness_requirement};

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Admission {
    Candidate,
    Excluded { reason: Reason },
    Unobserved { reason: Reason },
}

#[derive(Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
enum Reason {
    GraphNotReady,
    ProjectExecutionDisabled,
    ProjectDisabled,
    ProjectPaused,
    ProjectHistoryCapacityHold {
        resource: String,
    },
    HistoryCapacityHold {
        resource: String,
    },
    ReplacementEffectsUnreconciled,
    TaskPolicy {
        decision: &'static str,
    },
    RouteMissing,
    RouteOutdated,
    RouteUnreadable,
    HarnessUnavailable {
        harnesses: Vec<String>,
    },
    ProjectNodeIneligible,
    InventoryUnavailable,
    PollDecision {
        decision: String,
        observed_at_ms: i64,
    },
    NoRecentPollDecision,
}

pub(super) async fn read(
    State(state): State<AppState>,
    Extension(runtime): Extension<Arc<ReadRuntime>>,
    RequireOwner(actor): RequireOwner,
    Path((project, task)): Path<(Uuid, Uuid)>,
) -> Result<Json<Envelope>> {
    if task.is_nil() {
        return Err(invalid());
    }
    let access = access(&state, &runtime, actor, project).await?;
    let workspace = access.record.binding.graph_workspace_id;
    let graph = super::runtime(&state)?;
    let raw = graph
        .human_get(
            &format!("/v1/workspaces/{workspace}/nodes/{task}"),
            &[],
            1_000_000,
        )
        .await?;
    if raw["id"] != json!(task) {
        return Err(unavailable());
    }
    let digest = node(&raw, workspace, "task")?;
    let revision = graph_task_revision(&raw, workspace).map_err(|_| unavailable())?;
    let ready = digest["task_state"] == "active"
        && raw["retired"] == false
        && graph
            .scheduling_readiness_current(&revision, state.clock.as_ref())
            .await
            .map_err(|_| unavailable())?
            .ready;
    let admission = if !ready {
        Admission::Excluded {
            reason: Reason::GraphNotReady,
        }
    } else if let Some(reason) =
        current_exclusion(&state, &runtime.pool, &access.record, &revision, &raw).await?
    {
        Admission::Excluded { reason }
    } else if aq_machine_control::offer_assembly::current(project, task).is_some() {
        Admission::Candidate
    } else {
        // Polling is bounded and the diagnostic stream is best effort. A
        // missing decision cannot establish current worker eligibility.
        match latest_decision(&state, &runtime.pool, task).await? {
            Some(reason) => Admission::Excluded { reason },
            None => Admission::Unobserved {
                reason: Reason::NoRecentPollDecision,
            },
        }
    };
    let data = json!({
        "task_id": task, "version": digest["version"], "graph_ready": ready, "admission": admission
    });
    finish(&state, &runtime, access, data).await
}

async fn current_exclusion(
    state: &AppState,
    pool: &PgPool,
    record: &ProjectRecord,
    revision: &TaskRevision,
    node: &Value,
) -> Result<Option<Reason>> {
    let binding = &record.binding;
    let (project, task) = (binding.project_id, revision.task_id);
    if !effective::project(state, pool, project)
        .await
        .map_err(db)?
        .is_some_and(|p| p.enabled)
    {
        return Ok(Some(Reason::ProjectExecutionDisabled));
    }
    if !binding.enabled {
        return Ok(Some(Reason::ProjectDisabled));
    }
    if !project_bindings::pause::paused_among(state, &[project])
        .await?
        .is_empty()
    {
        return Ok(Some(Reason::ProjectPaused));
    }
    if !aq_profiled_state::replacement_sql::delivery_waits(pool, &[task])
        .await
        .map_err(db)?
        .is_empty()
    {
        return Ok(Some(Reason::ReplacementEffectsUnreconciled));
    }
    let routed = if crate::role_settings::tables(state) {
        let ended: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM execution_attempts WHERE task_id=$1 AND NOT holds_task",
        )
        .bind(task)
        .fetch_one(pool)
        .await
        .map_err(db)?;
        let on = crate::routing::enabled(pool).await?;
        let metadata = &node["metadata"];
        match Placement::of(true, on, metadata, ended as u64) {
            Placement::Wait => return Ok(Some(Reason::RouteMissing)),
            Placement::Reroute if matches!(CompactRoute::from_metadata(metadata), Ok(Some(_))) => {
                return Ok(Some(Reason::RouteOutdated));
            }
            Placement::Reroute => return Ok(Some(Reason::RouteUnreadable)),
            Placement::Routed(route) => Some(route),
            Placement::Unchanged => None,
        }
    } else {
        None
    };
    if let Some(policy) = routed
        .as_ref()
        .and_then(|route| route.limits().balancing)
        .filter(BalancingPolicy::valid)
        && let Some(harnesses) = parked_harnesses(pool, &[task])
            .await
            .map_err(db)?
            .remove(&task)
        && same_harness_requirement(&harnesses, &policy.required_harnesses)
    {
        return Ok(Some(Reason::HarnessUnavailable { harnesses }));
    }
    let role = crate::role_settings::held(
        state,
        binding,
        std::iter::once((task, node, routed.as_ref().map(|route| route.c.to_string()))),
    )
    .await?;
    if let Some(&decision) = role.get(&task) {
        return Ok(Some(Reason::TaskPolicy { decision }));
    }
    let now = stamp(state);
    if let replacement::Assessment::Blocked(decision) =
        replacement::assess_task_for_revision(state, task, now as u64, record.revision).await?
    {
        return Ok(Some(Reason::TaskPolicy { decision }));
    }
    let mut conn = pool.acquire().await.map_err(db)?;
    let staging = if state.source_retention.is_some() {
        let limits = crate::source_retention::limits(&mut conn).await?;
        Some((limits.max_staging_bytes, limits.max_bundle_bytes))
    } else {
        None
    };
    let holds = aq_history_caps::holds(
        &mut conn,
        &[],
        &[project],
        aq_history_caps::Snapshot::new(now as u64, staging),
    )
    .await
    .map_err(db)?;
    for hold in holds {
        match hold.scope {
            aq_history_caps::Scope::Global => {
                return Ok(Some(Reason::HistoryCapacityHold {
                    resource: hold.kind,
                }));
            }
            aq_history_caps::Scope::Project(id) if id == project => {
                return Ok(Some(Reason::ProjectHistoryCapacityHold {
                    resource: hold.kind,
                }));
            }
            _ => {}
        }
    }
    let inventory: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT n.id,COALESCE((s.snapshot->>'expires_at_ms')::bigint>$1,false)
         FROM nodes n LEFT JOIN intelligence_node_snapshots s ON n.id=s.node_id
         WHERE n.revoked_at IS NULL",
    )
    .bind(now)
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    let mut eligible = inventory
        .into_iter()
        .filter(|(id, _)| binding.eligible_node(&state.config.projects, *id))
        .peekable();
    if eligible.peek().is_none() {
        return Ok(Some(Reason::ProjectNodeIneligible));
    }
    if !eligible.any(|(_, live)| live) {
        return Ok(Some(Reason::InventoryUnavailable));
    }
    Ok(None)
}

async fn latest_decision(state: &AppState, pool: &PgPool, task: Uuid) -> Result<Option<Reason>> {
    #[cfg(feature = "test-support")]
    if state
        .store
        .fixture_profile
        .is_some_and(|format| format < 178)
    {
        return Ok(None);
    }
    let now = stamp(state);
    let decision: Option<(String, i64)> = sqlx::query_as(
        "SELECT reason,observed_at_ms FROM performance_scheduling_decisions
         WHERE task_id=$1 AND observed_at_ms BETWEEN $2 AND $3
         ORDER BY observed_at_ms DESC,operation_id DESC,reason LIMIT 1",
    )
    .bind(task)
    .bind(now.saturating_sub(300_000))
    .bind(now)
    .fetch_optional(pool)
    .await
    .map_err(db)?;
    Ok(
        decision.map(|(decision, observed_at_ms)| Reason::PollDecision {
            decision,
            observed_at_ms,
        }),
    )
}
