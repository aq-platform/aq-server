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
use std::future::Future;
use tokio::time::Instant;

pub(super) const READ_SECS: u64 = 4;

struct Stage {
    name: &'static str,
    start: Instant,
    outcome: &'static str,
}

impl Drop for Stage {
    fn drop(&mut self) {
        tracing::debug!(
            target: "aq_server::swarm_read",
            stage = self.name,
            elapsed_ms = self.start.elapsed().as_millis() as u64,
            outcome = self.outcome,
            "swarm read stage"
        );
    }
}

pub(super) async fn timed<T>(
    name: &'static str,
    read: impl Future<Output = Result<T>> + Send,
) -> Result<T> {
    let mut stage = Stage {
        name,
        start: Instant::now(),
        outcome: "cancelled",
    };
    let result = read.await;
    stage.outcome = if result.is_ok() { "ok" } else { "failed" };
    result
}

pub(super) async fn swarm(
    request: &DashboardRequest,
    scope: Scope,
    deadline: Instant,
) -> Result<Envelope<Swarm>> {
    let (state, runtime, user) = request.parts();
    let a = auth(state, runtime, user).await?;
    if !a.owner {
        return Err(AppError::Forbidden("swarm requires owner".into()).into());
    }
    let cap = timed(
        "capacity",
        super::capacity::capacity(request, scope.clone()),
    )
    .await?;
    let now = stamp(state)?;
    let Loaded {
        input,
        admission,
        reason,
    } = timed("database", load(request, &scope, cap, now)).await?;
    let mut data = timed("assembly", async move {
        let data = assemble(input)?;
        let mut data = aq_swarm::management::apply(&state.store.pool, data, now).await?;
        data.waiting.admission_capacity = admission;
        aq_swarm::routing::apply(&mut *state.store.pool.acquire().await?, &mut data).await?;
        state.store.inventory_diagnostics.annotate(&mut data);
        crate::machine_cli::annotate(&mut *state.store.pool.acquire().await?, &mut data, now)
            .await?;
        repositories(&mut *state.store.pool.acquire().await?, &mut data).await?;
        Ok(data)
    })
    .await?;
    // Leave time for the final authorization fence. The titles are optional
    // even when the database stages have consumed most of the request budget.
    let title_deadline = deadline - Duration::from_millis(750);
    timed("graph_titles", async {
        task_titles(state, user, &mut data, title_deadline).await;
        Ok(())
    })
    .await?;
    timed("authorization_fence", fence(state, runtime, user, &a)).await?;
    envelope(state, scope, data, reason.as_deref())
}

struct Loaded {
    input: SwarmInput,
    admission: Vec<AdmissionCapacity>,
    reason: Option<String>,
}

async fn load(
    request: &DashboardRequest,
    scope: &Scope,
    cap: Envelope<Capacity>,
    now: u64,
) -> Result<Loaded> {
    let (state, runtime, _) = request.parts();
    let ids: Vec<Uuid> = cap.data.nodes.iter().map(|n| n.node.id).collect();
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
    let projects =
        crate::profiled_execution::config::effective::enabled_projects(state, &mut *tx).await?;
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
    let held = aq_swarm::agents::load(&mut tx, query).await?;
    tx.commit().await?;
    let info = version_info();
    let server = SwarmServer {
        version: info.server_version,
        source_revision: info.source_revision,
        running_agents: u32::try_from(held.running).unwrap_or(u32::MAX),
        owner_availability,
    };
    let reason = aq_swarm::assemble::reason(cap.coverage.reason.clone(), held.cut);
    let input = SwarmInput {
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
    };
    Ok(Loaded {
        input,
        admission,
        reason,
    })
}
async fn task_titles(state: &AppState, user: &User, data: &mut Swarm, deadline: Instant) {
    let reader =
        (state.agent_access.is_some()).then(|| ReadRuntime::with_pool(state.store.pool.clone()));
    let until = deadline.min(Instant::now() + aq_swarm::agents::TITLE_BUDGET);
    let agents = data
        .machines
        .iter_mut()
        .flat_map(|m| &mut m.nodes)
        .flat_map(|n| &mut n.agents)
        .collect();
    let reader = reader.as_ref();
    aq_swarm::agents::titles(agents, |project, task| async move {
        let reader = reader.filter(|_| Instant::now() < until)?;
        let read = graph::task_brief(state, reader, user, project, task);
        let Ok(brief) = tokio::time::timeout_at(until, read).await else {
            tracing::debug!(target: "aq_server::swarm_read", "Graph title budget exhausted");
            return None;
        };
        if brief.is_err() {
            tracing::debug!(target: "aq_server::swarm_read", "Graph title unavailable");
        }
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

/// Each node's current repository seeding report (`POST /v1/git/seeds`).
async fn repositories(conn: &mut sqlx::PgConnection, data: &mut Swarm) -> Result<()> {
    use crate::repository_seeds::{SeedState, current};
    use aq_dashboard_contract::{NodeRepository, RepositoryReadiness};
    let nodes: Vec<Uuid> = (data.machines.iter())
        .flat_map(|m| &m.nodes)
        .map(|n| n.node.id)
        .collect();
    if nodes.is_empty() {
        return Ok(());
    }
    let reports = current(conn, &nodes, None).await?;
    for node in data.machines.iter_mut().flat_map(|m| &mut m.nodes) {
        node.repositories = (reports.iter())
            .filter(|r| r.node_id == node.node.id)
            .map(|r| {
                Ok(NodeRepository {
                    repository_id: r.repository_id,
                    state: match r.state {
                        SeedState::Seeding => RepositoryReadiness::Seeding,
                        SeedState::Ready => RepositoryReadiness::Ready,
                    },
                    partial: r.partial,
                    bytes: r.bytes,
                    reported_at: super::service::timestamp(r.reported_at_ms)?,
                    seeding_started_at: (r.seeding_started_at_ms)
                        .map(super::service::timestamp)
                        .transpose()?,
                    ready_at: r.ready_at_ms.map(super::service::timestamp).transpose()?,
                    seeding_exclusions: r.seeding_exclusions,
                    last_seeding_exclusion_at: (r.last_excluded_at_ms)
                        .map(super::service::timestamp)
                        .transpose()?,
                })
            })
            .collect::<Result<_>>()?;
    }
    Ok(())
}
