//! A retained result integrated through another pull request's branch (task
//! 27bbf312). A supervisor can carry the exact retained commit into protected
//! main on a branch other than the task's own `aq/<task>`: a verification
//! branch (aq-server PR 438, head 449148a1 of task c7a1e3f0) or another
//! task's branch (PR 441, head 3442c910 of task 81dec455). AQ then finds no
//! merged pull request of the task branch, and an ancestry delivery refuses
//! any later edit of a file the result changed.
//!
//! [`observe`] only reads. It finds the candidate integrations from the
//! retained commit itself: the merged pull requests into the onboarded,
//! protected base whose commits the forge associates with the exact retained
//! head. It keeps a candidate only when central aq-git, under the result's
//! repository binding, proves that the merge is on synced main, that the merge
//! holds the pull request's head and that the head holds the retained commit;
//! a pull request with a coincidentally similar patch is not one. Exactly one
//! candidate must remain. The original patch (source base to retained head) is
//! then judged against every later edit (retained head to synced main), so the
//! other content a multi-task pull request carried, and anything merged since,
//! is judged for this task alone: a revert is refused, and each ambiguous
//! later edit is named for a specific review. Passing CI is required on the
//! pull request and on synced main.
//!
//! Recording and settling are not here: the reviewed correction route
//! ([`crate::reviewed_revision`]) records the review's receipt and the
//! existing completion owner settles it.
use crate::{
    ChecksState, CommitPullRequest, DeliveryError, PullRequestState, Result,
    commands::{Delivery, DeliveryTarget, object_id},
    delivered_ancestry::{LaterEdits, later_edits},
    diff_patch::{Patch, PatchError},
    external_merge::Lineage,
    retained_publication::Identity,
};
use serde_json::{Value, json};

/// The `route` of an integration through another pull request's branch.
pub const ROUTE: &str = "alternate_branch";

/// No merged pull request of any branch carries the retained commit.
pub const NOT_INTEGRATED: &str = "no scoped pull request merged into the protected branch, and no other merged pull request carries the retained commit";
/// The forge associates a pull request whose head does not contain the
/// exact retained commit (for example the same patch, committed again).
pub const NOT_CONTAINED: &str =
    "the integrating pull request does not contain the exact retained commit";
/// The only integrating pull request comes from another repository.
pub const OTHER_REPOSITORY: &str = "the integrating pull request comes from another repository";
/// More than one merged pull request carries the retained commit.
pub const AMBIGUOUS: &str =
    "ambiguous integration: more than one merged pull request carries the retained commit";
/// The merge is not on synced main yet.
pub const NOT_IN_MAIN: &str = "the integrating merge is absent from synced main";
/// The merge commit does not hold the pull request head (a squash or rebase).
pub const UNPROVEN: &str = "the integrating merge does not contain its pull request head";
/// The base branch is not protected.
pub const NOT_PROTECTED: &str = "the integration base is not a protected branch";
/// A later edit put a changed path back to its pre-change state.
pub const REVERTED: &str = "a later edit reverts the retained change";
/// The patches are not exact evidence.
pub const UNREADABLE: &str = "exact patch evidence is unavailable";
/// The retained result changed nothing.
pub const EMPTY: &str = "the retained change is empty";
/// The forge answered differently on its second read.
pub const CHANGED: &str = "the integrating pull request changed during verification";
/// The protected branch moved past the synced main.
pub const MAIN_MOVED: &str = "the protected branch head changed";
/// CI did not pass on the pull request head or synced main.
pub const CI_REQUIRED: &str =
    "passing CI is required on the integrating pull request and synced main";
/// The repository binding is not the retained result's.
pub const WRONG_REPOSITORY: &str = "the repository binding differs from the retained result's";

/// A verified integration through another pull request.
#[derive(Debug)]
pub struct Integration {
    /// Source base to retained head: what the task delivered.
    pub original: Patch,
    /// Retained head to synced main: every later edit, including other
    /// content of the integrating pull request.
    pub later: Patch,
    /// Later edits a reviewer must judge against the original criteria.
    pub review: Vec<(String, &'static str)>,
    pub evidence: Value,
}

fn invalid(reason: &'static str) -> DeliveryError {
    DeliveryError::InvalidInput(reason)
}
fn oid(sha: &str) -> bool {
    sha.len() == 40 && object_id(sha) && sha.bytes().any(|b| b != b'0')
}
fn patch_error(error: PatchError) -> DeliveryError {
    match error {
        PatchError::Unavailable => DeliveryError::Transport,
        _ => invalid(UNREADABLE),
    }
}

/// What disqualified the listed pull requests, most specific first.
#[derive(Default)]
struct Rejected {
    not_contained: bool,
    other_repository: bool,
    not_in_main: bool,
    unproven: bool,
}
impl Rejected {
    fn reason(&self) -> &'static str {
        if self.not_contained {
            NOT_CONTAINED
        } else if self.other_repository {
            OTHER_REPOSITORY
        } else if self.not_in_main {
            NOT_IN_MAIN
        } else if self.unproven {
            UNPROVEN
        } else {
            NOT_INTEGRATED
        }
    }
}

