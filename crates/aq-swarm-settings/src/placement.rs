//! Provider capacity for a native offer, within the task's authorized route and level.
use crate::admission::{self, Cell};
use aq_profiles::roles::Launch;
use aq_selection::{
    ConcreteChoice, SelectionError, SelectionInputs, SelectionOutcome,
    antigravity_quota::limit_provider, select_for_offer_with_capacity,
    select_for_workspace_environment_with_capacity,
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
        provider: limit_provider(&choice.provider, &choice.harness, &choice.model).into(),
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
    for (candidate, provider) in limit_providers(launch) {
        for credential in input
            .credentials
            .iter()
            .filter(|c| c.provider == candidate.provider)
        {
            if !snapshot.providers.iter().any(|m| {
                m.provider == provider && m.account_reference == credential.account_reference
            }) {
                snapshot.providers.push(aq_selection::ProviderMeasurement {
                    provider: provider.into(),
                    account_reference: credential.account_reference.clone(),
                    ..Default::default()
                });
            }
        }
    }
    capacity.measure(input);
    let route_policy = input
        .route
        .as_ref()
        .and_then(|route| route.balancing.as_ref());
    let policy = route_policy.or_else(|| input.balancing.as_ref().map(|snapshot| &snapshot.policy));
    let required = policy.map_or(&[][..], |policy| policy.required_harnesses.as_slice());
    let parkable = route_policy.is_some_and(|policy| !policy.required_harnesses.is_empty());
    let class = &input.project.intelligence_profile;
    let cell_for = |provider: String| Cell {
        provider,
        intelligence_class: class.clone(),
    };
    let blocked_cells: Vec<_> = limit_providers(launch)
        .filter(|(c, _)| routed(policy, c))
        .filter_map(|(_, provider)| {
            let cell = cell_for(provider.into());
            capacity.reason(Some(&cell)).map(|reason| (cell, reason))
        })
        .collect();
    let unavailable = blocked_cells
        .iter()
        .map(|(cell, reason)| (cell.provider.clone(), *reason))
        .collect();
    let mut outcome = rank(launch, input, &unavailable)?;
    let wait = if outcome.resolved.is_none() {
        if parkable {
            admission::lock_harness_waits(&mut tx).await?;
        }
        if let Some(missing) =
            admission::unadvertised(&mut tx, required, input.now_ms as i64).await?
        {
            admission::record_harness_wait(
                &mut tx,
                input.project.lineage.task_id,
                class,
                &missing,
                input.now_ms as i64,
                parkable,
            )
            .await?;
            tx.commit().await?;
            outcome.reason_codes = vec![admission::HARNESS_UNAVAILABLE.into()];
            return Ok(outcome);
        }
        // A capacity wait names the first ranked composition admission actually
        // refused. A full cell with no otherwise eligible launch explains no wait.
        let blocked = outcome
            .traces
            .iter()
            .find_map(|trace| {
                let provider = limit_provider(&trace.provider, &trace.harness, &trace.model);
                let &reason = unavailable.get(provider)?;
                (trace.reason_codes.first()?.as_str() == reason)
                    .then(|| (cell_for(provider.into()), reason))
            })
            .or_else(|| {
                // Qualified routes require an otherwise eligible composition.
                // A blocked cell alone cannot establish approval or locality.
                if policy.is_some_and(|p| p.qualification.is_some()) {
                    return None;
                }
                // Provider membership may already have masked its credentials.
                blocked_cells
                    .into_iter()
                    .find(|(_, reason)| *reason != admission::CEILING)
            });
        blocked.map(|(cell, reason)| {
            outcome.reason_codes = vec![reason.into()];
            (cell, reason)
        })
    } else {
        None
    };
    admission::record_wait(
        &mut tx,
        input.project.lineage.task_id,
        input.now_ms as i64,
        wait.as_ref().map(|(cell, reason)| (cell, *reason)),
        None,
    )
    .await?;
    tx.commit().await?;
    Ok(outcome)
}

/// Each candidate with the limit provider of each of its harnesses.
fn limit_providers<'a>(
    launch: &'a Launch<'_>,
) -> impl Iterator<Item = (&'a aq_profiles::roles::Candidate, &'a str)> {
    launch.candidates.iter().flat_map(|candidate| {
        candidate.harnesses.iter().map(move |harness| {
            (
                candidate,
                limit_provider(&candidate.provider, harness, &candidate.model),
            )
        })
    })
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
