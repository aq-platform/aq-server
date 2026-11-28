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
        }
    }
}
impl BalancingPolicy {
    pub fn valid(&self) -> bool {
        self.availability_weight <= 100
            && self.usage_weight <= 100
            && self.availability_weight + self.usage_weight > 0
            && self.hard_ceiling_percent <= 100
            && self.stale_after_ms > 0
            && self.required_harnesses.len() <= 16
            && self.required_providers.len() <= 16
    }
}
