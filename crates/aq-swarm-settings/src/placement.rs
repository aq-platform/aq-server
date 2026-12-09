//! Provider capacity for a native offer, within the task's authorized route and level.
use crate::admission::{self, Cell};
use aq_profiles::roles::Launch;
use aq_selection::{
    ConcreteChoice, SelectionError, SelectionInputs, SelectionOutcome,
    select_for_offer_with_capacity, select_for_workspace_environment_with_capacity,
};
use sqlx::PgPool;
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error)]
pub enum PlacementError {
    #[error(transparent)]
    Selection(#[from] SelectionError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub fn cell(input: &SelectionInputs, choice: &ConcreteChoice) -> Cell {
    Cell {
        provider: choice.provider.clone(),
        intelligence_class: input.project.intelligence_profile.clone(),
    }
}

/// Score eligible candidates against one snapshot of occupancy and all limits.
/// The offer transaction independently fences the winner before claiming the task.
pub async fn select(
    pool: &PgPool,
    launch: &Launch<'_>,
    input: &mut SelectionInputs,
) -> Result<SelectionOutcome, PlacementError> {
    select_with_capacity(pool, launch, input, false).await
}

/// Provider capacity can rerank a workspace launch within its one already
/// admitted environment, retaining all other restrictions.
pub async fn select_for_workspace(
    pool: &PgPool,
    launch: &Launch<'_>,
    input: &mut SelectionInputs,
) -> Result<SelectionOutcome, PlacementError> {
    select_with_capacity(pool, launch, input, true).await
}

async fn select_with_capacity(
    pool: &PgPool,
    launch: &Launch<'_>,
    input: &mut SelectionInputs,
    workspace_alternative: bool,
) -> Result<SelectionOutcome, PlacementError> {
    let rank = if workspace_alternative {
        select_for_workspace_environment_with_capacity
    } else {
        select_for_offer_with_capacity
    };
    let mut tx = pool.begin().await?;
    let Some(capacity) = admission::Capacity::for_selection(&mut tx).await? else {
        tx.commit().await?;
        return Ok(rank(launch, input, &BTreeMap::new())?);
    };
    // Capacity and usage enter the same retained snapshot before scoring.
    // A caller without quota data still gets headroom balancing.
    let snapshot = input.balancing.get_or_insert_with(Default::default);
    for candidate in &launch.candidates {
        for credential in input
            .credentials
            .iter()
            .filter(|c| c.provider == candidate.provider)
        {
            if !snapshot.providers.iter().any(|m| {
                m.provider == candidate.provider
                    && m.account_reference == credential.account_reference
            }) {
                snapshot.providers.push(aq_selection::ProviderMeasurement {
                    provider: candidate.provider.clone(),
                    account_reference: credential.account_reference.clone(),
                    ..Default::default()
                });
            }
        }
    }
    capacity.measure(input);
    let policy = route_policy(input);
    let required = policy
        .map(|p| p.required_harnesses.clone())
        .unwrap_or_default();
    let mut unavailable = BTreeMap::new();
    let mut first = None;
    let mut wait = None;
    // A candidate the route excludes is refused by the route, not by capacity:
    // its full cell is no reason for this task to wait.
    for candidate in launch.candidates.iter().filter(|c| routed(policy, c)) {
        let cell = Cell {
            provider: candidate.provider.clone(),
            intelligence_class: input.project.intelligence_profile.clone(),
        };
        if let Some(reason) = capacity.reason(Some(&cell)) {
            unavailable.insert(cell.provider.clone(), reason);
            if first.is_none() {
                first = Some(cell);
                wait = Some(reason);
            }
        }
    }
    let mut outcome = rank(launch, input, &unavailable)?;
    let missing = match outcome.resolved {
        Some(_) => None,
        None => admission::unadvertised(&mut tx, &required, input.now_ms as i64).await?,
    };
    let recorded = admission::placement_wait(outcome.resolved.is_some(), missing.as_deref(), wait);
    if missing.is_some() {
        // No node anywhere can serve the route, whatever slots are free.
        first.get_or_insert_with(|| Cell {
            provider: (launch.candidates.iter().find(|c| routed(policy, c)))
                .map_or_else(|| "unknown".into(), |c| c.provider.clone()),
            intelligence_class: input.project.intelligence_profile.clone(),
        });
    } else if let (None, Some(reason)) = (&outcome.resolved, wait) {
        outcome.reason_codes = vec![reason.into()];
    }
    admission::record_wait(
        &mut tx,
        input.project.lineage.task_id,
        first.as_ref(),
        input.now_ms as i64,
        recorded.as_deref(),
    )
    .await?;
    tx.commit().await?;
    Ok(outcome)
}

/// The balancing policy ranking applies: the route's, else the Settings policy.
fn route_policy(input: &SelectionInputs) -> Option<&aq_selection::BalancingPolicy> {
    (input.route.as_ref().and_then(|r| r.balancing.as_ref()))
        .or_else(|| input.balancing.as_ref().map(|s| &s.policy))
}
/// Whether the route's required harnesses and providers admit `candidate`.
fn routed(
    policy: Option<&aq_selection::BalancingPolicy>,
    candidate: &aq_profiles::roles::Candidate,
) -> bool {
    policy.is_none_or(|p| {
        (p.required_harnesses.is_empty()
            || candidate
                .harnesses
                .iter()
                .any(|h| p.required_harnesses.contains(h)))
            && (p.required_providers.is_empty()
                || p.required_providers.contains(&candidate.provider))
    })
}
