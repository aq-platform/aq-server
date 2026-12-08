//! Optional worker journal availability, scoped to one enrolled node and boot.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SlotAvailabilityReport {
    pub node_id: Uuid,
    pub boot_id: Uuid,
    pub observed_at_ms: u64,
    #[schemars(length(max = 1024))]
    pub unavailable: Vec<UnavailableSlot>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UnavailableSlot {
    #[schemars(range(min = 1, max = 1024))]
    pub slot: u32,
    #[schemars(length(min = 1, max = 64), regex(pattern = "^[a-z0-9_]+$"))]
    pub code: String,
    pub since_ms: u64,
}
impl SlotAvailabilityReport {
    pub fn validate(&self) -> bool {
        !self.node_id.is_nil()
            && !self.boot_id.is_nil()
            && self.unavailable.len() <= 1024
            && self.unavailable.iter().all(|s| {
                (1..=1024).contains(&s.slot)
                    && (1..=64).contains(&s.code.len())
                    && s.code
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                    && s.since_ms <= self.observed_at_ms
            })
    }
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SlotAvailabilityState {
    Fresh,
    Stale,
    SupersededBoot,
    Unreported,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SlotAvailabilityObservation {
    pub state: SlotAvailabilityState,
    /// Server receive age; independent of the worker's clock.
    pub age_ms: Option<u64>,
    pub report: Option<SlotAvailabilityReport>,
}
