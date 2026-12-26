//! Versioned execution policy for the stall ladder.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionPolicy {
    pub version: u32,
    // Every limit below is a field of the Setting `global.stall_limits`; where
    // a field says so, 0 switches it off.
    /// No progress for this long opens a suspected stall (rung 1). 0: lack of
    /// progress never opens one.
    pub evidence_window_ms: u64,
    /// Time a suspected stall is held before the first nudge. Also how old the
    /// newest observation may be before the session cannot be judged, so never 0.
    pub grace_ms: u64,
    /// Nudges per episode; never reset by progress. 0: none, notify at once.
    pub nudge_limit: u32,
    pub nudge_backoff_ms: u64,
    /// Deferred nudges per episode before escalating to notify. 0: no limit.
    pub max_deferrals: u32,
    /// Time after the notification before a typed stop. 0: never stopped.
    pub notify_grace_ms: u64,
    /// A stop not confirmed within this window quarantines. 0: it waits for
    /// the stop's proof.
    pub stop_confirm_ms: u64,
    /// Ladder replacements per lineage, 0 for no ceiling; B4 budgets still
    /// fence each one.
    pub replacement_ceiling: u32,
    /// An open tool call younger than this is a known long check. 0: one of
    /// any age is.
    pub long_check_ms: u64,
    /// No output or events for this long on a heartbeating worker requests a
    /// stop. The stopped attempt is replaced, or held once the lineage's
    /// replacement ceiling is spent.
    pub silence_bound_ms: u64,
    /// Escalation destination recorded on notify and quarantine.
    pub escalation: String,
}

const MINUTE: u64 = 60_000;
pub const DEFAULT_SILENCE_BOUND_SECS: u64 = 60 * 60;
pub const DEFAULT_REPLACEMENT_CEILING: u32 = 1;
/// The most nudges an episode may be set to; their backoff doubles each time.
pub const MAX_NUDGES: u32 = 8;

impl ExecutionPolicy {
    pub fn v1() -> Self {
        Self {
            version: 1,
            evidence_window_ms: 15 * MINUTE,
            grace_ms: 5 * MINUTE,
            nudge_limit: 2,
            nudge_backoff_ms: 5 * MINUTE,
            max_deferrals: 3,
            notify_grace_ms: 10 * MINUTE,
            stop_confirm_ms: 5 * MINUTE,
            replacement_ceiling: DEFAULT_REPLACEMENT_CEILING,
            long_check_ms: 60 * MINUTE,
            silence_bound_ms: DEFAULT_SILENCE_BOUND_SECS * 1000,
            escalation: "owner".into(),
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version == 0 || self.grace_ms == 0 || self.silence_bound_ms == 0 {
            return Err("stall_policy_invalid_window");
        }
        if self.nudge_limit > MAX_NUDGES {
            return Err("stall_policy_invalid_nudges");
        }
        if self.escalation.trim().is_empty() || self.escalation.len() > 64 {
            return Err("stall_policy_invalid_escalation");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn v1_is_valid_and_bounds_are_enforced() {
        assert_eq!(ExecutionPolicy::v1().validate(), Ok(()));
        let mut p = ExecutionPolicy::v1();
        p.nudge_limit = MAX_NUDGES + 1;
        assert!(p.validate().is_err());
        let mut p = ExecutionPolicy::v1();
        p.grace_ms = 0;
        assert!(p.validate().is_err());
        let mut p = ExecutionPolicy::v1();
        p.silence_bound_ms = 0;
        assert!(p.validate().is_err());
        // The limits with an off value accept it.
        let mut p = ExecutionPolicy::v1();
        (p.evidence_window_ms, p.nudge_backoff_ms, p.notify_grace_ms) = (0, 0, 0);
        (p.stop_confirm_ms, p.long_check_ms) = (0, 0);
        (p.nudge_limit, p.max_deferrals, p.replacement_ceiling) = (0, 0, 0);
        assert_eq!(p.validate(), Ok(()));
    }
}
