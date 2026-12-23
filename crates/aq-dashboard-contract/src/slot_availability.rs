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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 2048))]
    pub recovery_incidents: Vec<RecoveryIncident>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RecoveryIncident {
    #[schemars(range(min = 1, max = 1024))]
    pub slot: u32,
    pub attempt_id: Option<Uuid>,
    pub archive_id: Option<Uuid>,
    #[schemars(length(min = 1, max = 64), regex(pattern = "^[a-z0-9_]+$"))]
    pub code: String,
    #[schemars(length(max = 512))]
    pub cause: String,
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
            && self.recovery_incidents.len() <= 2048
            && self.recovery_incidents.iter().all(|s| {
                (1..=1024).contains(&s.slot)
                    && valid_code(&s.code)
                    && s.cause.chars().count() <= 512
                    && !s.cause.chars().any(char::is_control)
                    && s.attempt_id.is_none_or(|id| !id.is_nil())
                    && s.archive_id.is_none_or(|id| !id.is_nil())
            })
            && self.unavailable.iter().all(|s| {
                (1..=1024).contains(&s.slot)
                    && valid_code(&s.code)
                    && s.since_ms <= self.observed_at_ms
            })
    }
}
fn valid_code(code: &str) -> bool {
    (1..=64).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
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
