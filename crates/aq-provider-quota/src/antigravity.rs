use super::*;
use aq_dashboard_contract::{AntigravityQuotaPool, AntigravityQuotaWindow};
use aq_selection::{
    AvailabilityObservation,
    antigravity_quota::{Balance, Pool, balances},
};

fn project_window(balance: Option<Balance<'_>>) -> AntigravityQuotaWindow {
    let observation = balance.as_ref().and_then(|b| {
        Some(Observation {
            observed_at: time(b.observation.received_at_ms)?,
            fresh_until: time(b.fresh_until_ms())?,
            source: "antigravity_quota_observation".into(),
            quality: Quality::Reported,
            coverage: Completeness::Complete,
        })
    });
    AntigravityQuotaWindow {
        remaining_percent: balance.as_ref().map(|b| b.reading.remaining_percent),
        resets_at: balance.and_then(|b| time(b.reading.resets_at_ms)),
        observation,
    }
}

pub fn antigravity_usage(
    account: Account,
    observations: &[AvailabilityObservation],
    now: u64,
) -> (ProviderUsage, bool) {
    let mut partial = false;
    let antigravity_quota_pools = Pool::ALL
        .into_iter()
        .map(|pool| {
            let [weekly, five_hour] = balances(observations, &account.account_reference, pool, now);
            partial |= weekly.is_none() || five_hour.is_none();
            AntigravityQuotaPool {
                id: pool.id().into(),
                label: pool.label().into(),
                weekly: project_window(weekly),
                five_hour: project_window(five_hour),
            }
        })
        .collect();
    (
        ProviderUsage {
            provider_id: account.provider,
            account_label: account.account_reference.clone(),
            account_ref: account.account_reference,
            scope: ProviderScope::ProviderAccount,
            windows: Vec::new(),
            preferred_window_id: None,
            availability_ref: None,
            antigravity_quota_pools,
            reset_credits: None,
            prepaid_credits: None,
            credit_preference: None,
        },
        partial,
    )
}
