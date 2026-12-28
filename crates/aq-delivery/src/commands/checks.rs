use super::*;
use crate::policy::{Checks, PullRequest};
use std::ops::ControlFlow::{self, Break, Continue};
use std::time::Duration;

/// The branch refresh the host recorded for a wait's result head
/// (`request.refresh`): the head the last refresh was asked from, the base
/// commit it was behind, the merge commit GitHub made of them once seen, and
/// whether this wait may ask for one now (`None`: a behind head is a
/// conflict, as it is without a refresh). `retried`: `task.retry` reran the
/// held result this wait is for (task d5ee42e1), so failed required checks on
/// a head that lacks the base's current head ask for a refresh as well.
#[derive(Clone, Copy)]
pub struct Refresh<'a> {
    pub from: Option<&'a str>,
    pub base: Option<&'a str>,
    pub merged: Option<&'a str>,
    pub allow: Option<bool>,
    pub retried: bool,
}
impl<'a> Refresh<'a> {
    pub(super) fn from_request(refresh: &'a Value) -> Self {
        Self {
            from: refresh["from"].as_str(),
            base: refresh["base"].as_str(),
            merged: refresh["merged"].as_str(),
            allow: refresh["allow"].as_bool(),
            retried: refresh["retried"].as_bool().unwrap_or(false),
        }
    }
}

/// The diagnostic of a check wait whose refresh of stale failed checks GitHub
/// refused: main does not merge into the head. Its detail names the base
/// head, the head and the conflicting paths (`stale_checks_conflict: ...`).
pub const STALE_CHECKS_CONFLICT: &str = "stale_checks_conflict";
/// The most conflicting paths a stale-checks conflict names.
const CONFLICT_PATHS: usize = 50;
/// The longest the scratch merge that lists conflicting paths may take.
/// shortcut: a fixed budget; move it to Settings `delivery-limits` if a
/// repository ever needs longer.
const CONFLICT_PATHS_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// What a wait did to the refresh of its pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refreshed {
    /// Behind with green checks at this head, it waits for the repository's
    /// refresh slot (it queues, oldest first).
    Queued(String),
    /// It asked GitHub to merge `base` into `from`.
    Requested { from: String, base: String },
    /// GitHub's merge commit of the requested refresh is the head now.
    Merged(String),
    /// `branch.renumber_migrations` merged `base` into `from`, renumbered its
    /// migrations and pushed `head`: the head now, with nothing to wait for.
    Renumbered {
        from: String,
        base: String,
        head: String,
    },
}

/// Which green PRs can release a particular check barrier.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HeldHead {
    CurrentOrDescendant,
    Descendant,
    OpenExact,
}

