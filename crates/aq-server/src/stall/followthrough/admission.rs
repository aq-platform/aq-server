use super::{Result, observe::Pending};
use crate::AppState;
use aq_dashboard_contract::{AdmissionCandidate, AdmissionCapacity};
use aq_stall_ladder::followthrough::{Actor, Effect, Ledger, Observation};
use uuid::Uuid;

const COMMAND: &str = "result.delivery.ancestry";

fn eligible(cap: &AdmissionCapacity, candidate: &AdmissionCandidate) -> bool {
    candidate.holds_task
        && candidate.stopped
        && candidate.authority_status.as_deref() == Some("finished")
        && candidate.report_id.is_some()
        && candidate.owner_decision.is_none()
        && candidate.task_hold.is_none()
        && !candidate.source_transfer_pending
        && aq_swarm::admission::helps(cap, candidate)
}

async fn read(state: &AppState, projects: &[Uuid]) -> Result<Vec<AdmissionCapacity>> {
    if projects.is_empty() {
        return Ok(Vec::new());
    }
    let mut tx = state.store.pool.begin().await?;
    sqlx::query("SET LOCAL statement_timeout='500ms'")
        .execute(&mut *tx)
        .await?;
    let rows =
        aq_swarm::admission::read(&mut tx, projects, (state.clock)().timestamp_millis(), true)
            .await?;
    tx.commit().await?;
    Ok(rows)
}

pub(super) async fn candidates(
    state: &AppState,
    ledger: &Ledger,
    obs: &Observation,
) -> Result<Vec<AdmissionCandidate>> {
    if ledger.outbox.iter().any(|effect| {
        matches!(
            effect,
            Effect::Run {
                admission_capacity: true,
                ..
            }
        )
    }) {
        return Ok(Vec::new());
    }
    // Stored project execution entries take precedence over the vault entries.
    let mut projects =
        crate::profiled_execution::config::effective::enabled_projects(state, &state.store.pool)
            .await?;
    projects.retain(|project| {
        obs.grants.iter().any(|grant| {
            grant.command == COMMAND
                && (grant.actor == Actor::GlobalSupervisor
                    || grant.actor == Actor::ProjectSupervisor(*project))
        })
    });
    Ok(read(state, &projects)
        .await?
        .into_iter()
        .flat_map(|cap| {
            cap.candidates
                .iter()
                .filter(|candidate| eligible(&cap, candidate))
                .cloned()
                .collect::<Vec<_>>()
        })
        .collect())
}

pub(super) async fn still_helps(state: &AppState, row: &Pending) -> Result<bool> {
    Ok(read(state, &[row.project]).await?.iter().any(|cap| {
        cap.candidates.iter().any(|candidate| {
            candidate.attempt_id == row.attempt
                && candidate.report_id == Some(row.report)
                && candidate.report_revision.as_deref() == Some(row.revision.as_str())
                && eligible(cap, candidate)
        })
    }))
}
