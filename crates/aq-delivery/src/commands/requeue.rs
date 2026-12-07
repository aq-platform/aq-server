//! A merge the merge queue took out with `invalid_merge_commit`.
//!
//! Incident 2026-12-07: GitHub removed aq-platform/aq-server#463 with
//! `invalid_merge_commit` at 01:47:12, 01:47:45 and 01:48:11 UTC. Its head
//! had not changed and did not conflict, and main kept advancing. Every merge
//! enqueued the same head again, so the bounded retry ran out and #465 kept
//! waiting. The branch later took a clean, non-force merge of main.
//!
//! The first such removal of a head ends the merge as `not_mergeable`, with
//! the note [`invalid_merge_commit_note`]. The playbook's retry then enqueues
//! the same inputs again. If a later merge of the same head is removed for
//! the same reason, the merge does not enqueue the same inputs a third time.
//! It re-reads the pull request, its base and its checks. When the head is
//! still open, unchanged, green and without a conflict, it asks GitHub to
//! merge the current base into the branch (`update-branch`, pinned to the
//! head: a merge commit, never a force push), and the host records the
//! refresh. The merge then waits for GitHub's merge commit. It pins that
//! commit once its parents are exactly [head, base], and enqueues it when
//! its required checks allow. Removals from before the refresh no longer
//! count. Anything else (a closed pull request, a moved head, a conflict,
//! failed checks, a refused refresh) is answered as it would be without
//! this recovery, or names the gate that remains.
use super::*;

const INVALID: &str = "invalid_merge_commit";
/// The diagnostic of an `invalid_merge_commit` removal that this recovery
/// could not get past. Its detail names the remaining gate.
const UNRECOVERED: &str = "invalid_merge_commit_unrecovered";
/// The most of GitHub's refusal message a gate keeps.
const GATE_BYTES: usize = 512;

/// The note the host keeps with a merge that ended at the first
/// `invalid_merge_commit` removal of `head` (`<diagnostic>: <detail>`). Its
/// exact text tells a later merge that a retry of these inputs already ran.
pub fn invalid_merge_commit_note(head: &str) -> String {
    format!("{INVALID}: {head}")
}

/// The refresh the host recorded for a merge's result head
/// (`delivery_branch_refreshes`). Default: none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordedRefresh {
    pub from: Option<String>,
    pub base: Option<String>,
    pub merged: Option<String>,
    pub requested_at_ms: Option<i64>,
}
impl RecordedRefresh {
    /// When a refresh from `head` was asked for. A refresh that was only
    /// queued, or that was asked for from another head, gives `None`.
    fn requested_from(&self, head: &str) -> Option<i64> {
        self.requested_at_ms
            .filter(|_| self.from.as_deref() == Some(head))
    }
}

/// The head a merge is pinned to, given the refresh recorded for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergePin {
    /// Merge at `head`. Only queue removals at or after `since_ms` count, so
    /// a removal from before the refresh is not taken as this head's.
    /// `verified`: this look found GitHub's merge commit of the recorded
    /// refresh, with the parents [from, base]. The host records it.
    At {
        head: String,
        since_ms: i64,
        verified: bool,
    },
    /// This merge asked for a refresh of the pinned head, and GitHub has not
    /// made the merge commit yet.
    Refreshing,
}

/// What a merge does about an `invalid_merge_commit` removal.
#[derive(Debug, Clone, PartialEq)]
pub enum Requeue {
    Done(Completion),
    /// Nothing to decide on this look.
    Retry(String),
    /// GitHub was asked to merge the base into the head. The host records it.
    Requested(Refreshed),
}

impl Completion {
    /// `not_mergeable` at the first `invalid_merge_commit` removal of `head`.
    pub(super) fn invalid_merge_commit(head: &str) -> Self {
        Self {
            diagnostic: Some(INVALID),
            detail: Some(head.to_owned()),
            ..Self::new("not_mergeable", json!({}))
        }
    }
    /// `not_mergeable`, naming the gate the recovery could not pass.
    pub fn invalid_merge_commit_unrecovered(gate: String) -> Self {
        Self {
            diagnostic: Some(UNRECOVERED),
            detail: Some(gate),
            ..Self::new("not_mergeable", json!({}))
        }
    }
}

