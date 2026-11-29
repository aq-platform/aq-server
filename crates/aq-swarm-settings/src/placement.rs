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
    let mut unavailable = BTreeMap::new();
    let mut first = None;
    let mut wait = None;
    for candidate in &launch.candidates {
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
    if outcome.resolved.is_some() {
        wait = None;
    } else if let Some(reason) = wait {
        outcome.reason_codes = vec![reason.into()];
    }
    admission::record_wait(
        &mut tx,
        input.project.lineage.task_id,
        first.as_ref(),
        input.now_ms as i64,
        wait,
    )
    .await?;
    tx.commit().await?;
    Ok(outcome)
}
