//! The bounds of an authoring run that are the server's to choose. They are
//! the Settings value `authoring-limits` (`aq_role_settings::authoring`), read
//! when a run starts or is checked, so a change needs no restart. The bounds
//! of a draft and of a case are the engine's.

pub use aq_role_settings::authoring::AuthoringLimits as Config;

/// How often the server looks for finished or stranded runs.
pub const POLL_MS: u64 = 2_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_and_ranges_are_what_the_engine_and_internal_work_accept() {
        use aq_role_settings::authoring as limits;
        let config = Config::default();
        assert_eq!(config.validate(), Ok(()));
        assert_eq!(
            config.case_transitions,
            aq_playbooks_simulation::cases::CASES_TRANSITION_BUDGET
        );
        assert_eq!(limits::DEADLINE_MS, aq_internal_work::AGENT_DEADLINE_MS);
        assert_eq!(limits::MAX_TURNS, aq_internal_work::AGENT_MAX_TURNS);
        assert_eq!(
            limits::OUTCOME_BYTES,
            aq_internal_work::AGENT_MAX_OUTPUT_BYTES
        );
    }
}
