//! The asynchronous delivery commands of host catalog 2.3.0 (Epic 0, spec 0016
//! section 6.2): `main.sync`, `branch.publish`, `pull_request.open`,
//! `pull_request.await_checks`, `pull_request.merge` and `pull_request.close`,
//! over the GitHub App adapter and aq-git.
//!
//! Code provides operations, facts and events; a playbook decides. Each
//! method makes the calls its command needs and reports a catalog outcome and
//! output as a [`Completion`]. Nothing here retries on its own, waits, or
//! chooses what a result is worth: a call that cannot be answered yet comes
//! back as [`Step::Retry`], and the caller (the host's operation loop) calls
//! it again with the same operation id, which aq-git and GitHub both treat as
//! the same operation. Time is a parameter (`now_ms`), never read here.
mod checks;
mod head_ancestry;

pub mod default_branch_checks;
mod run;
use checks::Refresh;
pub use checks::{CheckRequest, HeldHead, Refreshed, STALE_CHECKS_CONFLICT};
pub use head_ancestry::{HeadEvidence, PR_HEAD_HOLD};
pub use run::FrozenCommand;
mod git;
mod host;
mod renumber;
pub mod repair;
mod work_observation;
pub use renumber::{RENUMBER_TIMEOUT, RenumberScope};
pub use work_observation::record_queue;
mod fresh_pr;
mod requeue;
mod retired;
pub use fresh_pr::{
    ClosedPullRequestHold, automatic_opening_actor, automatic_opening_operation,
    closed_pull_request_holds, open_after_closed_pull_request, open_retained_pull_request,
};
pub use retired::{REFUSAL_HOLD, RetiredPullRequest, finished_elsewhere, retirement};

pub(crate) use git::empty_push;
pub use git::{
    CheckpointCandidate, GitFailure, GitPort, RefDeletion, RefPublication, RetainedRef,
    ReturnCheckout, ReturnOperations, ReturnRequest, SocketGit, TASK_BRANCH_PREFIX, TRY_PREFIX,
    object_id,
};
pub use host::{
    Accepting, CHECK_RUN_BODY, CheckRunRefusal, DeliveryRuntime, DueOperations, accepted_head,
    check_run_refusal, due_operations, frozen_request, onboarded_target, published_head,
    pull_request_text, run_step,
};

use crate::github::GitHubApiError;
use crate::policy::{
    CheckProgress, ChecksState, GitHubAdapter, GitHubRepository, InvalidQueueRemoval, MergeMethod,
    MergeObservation, MergeOutcome, MergeRefusal, Mergeability, PullRequestState, QueueWait,
};
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

impl Completion {
    fn merge_head_changed() -> Self {
        Self {
            diagnostic: Some(PR_HEAD_HOLD),
            detail: Some("The PR head differs from the recorded publication head.".into()),
            ..Self::refused("head_changed")
        }
    }
}

/// The most names `failed` carries and the longest one, as the catalog bounds them.
const FAILED_NAMES: usize = 64;
const NAME_BYTES: usize = 256;

/// A repository in central aq-git (its binding's id and generation).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GitTarget {
    pub repository_id: Uuid,
    pub binding_generation: u64,
}

/// Where a project's work is delivered.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DeliveryTarget {
    pub git: GitTarget,
    pub github: GitHubRepository,
    /// The project's default branch, a short name (`main`).
    pub default_branch: String,
}
impl DeliveryTarget {
    fn main_ref(&self) -> String {
        format!("refs/heads/{}", self.default_branch)
    }
}

/// A task's result branch in central aq-git and on the forge.
pub fn task_branch(task: Uuid) -> String {
    format!("{TASK_BRANCH_PREFIX}{task}")
}
fn short(reference: &str) -> &str {
    reference.strip_prefix("refs/heads/").unwrap_or(reference)
}

/// The deadline of a check wait: what the playbook asked for, bounded by
/// Settings `delivery-limits.longest_check_wait_ms`.
pub fn bounded_wait_ms(requested_ms: u64, longest_check_wait_ms: u64) -> u64 {
    requested_ms.min(longest_check_wait_ms)
}

/// What the host knows of a task's pull request after a command: the row
/// behind `work.read`'s `pull_request` fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestObserved {
    pub number: u64,
    /// `None` when the command did not read it (the stored one stays).
    pub url: Option<String>,
    /// `open`, `closed` or `merged`.
    pub state: &'static str,
    /// `mergeable`, `conflicting` or `unknown`.
    pub mergeable: &'static str,
    /// `none`, `pending`, `passed` or `failed`.
    pub checks_state: &'static str,
    pub checks_failed: Vec<String>,
    /// The pull request head `checks_state` was evaluated on, when this
    /// command evaluated checks (`work.read` `pull_request.checks_head`).
    pub checks_head: Option<String>,
    hold_head: Option<String>,
    required_progress: Option<CheckProgress>,
    /// The redacted log tail of the failed checks on the head that was
    /// checked, when the forge gave one.
    pub checks_log: Option<CheckLog>,
}

