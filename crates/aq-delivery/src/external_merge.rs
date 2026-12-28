//! Recovery of a retained result whose pull request was opened and merged
//! outside AQ delivery (task d5ea8d9f). A supervisor or operator can restore
//! the exact retained commit to the task branch and open its pull request
//! after the original dispatch was lost; GitHub then merges it, but AQ holds
//! no publication, pull request or merge for the result and its dependents
//! wait. Live cases: aq-git PR 32 (merge 42c80caf, task 95e78df1) and
//! aq-playbooks PR 22 (merge 20d1d2b7, task 2772df03).
//!
//! [`verify`] only reads. It checks the task branch's merged pull request
//! into the onboarded, protected base against the exact retained identity.
//! A caller may also name a pull request from another branch in the same
//! repository. Central aq-git must prove it carried the retained commit
//! into synced main. A task branch pull request at the retained head is GitHub's
//! own evidence. One at a later head (the branch updated with main) is
//! accepted only when central aq-git proves that the merge is on the synced
//! main, that the retained head is an ancestor of the merged head and that
//! every change of the retained result survived the update
//! ([`crate::delivered_ancestry`]): a revert, an ambiguous later edit of the
//! same file or a head without the retained commit is refused. A migration
//! the retained result created that the update only renumbered (renamed to
//! follow main's newest, its `state_format_version` stamp the only change) is
//! a surviving change; the receipt names each such renumbering. When the
//! update carried more of main than `diff.patch` serves, the later edits are
//! read path-scoped over the retained result's own paths (and their
//! renumbered migrations) and judged the same way; anything that cannot be
//! read that way is still refused as unverifiable.
//! When the original patch itself is over that limit (task 2c5918f3), it is
//! measured from the newest main the retained head merged (`own_change`,
//! recorded as `own_base`) and, if that is still over it, both patches are
//! read path by path ([`bounded`]); a path that cannot be verified is
//! refused by name.
//!
//! [`verify_reviewed`] (task d864d725) is the reviewed route for an updated
//! task branch the automatic proof refused only because later edits overlap
//! the retained result's own hunks (conflict resolutions; aq-server PR 1039).
//! The strict proof is unchanged. A supervisor names the synced main head and
//! a verdict with evidence for each refused path; AQ reruns the same lineage
//! and survival checks, accepts only when exactly those paths are reviewed
//! on the current synced main, and records the review in the receipt. A
//! revert, any other ambiguity and every lineage refusal still refuse.
//!
//! [`record`] stores the merge once per result in `delivery_merge_evidence`,
//! the same evidence the playbook's own merge records, with an immutable
//! receipt. It pushes, merges, settles and approves nothing: the delivery
//! playbook replays its publication, pull request, checks and merge against
//! the recorded merge ([`replay`]) and still decides `work.complete` itself.
use crate::{
    DeliveryError, PullRequestState,
    commands::{Completion, Delivery, DeliveryTarget, GitTarget, object_id, task_branch},
    delivered_ancestry::{Reviewable, Survival, reviewable_survival, survival_renumbered},
    diff_patch::{self, CommitRange, MAX_PATCH_BYTES, Patch, PatchError},
    retained_publication::Identity,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};
use uuid::Uuid;

pub mod bounded;
mod own_change;
mod record;
pub use record::{Exact, Recorded, exact, record, recorded, replay};

type Result<T> = std::result::Result<T, DeliveryError>;

/// The receipt kind of a recovered external merge.
pub const KIND: &str = "aq.external-merge.v1";

