use serde::{Deserialize, Serialize};

/// Routing playbook policy. Missing policy uses the installation's Settings.
/// Legacy preference lists never imply a requirement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BalancingPolicy {
    pub availability_weight: u32,
    pub usage_weight: u32,
    pub hard_ceiling_percent: u32,
    pub stale_after_ms: u64,
    pub required_harnesses: Vec<String>,
    pub required_providers: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::qualification::present"
    )]
    pub qualification: Option<crate::Qualification>,
}
impl Default for BalancingPolicy {
    fn default() -> Self {
        Self {
            availability_weight: 1,
            usage_weight: 1,
            hard_ceiling_percent: 95,
            stale_after_ms: 300_000,
            required_harnesses: vec![],
            required_providers: vec![],
            qualification: None,
        }
    }
}
impl BalancingPolicy {
    pub fn allows_composition(&self, harness: &str, provider: &str) -> bool {
        (self.required_harnesses.is_empty() || self.required_harnesses.iter().any(|h| h == harness))
            && (self.required_providers.is_empty()
                || self.required_providers.iter().any(|p| p == provider))
    }

    /// A qualification alone must not reset Swarm's scoring settings.
    /// A route can supply a distinct set of scoring parameters as a group.
    pub fn uses_default_scoring(&self) -> bool {
        let default = Self::default();
        self.availability_weight == default.availability_weight
            && self.usage_weight == default.usage_weight
            && self.hard_ceiling_percent == default.hard_ceiling_percent
            && self.stale_after_ms == default.stale_after_ms
    }

    pub fn valid(&self) -> bool {
        self.availability_weight <= 100
            && self.usage_weight <= 100
            && self.availability_weight + self.usage_weight > 0
            && self.hard_ceiling_percent <= 100
            && self.stale_after_ms > 0
            && self.required_harnesses.len() <= 16
            && self.required_providers.len() <= 16
            && self
                .qualification
                .as_ref()
                .is_none_or(crate::Qualification::valid)
    }
}
