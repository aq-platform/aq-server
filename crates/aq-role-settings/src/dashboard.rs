//! Dashboard read limits in `settings.profiles.limits.show` / `.set`, under
//! `limits.dashboard`. Older stored limits use the defaults.
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DashboardLimits {
    /// How long the Overview waits for one of its sources before it shows
    /// that source as unknown, in milliseconds (default 2500, 0 for no limit).
    pub overview_source_budget_ms: u32,
}

impl Default for DashboardLimits {
    fn default() -> Self {
        Self {
            overview_source_budget_ms: 2500,
        }
    }
}

impl DashboardLimits {
    /// The budget of one Overview source; `None` when it is off.
    pub fn overview_source_budget(&self) -> Option<Duration> {
        (self.overview_source_budget_ms > 0)
            .then(|| Duration::from_millis(self.overview_source_budget_ms.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_stored_limits_get_the_default_and_zero_is_off() {
        let mut old = serde_json::to_value(crate::StoreLimits::default()).unwrap();
        old.as_object_mut().unwrap().remove("dashboard");
        let mut limits = serde_json::from_value::<crate::StoreLimits>(old)
            .unwrap()
            .dashboard;
        assert_eq!(
            limits.overview_source_budget(),
            Some(Duration::from_millis(2500))
        );
        limits.overview_source_budget_ms = 0;
        assert_eq!(limits.overview_source_budget(), None);
    }
}