/// No merged pull request from the task branch into the protected base.
pub const NO_MERGED_PULL_REQUEST: &str = "no_merged_pull_request";
/// The caller named another pull request than the task branch's merged one.
pub const PULL_REQUEST_DIFFERS: &str = "pull_request_differs";
/// The base branch is not protected, so its merge proves no required checks.
pub const BASE_NOT_PROTECTED: &str = "base_not_protected";
/// The pull request's base or head branch is not the task's delivery target.
pub const WRONG_TARGET: &str = "wrong_target";
/// GitHub reported no merge commit for the merged pull request.
pub const NO_MERGE_COMMIT: &str = "no_merge_commit";
/// The merged head does not contain the exact retained commit.
pub const WRONG_CHANGE: &str = "retained_head_not_merged";
/// The merge is not on the synced main of the protected base yet.
pub const NOT_IN_SYNCED_MAIN: &str = "merge_not_in_synced_main";
/// A changed path of the retained result is back at its pre-change state.
pub const REVERTED: &str = "delivered_change_reverted";
/// The patches cannot prove that the retained change survived.
pub const UNVERIFIABLE: &str = "delivery_unverifiable";
/// A review names another head than the latest synced main.
pub const REVIEW_MAIN_STALE: &str = "review_main_stale";
/// A path the survival proof refused for an overlapping later edit has no
/// reviewer verdict.
pub const REVIEW_VERDICT_MISSING: &str = "review_verdict_missing";
/// A reviewed path is not one the survival proof refused.
pub const REVIEW_PATH_NOT_REFUSED: &str = "review_path_not_refused";
/// The merge needs no review: it is proven (or refused) without one.
pub const REVIEW_NOT_REQUIRED: &str = "review_not_required";

/// A supervisor's review of an updated task branch's merge that the survival
/// proof refused only for later edits overlapping the retained hunks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Review {
    /// Who reviewed (the recording actor).
    pub reviewer: Uuid,
    /// The synced main head each path was reviewed on.
    pub synced_main: String,
    /// The verdict and evidence for each refused path, keyed by exact path.
    pub paths: BTreeMap<String, PathReview>,
}

/// One reviewed path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathReview {
    pub verdict: PathVerdict,
    /// What the reviewer read on synced main, with the merged pull request.
    pub evidence: String,
}

/// The reviewer's verdict on one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathVerdict {
    /// The retained result's change on this path survives on synced main.
    Survives,
}

/// What the caller asserts: the exact retained result and, optionally, the
/// pull request it saw merged.
pub struct Claim<'a> {
    pub identity: &'a Identity,
    /// The base the retained change was made on (its lineage base), if known.
    pub source_base: Option<&'a str>,
    /// The latest synced head of the protected base, if any.
    pub synced_main: Option<&'a str>,
    /// The pull request the caller names; `None`: the one the forge finds.
    pub pull_request: Option<u64>,
}

/// Commit reads in central aq-git under the result's repository binding.
#[async_trait::async_trait]
pub trait Lineage: Send + Sync {
    /// Whether `ancestor` is `descendant` or one of its ancestors.
    async fn contains(&self, ancestor: &str, descendant: &str) -> Result<bool>;
    /// Exact later patch restricted to all original paths, with the verified selection digest.
    async fn original_paths_patch(
        &self,
        _original: &Patch,
        _target: &str,
    ) -> std::result::Result<(Patch, String), PatchError> {
        Err(PatchError::Unsupported)
    }
    /// Exact patch from `base` to `target` restricted to `paths`, with the
    /// verified selection digest.
    async fn paths_patch(
        &self,
        _base: &str,
        _target: &str,
        _paths: Vec<Vec<u8>>,
    ) -> std::result::Result<(Patch, String), PatchError> {
        Err(PatchError::Unsupported)
    }
    /// Every migration path `commit` holds ([`diff_patch::migration_catalog`]).
    async fn migrations(&self, _commit: &str) -> std::result::Result<Vec<String>, PatchError> {
        Err(PatchError::Unsupported)
    }
    /// The ordered parents of `commit` ([`diff_patch::parents`]).
    async fn parents(&self, _commit: &str) -> std::result::Result<Vec<String>, PatchError> {
        Err(PatchError::Unsupported)
    }
    /// Every path changed from `base` to `target`
    /// ([`diff_patch::changed_listing`]); `None`: listed only in part.
    async fn changed(
        &self,
        _base: &str,
        _target: &str,
    ) -> std::result::Result<Option<Vec<Vec<u8>>>, PatchError> {
        Err(PatchError::Unsupported)
    }
    /// The exact full-index patch from `base` to `target`.
    async fn patch(&self, base: &str, target: &str) -> std::result::Result<Patch, PatchError>;
}