/// The tail of the failed jobs' logs (spec 0021 section 5.3) and the pull
/// request head it was read for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckLog {
    pub head: String,
    pub tail: String,
}

/// A command's one completion: a catalog outcome and its output.
#[derive(Debug, Clone, PartialEq)]
pub struct Completion {
    pub outcome: &'static str,
    pub output: Value,
    /// The pull request as this command left it, when it touched one. Boxed
    /// so that a completion stays small inside [`Step`].
    pub pull_request: Option<Box<PullRequestObserved>>,
    /// Diagnostic retained with the operation, outside the versioned catalog response.
    pub diagnostic: Option<&'static str>,
    /// What failed, in words, retained after the diagnostic (`<diagnostic>: <detail>`).
    /// Only on completions whose diagnostic no query matches exactly.
    pub detail: Option<String>,
    /// aq-git's code of a Git LFS upload that failed before any push. aq-git keeps
    /// that publication pending and does not journal the code, so only this says why.
    pub lfs_failure: Option<&'static str>,
    /// Ancestry of the pull request head whose required checks passed.
    pub head_evidence: Option<Box<HeadEvidence>>,
    /// Why the remote refused a push, bounded and redacted
    /// ([`rejection_class`]), kept with the operation as `rejection_class`.
    pub rejection_class: Option<&'static str>,
}
impl Completion {
    pub fn new(outcome: &'static str, output: Value) -> Self {
        Self {
            outcome,
            output,
            pull_request: None,
            diagnostic: None,
            detail: None,
            lfs_failure: None,
            head_evidence: None,
            rejection_class: None,
        }
    }
    fn behind_base() -> Self {
        Self {
            diagnostic: Some("behind_base"),
            ..Self::new("conflict", json!({}))
        }
    }
    pub fn refused(reason: &'static str) -> Self {
        Self::new("refused", json!({"reason": reason}))
    }
    fn pull_request_validation_failed() -> Self {
        Self {
            diagnostic: Some("pull_request_validation_failed"),
            ..Self::refused("unreachable")
        }
    }
    /// The one completion of a wait or a close that has nothing to wait for or close.
    pub fn closed() -> Self {
        Self::new("closed", json!({}))
    }
    fn with(mut self, pull_request: PullRequestObserved) -> Self {
        self.pull_request = Some(Box::new(pull_request));
        self
    }
}

/// One look at a pull request for `pull_request.await_checks`.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckPoll {
    /// The command's one completion, once something is decided or the deadline
    /// has passed; `None` means keep waiting.
    pub completion: Option<Completion>,
    /// The pull request as this look found it (`None` when it could not be read).
    pub observed: Option<PullRequestObserved>,
    /// A branch refresh this look asked for or found done.
    pub refreshed: Option<Refreshed>,
}

/// One attempt at a command.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// The command's completion. It is final.
    Done(Completion),
    /// An effect of the command could not be finished yet (and nothing the
    /// playbook could be told about has happened). Call again, with the same
    /// operation id, later.
    Retry(String),
}

enum MergeAttempt {
    Confirmed(String),
    Unconfirmed(Step),
    /// The merge queue took the pull request out with `invalid_merge_commit`
    /// ([`requeue`]): the caller decides between a retry and a refresh.
    InvalidMergeCommit(InvalidQueueRemoval),
    QueueReady,
    EnqueueDeferred,
    /// Enqueued in the merge queue at the expected head, at GitHub's
    /// `enqueuedAt` (ms): the operation keeps it, then looks again.
    Enqueued(i64),
}

/// The diagnostic of a merge the queue took out by a `manual` removal that
/// no evidence attributes to AQ: an owner's removal, held until an owner acts.
pub const MERGE_QUEUE_MANUAL_REMOVAL: &str = "merge_queue_manual_removal";
/// The diagnostic of a `manual` removal proven to be AQ's own: AQ's App took
/// out the entry this operation recorded it enqueued at its expected head.
pub const MERGE_QUEUE_AQ_REMOVAL: &str = "merge_queue_aq_removal";

/// The retained evidence of a manual queue removal (`<diagnostic>: <detail>`).
fn queue_removal(
    operation: Uuid,
    pr: u64,
    head: &str,
    removal: crate::policy::QueueRemoval,
) -> Completion {
    use crate::policy::RemovalProvenance;
    let actor = removal.actor.as_deref().unwrap_or("unknown");
    let id = removal
        .actor_id
        .map_or_else(|| "unknown".to_owned(), |id| id.to_string());
    let mut detail = format!(
        "actor {actor} (GitHub user {id}) removed pull request #{pr} at head {head} at {} ms (GitHub clock), merge operation {operation};",
        removal.removed_at_ms
    );
    let diagnostic = match removal.provenance {
        RemovalProvenance::AqOperation { enqueued_at_ms } => {
            detail.push_str(&format!(
                " provenance AQ: this operation enqueued that head at {enqueued_at_ms} ms (GitHub clock) and AQ's App removed it"
            ));
            MERGE_QUEUE_AQ_REMOVAL
        }
        RemovalProvenance::Unknown => {
            detail.push_str(" provenance unknown: no AQ action of this operation is proven");
            MERGE_QUEUE_MANUAL_REMOVAL
        }
    };
    Completion {
        diagnostic: Some(diagnostic),
        detail: Some(detail),
        ..Completion::new("not_mergeable", json!({}))
    }
}