impl Delivery {
    /// The head merge operation `pr` is pinned to. `frozen` is the head and
    /// queue start time frozen with the request, and `refresh` is the refresh
    /// recorded for the result head. Only a refresh asked for from the frozen
    /// head moves the pin. Once that refresh is recorded as merged, nothing is
    /// read: the merge commit is the pin. Otherwise the pull request is read.
    /// A head that has not moved waits, but only if this merge asked for the
    /// refresh (`requested_at_ms` at or after the queue start). A moved head
    /// becomes the pin only if its parents are exactly [from, base]. Any other
    /// head leaves the pin, and the merge refuses it as `head_changed`.
    pub async fn merge_pin(
        &self,
        target: &DeliveryTarget,
        pr: u64,
        (pin, since_ms): (&str, i64),
        refresh: &RecordedRefresh,
    ) -> crate::github::GitHubResult<MergePin> {
        let at = |head: &str, since_ms, verified| MergePin::At {
            head: head.to_owned(),
            since_ms,
            verified,
        };
        let Some(requested) = refresh.requested_from(pin) else {
            return Ok(at(pin, since_ms, false));
        };
        let after = since_ms.max(requested);
        if let Some(merged) = &refresh.merged {
            return Ok(at(merged, after, false));
        }
        let current = self.github.pull_request(&target.github, pr).await?;
        if current.head_sha == pin {
            let ours = requested >= since_ms && current.state == PullRequestState::Open;
            return Ok(if ours {
                MergePin::Refreshing
            } else {
                at(pin, after, false)
            });
        }
        let parents = self
            .github
            .commit_parents(&target.github, &current.head_sha)
            .await?;
        // GitHub merges the base it has when it runs the refresh; main may have moved since.
        let made = matches!(parents.as_slice(), [first, second]
            if first == pin
                && (refresh.base.as_deref() == Some(second.as_str()) || *second == current.base_sha));
        Ok(if made {
            at(&current.head_sha, after, true)
        } else {
            at(pin, after, false)
        })
    }

    /// The merge queue took pull request `pr` out at `pin` with
    /// `invalid_merge_commit`. `retried` says whether an earlier merge of the
    /// same head already ended at the same removal. On the first removal the
    /// merge answers `not_mergeable` with [`invalid_merge_commit_note`], and
    /// the playbook's retry runs the same inputs again. On a later removal the
    /// merge reads the pull request, its base and its checks again. If the
    /// pull request is still open at `pin`, green and without a conflict, it
    /// asks GitHub once per (head, base) to merge the base into the head.
    pub async fn requeue_invalid(
        &self,
        target: &DeliveryTarget,
        pr: u64,
        pin: &str,
        retried: bool,
        refresh: &RecordedRefresh,
    ) -> Requeue {
        if !retried {
            return Requeue::Done(Completion::invalid_merge_commit(pin));
        }
        let checks = match self.github.checks(&target.github, pr, None).await {
            Ok(checks) => checks,
            Err(e) => {
                return Requeue::Retry(format!(
                    "reread the pull request before a refresh: {}",
                    e.code()
                ));
            }
        };
        let current = &checks.pull_request;
        // Closed, merged, moved or retargeted: the next look answers it as such.
        if current.state != PullRequestState::Open
            || current.head_sha != pin
            || current.base_branch != target.default_branch
        {
            return Requeue::Retry("the pull request changed since the queue took it out".into());
        }
        if current.mergeability == Mergeability::Conflict {
            return Requeue::Done(Completion::new("conflict", json!({})));
        }
        match checks.state {
            ChecksState::Pending => {
                return Requeue::Retry("required checks of the head have not concluded".into());
            }
            ChecksState::Failed => {
                return Requeue::Done(Completion::invalid_merge_commit_unrecovered(format!(
                    "required checks failed on {pin}: {}",
                    checks.failed.join(", ")
                )));
            }
            ChecksState::Passed => {}
        }
        let base = current.base_sha.clone();
        if refresh.requested_from(pin).is_some() && refresh.base.as_deref() == Some(base.as_str()) {
            return Requeue::Done(Completion::invalid_merge_commit_unrecovered(format!(
                "the refresh of {pin} onto {base} was asked for and GitHub made no merge commit"
            )));
        }
        match self.github.update_branch(&target.github, pr, pin).await {
            Ok(()) => Requeue::Requested(Refreshed::Requested {
                from: pin.to_owned(),
                base,
            }),
            Err(
                e @ (GitHubApiError::Transport(_)
                | GitHubApiError::Retryable { .. }
                | GitHubApiError::Status {
                    status: 500..=599, ..
                }),
            ) => Requeue::Retry(format!("ask GitHub for the refresh again: {}", e.code())),
            Err(GitHubApiError::Invalid { message })
                if message.to_ascii_lowercase().contains("conflict") =>
            {
                Requeue::Done(Completion::new("conflict", json!({})))
            }
            Err(GitHubApiError::Invalid { message }) => {
                Requeue::Done(Completion::invalid_merge_commit_unrecovered(format!(
                    "GitHub refused to merge {base} into {pin}: {}",
                    bounded_text(&message, GATE_BYTES)
                )))
            }
            Err(e) => Requeue::Done(Completion::invalid_merge_commit_unrecovered(format!(
                "GitHub refused to merge {base} into {pin}: {}",
                e.code()
            ))),
        }
    }
}