/// [`Lineage`] over the aq-git socket.
pub struct CentralLineage<'a> {
    pub socket: &'a Path,
    pub git: GitTarget,
}
#[async_trait::async_trait]
impl Lineage for CentralLineage<'_> {
    async fn contains(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        crate::main_sync::commit_contains(self.socket, &self.git, ancestor, descendant).await
    }
    async fn original_paths_patch(
        &self,
        original: &Patch,
        target: &str,
    ) -> std::result::Result<(Patch, String), PatchError> {
        diff_patch::selected_patch(
            self.socket,
            diff_patch::Repository {
                repository_id: self.git.repository_id,
                binding_generation: self.git.binding_generation,
            },
            original,
            target,
        )
        .await
    }
    async fn paths_patch(
        &self,
        base: &str,
        target: &str,
        paths: Vec<Vec<u8>>,
    ) -> std::result::Result<(Patch, String), PatchError> {
        diff_patch::paths_patch(self.socket, self.repository(), base, target, paths).await
    }
    async fn migrations(&self, commit: &str) -> std::result::Result<Vec<String>, PatchError> {
        diff_patch::migration_catalog(self.socket, self.repository(), commit).await
    }
    async fn parents(&self, commit: &str) -> std::result::Result<Vec<String>, PatchError> {
        diff_patch::parents(self.socket, self.repository(), commit).await
    }
    async fn changed(
        &self,
        base: &str,
        target: &str,
    ) -> std::result::Result<Option<Vec<Vec<u8>>>, PatchError> {
        let range = CommitRange { base, target };
        diff_patch::changed_listing(self.socket, self.repository(), range).await
    }
    async fn patch(&self, base: &str, target: &str) -> std::result::Result<Patch, PatchError> {
        let range = CommitRange { base, target };
        diff_patch::read(self.socket, self.repository(), range, MAX_PATCH_BYTES).await
    }
}
impl CentralLineage<'_> {
    fn repository(&self) -> diff_patch::Repository {
        diff_patch::Repository {
            repository_id: self.git.repository_id,
            binding_generation: self.git.binding_generation,
        }
    }
}

/// How the merged pull request carries the retained head.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Fit {
    /// The merged head is the exact retained commit.
    Exact,
    /// The task branch was updated (with main) after the retained commit;
    /// central aq-git proved the retained change survived.
    Updated,
    /// A named PR on another branch carried the retained commit into main.
    AlternateBranch,
    /// The task branch's own pull request merged at another head. Nothing
    /// compared the merged change with the retained one ([`task_branch_merge`]).
    TaskBranch,
}

/// A verified external merge of the exact retained result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Merged {
    pub pull_request: u64,
    pub url: String,
    /// The pull request's head when it merged.
    pub pull_request_head: String,
    pub merge_sha: String,
    pub base_branch: String,
    /// What the protected base requires before a merge.
    pub required_checks: Vec<String>,
    pub fit: Fit,
    /// The sha256 of the original and later patches (`Updated` only).
    pub patches: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Merged(Merged),
    Refused { reason: &'static str, detail: Value },
}
fn refused(reason: &'static str, detail: Value) -> Result<Verdict> {
    Ok(Verdict::Refused { reason, detail })
}
fn forge(_: crate::github::GitHubApiError) -> DeliveryError {
    DeliveryError::Transport
}
fn oid(sha: &str) -> bool {
    sha.len() == 40 && object_id(sha) && sha.bytes().any(|b| b != b'0')
}

/// Reads only: the forge's merged pull request and, when needed, central
/// aq-git's proof of how the retained commit reached main.
/// An unreadable forge or aq-git is an error, never a verdict.
pub async fn verify(
    delivery: &Delivery,
    target: &DeliveryTarget,
    claim: &Claim<'_>,
    lineage: &dyn Lineage,
) -> Result<Verdict> {
    let mut merged = match find(delivery, target, claim.identity, claim.pull_request).await? {
        Verdict::Merged(found) => found,
        refusal => return Ok(refusal),
    };
    if merged.fit == Fit::Exact && merged.pull_request_head == claim.identity.head {
        return Ok(Verdict::Merged(merged));
    }
    if let Err((reason, detail)) = verify_lineage(lineage, claim, &merged).await? {
        return refused(reason, detail);
    }
    if merged.fit == Fit::AlternateBranch {
        return Ok(Verdict::Merged(merged));
    }
    match survived(lineage, claim, &merged, None).await? {
        Ok(patches) => {
            merged.fit = Fit::Updated;
            merged.patches = Some(patches);
            Ok(Verdict::Merged(merged))
        }
        Err((reason, detail)) => refused(reason, detail),
    }
}

