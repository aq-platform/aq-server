//! Current worker eligibility for an environment named by an offer refusal.
use super::{Result, WorkerScope};
use crate::Error;
use aq_machine_control::{self as machine, DesiredState};
use aq_project_policy::ProjectBinding;
use aq_role_settings::environments::LISTS_ENVIRONMENT;
use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub project: Uuid,
    pub task: Uuid,
    pub environment: String,
    pub since_ms: i64,
    pub capacity: EnvironmentCapacity,
}

impl Observation {
    pub(super) fn finding(&self, fleet: Option<&super::CapacityMinute>) -> super::Finding {
        let capacity = &self.capacity;
        let cause = if capacity.reporting_nodes == 0 {
            "no_node_has_environment"
        } else if capacity.eligible_nodes == 0 {
            "environment workers held"
        } else {
            "environment workers eligible"
        };
        let environment = super::clean(&self.environment);
        let details = capacity.message();
        let fleet = fleet.map_or_else(String::new, |sample| {
            format!(". Fleet sample: {} free slots", sample.free_slots)
        });
        super::finding(
            super::Signal::WorkerAvailability,
            cause,
            Some(self.project),
            // Eligibility changes are news. Sample times and fleet counts age independently.
            format!("{}/{environment}/{details}", self.task),
            (1, self.since_ms),
            format!(
                "task {} needs environment `{environment}`. {details}{fleet}",
                self.task
            ),
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct EnvironmentCapacity {
    pub reporting_nodes: usize,
    pub draining_nodes: usize,
    pub stopped_nodes: usize,
    pub unauthorized_nodes: usize,
    pub offer_held_nodes: usize,
    pub eligible_nodes: usize,
    pub eligible_idle_slots: u64,
}

impl EnvironmentCapacity {
    pub fn message(&self) -> String {
        format!(
            "{} reporting workers, {} project-eligible workers with {} project-eligible idle slots. \
             Machine draining: {} workers. Machine stopped: {}. Missing project authorization: {}. Other worker offer holds: {}",
            self.reporting_nodes,
            self.eligible_nodes,
            self.eligible_idle_slots,
            self.draining_nodes,
            self.stopped_nodes,
            self.unauthorized_nodes,
            self.offer_held_nodes,
        )
    }
}

pub async fn read(
    db: &mut PgConnection,
    binding: &ProjectBinding,
    scope: WorkerScope<'_>,
    environment: &str,
    now_ms: i64,
) -> Result<EnvironmentCapacity> {
    let now = chrono::DateTime::from_timestamp_millis(now_ms).ok_or(Error::Invalid)?;
    let live_since = now - chrono::Duration::seconds(scope.offline_after_secs as i64);
    let nodes: Vec<(Uuid, i32)> = sqlx::query_as(&format!(
        "SELECT n.id, COALESCE((e.state->>'slots')::integer, 1)
         FROM intelligence_node_snapshots s
         JOIN nodes n ON n.id=s.node_id
         JOIN execution_nodes e ON e.node_id=n.id AND e.state#>>'{{identity,boot_id}}'=s.boot_id::text
         WHERE n.revoked_at IS NULL AND n.last_seen_at >= $3
           AND s.snapshot#>>'{{target,kind}}'='worker'
           AND s.snapshot#>>'{{target,node_id}}'=n.id::text
           AND s.snapshot#>>'{{target,boot_id}}'=s.boot_id::text
           AND (s.snapshot->>'observed_at_ms')::bigint <= $2
           AND {LISTS_ENVIRONMENT}
         ORDER BY n.id"
    ))
    .bind(environment)
    .bind(now_ms)
    .bind(live_since)
    .fetch_all(&mut *db)
    .await?;
    let mut result = EnvironmentCapacity {
        reporting_nodes: nodes.len(),
        ..Default::default()
    };
    for (node, registered_slots) in nodes {
        let desired = machine::desired_for_node(db, node)
            .await
            .map_err(|_| Error::Unknown)?;
        result.draining_nodes += usize::from(desired == DesiredState::Draining);
        result.stopped_nodes += usize::from(desired == DesiredState::Stopped);
        let authorized = binding.eligible_node(scope.projects, node);
        result.unauthorized_nodes += usize::from(!authorized);
        if !authorized || desired != DesiredState::Running {
            continue;
        }
        if machine::offer_hold(db, node)
            .await
            .map_err(|_| Error::Unknown)?
            .is_some()
        {
            result.offer_held_nodes += 1;
            continue;
        }
        result.eligible_nodes += 1;
        let slots = machine::slots::view_at(db, node, now_ms.max(0) as u64)
            .await
            .map_err(|_| Error::Unknown)?;
        let registered = u32::try_from(registered_slots).unwrap_or(0);
        result.eligible_idle_slots += (1..=slots.total.min(registered))
            .filter(|&slot| slots.free(slot))
            .count() as u64;
    }
    Ok(result)
}
