//! Epic 0 (spec 0016 §6.2-6.3): the pull-request operations the delivery
//! playbook commands call. Mechanism only: each operation makes the GitHub
//! calls it needs once and reports a typed fact or outcome. Nothing here
//! retries, waits or decides; the playbook does.
use super::{ChecksState, UnconfiguredGitHub};
use crate::github::{GitHubApiError, GitHubResult};
use serde::{Deserialize, Serialize};

/// A GitHub repository, `owner/name`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitHubRepository {
    pub owner: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestState {
    Open,
    Closed,
    Merged,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    /// The PR's web URL (`html_url`).
    pub url: String,
    pub head_sha: String,
    pub base_branch: String,
    pub base_sha: String,
    pub state: PullRequestState,
    pub mergeability: Mergeability,
}

/// A pull request in the delivery repository, including its head branch and
/// its merge commit when merged.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskPullRequest {
    pub pull_request: PullRequest,
    /// The short head branch name.
    pub head_branch: String,
    /// GitHub's `merge_commit_sha` of a merged pull request.
    pub merge_sha: Option<String>,
}

/// A merged pull request whose commits include a given commit, as the
/// forge's commit association and detail read report it (task 27bbf312).
/// It may come from any branch, including another task's or a fork's.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommitPullRequest {
    pub pull_request: PullRequest,
    /// The short head branch name.
    pub head_branch: String,
    /// The head repository's `owner/name`; `None` when the forge omits it
    /// (a deleted fork).
    pub head_repository: Option<String>,
    /// GitHub's `merge_commit_sha` of the merged pull request.
    pub merge_sha: Option<String>,
}

/// Whether a branch is protected (classic protection or an active ruleset),
/// and the check names that protection requires before a merge.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BaseProtection {
    pub protected: bool,
    pub required_checks: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct ComparedCommit {
    pub sha: String,
    pub parents: Vec<CommitOid>,
    pub author: Option<CommitAuthor>,
    pub committer: Option<CommitAuthor>,
    pub commit: ComparedCommitMetadata,
}

#[derive(Debug, Deserialize)]
pub struct CommitOid {
    pub sha: String,
}

#[derive(Debug, Deserialize)]
pub struct CommitAuthor {
    pub id: u64,
}

#[derive(Debug, Deserialize)]
pub struct ComparedCommitMetadata {
    pub verification: Option<CommitVerification>,
}

#[derive(Debug, Deserialize)]
pub struct CommitVerification {
    pub verified: bool,
    pub reason: String,
}

#[derive(Debug, Deserialize)]
pub struct CommitComparison {
    pub ahead_by: usize,
    pub behind_by: usize,
    pub merge_base_commit: CommitOid,
    pub commits: Vec<ComparedCommit>,
}

impl CommitComparison {
    pub fn descends_from(&self, head: &str) -> bool {
        self.ahead_by > 0 && self.behind_by == 0 && self.merge_base_commit.sha == head
    }
}

/// Check results for a PR's current head.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Checks {
    /// `failed` when any counted check failed, else `pending` when any is
    /// pending or a required one has not reported, else `passed`.
    pub state: ChecksState,
    /// Names of the counted checks that failed, sorted.
    pub failed: Vec<String>,
    /// The required names that were applied: the explicit list when one was
    /// given, else what branch protection and rulesets require on the base
    /// branch. Empty means every reported check counts.
    pub required: Vec<String>,
    /// The same pull request observation that selected the check head and base.
    pub pull_request: PullRequest,
    /// The base branch's rules require a merge queue: a head behind its base
    /// needs no refresh, the queue merges it onto the base it builds.
    pub merge_queue: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_progress: Option<CheckProgress>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckProgress {
    pub passed: usize,
    pub total: usize,
    /// At least one required check actually reported a pending state.
    pub running: bool,
}

#[derive(Default)]
pub struct MergeObservation {
    pub pull: Option<PullRequest>,
    pub queue_entry: Option<QueueEntry>,
    /// Display only. GitHub can report the merge group's commit on a live
    /// entry. This never supplies enqueue timing or authorizes a retry.
    pub queue_membership: Option<QueueEntry>,
    pub required_progress: Option<CheckProgress>,
    /// Delivery checks the migration catalog immediately before a forge write.
    pub verify_migrations: bool,
    /// Present when the merge runs under the durable task admission lock.
    pub dispatch: Option<crate::admission_holds::MergeDispatch>,
}