/// [`verify`] with a supervisor's per-path [`Review`]: accepted only for the
/// task branch's pull request at an updated head whose survival proof refused
/// exactly the reviewed paths, each for a later text edit overlapping the
/// retained hunks, with the review taken on the current synced main. The
/// merge is then [`Fit::Updated`] and its patches record the review.
pub async fn verify_reviewed(
    delivery: &Delivery,
    target: &DeliveryTarget,
    claim: &Claim<'_>,
    review: &Review,
    lineage: &dyn Lineage,
) -> Result<Verdict> {
    if claim.synced_main != Some(review.synced_main.as_str()) {
        let detail = json!({"reviewed_main":review.synced_main,"synced_main":claim.synced_main});
        return refused(REVIEW_MAIN_STALE, detail);
    }
    let mut merged = match find(delivery, target, claim.identity, claim.pull_request).await? {
        Verdict::Merged(found) => found,
        refusal => return Ok(refusal),
    };
    let not_required = |why: &str| refused(REVIEW_NOT_REQUIRED, json!({"why":why}));
    if merged.fit == Fit::Exact && merged.pull_request_head == claim.identity.head {
        return not_required("the merged head is the exact retained commit");
    }
    if let Err((reason, detail)) = verify_lineage(lineage, claim, &merged).await? {
        return refused(reason, detail);
    }
    if merged.fit == Fit::AlternateBranch {
        return not_required("an alternate-branch merge is not judged path by path");
    }
    match survived(lineage, claim, &merged, Some(review)).await? {
        Ok(patches) => {
            merged.fit = Fit::Updated;
            merged.patches = Some(patches);
            Ok(Verdict::Merged(merged))
        }
        Err((reason, detail)) => refused(reason, detail),
    }
}

/// The task branch's own pull request, merged into the protected base. A
/// head other than the retained one is accepted as [`Fit::TaskBranch`]
/// without proof that the retained change survived: whoever merged the
/// task's pull request decided what the task delivers. For an expired
/// delivery hold, which must not send merged work back to an agent.
pub async fn task_branch_merge(
    delivery: &Delivery,
    target: &DeliveryTarget,
    id: &Identity,
) -> Result<Verdict> {
    Ok(match find(delivery, target, id, None).await? {
        Verdict::Merged(mut merged) => {
            if merged.pull_request_head != id.head {
                merged.fit = Fit::TaskBranch;
            }
            Verdict::Merged(merged)
        }
        refusal => refusal,
    })
}

/// Task 20618c9d: whether pull request `number` of the project's repository
/// is merged into the protected base, read on the forge. It proves nothing
/// about which change merged; a pause that waits for the merge ends on it.
/// An unreadable forge is an error, never a verdict.
pub async fn pull_request_merged(
    delivery: &Delivery,
    target: &DeliveryTarget,
    number: u64,
) -> Result<bool> {
    let github = delivery.forge();
    let protection = github
        .base_protection(&target.github, &target.default_branch)
        .await
        .map_err(forge)?;
    if !protection.protected {
        return Ok(false);
    }
    let pr = match github.pull_request(&target.github, number).await {
        Ok(pr) => pr,
        Err(crate::github::GitHubApiError::NotFound) => return Ok(false),
        Err(error) => return Err(forge(error)),
    };
    Ok(pr.number == number
        && pr.state == PullRequestState::Merged
        && pr.base_branch == target.default_branch)
}

