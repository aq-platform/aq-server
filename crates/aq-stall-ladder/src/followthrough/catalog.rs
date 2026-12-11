//! The recovery paths for each stalled stage, in order of preference. Each
//! names the AQ command a supervisor runs, the mechanism that command relies
//! on, and the fact a transition must carry for the path to apply. A path
//! whose mechanism is the one that stalled, or one that already failed for
//! the finding, is never taken again: recovery moves to an alternate path.
use super::Stage;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Path {
    /// The AQ command, as `aq commands` names it.
    pub command: &'static str,
    /// What the command relies on to move the transition on.
    pub mechanism: &'static str,
    /// A fact the transition must report for this path to apply.
    pub requires: Option<&'static str>,
    /// What the path does, for the finding's next action.
    pub does: &'static str,
}

const fn path(
    command: &'static str,
    mechanism: &'static str,
    requires: Option<&'static str>,
    does: &'static str,
) -> Path {
    Path {
        command,
        mechanism,
        requires,
        does,
    }
}

/// The retained result's exact head is already in main's ancestry.
pub const HEAD_IN_MAIN: &str = "head_in_main";
/// Protected main already carries a Git-granted result.
pub const GRANTED_HEAD_IN_MAIN: &str = "granted_head_in_main";
/// Exact delivery can release a live charge needed for another offer.
pub const ADMISSION_CAPACITY: &str = "admission_capacity";
pub const ANCESTRY_MECHANISM: &str = "main_ancestry";
/// A retained patch and its source provenance exist for a fresh integration.
pub const RETAINED_PATCH: &str = "retained_patch";
/// The exact retained commit reached protected main through another pull
/// request's branch, and that integration verified for a review (task
/// 27bbf312). The ancestry operation is not tried again for it.
pub const INTEGRATED_ELSEWHERE: &str = "integrated_elsewhere";
pub const REVIEWED_INTEGRATION_MECHANISM: &str = "reviewed_integration";

pub(super) const REVIEWED_INTEGRATION: Path = path(
    "result.delivery.correction.accept",
    REVIEWED_INTEGRATION_MECHANISM,
    Some(INTEGRATED_ELSEWHERE),
    "review the integration through another pull request: read result.delivery.correction.show, judge each pinned criterion and each listed later edit, then accept it with that evidence and passing CI on synced main",
);

pub(super) const ANCESTRY: Path = path(
    "result.delivery.ancestry",
    ANCESTRY_MECHANISM,
    Some(HEAD_IN_MAIN),
    "record delivery from main's ancestry after CI on the synced main commit",
);
const FRESH: Path = path(
    "task.retry",
    "local_integration",
    Some(RETAINED_PATCH),
    "retry with fresh=true: one integration attempt of the retained patch on current main",
);

const ATTEMPT: [Path; 5] = [
    REVIEWED_INTEGRATION,
    path(
        "playbook.event.retry",
        "delivery_event",
        None,
        "re-send aq.work.result_ready for the stopped attempt's result",
    ),
    path(
        "playbook.driver.recover",
        "playbook_driver",
        None,
        "recover the delivery playbook driver so it decides the waiting result",
    ),
    ANCESTRY,
    FRESH,
];
/// A Git-granted result's exact publication was definitively refused.
pub const TERMINAL_PUBLICATION_REFUSAL: &str = "terminal_publication_refusal";

const PUBLICATION: [Path; 6] = [
    REVIEWED_INTEGRATION,
    path(
        "result.publication.reconcile",
        "forge_observation",
        None,
        "reconcile the publication against the forge branch",
    ),
    path(
        "result.publication.redispatch",
        "forge_push",
        None,
        "push the same commit once more under the recorded lease",
    ),
    ANCESTRY,
    FRESH,
    path(
        "task.retry",
        "replacement",
        Some(TERMINAL_PUBLICATION_REFUSAL),
        "reconcile the terminal publication refusal and release the stopped attempt for replacement",
    ),
];
const CI: [Path; 2] = [
    path(
        "playbook.event.retry",
        "ci_checks",
        None,
        "re-request the result's checks",
    ),
    path(
        "result.integration.check",
        "local_ci",
        Some(RETAINED_PATCH),
        "run applicable CI on the exact retained head and record it",
    ),
];
const DEPLOYMENT: [Path; 1] = [path(
    "server.deploy",
    "server_deploy",
    None,
    "deploy the merged commit of main",
)];

pub fn paths(stage: Stage) -> &'static [Path] {
    match stage {
        Stage::Attempt => &ATTEMPT,
        Stage::Publication => &PUBLICATION,
        // A queued merge belongs to delivery/CI. Once its own deadline expires,
        // inspect that operation; publication reconciliation cannot recover it.
        Stage::Merge => &[],
        Stage::Ci => &CI,
        Stage::Deployment => &DEPLOYMENT,
    }
}
