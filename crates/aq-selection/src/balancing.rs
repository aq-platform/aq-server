//! Injected measurements keep ranking deterministic and free of I/O and clocks.
use crate::BalancingPolicy;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BalancingSnapshot {
    pub policy: BalancingPolicy,
    pub providers: Vec<ProviderMeasurement>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub result_quality: Vec<ResultQuality>,
}

/// Reviewed success claims for one exact composition on the selected level.
#[derive(JsonSchema, Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultQuality {
    pub provider: String,
    pub harness: String,
    pub model: String,
    pub native_reasoning: String,
    pub reviewed: u64,
    pub partial: u64,
}
impl ResultQuality {
    pub(crate) fn matches(&self, choice: &crate::ConcreteChoice) -> bool {
        self.provider == choice.provider
            && self.harness == choice.harness
            && self.model == choice.model
            && self.native_reasoning == choice.native_reasoning
    }

    pub(crate) fn partial_rate(&self) -> f64 {
        self.partial.min(self.reviewed) as f64 / self.reviewed.max(1) as f64
    }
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
    /// The account's prepaid credit status, read with its included windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepaid_credits: Option<PrepaidCreditMeasurement>,
    /// End of the owner's credit preference for exactly this account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_preference_ends_at_ms: Option<u64>,
}
/// Prepaid credit status of one account, as the provider reported it. Read
/// only: selection never buys credits, enables reloads or redeems resets.
#[derive(JsonSchema, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepaidCreditMeasurement {
    pub has_credits: bool,
    pub unlimited: bool,
    /// Reported balance; `None` when the provider did not state one.
    pub balance: Option<f64>,
    pub observed_at_ms: u64,
}
/// Whether an owner's credit preference applies to one account now.
#[derive(JsonSchema, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditPreferenceState {
    /// Fresh positive balance before the policy end: kept preferred past the
    /// included limit.
    Active,
    PolicyExpired,
    BalanceMissing,
    BalanceStale,
    BalanceExhausted,
}
impl CreditPreferenceState {
    /// Pure evaluation shared by selection and the owner's usage read.
    pub fn evaluate(
        ends_at_ms: u64,
        credits: Option<&PrepaidCreditMeasurement>,
        stale_after_ms: u64,
        now: u64,
    ) -> Self {
        if now >= ends_at_ms {
            return Self::PolicyExpired;
        }
        let Some(credits) = credits else {
            return Self::BalanceMissing;
        };
        if credits.observed_at_ms > now || now - credits.observed_at_ms >= stale_after_ms {
            return Self::BalanceStale;
        }
        if credits.unlimited {
            return Self::Active;
        }
        match credits.balance {
            Some(b) if credits.has_credits && b.is_finite() && b > 0.0 => Self::Active,
            None if credits.has_credits => Self::BalanceMissing,
            _ => Self::BalanceExhausted,
        }
    }
}
#[derive(JsonSchema, Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreditPreferenceTrace {
    pub ends_at_ms: u64,
    pub state: CreditPreferenceState,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_quality: Option<ResultQuality>,
    /// Present only for an account with an owner credit preference. `Active`
    /// lifts the hard ceiling and ranks the account ahead of the others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_preference: Option<CreditPreferenceTrace>,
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
        let credit_preference =
            self.credit_preference_ends_at_ms
                .map(|ends_at_ms| CreditPreferenceTrace {
                    ends_at_ms,
                    state: CreditPreferenceState::evaluate(
                        ends_at_ms,
                        self.prepaid_credits.as_ref(),
                        policy.stale_after_ms,
                        now,
                    ),
                });
        let preferred = credit_preference
            .as_ref()
            .is_some_and(|c| c.state == CreditPreferenceState::Active);
        ScoreTrace {
            measurement: self.clone(),
            provider_headroom,
            cell_headroom,
            usage_fresh: usage.is_some(),
            remaining_percent_per_hour: usage.map(|u| {
                (100.0 - u.used_percent) * 3_600_000.0 / (u.resets_at_ms - now).max(60_000) as f64
            }),
            over_hard_ceiling: !preferred
                && usage.is_some_and(|u| u.used_percent >= f64::from(policy.hard_ceiling_percent)),
            availability_weight: policy.availability_weight,
            usage_weight: policy.usage_weight,
            hard_ceiling_percent: policy.hard_ceiling_percent,
            stale_after_ms: policy.stale_after_ms,
            score: 0.0,
            result_quality: None,
            credit_preference,
        }
    }
}
impl ScoreTrace {
    /// The owner's credit preference applies to this account now.
    pub fn credit_preferred(&self) -> bool {
        self.credit_preference
            .as_ref()
            .is_some_and(|c| c.state == CreditPreferenceState::Active)
    }
}
