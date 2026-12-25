//! The playbook authoring limits: a Settings value (`authoring-limits`),
//! stored beside the other Settings values and read at every authoring run,
//! so a change applies to the next run without a restart. They are the bounds
//! of an authoring run that are the server's to choose; the bounds of a draft
//! and of a case are the engine's.
use serde::{Deserialize, Serialize};

/// Allowed [`AuthoringLimits::deadline_ms`]: what internal work accepts as the
/// deadline of agent work (`aq_internal_work::AGENT_DEADLINE_MS`).
pub const DEADLINE_MS: std::ops::RangeInclusive<u64> = 1_000..=1_800_000;
/// Allowed [`AuthoringLimits::max_turns`] (`aq_internal_work::AGENT_MAX_TURNS`).
pub const MAX_TURNS: std::ops::RangeInclusive<u32> = 1..=400;
/// Allowed [`AuthoringLimits::outcome_bytes`]
/// (`aq_internal_work::AGENT_MAX_OUTPUT_BYTES`).
pub const OUTCOME_BYTES: std::ops::RangeInclusive<u64> = 1..=4_194_304;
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
    /// How long an agent may work on one source, from submission.
    pub deadline_ms: u64,
    /// How many turns the agent's harness may take.
    pub max_turns: u32,
    /// Largest `out/outcome.json` read back.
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
    /// Any `workspace_files` and `workspace_bytes` will do.
    pub fn validate(&self) -> Result<(), String> {
        let fields = [
            ("owner_tests", self.owner_tests, 1, 100_000),
            ("owner_test_bytes", self.owner_test_bytes, 1, 4_194_304),
            (
                "deadline_ms",
                self.deadline_ms,
                *DEADLINE_MS.start(),
                *DEADLINE_MS.end(),
            ),
            (
                "max_turns",
                self.max_turns.into(),
                (*MAX_TURNS.start()).into(),
                (*MAX_TURNS.end()).into(),
            ),
            (
                "outcome_bytes",
                self.outcome_bytes,
                *OUTCOME_BYTES.start(),
                *OUTCOME_BYTES.end(),
            ),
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
        let long = AuthoringLimits {
            deadline_ms: 1_800_001,
            ..Default::default()
        };
        assert!(long.validate().unwrap_err().starts_with("deadline_ms is"));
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