pub struct CheckRequest<'a> {
    number: u64,
    required: Option<&'a [String]>,
    log_bytes: u64,
    expected_head: Option<&'a str>,
    repair_behind: bool,
    refresh: Option<Refresh<'a>>,
    /// The pull request head this look accepted for `expected_head`.
    pin: Option<String>,
    refreshed: Option<Refreshed>,
    owner_id: Option<u64>,
    moved_detail: Option<&'static str>,
    unavailable: Option<&'static str>,
    /// A task agent's check run (P34): only the checks decide; a head behind
    /// the base is no reason to wait or refresh.
    checks_only: bool,
    /// The task whose branch this pull request is (`aq/<task>`), when known.
    task: Option<Uuid>,
}
impl<'a> CheckRequest<'a> {
    pub fn new(number: u64, required: Option<&'a [String]>, log_bytes: u64) -> Self {
        Self {
            number,
            required,
            log_bytes,
            expected_head: None,
            repair_behind: false,
            refresh: None,
            pin: None,
            refreshed: None,
            owner_id: None,
            moved_detail: None,
            unavailable: None,
            checks_only: false,
            task: None,
        }
    }
    pub(super) fn for_task(mut self, task: Option<Uuid>) -> Self {
        self.task = task;
        self
    }
    pub(super) fn checks_only(mut self, checks_only: bool) -> Self {
        self.checks_only = checks_only;
        self
    }
    pub(super) fn for_head(mut self, head: Option<&'a str>, frozen_target: bool) -> Self {
        self.expected_head = head;
        self.repair_behind = head.is_some() && frozen_target;
        self
    }
    pub(super) fn with_refresh(mut self, refresh: Option<Refresh<'a>>) -> Self {
        self.refresh = refresh;
        self
    }
    pub(super) fn with_owner(mut self, owner_id: Option<u64>) -> Self {
        self.owner_id = owner_id;
        self
    }
    fn head(&self) -> Option<&str> {
        self.pin.as_deref().or(self.expected_head)
    }
    fn matches(&self, pr: &PullRequest, base: &str, head: &str) -> bool {
        pr.number == self.number && pr.base_branch == base && pr.head_sha == head
    }
    fn closed(&self, state: PullRequestState) -> bool {
        state == PullRequestState::Closed
            || (state == PullRequestState::Merged && self.expected_head.is_none())
    }
    /// A conflict is final. A behind head is decided by its checks, and only for a frozen target and head.
    fn repair(
        &self,
        mergeability: Mergeability,
        seen: &mut PullRequestObserved,
    ) -> ControlFlow<Option<Completion>> {
        match mergeability {
            Mergeability::Conflict => {
                seen.mergeable = "conflicting";
                Break(Some(Completion::new("conflict", json!({}))))
            }
            Mergeability::Behind if self.checks_only => Continue(()),
            Mergeability::Behind if !self.repair_behind => Break(None),
            _ => Continue(()),
        }
    }
    fn initial(
        &self,
        pr: &PullRequest,
        base: &str,
        seen: &mut PullRequestObserved,
    ) -> ControlFlow<Option<Completion>> {
        if self.closed(pr.state) {
            return Break(Some(Completion::closed()));
        }
        let head = self.head().unwrap_or(&pr.head_sha);
        if !self.matches(pr, base, head) {
            return Break(Some(moved_head(
                "conflict",
                "The PR head differs from the retained result. Retry delivery with a frozen check target to verify the updated head, or reconcile the branch with the retained result.",
            )));
        }
        if pr.state == PullRequestState::Open {
            return self.repair(pr.mergeability, seen);
        }
        Continue(())
    }
    fn checked(
        &self,
        checks: &Checks,
        base: &str,
        (initial, seen): (&PullRequest, &mut PullRequestObserved),
    ) -> ControlFlow<Option<Completion>> {
        let pr = &checks.pull_request;
        let head = self.head().unwrap_or(&initial.head_sha);
        if !self.matches(pr, base, head) {
            if pr.state == PullRequestState::Merged
                && pr.number == self.number
                && pr.base_branch == base
            {
                seen.state = "merged";
                return Break(Some(Completion::closed()));
            }
            return Break(None);
        }
        if self.closed(pr.state) {
            return Break(Some(Completion::closed()));
        }
        self.checked_state(checks, initial, seen)
    }
    fn checked_state(
        &self,
        checks: &Checks,
        initial: &PullRequest,
        seen: &mut PullRequestObserved,
    ) -> ControlFlow<Option<Completion>> {
        let pr = &checks.pull_request;
        match pr.state {
            // A recovered merge needs green checks for its exact result head. Its base may have moved again since merge.
            PullRequestState::Merged if checks.state != ChecksState::Passed => Break(None),
            PullRequestState::Merged => {
                seen.state = "merged";
                Continue(())
            }
            PullRequestState::Open if initial.state == PullRequestState::Merged => Break(None),
            PullRequestState::Open => self.checked_open(pr, initial, seen),
            PullRequestState::Closed => Break(Some(Completion::closed())),
        }
    }
    fn checked_open(
        &self,
        pr: &PullRequest,
        initial: &PullRequest,
        seen: &mut PullRequestObserved,
    ) -> ControlFlow<Option<Completion>> {
        self.repair(pr.mergeability, seen)?;
        if pr.base_sha == initial.base_sha {
            Continue(())
        } else {
            Break(None)
        }
    }
}
/// A failed read decides nothing, so it is logged: a GitHub rate limit that
/// fails every look otherwise only shows as a wait reaching its deadline.
fn unread(number: u64, error: &GitHubApiError) {
    tracing::warn!(pull_request = number, %error, "check wait could not read GitHub");
}
impl PullRequestObserved {
    pub(super) fn from_pull(pr: &PullRequest) -> Self {
        Self {
            number: pr.number,
            url: Some(pr.url.clone()),
            state: match pr.state {
                PullRequestState::Open => "open",
                PullRequestState::Closed => "closed",
                PullRequestState::Merged => "merged",
            },
            mergeable: "unknown",
            checks_state: "none",
            checks_failed: vec![],
            checks_head: None,
            hold_head: None,
            required_progress: None,
            checks_log: None,
        }
    }
    fn record_checks(&mut self, checks: &Checks) -> Option<Completion> {
        self.checks_failed = checks
            .failed
            .iter()
            .take(FAILED_NAMES)
            .map(|n| n.chars().take(NAME_BYTES).collect())
            .collect();
        self.checks_head = Some(checks.pull_request.head_sha.clone());
        self.required_progress = checks.required_progress;
        self.checks_state = match checks.state {
            ChecksState::Passed => "passed",
            ChecksState::Failed => "failed",
            ChecksState::Pending => "pending",
        };
        match checks.state {
            ChecksState::Failed => Some(Completion::new(
                "failed",
                json!({"names":self.checks_failed}),
            )),
            ChecksState::Passed => Some(Completion::new("passed", json!({}))),
            ChecksState::Pending => None,
        }
    }
}
impl Delivery {
    /// A held result may rejoin delivery when its PR is green at the retained
    /// head or a verified descendant. The replay still checks before writing.
    pub async fn held_head_ready(
        &self,
        target: &DeliveryTarget,
        request: &Value,
        head: &str,
        eligible: HeldHead,
    ) -> bool {
        let Some(number) = request["pull_request"].as_u64() else {
            return false;
        };
        let Ok(required) =
            serde_json::from_value::<Option<Vec<String>>>(request["required"].clone())
        else {
            return false;
        };
        let Ok(checked) = self
            .github
            .checks(&target.github, number, required.as_deref())
            .await
        else {
            return false;
        };
        let pr = &checked.pull_request;
        if checked.state != ChecksState::Passed
            || pr.number != number
            || pr.base_branch != target.default_branch
            || pr.state == PullRequestState::Closed
            || (pr.state == PullRequestState::Open
                && pr.mergeability != Mergeability::Clean
                && !(checked.merge_queue && pr.mergeability == Mergeability::Behind))
        {
            return false;
        }
        if eligible == HeldHead::OpenExact {
            return pr.state == PullRequestState::Open && pr.head_sha == head;
        }
        if pr.head_sha == head {
            return eligible != HeldHead::Descendant;
        }
        let published = request["result_head"].as_str().unwrap_or(head);
        self.descendant_head(
            target,
            pr,
            (published, head),
            request["pr_head_owner_id"].as_u64(),
        )
        .await
        .is_ok_and(|proof| proof.is_ok())
    }