/// The one merged pull request whose proven ancestry carries the retained
/// commit into synced main, with its merge commit.
async fn candidate(
    delivery: &Delivery,
    target: &DeliveryTarget,
    identity: &Identity,
    main: &str,
    lineage: &dyn Lineage,
) -> Result<(CommitPullRequest, String)> {
    let listed = delivery
        .forge()
        .commit_pull_requests(&target.github, &identity.head, &target.default_branch)
        .await
        .map_err(|_| DeliveryError::Transport)?;
    let repository = format!("{}/{}", target.github.owner, target.github.name);
    let mut rejected = Rejected::default();
    let mut found = Vec::new();
    for pr in listed {
        let head = pr.pull_request.head_sha.as_str();
        if pr.pull_request.state != PullRequestState::Merged
            || pr.pull_request.base_branch != target.default_branch
            || !oid(head)
        {
            continue;
        }
        if pr
            .head_repository
            .as_deref()
            .is_none_or(|name| !name.eq_ignore_ascii_case(&repository))
        {
            rejected.other_repository = true;
            continue;
        }
        let Some(merge) = pr.merge_sha.clone().filter(|sha| oid(sha)) else {
            rejected.unproven = true;
            continue;
        };
        // Central aq-git holds the merged commits once main is synced past them.
        if !lineage.contains(&merge, main).await? {
            rejected.not_in_main = true;
            continue;
        }
        if !lineage.contains(head, &merge).await? {
            rejected.unproven = true;
            continue;
        }
        if !lineage.contains(&identity.head, head).await? {
            rejected.not_contained = true;
            continue;
        }
        found.push((pr, merge));
    }
    match found.len() {
        0 => Err(invalid(rejected.reason())),
        1 => Ok(found.remove(0)),
        _ => Err(invalid(AMBIGUOUS)),
    }
}

async fn later_patch(
    lineage: &dyn Lineage,
    original: &Patch,
    target: &str,
) -> Result<(Patch, Option<String>)> {
    match lineage.patch(&original.target, target).await {
        Ok(patch) => Ok((patch, None)),
        Err(PatchError::LimitExceeded { .. }) => {
            let (patch, selection) = lineage
                .original_paths_patch(original, target)
                .await
                .map_err(patch_error)?;
            Ok((patch, Some(selection)))
        }
        Err(error) => Err(patch_error(error)),
    }
}

/// Verify the integration of `identity`'s exact retained head through another
/// pull request into `main`, the latest synced head of the protected base.
/// `base` is the retained change's source base. Reads only.
pub async fn observe(
    delivery: &Delivery,
    target: &DeliveryTarget,
    identity: &Identity,
    base: &str,
    main: &str,
    lineage: &dyn Lineage,
) -> Result<Integration> {
    if target.git.repository_id != identity.repository_id
        || target.git.binding_generation != identity.binding_generation
    {
        return Err(invalid(WRONG_REPOSITORY));
    }
    let forge = delivery.forge();
    let protection = forge
        .base_protection(&target.github, &target.default_branch)
        .await
        .map_err(|_| DeliveryError::Transport)?;
    if !protection.protected {
        return Err(invalid(NOT_PROTECTED));
    }
    let (pr, merge) = candidate(delivery, target, identity, main, lineage).await?;
    let head = pr.pull_request.head_sha.as_str();
    let original = lineage
        .patch(base, &identity.head)
        .await
        .map_err(patch_error)?;
    if original.bytes.is_empty() {
        return Err(invalid(EMPTY));
    }
    let (later, later_selection) = later_patch(lineage, &original, main).await?;
    let (carried, carried_selection) = if head == identity.head {
        (None, None)
    } else {
        let (patch, selection) = later_patch(lineage, &original, head).await?;
        (Some(patch.sha256), selection)
    };
    let (review, edits) = match later_edits(&original.bytes, &later.bytes) {
        LaterEdits::Intact => (Vec::new(), json!({"state":"intact"})),
        LaterEdits::Reverted { .. } => return Err(invalid(REVERTED)),
        LaterEdits::Unreadable { .. } => return Err(invalid(UNREADABLE)),
        LaterEdits::Ambiguous { paths } => {
            let listed: Vec<Value> = paths
                .iter()
                .map(|(path, why)| json!({"path":path,"why":why}))
                .collect();
            (
                paths,
                json!({"state":"review_required","paths":listed,
                    "review":"evidence per listed path that its later edit keeps every pinned criterion"}),
            )
        }
    };
    let checks = forge
        .checks(
            &target.github,
            pr.pull_request.number,
            Some(&protection.required_checks),
        )
        .await
        .map_err(|_| DeliveryError::Transport)?;
    if checks.pull_request.number != pr.pull_request.number
        || checks.pull_request.base_branch != target.default_branch
        || checks.pull_request.head_sha != head
        || checks.pull_request.state != PullRequestState::Merged
    {
        return Err(invalid(CHANGED));
    }
    let integrated = forge
        .protected_branch_checks(&target.github, &target.default_branch)
        .await
        .map_err(|_| DeliveryError::Transport)?;
    if integrated.head != main {
        return Err(invalid(MAIN_MOVED));
    }
    if checks.state != ChecksState::Passed
        || integrated.state != ChecksState::Passed
        || !checks.failed.is_empty()
        || !integrated.failing.is_empty()
    {
        return Err(invalid(CI_REQUIRED));
    }
    let mut evidence = json!({
        "route":ROUTE, "source_base":base, "retained_head":identity.head,
        "pull_request":pr.pull_request.number, "pull_request_url":pr.pull_request.url,
        "head_branch":pr.head_branch, "pull_request_head":head, "merge_sha":merge,
        "main_head":main, "original_patch_sha256":original.sha256,
        "later_patch_sha256":later.sha256, "carried_patch_sha256":carried,
        "patches":{"reviewed":"source_base..retained_head","correction":"retained_head..main_head"},
        "later_edits":edits, "required_checks":checks.required,
        "pull_request_ci":"passed", "main_ci":"passed"
    });
    if later_selection.is_some() || carried_selection.is_some() {
        evidence["original_paths_selection_sha256"] =
            json!({"later":later_selection,"carried":carried_selection});
    }
    Ok(Integration {
        original,
        later,
        review,
        evidence,
    })
}

#[cfg(test)]
mod tests;
