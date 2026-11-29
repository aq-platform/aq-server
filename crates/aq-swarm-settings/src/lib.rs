//! Shared, owner-managed provider/class admission ceilings.
pub mod admission;
pub mod http;
pub mod placement;
pub mod providers;
mod store;
use serde::{Deserialize, Serialize};
pub use store::{levels, lock, operation, read, save, set_limits, set_mode};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    NotFound(String),
    #[error("database")]
    Database(#[from] sqlx::Error),
    #[error("invalid stored swarm settings")]
    Internal,
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Normal,
    Reduced,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellLimit {
    pub provider: String,
    pub intelligence_class: String,
    pub limit: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderLimit {
    pub provider: String,
    pub limit: Option<u32>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndividualCellLimit {
    pub provider: String,
    pub intelligence_class: String,
    pub limit: Option<u32>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Limits {
    /// Independent supervisor capacity; absent or zero is unlimited.
    #[cfg(feature = "long_running_supervisors")]
    #[serde(default)]
    pub supervisor_capacity: Option<u32>,
    #[cfg(feature = "long_running_supervisors")]
    #[serde(default)]
    pub supervisor_provider_limits: Vec<ProviderLimit>,
    #[serde(default)]
    pub balancing: aq_selection::BalancingPolicy,
    #[serde(default)]
    pub provider_limits: Vec<ProviderLimit>,
    #[serde(default)]
    pub cell_limits: Vec<IndividualCellLimit>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsRequest {
    #[cfg(feature = "long_running_supervisors")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_provider: Option<ProviderLimit>,
    #[cfg(feature = "long_running_supervisors")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_capacity: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balancing: Option<aq_selection::BalancingPolicy>,
    pub operation_id: uuid::Uuid,
    pub expected_revision: String,
    pub provider: Option<ProviderLimit>,
    pub cell: Option<IndividualCellLimit>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(flatten, default)]
    pub limits: Limits,
    pub revision: String,
    pub active_mode: Mode,
    pub normal: Option<Vec<CellLimit>>,
    pub reduced: Option<Vec<CellLimit>>,
}
/// One provider of one level document: the unit a limit is set for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LevelCell {
    pub provider: String,
    pub intelligence_class: String,
    pub display_name: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveRequest {
    pub operation_id: uuid::Uuid,
    pub expected_revision: String,
    pub normal: Vec<CellLimit>,
    pub reduced: Option<Vec<CellLimit>>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModeRequest {
    pub operation_id: uuid::Uuid,
    pub expected_revision: String,
    pub active_mode: Mode,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cell {
    #[serde(flatten)]
    pub level: LevelCell,
    pub normal_limit: Option<u32>,
    pub reduced_limit: Option<u32>,
    pub effective_limit: Option<u32>,
    pub running: Option<u64>,
    pub waiting: Option<u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(flatten)]
    pub settings: Settings,
    pub cells: Vec<Cell>,
    pub unclassified: Vec<Unclassified>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Unclassified {
    pub provider: String,
    pub running: u64,
    pub waiting: u64,
}
pub fn effective_limit(settings: &Settings, provider: &str, class: &str) -> Option<u32> {
    if let Some(cell) = settings
        .limits
        .cell_limits
        .iter()
        .find(|c| c.provider == provider && c.intelligence_class == class)
    {
        return cell.limit;
    }
    let matrix = match settings.active_mode {
        Mode::Normal => &settings.normal,
        Mode::Reduced => &settings.reduced,
    };
    cell_limit(matrix.as_deref(), provider, class)
}
fn cell_limit(matrix: Option<&[CellLimit]>, provider: &str, class: &str) -> Option<u32> {
    matrix?
        .iter()
        .find(|c| c.provider == provider && c.intelligence_class == class)
        .map(|c| c.limit)
}
fn invalid(message: &str) -> Error {
    Error::Invalid(message.into())
}
fn conflict(message: &str) -> Error {
    Error::Conflict(message.into())
}

/// A matrix names exactly the cells of the levels as they are now, so one
/// read before a level changed is refused without a separate revision fence.
fn validate(matrix: &[CellLimit], levels: &[LevelCell]) -> Result<()> {
    use std::collections::BTreeSet;
    let expected: BTreeSet<_> = levels
        .iter()
        .map(|c| (&c.provider, &c.intelligence_class))
        .collect();
    let actual: BTreeSet<_> = matrix
        .iter()
        .map(|c| (&c.provider, &c.intelligence_class))
        .collect();
    let valid_size = matrix.len() <= 4096 && actual.len() == matrix.len();
    if !valid_size || actual != expected {
        return Err(invalid(
            "Save one limit for every supported provider and intelligence class",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod balancing_tests {
    use super::*;
    #[test]
    fn existing_settings_load_balancing_defaults_and_limits_requests_accept_policy() {
        let old: Limits = serde_json::from_str("{}").unwrap();
        assert_eq!(old.balancing, aq_selection::BalancingPolicy::default());
        let request: LimitsRequest = serde_json::from_value(serde_json::json!({
            "operation_id": uuid::Uuid::from_u128(1), "expected_revision":"1",
            "provider":null,"cell":null,"balancing":{"usage_weight":4,"stale_after_ms":60000}
        }))
        .unwrap();
        let policy = request.balancing.unwrap();
        assert!(policy.valid());
        assert_eq!(policy.usage_weight, 4);
        assert_eq!(policy.stale_after_ms, 60000);
        assert_eq!(policy.hard_ceiling_percent, 95);
    }
}
