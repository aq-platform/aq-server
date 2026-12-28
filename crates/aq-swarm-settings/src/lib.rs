//! Shared, owner-managed provider/class admission ceilings.
pub mod admission;
pub mod http;
pub mod placement;
pub mod providers;
pub mod settings_backend;
mod store;
use serde::{Deserialize, Serialize};
pub use store::{levels, limits, lock, operation, read, save, set_limits, set_mode};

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndividualCellLimit {
    pub provider: String,
    pub intelligence_class: String,
    pub limit: Option<u32>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Limits {
    /// Independent supervisor capacity; absent or zero is unlimited.
    #[serde(default)]
    pub supervisor_capacity: Option<u32>,

    #[serde(default)]
    pub supervisor_provider_limits: Vec<ProviderLimit>,
    #[serde(default)]
    pub balancing: aq_selection::BalancingPolicy,
    /// How far back routing scores include result reviews. Zero disables the
    /// adjustment. Missing uses the default window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_review_window_ms: Option<u64>,
    #[serde(default)]
    pub provider_limits: Vec<ProviderLimit>,
    #[serde(default)]
    pub cell_limits: Vec<IndividualCellLimit>,
    /// Owner credit preferences, one per account. Absent from older settings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credit_preferences: Vec<CreditPreference>,
}
/// Keep one provider account preferred past its included usage limit while a
/// fresh positive prepaid credit balance is observed, until `ends_at_ms`.
/// Never buys credits, enables automatic reloads or redeems resets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreditPreference {
    pub provider: String,
    pub account_reference: String,
    pub ends_at_ms: u64,
}
/// Set (`ends_at_ms`) or remove (`null`) one account's credit preference.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreditPreferenceChange {
    pub provider: String,
    pub account_reference: String,
    pub ends_at_ms: Option<u64>,
}
impl Limits {
    pub fn result_review_window_ms(&self) -> u64 {
        self.result_review_window_ms
            .unwrap_or(30 * 24 * 60 * 60 * 1000)
    }

    /// The preference for exactly this provider account.
    pub fn credit_preference(&self, provider: &str, account_reference: &str) -> Option<u64> {
        self.credit_preferences
            .iter()
            .find(|p| p.provider == provider && p.account_reference == account_reference)
            .map(|p| p.ends_at_ms)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_provider: Option<ProviderLimit>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_capacity: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balancing: Option<aq_selection::BalancingPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_preference: Option<CreditPreferenceChange>,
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
        assert!(old.credit_preferences.is_empty());
        assert!(
            !serde_json::to_string(&old)
                .unwrap()
                .contains("credit_preferences")
        );
    }
    #[test]
    fn credit_preferences_are_account_scoped_replaced_and_removed() {
        let levels = [LevelCell {
            provider: "openai".into(),
            intelligence_class: "standard".into(),
            display_name: "Standard".into(),
        }];
        let change = |account: &str, ends: Option<u64>| CreditPreferenceChange {
            provider: "openai".into(),
            account_reference: account.into(),
            ends_at_ms: ends,
        };
        let mut limits = Limits::default();
        limits
            .set_credit_preference(change("Codex ChatGPT", Some(10)), &levels)
            .unwrap();
        limits
            .set_credit_preference(change("Codex ChatGPT", Some(20)), &levels)
            .unwrap();
        assert_eq!(
            limits.credit_preference("openai", "Codex ChatGPT"),
            Some(20)
        );
        assert_eq!(limits.credit_preference("openai", "other"), None);
        let mut unknown = change("Codex ChatGPT", Some(1));
        unknown.provider = "nobody".into();
        assert!(limits.set_credit_preference(unknown, &levels).is_err());
        assert!(
            limits
                .set_credit_preference(change("", Some(1)), &levels)
                .is_err()
        );
        assert!(
            limits
                .set_credit_preference(change("x", Some(0)), &levels)
                .is_err()
        );
        limits
            .set_credit_preference(change("Codex ChatGPT", None), &levels)
            .unwrap();
        assert!(limits.credit_preferences.is_empty());
        let request: LimitsRequest = serde_json::from_value(serde_json::json!({
            "operation_id": uuid::Uuid::from_u128(1), "expected_revision":"1",
            "provider":null,"cell":null,
            "credit_preference":{"provider":"openai","account_reference":"Codex ChatGPT","ends_at_ms":1}
        }))
        .unwrap();
        assert_eq!(request.credit_preference.unwrap().ends_at_ms, Some(1));
    }
}
