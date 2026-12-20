use super::*;
use crate::{
    github::GitHubResult,
    policy::{ComparedCommit, PullRequest},
};
use std::collections::{BTreeMap, BTreeSet};

pub const PR_HEAD_HOLD: &str = "pull_request_head_changed";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct HeadEvidence {
    pub head: String,
    pub published_head: String,
    pub verified_from: String,
    pub base_head: String,
    pub ahead_by: usize,
    pub base_merges: usize,
    pub owner_commits: usize,
    pub owner_id: Option<u64>,
}

impl Delivery {
    /// Compare immutable SHAs. On the PR's first-parent path back to the
    /// published head, each merge must bring in a parent reachable from the
    /// protected base. The comparison's ahead set includes those parents
    /// exactly when they are outside the base's history.
    pub(super) async fn descendant_head(
        &self,
        target: &DeliveryTarget,
        pr: &PullRequest,
        (published, anchor): (&str, &str),
        owner: Option<u64>,
    ) -> GitHubResult<Result<HeadEvidence, &'static str>> {
        let repo = &target.github;
        let comparison = self
            .github
            .compare_commits(repo, published, &pr.head_sha, true)
            .await?;
        if !comparison.descends_from(published) {
            return Ok(Err("The PR head does not descend from the published head."));
        }
        if !self
            .github
            .base_protection(repo, &target.default_branch)
            .await?
            .protected
        {
            return Ok(Err("The PR base branch is no longer protected."));
        }
        let outside_base = self
            .github
            .compare_commits(repo, &pr.base_sha, &pr.head_sha, true)
            .await?;
        let outside_base: BTreeSet<_> = outside_base
            .commits
            .iter()
            .map(|c| c.sha.as_str())
            .collect();
        let commits: BTreeMap<_, _> = comparison
            .commits
            .iter()
            .map(|c| (c.sha.as_str(), c))
            .collect();
        let mut evidence = HeadEvidence {
            head: pr.head_sha.clone(),
            published_head: published.to_owned(),
            verified_from: anchor.to_owned(),
            base_head: pr.base_sha.clone(),
            ahead_by: comparison.ahead_by,
            base_merges: 0,
            owner_commits: 0,
            owner_id: owner,
        };
        let mut current = pr.head_sha.as_str();
        for _ in 0..comparison.ahead_by {
            let Some(commit) = commits.get(current) else {
                break;
            };
            match commit.parents.as_slice() {
                [first, base] if !outside_base.contains(base.sha.as_str()) => {
                    evidence.base_merges += 1;
                    current = &first.sha;
                }
                [first] if verified_owner(commit, owner) => {
                    evidence.owner_commits += 1;
                    current = &first.sha;
                }
                [_] => {
                    return Ok(Err(
                        "The PR includes a non-merge commit without an allowed, verified owner author.",
                    ));
                }
                _ => {
                    return Ok(Err(
                        "The PR includes a merge from outside the protected base.",
                    ));
                }
            }
            if current == anchor {
                return Ok(Ok(evidence));
            }
        }
        Ok(Err(
            "The published head is outside the PR's first-parent history.",
        ))
    }

    /// A read-only publication receipt for the canonical task ref. Checks and
    /// the policy for accepting an advanced PR head still apply before merging.
    pub async fn observe_publication(
        &self,
        target: &DeliveryTarget,
        task: Uuid,
        source: &str,
    ) -> Option<Value> {
        if !object_id(source) {
            return None;
        }
        let observed = self.observe_task_branch(target, task).await.ok()??;
        let ahead_by = if observed == source {
            0
        } else {
            let comparison = self
                .github
                .compare_commits(&target.github, source, &observed, false)
                .await
                .ok()?;
            if !comparison.descends_from(source) {
                return None;
            }
            comparison.ahead_by
        };
        Some(
            json!({"state":"published","head":source,"observed_head":observed,
            "ahead_by":ahead_by,"caused_by_this_operation":false,"receipt":"forge_branch_contains_result"}),
        )
    }

    pub(crate) fn observed_publication_completion(source: &str, receipt: &Value) -> Completion {
        Completion {
            diagnostic: Some("forge_branch_contains_result"),
            detail: Some(receipt.to_string()),
            ..Completion::new("published", json!({"head":source}))
        }
    }
}

fn verified_owner(commit: &ComparedCommit, owner: Option<u64>) -> bool {
    // A verified signature attests the committer. Requiring the same account
    // as author avoids trusting an author email someone else supplied.
    owner.is_some_and(|id| {
        commit.author.as_ref().is_some_and(|author| author.id == id)
            && commit
                .committer
                .as_ref()
                .is_some_and(|committer| committer.id == id)
    }) && commit
        .commit
        .verification
        .as_ref()
        .is_some_and(|v| v.verified && v.reason == "valid")
}
