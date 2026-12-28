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
    TaskHeld {
        hold_reason: String,
        message: String,
        ends_on: String,
    },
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
    PollDecision(PollDecision),
    NoRecentPollDecision,
    /// The task needs the hosted Git and PostgreSQL workspace and no node
    /// has every component ready; `missing` names the components no node has
    /// ready (`git_home` is the server's own). See `hosted_workspace`.
    HostedWorkspaceUnavailable {
        missing: Vec<&'static str>,
    },
    /// Nodes are admitted for the hosted workspace, but the latest poll of
    /// every slot of each admitted node advertised no idle slot (or none
    /// polled on its boot recently). Admission alone reserves no slot.
    HostedWorkspaceNoIdleSlot {
        nodes: Vec<Uuid>,
    },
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
            .scheduling_readiness_gated(&revision, project, state.clock.as_ref())
            .await
            .map_err(|_| unavailable())?
            .ready;
    let hosted = hosted::report(&state, &access.record, task, &raw).await?;
    let admission = if !ready {
        Admission::Excluded {
            reason: Reason::GraphNotReady,
        }
    } else if let Some(reason) =
        current_exclusion(&state, &runtime.pool, &access.record, &revision, &raw).await?
    {
        Admission::Excluded { reason }
    } else if let Some(missing) = hosted.as_ref().and_then(hosted::Report::missing) {
        // An unqualified node is never a candidate, whatever a poll last decided.
        Admission::Excluded {
            reason: Reason::HostedWorkspaceUnavailable { missing },
        }
    } else if aq_machine_control::offer_assembly::current(project, task).is_some() {
        Admission::Candidate
    } else if let Some(nodes) = hosted.as_ref().and_then(hosted::Report::without_idle_slot) {
        Admission::Excluded {
            reason: Reason::HostedWorkspaceNoIdleSlot { nodes },
        }
    } else {
        // Polling is bounded and the diagnostic stream is best effort. A
        // missing decision cannot establish current worker eligibility.
        match latest_decision(&state, &runtime.pool, task).await? {
            Some(decision) => Admission::Excluded {
                reason: Reason::PollDecision(decision),
            },
            None => Admission::Unobserved {
                reason: Reason::NoRecentPollDecision,
            },
        }
    };
    let mut data = json!({
        "task_id": task, "version": digest["version"], "graph_ready": ready, "admission": admission
    });
    if let Some(hosted) = hosted {
        data["hosted_workspace"] = serde_json::to_value(hosted).map_err(|_| unavailable())?;
    }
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
    if let Some(hold) = aq_machine_control::holds::current(pool, project, task)
        .await
        .map_err(|_| unavailable())?
    {
        return Ok(Some(Reason::TaskHeld {
            ends_on: aq_machine_control::holds::ends_on_words(&hold.ends_on),
            hold_reason: hold.reason,
            message: hold.comment_body,
        }));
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

/// A worker poll's latest decision about a task, also shown by `task.work`.
#[derive(Serialize)]
pub(super) struct PollDecision {
    decision: String,
    /// The refusal code behind the decision, such as `composition_refused`'s.
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<String>,
    observed_at_ms: i64,
}

/// The task's latest poll decision in the last five minutes.
pub(super) async fn latest_decision(
    state: &AppState,
    pool: &PgPool,
    task: Uuid,
) -> Result<Option<PollDecision>> {
    #[cfg(feature = "test-support")]
    if state
        .store
        .fixture_profile
        .is_some_and(|format| format < 178)
    {
        return Ok(None);
    }
    let now = stamp(state);
    let decision: Option<(String, String, i64)> = sqlx::query_as(
        "SELECT reason,cause,last_seen_at_ms FROM performance_scheduling_decisions
         WHERE task_id=$1 AND last_seen_at_ms BETWEEN $2 AND $3
         ORDER BY last_seen_at_ms DESC,reason,cause LIMIT 1",
    )
    .bind(task)
    .bind(now.saturating_sub(300_000))
    .bind(now)
    .fetch_optional(pool)
    .await
    .map_err(db)?;
    Ok(
        decision.map(|(decision, cause, observed_at_ms)| PollDecision {
            decision,
            cause: (!cause.is_empty()).then_some(cause),
            observed_at_ms,
        }),
    )
}

/// The hosted Git and PostgreSQL workspace a task needs by its project's
/// default: whether the server can serve it (`git_home`) and, per node
/// eligible for the project, each component with its evidence.
mod hosted {
    use super::*;

    #[derive(Serialize)]
    pub(super) struct Report {
        environment: &'static str,
        observed_at_ms: i64,
        git_home: Component,
        nodes: Vec<Node>,
    }

    #[derive(Serialize)]
    struct Component {
        component: &'static str,
        state: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        evidence: Option<&'static str>,
    }

    #[cfg(feature = "project_environments")]
    type Node = aq_environments::hosted::NodeEvidence;
    #[cfg(not(feature = "project_environments"))]
    type Node = Value;

    impl Report {
        /// `None` when some node has every component ready and Git Home is ready.
        pub(super) fn missing(&self) -> Option<Vec<&'static str>> {
            if self.git_home.state != "ready" {
                return Some(vec!["git_home"]);
            }
            #[cfg(feature = "project_environments")]
            {
                if self.nodes.iter().any(|node| node.admitted) {
                    return None;
                }
                let mut missing: Vec<&'static str> = ["inventory"]
                    .into_iter()
                    .filter(|_| self.nodes.is_empty())
                    .collect();
                for node in &self.nodes {
                    for component in node.components.iter().filter(|c| !c.is_ready()) {
                        if !missing.contains(&component.component) {
                            missing.push(component.component);
                        }
                    }
                }
                Some(missing)
            }
            #[cfg(not(feature = "project_environments"))]
            Some(vec!["git_home"])
        }

        /// The admitted nodes when none of them advertised an idle slot in
        /// its latest polls; `None` when one did or none is admitted.
        pub(super) fn without_idle_slot(&self) -> Option<Vec<Uuid>> {
            #[cfg(feature = "project_environments")]
            {
                let admitted: Vec<&Node> = self.nodes.iter().filter(|n| n.admitted).collect();
                if admitted.is_empty()
                    || admitted
                        .iter()
                        .any(|n| n.available_slots.is_some_and(|slots| slots > 0))
                {
                    return None;
                }
                Some(admitted.iter().map(|n| n.node_id).collect())
            }
            #[cfg(not(feature = "project_environments"))]
            None
        }
    }

    /// `None` when the task does not need the hosted workspace.
    pub(super) async fn report(
        state: &AppState,
        record: &ProjectRecord,
        task: Uuid,
        node: &Value,
    ) -> Result<Option<Report>> {
        let binding = &record.binding;
        let project = binding.project_id;
        if !state
            .config
            .projects
            .hosted_git_postgres_projects
            .contains(&project)
            || node["metadata"][aq_project_policy::USE_WORKSPACE_DEFAULTS].as_bool() == Some(false)
        {
            return Ok(None);
        }
        let now = stamp(state);
        let git_home = git_home(state, project, task).await?;
        #[cfg(feature = "project_environments")]
        let (environment, nodes) = {
            let environment = crate::task_workspace_resume::hosted_environment(
                &binding.allowed_environments,
                &node["metadata"],
            );
            let pool = &state.store.pool;
            let catalog = crate::profiled_execution::definitions::catalog(state, pool).await?;
            let scope = aq_environments::WorkerScope {
                binding,
                projects: &state.config.projects,
                offline_after_secs: state.config.workers.offline_after_secs,
                harnesses: None,
            };
            let nodes = aq_environments::hosted::inspect(pool, scope, &catalog, environment, now)
                .await
                .map_err(crate::error::db)?;
            (environment, nodes)
        };
        #[cfg(not(feature = "project_environments"))]
        let (environment, nodes) = ("postgres17-canary@2", Vec::new());
        Ok(Some(Report {
            environment,
            observed_at_ms: now,
            git_home,
            nodes,
        }))
    }

    /// The server side of the hosted workspace, as the offer path checks it.
    async fn git_home(state: &AppState, project: Uuid, task: Uuid) -> Result<Component> {
        let missing = if !cfg!(feature = "project_environments") {
            Some("project_environments_disabled")
        } else if state.source_retention.is_none() {
            Some("source_retention_unconfigured")
        } else if state
            .config
            .delivery
            .as_ref()
            .is_none_or(|d| d.git_http_socket.is_none())
        {
            Some("git_http_unconfigured")
        } else if !crate::profiled_execution::delivery_enrolled(state, project, task).await? {
            Some("delivery_not_enrolled")
        } else {
            None
        };
        Ok(Component {
            component: "git_home",
            state: if missing.is_some() {
                "unavailable"
            } else {
                "ready"
            },
            evidence: missing,
        })
    }
}
