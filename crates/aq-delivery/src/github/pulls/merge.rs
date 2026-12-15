use super::*;
use std::ops::ControlFlow;

#[derive(Deserialize)]
struct MergeResponse {
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    message: String,
}

pub(super) struct MergeTarget<'a> {
    pub(super) repo: &'a GitHubRepository,
    pub(super) head: &'a str,
    pub(super) base: &'a str,
    pub(super) queue: QueueWait<'a>,
}
impl MergeTarget<'_> {
    pub(super) fn moved(&self, actual: &str) -> MergeOutcome {
        MergeOutcome::Refused {
            reason: MergeRefusal::HeadMoved,
            message: format!("head is {actual}, expected {}", self.head),
        }
    }
    fn inspect(&self, pull: &WirePull) -> GitHubResult<Option<MergeOutcome>> {
        if pull.base.name != self.base {
            return Ok(Some(MergeOutcome::NotMergeable {
                message: format!(
                    "pull request targets {}, expected {}",
                    pull.base.name, self.base
                ),
            }));
        }
        let outcome = match pull.state()? {
            PullRequestState::Merged if pull.head.sha == self.head => {
                let sha = pull.merge_commit_sha.clone().ok_or_else(|| {
                    GitHubApiError::Protocol("merged pull request without a merge commit".into())
                })?;
                MergeOutcome::Merged { sha }
            }
            PullRequestState::Closed => MergeOutcome::Refused {
                reason: MergeRefusal::Closed,
                message: "pull request is closed".into(),
            },
            _ if pull.head.sha != self.head => self.moved(&pull.head.sha),
            _ if pull.mergeability(PullRequestState::Open) == Mergeability::Conflict => {
                MergeOutcome::Conflict
            }
            _ => return Ok(None),
        };
        Ok(Some(outcome))
    }
    /// A refusal that the head's required checks explain (none failed, one
    /// has not concluded) waits for them until the merge wait ends; any other
    /// refusal, or one whose checks cannot be read, is `NotMergeable`.
    pub(super) async fn refused(
        &self,
        s: &Session<'_>,
        message: String,
        observation: &mut MergeObservation,
    ) -> MergeOutcome {
        match s.pending_checks(self.base, self.head).await {
            Ok((true, _)) if self.queue.give_up => MergeOutcome::NotMergeable {
                message: format!("required checks did not conclude in the merge wait: {message}"),
            },
            Ok((true, progress)) => {
                observation.required_progress = progress;
                MergeOutcome::ChecksPending { message }
            }
            Ok((false, _)) | Err(_) => MergeOutcome::NotMergeable { message },
        }
    }
    fn after_refusal(&self, current: WirePull) -> Option<MergeOutcome> {
        if current.base.name != self.base || !matches!(current.state(), Ok(PullRequestState::Open))
        {
            return None;
        }
        if current.head.sha != self.head {
            return Some(self.moved(&current.head.sha));
        }
        (current.mergeability(PullRequestState::Open) == Mergeability::Behind)
            .then_some(MergeOutcome::Behind)
    }
    pub(super) async fn merge(
        &self,
        s: &Session<'_>,
        pr: u64,
        method: MergeMethod,
        observation: &mut MergeObservation,
    ) -> GitHubResult<MergeOutcome> {
        let pull = s.pull(pr).await?;
        observation.pull = pull.pull().ok();
        if let Some(outcome) = self.inspect(&pull)? {
            return Ok(outcome);
        }
        // GitHub Free private repositories cannot enforce required checks
        // at merge time. Revalidate the exact head before dispatch.
        if s.app.client().dotcom {
            let private = pull
                .base
                .repo
                .as_ref()
                .and_then(|r| r.private)
                .ok_or_else(|| {
                    GitHubApiError::Protocol("missing base repository visibility".into())
                })?;
            if private && let Some(outcome) = s.private_merge_guard(&pull).await? {
                return Ok(match outcome {
                    MergeOutcome::ChecksPending { message } if self.queue.give_up => {
                        MergeOutcome::NotMergeable { message }
                    }
                    other => other,
                });
            }
        }
        // Behind is no obstacle to a merge queue: it merges onto the base it builds.
        if let Some(outcome) = self.through_queue(s, &pull, observation).await? {
            return Ok(outcome);
        }
        if !matches!(self.queue.action, QueueAction::Normal) {
            return Ok(MergeOutcome::NotMergeable {
                message: "the base no longer requires the merge queue".into(),
            });
        }
        if pull.mergeability(PullRequestState::Open) == Mergeability::Behind {
            return Ok(MergeOutcome::Behind);
        }
        if let Some(outcome) = self.migration_order(s, observation, &pull.base.sha).await? {
            return Ok(outcome);
        }
        if !observation.reserve_dispatch().await? {
            return Ok(if self.queue.give_up {
                MergeOutcome::NotMergeable {
                    message: "the approved merge was already dispatched".into(),
                }
            } else {
                MergeOutcome::Queued
            });
        }
        let body = json!({"merge_method": method.as_str(), "sha": self.head});
        let merged: GitHubResult<MergeResponse> = s
            .call(ApiRequest::new(Method::PUT, &format!("/pulls/{pr}/merge")).json(&body))
            .await;
        let message = match merge_result(merged)? {
            ControlFlow::Break(outcome) => return Ok(outcome),
            ControlFlow::Continue(message) => message,
        };
        // GitHub can advance the base between the read and the merge request.
        // A refusal alone is also consistent with checks or review policy.
        let current = s.pull(pr).await.ok();
        match current.and_then(|current| self.after_refusal(current)) {
            Some(outcome) => Ok(outcome),
            None => Ok(self.refused(s, message, observation).await),
        }
    }

    pub(super) async fn migration_order(
        &self,
        s: &Session<'_>,
        observation: &MergeObservation,
        base: &str,
    ) -> GitHubResult<Option<MergeOutcome>> {
        if !observation.verify_migrations {
            return Ok(None);
        }
        s.migration_order(self.head, base).await
    }
}

fn merge_result(
    merged: GitHubResult<MergeResponse>,
) -> GitHubResult<ControlFlow<MergeOutcome, String>> {
    match merged {
        Ok(MergeResponse {
            merged: true,
            sha: Some(sha),
            ..
        }) => Ok(ControlFlow::Break(MergeOutcome::Merged { sha })),
        Ok(MergeResponse {
            merged: true,
            sha: None,
            ..
        }) => Err(GitHubApiError::Protocol(
            "merge response without a sha".into(),
        )),
        Ok(MergeResponse { message, .. })
        | Err(GitHubApiError::Status {
            status: 405,
            message,
        }) => Ok(ControlFlow::Continue(message)),
        Err(GitHubApiError::Status {
            status: 409,
            message,
        }) => Ok(ControlFlow::Break(MergeOutcome::Refused {
            reason: MergeRefusal::HeadMoved,
            message,
        })),
        Err(GitHubApiError::Invalid { message }) => Ok(ControlFlow::Break(MergeOutcome::Refused {
            reason: MergeRefusal::Invalid,
            message,
        })),
        Err(e) => Err(e),
    }
}