/// Observe the scoped protected merge. Callers must prove which change it delivered.
pub(crate) async fn find(
    delivery: &Delivery,
    target: &DeliveryTarget,
    id: &Identity,
    pull_request: Option<u64>,
) -> Result<Verdict> {
    if target.git.repository_id != id.repository_id
        || target.git.binding_generation != id.binding_generation
    {
        return Err(DeliveryError::InvalidInput(
            "the repository binding differs from the retained result's",
        ));
    }
    let github = delivery.forge();
    let protection = github
        .base_protection(&target.github, &target.default_branch)
        .await
        .map_err(forge)?;
    if !protection.protected {
        return refused(BASE_NOT_PROTECTED, json!({"base":target.default_branch}));
    }
    let branch = task_branch(id.task_id);
    let short = branch.strip_prefix("refs/heads/").unwrap_or(&branch);
    let named = match pull_request {
        Some(number) => github
            .delivery_pull_request(&target.github, number)
            .await
            .map_err(forge)?
            .filter(|pr| pr.head_branch != short),
        None => None,
    };
    let (found, fit) = if let Some(named) = named {
        (named, Fit::AlternateBranch)
    } else {
        let Some(found) = github
            .merged_task_pull_request(&target.github, short, &target.default_branch)
            .await
            .map_err(forge)?
        else {
            return refused(NO_MERGED_PULL_REQUEST, json!({"head_branch":short}));
        };
        (found, Fit::Exact)
    };
    let pr = &found.pull_request;
    if pull_request.is_some_and(|named| named != pr.number) {
        return refused(PULL_REQUEST_DIFFERS, json!({"merged":pr.number}));
    }
    if (fit == Fit::Exact && found.head_branch != short) || pr.base_branch != target.default_branch
    {
        return refused(
            WRONG_TARGET,
            json!({"head_branch":found.head_branch,"base_branch":pr.base_branch}),
        );
    }
    if pr.state != PullRequestState::Merged || !oid(&pr.head_sha) {
        return refused(NO_MERGED_PULL_REQUEST, json!({"pull_request":pr.number}));
    }
    let Some(merge_sha) = found.merge_sha.clone().filter(|sha| oid(sha)) else {
        return refused(NO_MERGE_COMMIT, json!({"pull_request":pr.number}));
    };
    Ok(Verdict::Merged(Merged {
        pull_request: pr.number,
        url: pr.url.clone(),
        pull_request_head: pr.head_sha.clone(),
        merge_sha,
        base_branch: pr.base_branch.clone(),
        required_checks: protection.required_checks,
        fit,
        patches: None,
    }))
}

/// The PR head carried the retained commit and its merge is on synced main.
async fn verify_lineage(
    lineage: &dyn Lineage,
    claim: &Claim<'_>,
    merged: &Merged,
) -> Result<std::result::Result<(), (&'static str, Value)>> {
    let retained = claim.identity.head.as_str();
    let head = merged.pull_request_head.as_str();
    let Some(main) = claim.synced_main else {
        return Ok(Err((NOT_IN_SYNCED_MAIN, json!({"synced_main":null}))));
    };
    // Central aq-git holds the merged commits once main is synced past them.
    if !lineage.contains(&merged.merge_sha, main).await? {
        let detail = json!({"merge_sha":merged.merge_sha,"synced_main":main});
        return Ok(Err((NOT_IN_SYNCED_MAIN, detail)));
    }
    if merged.fit == Fit::AlternateBranch {
        if !lineage.contains(retained, &merged.merge_sha).await? {
            return Ok(Err((WRONG_CHANGE, json!({"merge_sha":merged.merge_sha}))));
        }
    } else if !lineage.contains(head, &merged.merge_sha).await? {
        // A squash or rebase merge leaves no merged head to judge.
        let detail = json!({"why":"the merge commit does not contain the pull request head"});
        return Ok(Err((UNVERIFIABLE, detail)));
    }
    if retained != head && !lineage.contains(retained, head).await? {
        return Ok(Err((WRONG_CHANGE, json!({"pull_request_head":head}))));
    }
    Ok(Ok(()))
}

