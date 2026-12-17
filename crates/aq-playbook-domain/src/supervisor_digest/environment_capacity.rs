//! Current worker eligibility for an environment named by an offer refusal.
use super::{Result, WorkerScope};
use crate::Error;
use aq_machine_control::{self as machine, DesiredState};
use aq_project_policy::ProjectBinding;
use aq_role_settings::environments::LISTS_ENVIRONMENT;
use serde::Serialize;
use serde_json::{Value, json};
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
    /// Preserve the original wait until a worker reports a usable definition.
    /// A reporting worker can still be held by a drain or project policy.
    pub fn hold(&self, mut previous: Value, services: &[String], now: i64) -> Option<Value> {
        let environment = previous["environment"].as_str()?;
        if self.reporting_nodes == 0 {
            if !services.is_empty() {
                previous["message"] = json!(format!(
                    "No worker lists a definition of `{environment}` that provides {}.",
                    services.join(", ")
                ));
            }
            return Some(previous);
        }
        (self.eligible_nodes == 0).then(|| {
            json!({
                "code": "environment_workers_ineligible",
                "environment": environment,
                "capacity": self,
                "message": format!("Workers report environment `{environment}`. {}.", self.message()),
                "observed_at_ms": now,
            })
        })
    }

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
    services: &[String],
    now_ms: i64,
) -> Result<EnvironmentCapacity> {
    let now = chrono::DateTime::from_timestamp_millis(now_ms).ok_or(Error::Invalid)?;
    let live_since = now - chrono::Duration::seconds(scope.offline_after_secs as i64);
    type Worker = (Uuid, i32, sqlx::types::Json<Vec<Value>>);
    let mut nodes: Vec<Worker> = sqlx::query_as(&format!(
        "SELECT n.id, COALESCE((e.state->>'slots')::integer, 1),
                CASE WHEN $4 THEN jsonb_path_query_array(s.snapshot,'$.harnesses[*].environment')
                     ELSE '[]'::jsonb END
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
    .bind(!services.is_empty())
    .fetch_all(&mut *db)
    .await?;
    // A name match alone can be an older version or a different digest that
    // cannot provide the requested workspace. Use the same catalog as placement.
    if !services.is_empty() {
        let empty = aq_environments::BootEnvironments::new([], None);
        let catalog =
            aq_environments::Catalog::load(&mut *db, scope.boot.unwrap_or(&empty)).await?;
        nodes.retain(|(_, _, references)| {
            references.iter().any(|r| {
                serde_json::from_value(r.clone()).is_ok_and(|reference| {
                    catalog.serves(&reference, services)
                        && (reference.id.as_str() == environment
                            || format!("{}@{}", reference.id.as_str(), reference.version.as_str())
                                == environment)
                })
            })
        });
    }
    let mut result = EnvironmentCapacity {
        reporting_nodes: nodes.len(),
        ..Default::default()
    };
    for (node, registered_slots, _) in nodes {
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