/// The task branch and the idempotency key for one operation on it.
#[derive(Clone, Copy)]
pub struct TaskOperation<'a> {
    pub operation: Uuid,
    pub target: &'a DeliveryTarget,
    pub task: Uuid,
}
impl<'a> TaskOperation<'a> {
    pub fn new(operation: Uuid, target: &'a DeliveryTarget, task: Uuid) -> Self {
        Self {
            operation,
            target,
            task,
        }
    }
}
pub struct OpenPullRequest<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub known_pr: Option<u64>,
    /// Finished pull requests of the task branch's earlier results, which a
    /// new result's pull request never reuses ([`Delivery::retired_pull_request`]).
    pub retired: &'a [u64],
    /// A new pull request is opened as a draft (a task agent's check run, P34).
    pub draft: bool,
}
#[derive(Clone, Copy)]
pub struct MergeGuard<'a> {
    pub method: MergeMethod,
    /// The pull request head the merge is pinned to.
    pub expected_head: &'a str,
    /// The result head, when a recorded refresh moved the pull request past
    /// it: the central branch is still there.
    pub result_head: Option<&'a str>,
    /// A base branch with a merge queue: when the merge began and whether its
    /// wait (Settings `delivery-limits.longest_merge_queue_wait_ms`) is over.
    pub queue: QueueWait<'a>,
    /// Settings `delivery-limits.check_log_bytes`, for the failed checks of a
    /// merge group the queue took the pull request out for.
    pub check_log_bytes: u64,
}
/// The commands, over a forge adapter and aq-git.
#[derive(Clone)]
pub struct Delivery {
    git: Arc<dyn GitPort>,
    github: Arc<dyn GitHubAdapter>,
    /// Where `branch.renumber_migrations` makes its scratch clone (`None`:
    /// the system's temporary directory).
    scratch: Option<std::path::PathBuf>,
}

/// The bounded, static reason aq-git did not publish, kept with the refused operation.
fn failure_diagnostic(failure: &git::GitFailure) -> &'static str {
    match (failure.code.as_str(), failure.message.as_str()) {
        ("operation_indeterminate", _) => "publication_indeterminate",
        ("rejected", "remote_rejected") => "remote_rejected",
        ("rejected", _) => "rejected",
        ("transport", _) => "git_transport",
        ("protocol", _) => "git_protocol",
        _ => "git_error",
    }
}

/// The bounded classes a refused push is recorded under. aq-git's own
/// classification (`publication_rejection_classification_v1`) is kept when it
/// names one of them; any other value it reports is `unknown`. Delivery adds
/// [`crate::queue_lock::MERGE_QUEUE_LOCKED`] from the forge, and
/// `unclassified` when neither says more. Never raw remote text.
pub fn rejection_class(class: &str) -> &'static str {
    [
        "non_fast_forward",
        "stale_lease",
        "hook_declined",
        "protected_branch",
        "permission",
        crate::queue_lock::MERGE_QUEUE_LOCKED,
        "unclassified",
    ]
    .into_iter()
    .find(|known| *known == class)
    .unwrap_or("unknown")
}

/// aq-git's class of a push the remote refused, when its answer carried one.
fn failure_rejection_class(failure: &git::GitFailure) -> Option<&'static str> {
    (failure.code == "rejected")
        .then(|| failure.details["rejection_class"].as_str())
        .flatten()
        .map(rejection_class)
}

fn lfs_failure(failure: &git::GitFailure) -> Option<&'static str> {
    [
        "lfs_object_unavailable",
        "lfs_object_corrupt",
        "lfs_credentials_unavailable",
        "lfs_grant_revoked",
        "lfs_remote_denied",
        "lfs_remote_unavailable",
    ]
    .into_iter()
    .find(|code| *code == failure.code)
}

impl Delivery {
    /// Exact original aq-git journal, bounded to structured diagnostics. Never resends publish.
    /// aq-git's own `operation_not_found` answer is `absent`: it holds no journal of that
    /// operation. Any other failed read stays `unavailable`.
    pub async fn inspect_publication(
        &self,
        target: &DeliveryTarget,
        operation: Uuid,
        task: Uuid,
        old: Option<&str>,
        source: &str,
    ) -> Value {
        self.inspect_publication_from(
            TaskOperation::new(operation, target, task),
            old,
            source,
            None,
        )
        .await
    }