impl MergeObservation {
    pub(crate) async fn reserve_dispatch(&self) -> GitHubResult<bool> {
        match &self.dispatch {
            Some(dispatch) => dispatch.reserve().await.map_err(|_| {
                GitHubApiError::Protocol("could not reserve the merge dispatch".into())
            }),
            None => Ok(true),
        }
    }
}

pub struct QueueEntry {
    pub position: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mergeability {
    Clean,
    Conflict,
    /// The head needs to incorporate changes from the base.
    Behind,
    /// Protection, a draft, or a PR that is no longer open.
    Blocked,
    /// GitHub has not computed it yet; a later read may answer.
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}
impl MergeMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MergeRefusal {
    /// The PR head is not the expected SHA (GitHub 409, or seen before merging).
    HeadMoved,
    /// The PR is closed without being merged.
    Closed,
    /// GitHub refused the request itself (422), for example a merge method
    /// the repository does not allow.
    Invalid,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum MergeOutcome {
    /// Merged, now or earlier at the expected head; `sha` is the merge commit.
    Merged {
        sha: String,
    },
    Conflict,
    MigrationOrderConflict {
        message: String,
    },
    /// GitHub positively observed that the tracked head is behind its base.
    Behind,
    /// GitHub 405: not mergeable now (protection, pending checks, ...), or
    /// the merge queue took it out for a reason other than a conflict or
    /// failed checks.
    NotMergeable {
        message: String,
    },
    /// GitHub recorded an explicit removal from the merge queue, with what
    /// is known about who made it.
    QueueRemovedManually {
        removal: QueueRemoval,
    },
    /// In the base branch's merge queue: enqueued now or earlier. Look again.
    Queued,
    /// This look enqueued the pull request at the expected head, and GitHub
    /// answered with the entry's own enqueue time (GitHub's clock). The caller
    /// keeps it with the operation and passes it back as
    /// [`QueueWait::enqueued_at_ms`]. Look again, as for [`Self::Queued`].
    Enqueued {
        enqueued_at_ms: i64,
    },
    /// GitHub refused the merge (or the enqueue) while the checks the base
    /// requires on the head have not all concluded and none failed. Look
    /// again; the merge wait's deadline ends it as `NotMergeable`.
    ChecksPending {
        message: String,
    },
    /// The merge queue took it out because required checks failed on its
    /// merge group commit `merge_group` (`None` when GitHub shows no run).
    ChecksFailed {
        names: Vec<String>,
        merge_group: Option<String>,
    },
    /// The merge queue took it out with `invalid_merge_commit`: GitHub could
    /// not make a valid merge group commit for the open pull request at the
    /// expected head, which does not conflict (incident 2026-12-07, #463).
    /// Not a judgement of the pull request: the delivery commands refresh it
    /// onto its current base once an unchanged retry also failed.
    InvalidMergeCommit(InvalidQueueRemoval),
    /// The queue is empty and the last event is the invalid commit removal
    /// that this recovery is acting on.
    QueueReady,
    /// A newer or incomplete queue snapshot prevented sending the enqueue.
    EnqueueDeferred,
    Refused {
        reason: MergeRefusal,
        message: String,
    },
}

/// The GitHub timeline event that anchors an invalid merge-commit recovery.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InvalidQueueRemoval {
    pub id: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum QueueAction<'a> {
    #[default]
    Normal,
    Observe(&'a InvalidQueueRemoval),
    Enqueue(&'a InvalidQueueRemoval),
}

/// What a merge into a branch that requires a merge queue needs besides the
/// head: when the operation began, so that only a removal from the queue
/// after it counts, and whether the deadline for a new enqueue has passed.
/// The deadline never takes a live entry out of the queue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueWait<'a> {
    /// The host's clock when the operation was accepted: the fallback bound
    /// for which queue events count, until the operation has enqueued.
    pub since_ms: i64,
    pub give_up: bool,
    /// GitHub's `enqueuedAt` for this operation's own enqueue at its expected
    /// head, as the operation recorded it durably ([`MergeOutcome::Enqueued`]).
    /// When known, queue events count from it on GitHub's clock, so neither a
    /// restart nor clock skew between the host and GitHub moves the bound.
    pub enqueued_at_ms: Option<i64>,
    /// AQ's own GitHub App bot user ID (Settings
    /// `delivery-limits.pr_head_owner_id`, frozen with the operation).
    pub aq_actor_id: Option<u64>,
    /// Recovery acts on one invalid removal and observes ambiguous writes without resending.
    pub action: QueueAction<'a>,
}

/// A removal from the merge queue that GitHub recorded as `manual`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueueRemoval {
    /// The removal's actor login, as GitHub names it.
    pub actor: Option<String>,
    /// The actor's GitHub user ID, when GitHub reports one.
    pub actor_id: Option<u64>,
    /// When GitHub recorded the removal (GitHub's clock).
    pub removed_at_ms: i64,
    pub provenance: RemovalProvenance,
}

/// Who took a pull request out of the merge queue, as far as evidence shows.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemovalProvenance {
    /// AQ's own App removed the entry this very operation enqueued at its
    /// expected head: the actor's user ID is AQ's App ID and the operation
    /// recorded the enqueue (GitHub's `enqueuedAt`) at or before the removal.
    AqOperation { enqueued_at_ms: i64 },
    /// No such proof: an owner's removal, or AQ's without a durable record.
    /// An actor login or an elapsed deadline alone never proves AQ made it.
    Unknown,
}