/// For an updated task branch, check the retained change against its edits,
/// or (with `review`) accept the reviewed overlapping paths.
async fn survived(
    lineage: &dyn Lineage,
    claim: &Claim<'_>,
    merged: &Merged,
    review: Option<&Review>,
) -> Result<std::result::Result<Value, (&'static str, Value)>> {
    let retained = claim.identity.head.as_str();
    let head = merged.pull_request_head.as_str();
    let Some(base) = claim.source_base else {
        return Ok(Err((
            UNVERIFIABLE,
            json!({"why":"the retained change's base is unknown"}),
        )));
    };
    let unverifiable = |e: PatchError| match e {
        PatchError::Unavailable => Err(DeliveryError::Transport),
        e => Ok(Err((UNVERIFIABLE, json!({"why":e.to_string()})))),
    };
    let (original, own) = match lineage.patch(base, retained).await {
        Ok(original) => (original, None),
        // Task 2c5918f3: the original itself is over the limit. Measure it
        // from the newest main the retained head merged, read whole when that
        // fits, and otherwise judge it path by path.
        Err(PatchError::LimitExceeded { .. }) => {
            let pr = (merged.merge_sha.as_str(), head);
            // `Err(own)`: judge path by path from `own` (or the lineage base).
            let narrowed = match own_change::own_base(lineage, base, retained, pr).await? {
                Some(own) => match lineage.patch(&own.commit, retained).await {
                    Ok(original) if !original.bytes.is_empty() => Ok((original, own)),
                    // An empty own change proves nothing: the lineage base.
                    Ok(_) => Err(None),
                    Err(PatchError::LimitExceeded { .. }) => Err(Some(own)),
                    Err(e) => return unverifiable(e),
                },
                None => Err(None),
            };
            match narrowed {
                Ok((original, own)) => (original, Some(own)),
                Err(_) if review.is_some() => {
                    let why =
                        "a review needs the whole original patch, which exceeds the patch limit";
                    return Ok(Err((UNVERIFIABLE, json!({"why":why}))));
                }
                Err(own) => {
                    let from = own.as_ref().map_or(base, |own| own.commit.as_str());
                    return match bounded::judge(lineage, from, retained, head, true).await {
                        Ok(judged) => Ok(path_scoped(base, own.as_ref(), judged)),
                        Err(e) => unverifiable(e),
                    };
                }
            }
        }
        Err(e) => return unverifiable(e),
    };
    // Task f30f1e75: an update with main can carry far more than the patch
    // limit (aq-server PR 1039: 40 MB of main beside a 0.7 MB result). Every
    // later edit of the result's own paths, both sides of a move, is then
    // read path-scoped and judged exactly as the full later patch would be.
    let (later, selection) = match lineage.patch(retained, head).await {
        Ok(later) => (later, None),
        Err(PatchError::LimitExceeded { .. }) if !original.bytes.is_empty() => {
            match scoped_later(lineage, &original, head).await {
                Ok((later, selection)) => (later, Some(selection)),
                Err(e) => return unverifiable(e),
            }
        }
        Err(e) => return unverifiable(e),
    };
    let patches = |renumbered: Vec<crate::delivered_ancestry::Renumbering>| {
        let mut patches = json!({"original_sha256":original.sha256,
            "later_sha256":later.sha256,"source_base":base});
        if let Some(own) = &own {
            patches["own_base"] = json!(own);
        }
        if let Some(selection) = &selection {
            patches["original_paths_selection_sha256"] = json!(selection);
        }
        if !renumbered.is_empty() {
            patches["renumbered_migrations"] = json!(renumbered);
        }
        patches
    };
    if let Some(review) = review {
        return Ok(reviewed(&original.bytes, &later.bytes, review, merged).map(
            |(renumbered, paths)| {
                let mut patches = patches(renumbered);
                patches["review"] = json!({"reviewer":review.reviewer,
                    "synced_main":review.synced_main,"pull_request_url":merged.url,
                    "paths":paths});
                patches
            },
        ));
    }
    let (survival, renumbered) = survival_renumbered(&original.bytes, &later.bytes);
    Ok(match survival {
        Survival::Intact => Ok(patches(renumbered)),
        Survival::Reverted { path } => Err((REVERTED, json!({"path":path}))),
        Survival::Unverifiable { path, why } => {
            let mut detail = json!({"path":path,"why":why});
            // Name every path a reviewer could clear (task d864d725).
            if let (Reviewable::Overlaps(overlaps), _) =
                reviewable_survival(&original.bytes, &later.bytes)
            {
                detail["overlapping_paths"] = json!(overlaps);
            }
            Err((UNVERIFIABLE, detail))
        }
    })
}

/// The receipt patches of a path-scoped judgement, or its refusal.
fn path_scoped(
    base: &str,
    own: Option<&own_change::OwnBase>,
    judged: std::result::Result<bounded::Proven, bounded::Refused>,
) -> std::result::Result<Value, (&'static str, Value)> {
    match judged {
        Ok(proven) => {
            let mut patches = json!({"source_base":base,"original_path_scoped":proven.evidence});
            if let Some(own) = own {
                patches["own_base"] = json!(own);
            }
            if !proven.renumbered.is_empty() {
                patches["renumbered_migrations"] = json!(proven.renumbered);
            }
            Ok(patches)
        }
        Err(bounded::Refused::Reverted { path }) => Err((REVERTED, json!({"path":path}))),
        Err(bounded::Refused::Unverifiable { path, why }) => {
            Err((UNVERIFIABLE, json!({"path":path,"why":why})))
        }
    }
}