    pub(crate) async fn inspect_publication_from(
        &self,
        branch: TaskOperation<'_>,
        old: Option<&str>,
        head: &str,
        candidate: Option<CheckpointCandidate<'_>>,
    ) -> Value {
        let TaskOperation {
            operation,
            target,
            task,
        } = branch;
        let reference = task_branch(task);
        let result = match candidate {
            Some(candidate) => {
                self.git
                    .inspect_checkpoint_publication(
                        operation,
                        &target.git,
                        &reference,
                        old,
                        candidate,
                    )
                    .await
            }
            None => {
                self.git
                    .inspect_publication(operation, &target.git, &reference, old, head)
                    .await
            }
        };
        match result {
            Ok(journal) => journal,
            Err(failure) if failure.code == "operation_not_found" => {
                json!({"state":"absent","operation_id":operation,
                "required_action":"aq-git holds no journal of this operation. It does not prove any other operation of the result never pushed."})
            }
            Err(failure) => {
                json!({"state":"unavailable","failure":failure_diagnostic(&failure),"required_action":"Operator must inspect the original aq-git operation; absence of this read is not proof of absence of a push."})
            }
        }
    }

    pub(crate) async fn prepare_checkpoint(
        &self,
        target: &DeliveryTarget,
        candidate: CheckpointCandidate<'_>,
        handle: Uuid,
    ) -> Result<(), GitFailure> {
        self.git
            .prepare_checkpoint(candidate.id, &target.git, candidate.head, handle)
            .await
    }
    /// Reconcile only pending dispatched/indeterminate records of the bound original journal.
    pub async fn reconcile_publication(
        &self,
        target: &DeliveryTarget,
        operation: Uuid,
        original: Uuid,
        source: &str,
        journal: &Value,
    ) -> Value {
        if journal["published"] == true {
            return json!({"state":"published","head":source,"caused_by_this_operation":false,"receipt":"original_journal"});
        }
        if journal["status"] == "complete" && journal["outcome"] == "rejected" {
            return json!({"state":"held","reason":"publication_rejected","required_action":"Inspect the bound original rejection class. Any remote-policy or publisher permission correction and any retry require a separate operator decision. Do not force, release or replace work."});
        }
        if journal["status"] != "pending"
            || !matches!(
                journal["phase"].as_str(),
                Some("dispatched" | "indeterminate")
            )
        {
            return json!({"state":"held","reason":"publisher_inspection_required","required_action":"Read the bound original publisher journal. Unavailable evidence proves neither rejection nor acceptance; no retry, release or replacement is authorized."});
        }
        let Some(generation) = journal["generation"].as_u64().filter(|n| *n > 0) else {
            return json!({"state":"held","reason":"journal_generation_missing"});
        };
        self.git
            .reconcile_publication(operation, &target.git, original, generation, source)
            .await
            .unwrap_or_else(|_| json!({"state":"held","reason":"operation_indeterminate"}))
    }
    /// Confirm the exact result is on the forge or the existing publish lease is usable.
    pub async fn publish_lease_usable(
        &self,
        target: &DeliveryTarget,
        task: Uuid,
        head: &str,
        expected_old: Option<&str>,
    ) -> bool {
        match self
            .github
            .branch_head(&target.github, &task_branch(task))
            .await
        {
            Ok(Some(observed)) => observed == head || expected_old == Some(observed.as_str()),
            Ok(None) => expected_old.is_none(),
            Err(_) => false,
        }
    }

    /// The head the forge's branch of `task` is at now (`None`: no such branch), a read.
    pub async fn observe_task_branch(
        &self,
        target: &DeliveryTarget,
        task: Uuid,
    ) -> Result<Option<String>, ()> {
        let branch = task_branch(task);
        self.github
            .branch_head(&target.github, &branch)
            .await
            .map_err(|_| ())
    }

    /// Remove pull request `pr` from the target's merge queue. A merge gate
    /// that refuses a result after AQ enqueued it must withdraw that entry,
    /// or the queue lands the held result anyway. `Ok(false)`: it was not
    /// queued (nothing removed). `Err`: the forge could not be asked; the
    /// caller keeps the merge pending and asks again.
    pub async fn withdraw_from_queue(&self, target: &DeliveryTarget, pr: u64) -> Result<bool, ()> {
        self.github
            .dequeue(&target.github, pr)
            .await
            .map_err(|error| {
                tracing::warn!(pull_request = pr, %error, "could not withdraw a held merge from the merge queue");
            })
    }

    /// The forge adapter, for reads outside the catalog commands.
    pub(crate) fn forge(&self) -> &dyn GitHubAdapter {
        self.github.as_ref()
    }

    /// The central aq-git port, for calls outside the catalog commands.
    pub(crate) fn git_port(&self) -> &dyn GitPort {
        self.git.as_ref()
    }

    pub fn new(git: Arc<dyn GitPort>, github: Arc<dyn GitHubAdapter>) -> Self {
        Self {
            git,
            github,
            scratch: None,
        }
    }

    /// The same commands, making scratch clones under `dir`.
    pub fn with_scratch(self, dir: impl Into<std::path::PathBuf>) -> Self {
        Self {
            scratch: Some(dir.into()),
            ..self
        }
    }

