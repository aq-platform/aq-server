//! Injected measurements keep ranking deterministic and free of I/O and clocks.
use crate::BalancingPolicy;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BalancingSnapshot {
    pub policy: BalancingPolicy,
    pub providers: Vec<ProviderMeasurement>,
}
#[derive(JsonSchema, Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderMeasurement {
    pub provider: String,
    pub account_reference: String,
    pub provider_limit: Option<u32>,
    pub provider_running: u32,
    pub cell_limit: Option<u32>,
    pub cell_running: u32,
    pub usage: Option<UsageMeasurement>,
}
#[derive(JsonSchema, Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageMeasurement {
    pub window_id: String,
    pub used_percent: f64,
    pub observed_at_ms: u64,
    pub resets_at_ms: u64,
}
#[derive(JsonSchema, Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoreTrace {
    pub measurement: ProviderMeasurement,
    pub provider_headroom: Option<u32>,
    pub cell_headroom: Option<u32>,
    pub usage_fresh: bool,
    pub remaining_percent_per_hour: Option<f64>,
    pub over_hard_ceiling: bool,
    pub availability_weight: u32,
    pub usage_weight: u32,
    pub hard_ceiling_percent: u32,
    pub stale_after_ms: u64,
    pub score: f64,
}
impl ProviderMeasurement {
    pub(crate) fn trace(&self, policy: &BalancingPolicy, now: u64) -> ScoreTrace {
        let provider_headroom = self
            .provider_limit
            .map(|n| n.saturating_sub(self.provider_running));
        let cell_headroom = self.cell_limit.map(|n| n.saturating_sub(self.cell_running));
        let usage = self.usage.as_ref().filter(|u| {
            u.used_percent.is_finite()
                && (0.0..=100.0).contains(&u.used_percent)
                && u.observed_at_ms <= now
                && now - u.observed_at_ms < policy.stale_after_ms
                && u.resets_at_ms > now
        });
        ScoreTrace {
            measurement: self.clone(),
            provider_headroom,
            cell_headroom,
            usage_fresh: usage.is_some(),
            remaining_percent_per_hour: usage.map(|u| {
                (100.0 - u.used_percent) * 3_600_000.0 / (u.resets_at_ms - now).max(60_000) as f64
            }),
            over_hard_ceiling: usage
                .is_some_and(|u| u.used_percent >= f64::from(policy.hard_ceiling_percent)),
            availability_weight: policy.availability_weight,
            usage_weight: policy.usage_weight,
            hard_ceiling_percent: policy.hard_ceiling_percent,
            stale_after_ms: policy.stale_after_ms,
            score: 0.0,
        }
    }
}
