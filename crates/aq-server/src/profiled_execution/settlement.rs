//! Actual finite settlement owners and data-only eligibility evaluation.
//! No router, scheduler or public capability is enabled by module registration.
//! Schema39 and positive owner qualification remain explicit rollout gates.
pub(crate) mod actor;
pub(crate) mod applicability;
pub mod effects;
pub mod eligibility;

mod automatic;
pub(crate) use automatic::blocked_unchanged::retry_export;
pub(crate) use automatic::rebase::retained_context;
mod completion;
use aq_profiled_state::default_policy;
mod facts;
pub(crate) use facts::retained_bundle_head;
mod owner;
pub mod publication;
mod reopen;
pub(crate) use automatic::checkpoint::complete as complete_checkpoint;
pub(crate) use automatic::deliverable::source_locked as checkpoint_source;
pub(crate) use automatic::independent;
pub(crate) use automatic::require_squash_eligible;
pub use automatic::settle_after_record;
pub use automatic::{
    AutoDisposition, AutoSettlement, ReplacementFacts, record_replacement_facts,
    reworked_without_facts,
};
pub use automatic::{complete_by_playbook, recover_held_for_retry, return_by_playbook};
pub(crate) use automatic::{
    complete_reviewed_revision, complete_workspace_target, delivered_without_facts,
    observe_reviewed_overlap_task, record_delivered_facts, reviewed_overlap_owner_gates,
    reviewed_revision_owner_gates, settle_workspace_checkpoint_locked,
};
pub(crate) use automatic::{recover_held_for_retry_exact, refresh_stopped_facts_locked};
pub use facts::record_facts;
pub(super) use facts::record_facts_locked;
pub(crate) use reopen::recover_unretained_completion;

/// The review requirement an offer must name for this validation policy body:
/// D3's default completion policy is settled by the policy actor, every other
/// policy by the human owner. Naming the policy actor removes the human review
/// fallback for default-policy tasks: a held or reworked result has no human
/// approval path (AQ review; a later follow-up, no code change now).
pub(crate) fn review_requirement(policy_body: &str) -> aq_admission::outcome::ReviewRequirement {
    if default_policy::parse(policy_body).is_some() {
        aq_admission::outcome::ReviewRequirement::PolicyActor
    } else {
        aq_admission::outcome::ReviewRequirement::HumanOwner
    }
}
pub use completion::{CompletionReceipt, CompletionStatus};
/// A retained-evidence reference over canonical JSON, as settlement records them.
pub(crate) use owner::reference as evidence_reference;
pub use owner::{EvaluateRequest, EvaluationDisposition, EvaluationReceipt, Service};

#[cfg(test)]
#[test]
fn default_policy_offers_name_the_policy_actor() {
    use aq_admission::outcome::ReviewRequirement::{HumanOwner, PolicyActor};
    let policy =
        r#"{"schema_version":1,"kind":"aq.default-completion.v1","delivery":"not_required"}"#;
    assert_eq!(review_requirement(policy), PolicyActor);
    let other = r#"{"schema_version":1,"kind":"source_change_reviewed_human_owner_no_checks_v1"}"#;
    assert_eq!(review_requirement(other), HumanOwner);
}

#[cfg(any(feature = "project_environments", feature = "supervisor_full_access"))]
pub(crate) use automatic::publication_retry::terminal_refusal;