    /// `main.sync`: syncs the default branch from the forge into central
    /// aq-git, retains its head, and tells the head.
    pub async fn main_sync(&self, operation: Uuid, target: &DeliveryTarget) -> Step {
        Step::Done(
            match self
                .git
                .retain_ref(operation, &target.git, &target.main_ref())
                .await
            {
                Ok(retained) => Completion::new("synced", json!({"head": retained.head})),
                Err(_) => Completion::refused("unreachable"),
            },
        )
    }

    /// `branch.publish`: pushes `aq/<task>` from central aq-git to the forge
    /// under the same name. `expected_old` is the lease, the head the forge's
    /// branch was last published at (`None` when it was never).
    pub async fn branch_publish(
        &self,
        branch: TaskOperation<'_>,
        expected_old: Option<&str>,
        expected_source: Option<&str>,
    ) -> Step {
        self.branch_publish_from(branch, expected_old, expected_source, None)
            .await
    }

    pub(crate) async fn branch_publish_from(
        &self,
        branch: TaskOperation<'_>,
        expected_old: Option<&str>,
        expected_source: Option<&str>,
        candidate: Option<CheckpointCandidate<'_>>,
    ) -> Step {
        let TaskOperation {
            operation,
            target,
            task,
        } = branch;
        let reference = task_branch(task);
        let published = match candidate {
            Some(candidate) => {
                self.git
                    .publish_checkpoint(operation, &target.git, &reference, expected_old, candidate)
                    .await
            }
            None => {
                self.git
                    .publish_ref(
                        operation,
                        &target.git,
                        &reference,
                        expected_old,
                        expected_source,
                    )
                    .await
            }
        };
        let step = match published {
            Ok(RefPublication::Published { head }) => {
                return Step::Done(Completion::new("published", json!({"head": head})));
            }
            Ok(RefPublication::NoRef) => return Step::Done(Completion::refused("no_branch")),
            Ok(RefPublication::Moved) => Completion::new("conflict", json!({})),
            Err(e) => Completion {
                diagnostic: Some(failure_diagnostic(&e)),
                lfs_failure: lfs_failure(&e),
                rejection_class: failure_rejection_class(&e),
                ..Completion::refused("unreachable")
            },
        };
        // An answer that is not a publication does not prove the exact result is absent: the
        // push may have landed before its answer was lost or its lease moved. Observe the
        // forge and recover that receipt instead of refusing, and never push again.
        if let Some(source) = expected_source
            && let Some(receipt) = self.observe_publication(target, task, source).await
        {
            return Step::Done(Self::observed_publication_completion(source, &receipt));
        }
        Step::Done(step)
    }

    /// `pull_request.open`: opens the pull request of the task's branch
    /// against the default branch, or finds the one that is open.
    pub async fn pull_request_open(
        &self,
        target: &DeliveryTarget,
        task: Uuid,
        request: OpenPullRequest<'_>,
    ) -> Step {
        let OpenPullRequest {
            title,
            body,
            known_pr,
            retired,
            draft,
        } = request;
        // Older frozen requests may still name a retired PR as the cached PR.
        let known_pr = known_pr.filter(|number| !retired.contains(number));
        let branch = task_branch(task);
        let branches = (short(&branch), target.default_branch.as_str());
        let opened = match known_pr {
            Some(pr) => self.github.pull_request(&target.github, pr).await,
            None if draft => {
                self.github
                    .open_draft_or_find(&target.github, branches, (title, body), retired)
                    .await
            }
            None => {
                self.github
                    .open_or_find_after(&target.github, branches, (title, body), retired)
                    .await
            }
        };
        Step::Done(match opened {
            Ok(pr) if pr.state == PullRequestState::Open => {
                Completion::new("opened", json!({"number": pr.number, "url": pr.url})).with(
                    PullRequestObserved {
                        number: pr.number,
                        url: Some(pr.url),
                        state: "open",
                        mergeable: "unknown",
                        checks_state: "none",
                        checks_failed: vec![],
                        checks_head: None,
                        hold_head: None,
                        required_progress: None,
                        checks_log: None,
                    },
                )
            }
            Ok(pr) => Completion::refused("unreachable").with(PullRequestObserved {
                number: pr.number,
                url: Some(pr.url),
                state: if pr.state == PullRequestState::Merged {
                    "merged"
                } else {
                    "closed"
                },
                mergeable: "unknown",
                checks_state: "none",
                checks_failed: vec![],
                checks_head: None,
                hold_head: None,
                required_progress: None,
                checks_log: None,
            }),
            Err(GitHubApiError::Invalid { .. }) => {
                // GitHub also uses 422 for other validation failures.
                if known_pr.is_none()
                    && matches!(self.observe_task_branch(target, task).await, Ok(None))
                {
                    Completion::refused("not_published")
                } else {
                    Completion::pull_request_validation_failed()
                }
            }
            Err(_) => Completion::refused("unreachable"),
        })
    }