    /// One look at a pull request for `pull_request.await_checks`. The
    /// completion is one of `closed`, `conflict`, `failed`, `passed` or, once
    /// `now_ms` has reached `deadline_at_ms` with nothing decided, `timeout`;
    /// a decision that is made wins over a deadline that has also passed. A
    /// read that fails counts as nothing decided; the deadline still ends the
    /// wait.
    pub async fn await_checks_step(
        &self,
        target: &DeliveryTarget,
        request: CheckRequest<'_>,
        (now_ms, deadline_at_ms): (i64, i64),
    ) -> CheckPoll {
        let mut request = request;
        let initial = self
            .github
            .pull_request(&target.github, request.number)
            .await
            .inspect_err(|error| unread(request.number, error))
            .ok();
        let mut seen = initial.as_ref().map(PullRequestObserved::from_pull);
        let decided = match (initial.as_ref(), seen.as_mut()) {
            (Some(pr), Some(seen)) => self.poll_checks(target, &mut request, (pr, seen)).await,
            _ => None,
        };
        let completion = decided.or_else(|| {
            if now_ms >= deadline_at_ms
                && let (Some(detail), Some(seen)) = (request.unavailable, seen.as_mut())
            {
                // Give Actions the ordinary check window to start. If no
                // eligible run ever appears, surface a failed verification
                // instead of an endless sequence of anonymous timeouts.
                let name: String = detail.chars().take(NAME_BYTES).collect();
                seen.checks_state = "failed";
                seen.checks_failed = vec![name.clone()];
                return Some(Completion {
                    diagnostic: Some("github_checks_unavailable"),
                    detail: Some(detail.to_owned()),
                    ..Completion::new("failed", json!({"names":[name]}))
                });
            }
            (now_ms >= deadline_at_ms).then(|| match request.moved_detail {
                Some(detail) => moved_head("timeout", detail),
                None => Completion::new("timeout", json!({})),
            })
        });
        CheckPoll {
            completion,
            observed: seen,
            refreshed: request.refreshed,
        }
    }
    /// Pins the wait to the pull request head when it is the result head or a
    /// head AQ refreshed it to: the one GitHub made last, or a merge commit of
    /// the last requested refresh whose parents are exactly [from, base].
    async fn accept_head(
        &self,
        target: &DeliveryTarget,
        request: &mut CheckRequest<'_>,
        pr: &PullRequest,
    ) {
        let Some(result) = request.expected_head else {
            return;
        };
        let head = pr.head_sha.as_str();
        if head == result {
            request.pin = Some(head.to_owned());
            return;
        }
        let Some(refresh) = request.refresh else {
            return;
        };
        if refresh.merged.or(refresh.from) == Some(head) {
            request.pin = Some(head.to_owned());
            return;
        }
        let (None, Some(from), Some(base)) = (refresh.merged, refresh.from, refresh.base) else {
            return;
        };
        let parents = self.github.commit_parents(&target.github, head).await;
        // GitHub merges the base it has when it runs the refresh; main may have moved since.
        if let Ok([first, second]) = parents.as_deref()
            && first == from
            && (second == base || *second == pr.base_sha)
        {
            request.pin = Some(head.to_owned());
            request.refreshed = Some(Refreshed::Merged(head.to_owned()));
        }
    }
    /// Whether `pr`'s head is the result head `result` or one a refresh AQ
    /// recorded for it made ([`Delivery::accept_head`]).
    pub(super) async fn accepts(
        &self,
        target: &DeliveryTarget,
        (result, refresh): (&str, Option<Refresh<'_>>),
        pr: &PullRequest,
    ) -> bool {
        let mut request = CheckRequest::new(pr.number, None, 0)
            .for_head(Some(result), true)
            .with_refresh(refresh);
        self.accept_head(target, &mut request, pr).await;
        request.pin.as_deref() == Some(pr.head_sha.as_str())
    }
    /// A behind head with green checks: asks GitHub to refresh it when the
    /// host allows (keeps waiting otherwise); a conflict when there is no
    /// refresh to ask for or GitHub refuses it.
    async fn refresh(
        &self,
        target: &DeliveryTarget,
        request: &mut CheckRequest<'_>,
        pr: &PullRequest,
    ) -> Option<Completion> {
        match request.refresh.and_then(|refresh| refresh.allow) {
            None => return Some(Completion::behind_base()),
            Some(false) => {
                request.refreshed = Some(Refreshed::Queued(pr.head_sha.clone()));
                return None;
            }
            Some(true) => {}
        }
        // Each (head, base) is asked for once: a refresh needs a new head or a base that moved.
        let refresh = request.refresh.filter(|r| r.from.is_some());
        if refresh.is_some_and(|r| {
            r.from == Some(pr.head_sha.as_str()) && r.base == Some(pr.base_sha.as_str())
        }) {
            request.refreshed = Some(Refreshed::Queued(pr.head_sha.clone()));
            return None;
        }
        match self
            .github
            .update_branch(&target.github, pr.number, &pr.head_sha)
            .await
        {
            Ok(()) => {
                request.refreshed = Some(Refreshed::Requested {
                    from: pr.head_sha.clone(),
                    base: pr.base_sha.clone(),
                });
                None
            }
            Err(
                GitHubApiError::Transport(_)
                | GitHubApiError::Retryable { .. }
                | GitHubApiError::Status {
                    status: 500..=599, ..
                },
            ) => None,
            Err(_) => Some(Completion::behind_base()),
        }
    }
    async fn poll_checks(
        &self,
        target: &DeliveryTarget,
        request: &mut CheckRequest<'_>,
        (initial, seen): (&PullRequest, &mut PullRequestObserved),
    ) -> Option<Completion> {
        if initial.number != request.number || initial.base_branch != target.default_branch {
            return None;
        }
        if request.closed(initial.state) {
            return Some(Completion::closed());
        }
        self.accept_head(target, request, initial).await;
        // Exact results and recorded refreshes can replay a confirmed merge.
        // An older merged PR cannot carry this result, so skip ancestry checks.
        if initial.state == PullRequestState::Merged && request.pin.is_none() {
            return Some(Completion::closed());
        }
        let ancestry = if let Some(published) = request.expected_head
            && request.pin.is_none()
            && request.repair_behind
        {
            request.moved_detail = Some("AQ could not verify the changed PR head.");
            let anchor = request
                .refresh
                .and_then(|r| r.merged.or(r.from))
                .unwrap_or(published);
            match self
                .descendant_head(target, initial, (published, anchor), request.owner_id)
                .await
            {
                Ok(Ok(proof)) => {
                    request.pin = Some(proof.head.clone());
                    request.moved_detail =
                        Some("Required checks did not settle on the updated PR head.");
                    Some(proof)
                }
                Ok(Err(detail)) => return Some(moved_head("conflict", detail)),
                Err(error) => {
                    unread(request.number, &error);
                    return None;
                }
            }
        } else {
            None
        };
        if let Some(head) = request.pin.as_deref()
            && request.matches(initial, &target.default_branch, head)
        {
            seen.hold_head = Some(head.to_owned());
        }
        if let Break(result) = request.initial(initial, &target.default_branch, seen) {
            return result;
        }
        let checks = match self
            .github
            .checks(&target.github, request.number, request.required)
            .await
        {
            Ok(checks) => checks,
            Err(error) => {
                unread(request.number, &error);
                let detail = match error {
                    GitHubApiError::ChecksUnavailable(reason) => reason,
                    GitHubApiError::Status {
                        status: 401 | 403, ..
                    } => {
                        "GitHub denied access. Confirm the App can read branch rules, checks and statuses."
                    }
                    _ => return None,
                };
                request.unavailable = Some(detail);
                seen.checks_state = "pending";
                seen.checks_head = Some(initial.head_sha.clone());
                seen.checks_log = Some(CheckLog {
                    head: initial.head_sha.clone(),
                    tail: detail.to_owned(),
                });
                return None;
            }
        };
        if let Break(result) = request.checked(&checks, &target.default_branch, (initial, seen)) {
            if checks.pull_request.head_sha != initial.head_sha && request.repair_behind {
                request.moved_detail =
                    Some("The PR head changed while AQ read its required checks.");
            }
            return result;
        }
        let mut completion = seen.record_checks(&checks);
        let pr = &checks.pull_request;
        // A merge queue builds onto the base itself: behind alone asks for no refresh.
        if checks.state == ChecksState::Passed
            && pr.state == PullRequestState::Open
            && !checks.merge_queue
            && !request.checks_only
        {
            match pr.mergeability {
                // A check may verify an external descendant for reporting.
                // It cannot turn that head into an AQ publication by refreshing it.
                Mergeability::Behind if ancestry.is_some() => {
                    return Some(moved_head(
                        "conflict",
                        "The PR head must be reconciled before AQ can refresh it.",
                    ));
                }
                Mergeability::Behind => return self.refresh(target, request, pr).await,
                // GitHub recomputes after main moves: a merge now could find it behind.
                Mergeability::Unknown if request.repair_behind => return None,
                _ => {}
            }
        }
        // Task d5ee42e1: required checks that failed on a head lacking the base's
        // current head ran before the target moved. For a held result that
        // task.retry reran, merge the base into the head (the refresh above) and
        // wait for the checks on that new head instead of answering the old failure.
        if checks.state == ChecksState::Failed
            && pr.state == PullRequestState::Open
            && !request.checks_only
            && ancestry.is_none()
            && request
                .refresh
                .is_some_and(|r| r.retried && r.allow.is_some())
        {
            match self.lacks_base(target, pr).await {
                None => return None,
                Some(true) => {
                    return match self.refresh(target, request, pr).await {
                        None => None,
                        Some(_) => Some(
                            self.stale_conflict(target, (pr, request.task), &checks.failed)
                                .await,
                        ),
                    };
                }
                Some(false) => {}
            }
        }
        // A failed courtesy log read leaves the failed check recorded without a tail.
        if checks.state == ChecksState::Failed && request.log_bytes > 0 {
            let head = &checks.pull_request.head_sha;
            let log = self
                .github
                .failed_check_log(&target.github, head, &checks.failed, request.log_bytes)
                .await;
            seen.checks_log = log.ok().flatten().map(|tail| CheckLog {
                head: head.clone(),
                tail,
            });
        }
        if let Some(completion) = &mut completion
            && completion.outcome == "passed"
        {
            completion.head_evidence = ancestry.map(Box::new);
        }
        completion
    }

    /// Whether `pr`'s head lacks the current head of its base branch
    /// (`Some(true)`): checks that ran on it predate the base's last move.
    /// `None` while GitHub cannot say for now; a definite refusal reads as
    /// current, so the checks decide as they did before task d5ee42e1.
    async fn lacks_base(&self, target: &DeliveryTarget, pr: &PullRequest) -> Option<bool> {
        match self
            .github
            .compare_commits(&target.github, &pr.base_sha, &pr.head_sha, false)
            .await
        {
            Ok(compared) => Some(compared.behind_by > 0),
            Err(
                error @ (GitHubApiError::Transport(_)
                | GitHubApiError::Retryable { .. }
                | GitHubApiError::Status {
                    status: 500..=599, ..
                }),
            ) => {
                unread(pr.number, &error);
                None
            }
            Err(_) => Some(false),
        }
    }

    /// The `conflict` of a stale-checks refresh GitHub refused: main's head
    /// does not merge into the head. Nothing is merged or resolved; the
    /// detail names both heads and the conflicting paths a scratch merge
    /// lists, for the agent the task goes back to.
    async fn stale_conflict(
        &self,
        target: &DeliveryTarget,
        (pr, task): (&PullRequest, Option<Uuid>),
        failed: &[String],
    ) -> Completion {
        let (base, head) = (pr.base_sha.as_str(), pr.head_sha.as_str());
        let main = &target.default_branch;
        let scratch = self.scratch.clone().unwrap_or_else(std::env::temp_dir);
        let paths = match (task, self.github.git_remote(&target.github).await) {
            (Some(task), Ok(remote)) => crate::migration_renumber::conflicting_paths(
                &remote,
                (&task_branch(task), main),
                (base, head),
                &scratch,
                CONFLICT_PATHS_TIMEOUT,
            )
            .await
            .map_err(|error| error.0),
            (None, _) => Err("the wait names no task".to_owned()),
            (_, Err(error)) => Err(error.to_string()),
        };
        let names: Vec<&str> = failed.iter().take(8).map(String::as_str).collect();
        let mut detail = format!(
            "Required checks ({}) failed on {head}, which lacks {main} head {base}. AQ asked GitHub to merge {base} into {head} and GitHub refused: the merge conflicts. Nothing was merged or resolved.",
            names.join(", ")
        );
        match paths {
            Ok(Some(paths)) if !paths.is_empty() => {
                let shown: Vec<&str> = paths
                    .iter()
                    .take(CONFLICT_PATHS)
                    .map(String::as_str)
                    .collect();
                let more = paths.len().saturating_sub(shown.len());
                detail.push_str(&format!(" Conflicting paths: {}", shown.join(", ")));
                if more > 0 {
                    detail.push_str(&format!(" and {more} more"));
                }
                detail.push('.');
            }
            Ok(_) => detail.push_str(" A scratch merge of the two found no conflicting path."),
            Err(error) => {
                tracing::warn!(pull_request = pr.number, %error, "could not list conflicting paths");
                detail.push_str(" AQ could not list the conflicting paths.");
            }
        }
        detail.push_str(&format!(
            " Merge {main} at {base} into the task branch at {head}, resolve the conflicts keeping both sides' intended changes, and rerun the checks."
        ));
        Completion {
            diagnostic: Some(STALE_CHECKS_CONFLICT),
            detail: Some(detail.chars().take(4096).collect()),
            ..Completion::new("conflict", json!({}))
        }
    }
}

pub(super) fn moved_head(outcome: &'static str, detail: &'static str) -> Completion {
    Completion {
        diagnostic: Some(PR_HEAD_HOLD),
        detail: Some(detail.to_owned()),
        ..Completion::new(outcome, json!({}))
    }
}
