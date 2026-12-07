//! Swarm read: machines, worker nodes and slot-holding attempts (spec 0007). Owner
//! only; nothing here grants placement.
use super::{
    contract::*,
    service::{auth, envelope, fence, stamp, tx},
    *,
};
use crate::agent_access::human::{self as graph, ReadRuntime};
use crate::{store::User, version_info};
use aq_swarm::assemble::{MAX_CANDIDATES, NodeExtra, SwarmInput, assemble};

fn projects_of(state: &AppState) -> Vec<Uuid> {
    (state.config.profiled_execution.as_ref())
        .map(|c| c.enabled_projects())
        .unwrap_or_default()
}
pub(super) async fn swarm(request: &DashboardRequest, scope: Scope) -> Result<Envelope<Swarm>> {
    let (state, runtime, user) = request.parts();
    let a = auth(state, runtime, user).await?;
    if !a.owner {
        return Err(AppError::Forbidden("swarm requires owner".into()).into());
    }
    let cap = super::capacity::capacity(request, scope.clone()).await?;
    let ids: Vec<Uuid> = cap.data.nodes.iter().map(|n| n.node.id).collect();
    let now = stamp(state)?;
    let mut tx = tx(runtime).await?;
    // Placement needs no measurement (spec 0014 §8), so none is ever a hold.
    let mut extras = NodeExtra::load(&mut tx, &ids, &[], now).await?;
    extras.iter_mut().for_each(|e| e.measurement = None);
    let machines = aq_swarm::machine::latest(&mut tx, &ids, now).await?;
    let services = aq_swarm::service::states(&mut tx, &ids).await?;
    let controls = aq_swarm::service::controls(&mut tx, &ids).await?;
    let owner_availability = aq_swarm::service::owner_availability(&mut tx).await?;
    let online: Vec<Uuid> = (cap.data.nodes.iter())
        .filter(|n| n.health == WorkerHealth::Online)
        .map(|n| n.node.id)
        .collect();
    let projects = projects_of(state);
    let snapshot = history_snapshot(state, &mut tx, now).await?;
    let history = aq_history_caps::swarm_holds(&mut tx, &online, &projects, snapshot).await?;
    let admission_projects: Vec<_> = projects
        .iter()
        .copied()
        .filter(|p| scope.project().is_none_or(|own| own == *p))
        .filter(|p| {
            history.iter().any(|hold| {
                hold.kind == "admission_artifacts"
                    && (hold.scope == aq_history_caps::Scope::Global
                        || hold.scope == aq_history_caps::Scope::Project(*p))
            })
        })
        .collect();
    let admission = aq_swarm::admission::read(
        &mut tx,
        &admission_projects,
        now as i64,
        scope.project().is_some(),
    )
    .await?;
    // R6: tasks a server-side hold keeps from being offered, per project and reason.
    let task_holds = aq_machine_control::holds::counts(&mut tx, &projects)
        .await
        .map_err(|_| Error::Unavailable)?;
    // Granted attempts whose agent did not start within the launch deadline (a Setting).
    let launch_deadline =
        crate::profiled_execution::closure::settlement::launch_deadline_ms(&mut tx).await;
    let launch_deadline = launch_deadline.map_err(|_| Error::Unavailable)?;
    let now_ms = i64::try_from(now).unwrap_or(i64::MAX);
    let launch_overdue =
        aq_machine_control::lapse::overdue_on(&mut tx, &ids, now_ms, launch_deadline)
            .await
            .map_err(|_| Error::Unavailable)?;
    let query = aq_swarm::agents::Query {
        nodes: &ids,
        project: scope.project(),
        runtime: state.config.terminals.as_ref().map(|t| t.runtime_id),
        summaries: crate::role_settings::tables(state),
        now_ms: now,
        limit: MAX_CANDIDATES,
    };
    let mut allocations = live_allocations(&mut tx, &ids, now).await?;
    let mut held = aq_swarm::agents::load(&mut tx, query).await?;
    tx.commit().await?;
    task_titles(state, user, &mut held).await;
    let info = version_info();
    let server = SwarmServer {
        version: info.server_version,
        source_revision: info.source_revision,
        running_agents: u32::try_from(held.running).unwrap_or(u32::MAX),
        owner_availability,
    };
    let reason = aq_swarm::assemble::reason(cap.coverage.reason.clone(), held.cut);
    let data = assemble(SwarmInput {
        now_ms: now,
        server,
        capacity: cap.data,
        extras,
        machines,
        services,
        controls,
        agents: held.agents,
        history,
        task_holds,
        launch_overdue,
    })?;
    let mut data = aq_swarm::management::apply(&state.store.pool, data, now).await?;
    data.waiting.admission_capacity = admission;
    aq_swarm::routing::apply(&mut *state.store.pool.acquire().await?, &mut data).await?;
    for node in data
        .machines
        .iter_mut()
        .flat_map(|machine| &mut machine.nodes)
    {
        node.allocation = allocations.remove(&node.node.id);
    }
    state.store.inventory_diagnostics.annotate(&mut data);
    fence(state, runtime, user, &a).await?;
    envelope(state, scope, data, reason.as_deref())
}
/// Read all returned nodes in a single statement. Compute release is independent
/// of result settlement, and a local recovery hold can overlap an active claim.
async fn live_allocations(
    conn: &mut sqlx::PgConnection,
    nodes: &[Uuid],
    now: u64,
) -> Result<std::collections::BTreeMap<Uuid, SwarmAllocation>> {
    let mut allocations = std::collections::BTreeMap::new();
    if !aq_machine_control::slots::available(conn)
        .await
        .map_err(AppError::from)?
    {
        return Ok(allocations);
    }
    let observed_at = aq_swarm::timestamp(now)?;
    let rows = sqlx::query_as::<_,(Uuid,i64,i64)>(
        "SELECT n.id,
            (SELECT count(*) FROM execution_attempts a WHERE a.node_id=n.id AND a.holds_task
             AND NOT EXISTS (SELECT 1 FROM execution_attempt_compute c WHERE c.attempt_id=a.attempt_id AND c.released)),
            (SELECT count(*) FROM manual_agent_sessions m WHERE m.node_id=n.id AND m.stopped_at_ms IS NULL)
         FROM unnest($1::uuid[]) AS n(id)"
    ).bind(nodes).fetch_all(conn).await?;
    for (id, compute, manual) in rows {
        allocations.insert(
            id,
            SwarmAllocation {
                schema_version: 1,
                compute_claims: compute as u64,
                manual_sessions: manual as u64,
                observed_at: observed_at.clone(),
            },
        );
    }
    Ok(allocations)
}
async fn task_titles(state: &AppState, user: &User, held: &mut aq_swarm::agents::Held) {
    let reader =
        (state.agent_access.is_some()).then(|| ReadRuntime::with_pool(state.store.pool.clone()));
    let until = tokio::time::Instant::now() + aq_swarm::agents::TITLE_BUDGET;
    held.titles(async |project, task| {
        let read = graph::task_brief(state, reader.as_ref()?, user, project, task);
        let brief = tokio::time::timeout_at(until, read).await.ok()?;
        Some(brief.ok().and_then(|b| b.title))
    })
    .await;
}
async fn history_snapshot(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    now: u64,
) -> Result<aq_history_caps::Snapshot> {
    let mut staging = None;
    if state.source_retention.is_some() {
        let limits = crate::source_retention::limits(conn).await;
        let limits = limits.map_err(|_| Error::Unavailable)?;
        staging = Some((limits.max_staging_bytes, limits.max_bundle_bytes));
    }
    Ok(aq_history_caps::Snapshot::new(now, staging))
}