    /// Read the forge PR and verify its exact revision and destination.
    pub async fn pull_request_at(
        &self,
        target: &DeliveryTarget,
        number: u64,
        head: &str,
    ) -> crate::github::GitHubResult<Option<crate::policy::PullRequest>> {
        let pr = self.github.pull_request(&target.github, number).await?;
        Ok(
            (pr.number == number && pr.head_sha == head && pr.base_branch == target.default_branch)
                .then_some(pr),
        )
    }

    /// Read a numbered PR, excluding forks. This is an observation only,
    /// never a receipt that a retained result was delivered.
    pub async fn task_pull_request(
        &self,
        target: &DeliveryTarget,
        number: u64,
    ) -> crate::github::GitHubResult<Option<crate::TaskPullRequest>> {
        self.github
            .delivery_pull_request(&target.github, number)
            .await
    }

    /// Read external merge evidence without issuing a merge request.
    pub async fn verified_external_merge(
        &self,
        target: &DeliveryTarget,
        number: u64,
        head: &str,
    ) -> crate::github::GitHubResult<Option<crate::policy::PullRequest>> {
        Ok(self
            .pull_request_at(target, number, head)
            .await?
            .filter(|pr| pr.state == PullRequestState::Merged))
    }

    /// `pull_request.merge`: merges with `method` if the head is still
    /// `expected_head_sha`, then deletes the task's branch on the remote and in
    /// central aq-git. A merge that is already done is not done twice, so a
    /// retry after a failed deletion only deletes.
    pub async fn pull_request_merge(
        &self,
        scope: TaskOperation<'_>,
        pr: u64,
        guard: MergeGuard<'_>,
    ) -> Step {
        match self
            .merge_on_github(
                scope.target,
                (scope.operation, pr),
                guard,
                &mut MergeObservation::default(),
            )
            .await
        {
            MergeAttempt::Confirmed(_) => {}
            MergeAttempt::Unconfirmed(step) => return step,
            MergeAttempt::Enqueued(_) => {
                return Step::Retry("enqueued in the merge queue".into());
            }
            // Without the host's records there is no earlier retry to know of.
            MergeAttempt::InvalidMergeCommit(_) => {
                return Step::Done(Completion::invalid_merge_commit_unrecovered(
                    "no durable queue recovery is available for this merge".into(),
                ));
            }
            MergeAttempt::QueueReady => return Step::Retry("the merge queue is ready".into()),
            MergeAttempt::EnqueueDeferred => {
                return Step::Retry("the queue state is not confirmed".into());
            }
        }
        let central = guard.result_head.unwrap_or(guard.expected_head);
        self.finish_merge(scope, pr, (central, guard.expected_head))
            .await
    }