/// The reviewed paths, when they are exactly the overlapping later edits the
/// proof refused: each path's verdict, evidence and why it was refused.
fn reviewed(
    original: &[u8],
    later: &[u8],
    review: &Review,
    merged: &Merged,
) -> std::result::Result<(Vec<crate::delivered_ancestry::Renumbering>, Value), (&'static str, Value)>
{
    let (verdict, renumbered) = reviewable_survival(original, later);
    let overlaps = match verdict {
        Reviewable::Overlaps(overlaps) => overlaps,
        Reviewable::Intact => {
            let why = "the retained change survived without a review";
            return Err((REVIEW_NOT_REQUIRED, json!({"why":why})));
        }
        Reviewable::Reverted { path } => return Err((REVERTED, json!({"path":path}))),
        Reviewable::Unverifiable { path, why } => {
            return Err((UNVERIFIABLE, json!({"path":path,"why":why})));
        }
    };
    let missing: Vec<&str> = overlaps
        .iter()
        .map(|o| o.path.as_str())
        .filter(|path| !review.paths.contains_key(*path))
        .collect();
    if !missing.is_empty() {
        return Err((
            REVIEW_VERDICT_MISSING,
            json!({"paths":missing,"overlapping_paths":overlaps}),
        ));
    }
    let extra: Vec<&str> = review
        .paths
        .keys()
        .map(String::as_str)
        .filter(|path| !overlaps.iter().any(|o| o.path == *path))
        .collect();
    if !extra.is_empty() {
        return Err((
            REVIEW_PATH_NOT_REFUSED,
            json!({"paths":extra,"overlapping_paths":overlaps}),
        ));
    }
    let paths: serde_json::Map<String, Value> = overlaps
        .iter()
        .map(|o| {
            let r = &review.paths[&o.path];
            let entry = json!({"verdict":r.verdict,"evidence":r.evidence,"refused":o.reason,
                "pull_request":merged.pull_request});
            (o.path.clone(), entry)
        })
        .collect();
    Ok((renumbered, Value::Object(paths)))
}

/// The later patch from the retained head to `head` over every path the
/// original changed, plus each migration `head` holds under the description of
/// a migration the original touched, so a renumbering (a rename to a path the
/// original never named) is read whole and judged as in the full patch.
async fn scoped_later(
    lineage: &dyn Lineage,
    original: &Patch,
    head: &str,
) -> std::result::Result<(Patch, String), PatchError> {
    use crate::delivered_ancestry::{changed_paths, migration};
    let mut paths = changed_paths(&original.bytes)
        .map_err(|_| PatchError::Incomplete("the original patch's paths cannot be read exactly"))?;
    let described: Vec<String> = paths
        .iter()
        .filter_map(|path| migration(path).map(|(_, description)| description.to_owned()))
        .collect();
    if !described.is_empty() {
        for path in lineage.migrations(head).await? {
            let same =
                migration(path.as_bytes()).is_some_and(|(_, d)| described.iter().any(|x| x == d));
            if same {
                paths.push(path.into_bytes());
            }
        }
    }
    lineage.paths_patch(&original.target, head, paths).await
}

/// The delivery playbook's answer to `command` for a result whose external
/// merge is recorded: the same outcomes the forge would give a delivery that
/// AQ made itself, with no push, pull request, merge or forge read.
/// `pull_request.merge` is answered by the caller's merge readiness.
pub fn replay_completion(command: &str, recorded: &Recorded) -> Option<Completion> {
    Some(match command {
        "branch.publish" => recorded.publication_replay(),
        "pull_request.open" => Completion::new(
            "opened",
            json!({"number":recorded.pull_request,"url":recorded.url}),
        ),
        // The protected base enforced its required checks before it merged.
        "pull_request.await_checks" => Completion::new("passed", json!({})),
        _ => return None,
    })
}

pub(crate) const PUBLICATION_REPLAY: &str = "publication_replayed_external_merge";

impl Recorded {
    pub(crate) fn publication_replay(&self) -> Completion {
        Completion {
            diagnostic: Some(PUBLICATION_REPLAY),
            ..Completion::new("published", json!({"head":self.result_head}))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
