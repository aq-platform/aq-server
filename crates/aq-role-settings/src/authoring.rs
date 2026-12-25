//! The playbook authoring limits: a Settings value (`authoring-limits`),
//! stored beside the other Settings values and read at every authoring run,
//! so a change applies to the next run without a restart. They are the bounds
//! of an authoring run that are the server's to choose; the bounds of a draft
//! and of a case are the engine's.
use serde::{Deserialize, Serialize};

/// The shortest [`AuthoringLimits::deadline_ms`] other than 0 (no limit):
/// the least internal work accepts (the start of
/// `aq_internal_work::DEADLINE_MS`).
pub const MIN_DEADLINE_MS: u64 = 1_000;
/// [`AuthoringLimits::case_transitions`] of a build: the engine's budget for
/// the cases of one playbook (`CASES_TRANSITION_BUDGET`).
pub const CASE_TRANSITIONS: usize = 40_000;
/// Description bytes already covered by the definition endpoint's base budget.
pub const BASE_DESCRIPTION_BYTES: u64 = 131_072;

fn default_inspection_artifact_bytes() -> u64 {
    4_194_304
}

fn default_inspection_description_bytes() -> u64 {
    262_144
}

fn default_owner_tests() -> u64 {
    100
}
fn default_owner_test_bytes() -> u64 {
    65_536
}
fn default_workspace_files() -> u64 {
    2_048
}
fn default_workspace_bytes() -> u64 {
    16_777_216
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthoringLimits {
    /// Owner tests allowed per source.
    #[serde(default = "default_owner_tests")]
    pub owner_tests: u64,
    /// Encoded bytes of one owner test, including its name and situation.
    #[serde(default = "default_owner_test_bytes")]
    pub owner_test_bytes: u64,
    /// How long an agent may work on one source, from submission; 0 is no
    /// limit. Without one, a run whose runner died is not ended for it: the
    /// deadline is also how a dead runner is noticed.
    pub deadline_ms: u64,
    /// How many turns the agent's harness may take; 0 is no limit.
    pub max_turns: u32,
    /// Largest `out/outcome.json` read back; 0 is no limit.
    pub outcome_bytes: u64,
    /// Most files the workspace an agent starts with may hold; 0 is no limit.
    #[serde(default = "default_workspace_files")]
    pub workspace_files: u64,
    /// Most bytes of those files, paths and contents together; 0 is no limit.
    #[serde(default = "default_workspace_bytes")]
    pub workspace_bytes: u64,
    /// Engine transitions all cases of one save may take together.
    pub case_transitions: usize,
    /// Cases of the previous artifact one save may leave out and still carry
    /// as regression cases; above it the save is refused.
    pub regression_cases: usize,
    /// Wall time the server's own check of a save may take. The check runs
    /// every sealed case again, so it grows with the case count.
    pub check_deadline_ms: u64,
    /// Finished runs kept per source; older ones are deleted. The active run
    /// and the one a rollback would bring back are always kept.
    pub keep_finished_runs: u64,
    /// How many times in a row authoring starts again by itself because the
    /// facts changed while the agent worked.
    pub facts_restarts: u32,
    /// Largest verified retained artifact decoded for detailed step inspection.
    #[serde(default = "default_inspection_artifact_bytes")]
    pub inspection_artifact_bytes: u64,
    /// Largest encoded source description returned by definition inspection.
    #[serde(default = "default_inspection_description_bytes")]
    pub inspection_description_bytes: u64,
}
impl Default for AuthoringLimits {
    fn default() -> Self {
        Self {
            owner_tests: default_owner_tests(),
            owner_test_bytes: default_owner_test_bytes(),
            deadline_ms: 1_800_000,
            max_turns: 200,
            outcome_bytes: 4_194_304,
            workspace_files: default_workspace_files(),
            workspace_bytes: default_workspace_bytes(),
            case_transitions: CASE_TRANSITIONS,
            regression_cases: 200,
            check_deadline_ms: 600_000,
            keep_finished_runs: 50,
            facts_restarts: 3,
            inspection_artifact_bytes: default_inspection_artifact_bytes(),
            inspection_description_bytes: default_inspection_description_bytes(),
        }
    }
}
impl AuthoringLimits {
    /// Every value in its range; the message names the first that is not.
    /// Any `workspace_files` and `workspace_bytes` will do. `deadline_ms`,
    /// `max_turns` and `outcome_bytes` have no largest value, and 0 is no
    /// limit.
    pub fn validate(&self) -> Result<(), String> {
        if (1..MIN_DEADLINE_MS).contains(&self.deadline_ms) {
            return Err(format!(
                "deadline_ms is {}; it must be 0 (no limit) or at least {MIN_DEADLINE_MS}",
                self.deadline_ms
            ));
        }
        let fields = [
            ("owner_tests", self.owner_tests, 1, 100_000),
            ("owner_test_bytes", self.owner_test_bytes, 1, 4_194_304),
            (
                "case_transitions",
                self.case_transitions as u64,
                1,
                100_000_000,
            ),
            ("regression_cases", self.regression_cases as u64, 1, 100_000),
            (
                "check_deadline_ms",
                self.check_deadline_ms,
                1_000,
                3_600_000,
            ),
            ("keep_finished_runs", self.keep_finished_runs, 1, 1_000_000),
            ("facts_restarts", self.facts_restarts.into(), 0, 100),
            (
                "inspection_artifact_bytes",
                self.inspection_artifact_bytes,
                1,
                16_777_216,
            ),
            (
                "inspection_description_bytes",
                self.inspection_description_bytes,
                1,
                4_194_304,
            ),
        ];
        for (name, value, least, most) in fields {
            if !(least..=most).contains(&value) {
                return Err(format!(
                    "{name} is {value}; it must be between {least} and {most}"
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid_and_each_range_is_checked() {
        assert_eq!(AuthoringLimits::default().validate(), Ok(()));
        // The agent's deadline, turns and outcome size have no largest
        // value, and 0 is no limit.
        for (deadline_ms, max_turns, outcome_bytes) in [
            (0, 0, 0),
            (7_200_000, 401, 4_194_305),
            (u64::MAX, u32::MAX, u64::MAX),
        ] {
            let limits = AuthoringLimits {
                deadline_ms,
                max_turns,
                outcome_bytes,
                ..Default::default()
            };
            assert_eq!(limits.validate(), Ok(()), "{limits:?}");
        }
        let short = AuthoringLimits {
            deadline_ms: 999,
            ..Default::default()
        };
        assert!(short.validate().unwrap_err().starts_with("deadline_ms is"));
        let none_kept = AuthoringLimits {
            keep_finished_runs: 0,
            ..Default::default()
        };
        assert!(none_kept.validate().is_err());
        let no_check = AuthoringLimits {
            check_deadline_ms: 0,
            ..Default::default()
        };
        assert!(no_check.validate().is_err());
        let no_restarts = AuthoringLimits {
            facts_restarts: 0,
            ..Default::default()
        };
        assert_eq!(no_restarts.validate(), Ok(()));
    }
}