    async fn merge_on_github(
        &self,
        target: &DeliveryTarget,
        (operation, pr): (Uuid, u64),
        guard: MergeGuard<'_>,
        observation: &mut MergeObservation,
    ) -> MergeAttempt {
        let MergeGuard {
            method,
            expected_head,
            queue,
            check_log_bytes,
            ..
        } = guard;
        let done = |completion| MergeAttempt::Unconfirmed(Step::Done(completion));
        observation.verify_migrations = true;
        let merged = self
            .github
            .merge_observed(
                &target.github,
                pr,
                method,
                expected_head,
                &target.default_branch,
                queue,
                observation,
            )
            .await;
        match merged {
            Ok(MergeOutcome::Merged { sha })
                if object_id(&sha) && sha.bytes().any(|b| b != b'0') =>
            {
                MergeAttempt::Confirmed(sha)
            }
            Ok(MergeOutcome::Merged { .. }) => MergeAttempt::Unconfirmed(Step::Retry(
                "GitHub did not report a valid merge SHA".into(),
            )),
            Ok(MergeOutcome::Behind) => done(Completion::behind_base()),
            Ok(MergeOutcome::Conflict) => done(Completion::new("conflict", json!({}))),
            Ok(MergeOutcome::MigrationOrderConflict { message }) => done(Completion {
                diagnostic: Some("migration_order_conflict"),
                detail: Some(message),
                ..Completion::new("conflict", json!({}))
            }),
            Ok(MergeOutcome::NotMergeable { message })
                if !matches!(queue.action, crate::policy::QueueAction::Normal) =>
            {
                done(Completion::invalid_merge_commit_unrecovered(message))
            }
            Ok(MergeOutcome::QueueRemovedManually { removal }) => {
                done(queue_removal(operation, pr, expected_head, removal))
            }
            Ok(MergeOutcome::NotMergeable { .. }) => {
                done(Completion::new("not_mergeable", json!({})))
            }
            Ok(MergeOutcome::Queued) => {
                MergeAttempt::Unconfirmed(Step::Retry("in the merge queue".into()))
            }
            Ok(MergeOutcome::Enqueued { enqueued_at_ms }) => MergeAttempt::Enqueued(enqueued_at_ms),
            // Live 2026-11-30 (museum #92): refused only while required
            // checks ran is no reason to hold the result. The request's
            // merge wait bounds this; past it the adapter says NotMergeable.
            Ok(MergeOutcome::ChecksPending { .. }) => {
                MergeAttempt::Unconfirmed(Step::Retry("required checks have not concluded".into()))
            }
            // The pull request is fine alone but not on the base the queue
            // built. 2.10.0's merge has no failed outcome, so it answers
            // conflict and records the failed checks; the delivery playbook
            // reads them (`failed_checks_head`) and returns `checks_failed`.
            Ok(MergeOutcome::ChecksFailed { names, merge_group }) => {
                let log = match merge_group {
                    Some(group) if check_log_bytes > 0 && !names.is_empty() => self
                        .github
                        .failed_check_log(&target.github, &group, &names, check_log_bytes)
                        .await
                        .ok()
                        .flatten(),
                    _ => None,
                };
                done(Self::merge_group_failed(pr, expected_head, &names, log))
            }
            Ok(MergeOutcome::InvalidMergeCommit(removal)) => {
                MergeAttempt::InvalidMergeCommit(removal)
            }
            Ok(MergeOutcome::QueueReady) => MergeAttempt::QueueReady,
            Ok(MergeOutcome::EnqueueDeferred) => MergeAttempt::EnqueueDeferred,
            Ok(MergeOutcome::Refused { reason, .. }) => done(match reason {
                MergeRefusal::HeadMoved => Completion::merge_head_changed(),
                MergeRefusal::Closed => Completion::refused("no_pull_request"),
                MergeRefusal::Invalid => Completion::new("not_mergeable", json!({})),
            }),
            Err(GitHubApiError::NotFound) => done(Completion::refused("no_pull_request")),
            Err(GitHubApiError::ChecksUnavailable(detail)) => done(Completion {
                diagnostic: Some("github_checks_unavailable"),
                detail: Some(detail.to_string()),
                ..Completion::new("not_mergeable", json!({}))
            }),
            // On replay the adapter reads the PR and checks its head before any PUT.
            // A rate limit is transient: it retries (paced) instead of a final `unreachable`.
            Err(
                error @ (GitHubApiError::Transport(_)
                | GitHubApiError::Protocol(_)
                | GitHubApiError::Retryable { .. }
                | GitHubApiError::Status {
                    status: 500..=599, ..
                }),
            ) => MergeAttempt::Unconfirmed(Step::Retry(format!(
                "recheck the pull request: {}",
                error.code()
            ))),
            Err(_) => done(Completion::refused("unreachable")),
        }
    }

    /// `conflict`, with the failed merge group checks in the pull request fact.
    /// The log is kept for the head the group tested, the pull request's.
    fn merge_group_failed(
        pr: u64,
        head: &str,
        names: &[String],
        log: Option<String>,
    ) -> Completion {
        Completion {
            diagnostic: Some("merge_group_failed"),
            ..Completion::new("conflict", json!({}))
        }
        .with(PullRequestObserved {
            number: pr,
            url: None,
            state: "open",
            mergeable: "unknown",
            checks_state: "failed",
            checks_failed: names
                .iter()
                .take(FAILED_NAMES)
                .map(|n| n.chars().take(NAME_BYTES).collect())
                .collect(),
            checks_head: Some(head.to_owned()),
            hold_head: None,
            required_progress: None,
            checks_log: log.map(|tail| CheckLog {
                head: head.to_owned(),
                tail,
            }),
        })
    }

    /// Deletes the task branch, in central aq-git under the lease `central`
    /// and on the forge under `forge`; they differ after a branch refresh.
    async fn delete_task_branch(
        &self,
        scope: TaskOperation<'_>,
        (central, forge): (Option<&str>, Option<&str>),
    ) -> Result<RefDeletion, GitFailure> {
        let (repo, branch) = (&scope.target.git, task_branch(scope.task));
        if central != forge {
            // An absent central ref holds any lease, so a replay passes this.
            self.git
                .delete_central_ref(Uuid::new_v4(), repo, &branch, central)
                .await?;
        }
        self.git
            .delete_ref(scope.operation, repo, &branch, forge)
            .await
    }

    async fn finish_merge(
        &self,
        scope: TaskOperation<'_>,
        pr: u64,
        (central, forge): (&str, &str),
    ) -> Step {
        if let Err(e) = self
            .delete_task_branch(scope, (Some(central), Some(forge)))
            .await
        {
            return Step::Retry(format!("the merged branch is not deleted yet: {e}"));
        }
        Step::Done(
            Completion::new("merged", json!({})).with(PullRequestObserved {
                number: pr,
                url: None,
                state: "merged",
                mergeable: "unknown",
                checks_state: "passed",
                checks_failed: vec![],
                checks_head: None,
                hold_head: None,
                required_progress: None,
                checks_log: None,
            }),
        )
    }