/// What [`GitHubAdapter::rerun_failed_jobs`] did for a head (P36).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rerun {
    /// The failed workflow runs of the head were asked to run again.
    Requested,
    /// No workflow run of the head failed: nothing to rerun.
    NothingToRerun,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BranchDeletion {
    Deleted,
    /// GitHub reports no such branch: already gone, which is success.
    AlreadyAbsent,
}

/// Pull-request operations for the delivery playbook commands. Branch names
/// are short names (`aq/<task-id>`); a `refs/heads/` prefix is accepted.
/// Errors are [`GitHubApiError`]; rate limits
/// come back as `retryable` with the reset time.
#[async_trait::async_trait]
pub trait GitHubAdapter: Send + Sync {
    /// The open PR from `head_branch` into `base_branch`, or a new one.
    async fn open_or_find(
        &self,
        repo: &GitHubRepository,
        head_branch: &str,
        base_branch: &str,
        title: &str,
        body: &str,
    ) -> GitHubResult<PullRequest>;
    /// Read any open PR for this branch, including one targeting another base.
    async fn branch_open_pull_request(
        &self,
        _repo: &GitHubRepository,
        _head: &str,
    ) -> GitHubResult<Option<PullRequest>> {
        Err(GitHubApiError::Unconfigured)
    }
    /// Recover a fresh opening by its operation marker, even if it has since
    /// closed. Historical PRs belonging to other operations are never reused.
    async fn open_fresh_or_find(
        &self,
        _operation: uuid::Uuid,
        _repo: &GitHubRepository,
        _branches: (&str, &str),
        _text: (&str, &str),
    ) -> GitHubResult<PullRequest> {
        Err(GitHubApiError::Unconfigured)
    }
    /// [`Self::open_or_find`], skipping the pull requests `retired` names:
    /// finished pull requests of earlier results of the same task branch
    /// (task 5e6ef613). A new result of the branch gets a new pull request.
    async fn open_or_find_after(
        &self,
        repo: &GitHubRepository,
        (head_branch, base_branch): (&str, &str),
        (title, body): (&str, &str),
        retired: &[u64],
    ) -> GitHubResult<PullRequest> {
        let _ = retired;
        self.open_or_find(repo, head_branch, base_branch, title, body)
            .await
    }
    /// [`Self::open_or_find_after`], opening a new pull request as a draft
    /// (a task agent's check run, P34). An open pull request is found as is.
    async fn open_draft_or_find(
        &self,
        repo: &GitHubRepository,
        branches: (&str, &str),
        text: (&str, &str),
        retired: &[u64],
    ) -> GitHubResult<PullRequest> {
        self.open_or_find_after(repo, branches, text, retired).await
    }
    /// Replace the description of pull request `pr` with `body`.
    async fn describe(&self, _repo: &GitHubRepository, _pr: u64, _body: &str) -> GitHubResult<()> {
        Err(GitHubApiError::Unconfigured)
    }
    /// Mark a draft pull request ready for review; a ready one stays ready.
    async fn ready_for_review(&self, _repo: &GitHubRepository, _pr: u64) -> GitHubResult<()> {
        Err(GitHubApiError::Unconfigured)
    }
    /// Rerun the failed GitHub Actions workflow runs of commit `head_sha`
    /// (`rerun-failed-jobs`, P36). GitHub queues the new attempt when it answers.
    async fn rerun_failed_jobs(
        &self,
        _repo: &GitHubRepository,
        _head_sha: &str,
    ) -> GitHubResult<Rerun> {
        Err(GitHubApiError::Unconfigured)
    }
    /// One read of the PR: its state and head. Safe to poll.
    async fn pull_request(&self, repo: &GitHubRepository, pr: u64) -> GitHubResult<PullRequest>;
    /// Whether the branch backs an open draft PR in this repository.
    async fn branch_has_draft(
        &self,
        _repo: &GitHubRepository,
        _head_branch: &str,
    ) -> GitHubResult<bool> {
        Err(GitHubApiError::Unconfigured)
    }
    /// Leave one repair finding on the existing PR, keyed by the repair task.
    async fn repair_finding(
        &self,
        _repo: &GitHubRepository,
        _pr: u64,
        _repair: uuid::Uuid,
        _body: &str,
    ) -> GitHubResult<()> {
        Err(GitHubApiError::Unconfigured)
    }
    /// Read a numbered PR and its merge metadata. Both branches must belong
    /// to this repository. Missing PRs and PRs from forks return `None`.
    async fn delivery_pull_request(
        &self,
        _repo: &GitHubRepository,
        _pr: u64,
    ) -> GitHubResult<Option<TaskPullRequest>> {
        Err(GitHubApiError::Unconfigured)
    }
    /// The one merged pull request from `head_branch` into `base_branch`,
    /// read without any write. `None` when none of them merged; more than one
    /// merged pull request for the same branch is a protocol error.
    async fn merged_task_pull_request(
        &self,
        _repo: &GitHubRepository,
        _head_branch: &str,
        _base_branch: &str,
    ) -> GitHubResult<Option<TaskPullRequest>> {
        Err(GitHubApiError::Unconfigured)
    }
    /// The merged pull requests into `base_branch` whose commits include
    /// `sha`, read without any write. An empty list when the forge knows no
    /// such pull request; more than a bounded number is a protocol error.
    async fn commit_pull_requests(
        &self,
        _repo: &GitHubRepository,
        _sha: &str,
        _base_branch: &str,
    ) -> GitHubResult<Vec<CommitPullRequest>> {
        Err(GitHubApiError::Unconfigured)
    }
    /// Whether `branch` is protected, and the checks its protection requires.
    async fn base_protection(
        &self,
        _repo: &GitHubRepository,
        _branch: &str,
    ) -> GitHubResult<BaseProtection> {
        Err(GitHubApiError::Unconfigured)
    }
    /// Every reported check and commit status on the default branch head.
    async fn default_branch_checks(
        &self,
        _repo: &GitHubRepository,
        _branch: &str,
    ) -> GitHubResult<crate::default_branch_checks::HeadChecks> {
        Err(GitHubApiError::Unconfigured)
    }
    /// All reported checks, including the required App-pinned checks, on the
    /// current protected base. Used when reviewing an integrated revision.
    async fn protected_branch_checks(
        &self,
        _repo: &GitHubRepository,
        _branch: &str,
    ) -> GitHubResult<crate::default_branch_checks::HeadChecks> {
        Err(GitHubApiError::Unconfigured)
    }
    /// Check the PR head against base branch protection, rulesets, and any
    /// additional names supplied by the project.
    async fn checks(
        &self,
        repo: &GitHubRepository,
        pr: u64,
        required: Option<&[String]>,
    ) -> GitHubResult<Checks>;
    /// What the failed check runs named `failed` on `head_sha` show, redacted
    /// and at most `bytes` bytes in all: each run's name and page, then what
    /// failed in its log (failed tests, panics, compiler errors) or else the
    /// log's tail. `None` when the forge has no such run. A caller treats an
    /// error the same way: the check stays recorded as failed, without a log.
    async fn failed_check_log(
        &self,
        _repo: &GitHubRepository,
        _head_sha: &str,
        _failed: &[String],
        _bytes: u64,
    ) -> GitHubResult<Option<String>> {
        Ok(None)
    }
    /// Check the base branch and submit the merge with the expected head SHA,
    /// or, when the base branch requires a merge queue, enqueue it there and
    /// report its place ([`MergeOutcome::Queued`]) until it is merged or out.
    async fn merge(
        &self,
        repo: &GitHubRepository,
        pr: u64,
        method: MergeMethod,
        expected_head_sha: &str,
        expected_base: &str,
        queue: QueueWait<'_>,
    ) -> GitHubResult<MergeOutcome>;
    #[allow(clippy::too_many_arguments)]
    async fn merge_observed(
        &self,
        repo: &GitHubRepository,
        pr: u64,
        method: MergeMethod,
        expected_head_sha: &str,
        expected_base: &str,
        queue: QueueWait<'_>,
        observation: &mut MergeObservation,
    ) -> GitHubResult<MergeOutcome> {
        if !observation.reserve_dispatch().await? {
            return Ok(MergeOutcome::Queued);
        }
        self.merge(repo, pr, method, expected_head_sha, expected_base, queue)
            .await
    }
    async fn close(&self, repo: &GitHubRepository, pr: u64) -> GitHubResult<PullRequest>;
    /// Take the pull request out of its base branch's merge queue (GraphQL
    /// `dequeuePullRequest`). `false` when it had no queue entry, so nothing
    /// was removed.
    async fn dequeue(&self, _repo: &GitHubRepository, _pr: u64) -> GitHubResult<bool> {
        Err(GitHubApiError::Unconfigured)
    }
    /// Read queue membership alongside a verified REST pull request observation.
    async fn queue_membership(
        &self,
        _repo: &GitHubRepository,
        _pull: &PullRequest,
    ) -> GitHubResult<Option<QueueEntry>> {
        Err(GitHubApiError::Unconfigured)
    }
    /// Admit the exact head to the merge queue. Returns false if that head is
    /// already queued.
    async fn enqueue(
        &self,
        _repo: &GitHubRepository,
        _pr: u64,
        _expected_head_sha: &str,
    ) -> GitHubResult<bool> {
        Err(GitHubApiError::Unconfigured)
    }
    async fn branch_head(
        &self,
        _repo: &GitHubRepository,
        _branch: &str,
    ) -> GitHubResult<Option<String>> {
        Err(GitHubApiError::Unconfigured)
    }
    async fn delete_branch(
        &self,
        repo: &GitHubRepository,
        branch: &str,
    ) -> GitHubResult<BranchDeletion>;
    /// Asks GitHub to merge the base branch into the PR branch if its head is
    /// still `expected_head_sha`. GitHub makes the merge commit later.
    async fn update_branch(
        &self,
        _repo: &GitHubRepository,
        _pr: u64,
        _expected_head_sha: &str,
    ) -> GitHubResult<()> {
        Err(GitHubApiError::Unconfigured)
    }
    /// Refresh an approved task branch after an invalid queue commit. The
    /// adapter rechecks the source branch, base and removal before dispatch.
    async fn refresh_queue_branch(
        &self,
        _repo: &GitHubRepository,
        _pr: &PullRequest,
        _branch: &str,
        _removal: &InvalidQueueRemoval,
    ) -> GitHubResult<()> {
        Err(GitHubApiError::Unconfigured)
    }
    /// The parents of commit `sha`, in order.
    async fn commit_parents(
        &self,
        _repo: &GitHubRepository,
        _sha: &str,
    ) -> GitHubResult<Vec<String>> {
        Err(GitHubApiError::Unconfigured)
    }
    /// Compare immutable commits. When requested, include the complete ahead set.
    async fn compare_commits(
        &self,
        _repo: &GitHubRepository,
        _base: &str,
        _head: &str,
        _include_commits: bool,
    ) -> GitHubResult<CommitComparison> {
        Err(GitHubApiError::Unconfigured)
    }
    /// Where git fetches and pushes the repository, with the HTTP header that
    /// authenticates it (a secret, for git's environment only).
    async fn git_remote(
        &self,
        _repo: &GitHubRepository,
    ) -> GitHubResult<crate::migration_renumber::ForgeRemote> {
        Err(GitHubApiError::Unconfigured)
    }
}

/// Every operation refuses with `github_unconfigured`.
#[async_trait::async_trait]
impl GitHubAdapter for UnconfiguredGitHub {
    async fn open_or_find(
        &self,
        _: &GitHubRepository,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> GitHubResult<PullRequest> {
        Err(GitHubApiError::Unconfigured)
    }
    async fn pull_request(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        Err(GitHubApiError::Unconfigured)
    }
    async fn checks(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: Option<&[String]>,
    ) -> GitHubResult<Checks> {
        Err(GitHubApiError::Unconfigured)
    }
    async fn merge(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: MergeMethod,
        _: &str,
        _: &str,
        _: QueueWait<'_>,
    ) -> GitHubResult<MergeOutcome> {
        Err(GitHubApiError::Unconfigured)
    }
    async fn close(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        Err(GitHubApiError::Unconfigured)
    }
    async fn delete_branch(&self, _: &GitHubRepository, _: &str) -> GitHubResult<BranchDeletion> {
        Err(GitHubApiError::Unconfigured)
    }
}