    /// `pull_request.rerun_checks` (P36): reruns the failed GitHub Actions
    /// jobs of the head pull request `pr` has now. A requested rerun records
    /// that head's checks as pending again, so `failed_checks_head` clears and
    /// the next check wait reads the new run.
    pub async fn rerun_checks(&self, target: &DeliveryTarget, pr: u64) -> Step {
        let pull = match self.github.pull_request(&target.github, pr).await {
            Ok(pull) if pull.state == PullRequestState::Open => pull,
            Ok(_) | Err(GitHubApiError::NotFound) => {
                return Step::Done(Completion::refused("no_pull_request"));
            }
            Err(error) => return Step::Retry(format!("read the pull request: {}", error.code())),
        };
        match self
            .github
            .rerun_failed_jobs(&target.github, &pull.head_sha)
            .await
        {
            Ok(crate::policy::Rerun::NothingToRerun) => {
                Step::Done(Completion::new("nothing_to_rerun", json!({})))
            }
            Ok(crate::policy::Rerun::Requested) => {
                let mut seen = PullRequestObserved::from_pull(&pull);
                seen.checks_state = "pending";
                seen.checks_head = Some(pull.head_sha.clone());
                Step::Done(Completion::new("requested", json!({})).with(seen))
            }
            Err(
                error @ (GitHubApiError::Transport(_)
                | GitHubApiError::Retryable { .. }
                | GitHubApiError::Status {
                    status: 500..=599, ..
                }),
            ) => Step::Retry(format!("rerun the failed jobs: {}", error.code())),
            Err(error) => Step::Done(Completion {
                diagnostic: Some("rerun_refused"),
                detail: Some(error.to_string()),
                ..Completion::refused("unreachable")
            }),
        }
    }

    /// `pull_request.close`: closes the pull request without merging it and
    /// deletes the task's branch on the remote and in central aq-git.
    pub async fn pull_request_close(&self, scope: TaskOperation<'_>, pr: u64) -> Step {
        self.close_result(scope, pr, (None, None)).await
    }
    async fn close_result(
        &self,
        scope: TaskOperation<'_>,
        pr: u64,
        leases: (Option<&str>, Option<&str>),
    ) -> Step {
        let target = scope.target;
        let closed = match self.github.close(&target.github, pr).await {
            Ok(p) => p,
            // No such pull request: nothing is open, which is what was asked.
            Err(GitHubApiError::NotFound) => crate::policy::PullRequest {
                number: pr,
                url: String::new(),
                head_sha: String::new(),
                base_branch: target.default_branch.clone(),
                base_sha: String::new(),
                state: PullRequestState::Closed,
                mergeability: Mergeability::Blocked,
            },
            Err(e) => return Step::Retry(format!("the forge did not close it: {}", e.code())),
        };
        if let Err(e) = self.delete_task_branch(scope, leases).await {
            return Step::Retry(format!("the branch is not deleted yet: {e}"));
        }
        Step::Done(
            Completion::new("closed", json!({})).with(PullRequestObserved {
                number: pr,
                url: (!closed.url.is_empty()).then_some(closed.url),
                state: "closed",
                mergeable: "unknown",
                checks_state: "none",
                checks_failed: vec![],
                checks_head: None,
                hold_head: None,
                required_progress: None,
                checks_log: None,
            }),
        )
    }
}

/// One step of a running operation: its completion if it has one, and the
/// pull request as the step found it.
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub step: Option<Step>,
    pub observed: Option<PullRequestObserved>,
    pub refreshed: Option<Refreshed>,
}

/// What a command whose project is no longer bound answers: there is nothing
/// to deliver, to wait for or to close.
pub fn without_target(command: &str) -> Step {
    Step::Done(match command {
        "main.sync" => Completion::refused("unknown_project"),
        "pull_request.await_checks" | "pull_request.close" => Completion::closed(),
        _ => Completion::refused("unknown_task"),
    })
}

/// What a command answers when no forge or no central git is configured;
/// `None` keeps it waiting (a check wait ends at its deadline).
pub fn without_delivery(command: &str) -> Option<Step> {
    match command {
        "pull_request.await_checks" => None,
        "pull_request.close" => Some(Step::Retry("delivery is not configured".into())),
        _ => Some(Step::Done(Completion::refused("unreachable"))),
    }
}

fn merge_method(method: &str) -> MergeMethod {
    match method {
        "squash" => MergeMethod::Squash,
        "rebase" => MergeMethod::Rebase,
        _ => MergeMethod::Merge,
    }
}

/// `text` cut to at most `bytes` bytes at a character boundary.
pub fn bounded_text(text: &str, bytes: usize) -> &str {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::bounded_text;

    #[test]
    fn text_is_cut_at_a_character_boundary() {
        assert_eq!(bounded_text("abc", 8), "abc");
        assert_eq!(bounded_text("abcdef", 3), "abc");
        // "é" is two bytes: a cut inside it backs up.
        assert_eq!(bounded_text("aé", 2), "a");
        assert_eq!(bounded_text("aé", 3), "aé");
    }
}
