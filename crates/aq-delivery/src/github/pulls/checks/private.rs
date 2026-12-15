//! GitHub Free private repositories can run Actions but cannot configure
//! required checks. Never synthesize a protected base or a passing check.
use super::*;

const ACTIONS: u64 = 15368;
const NO_CHECKS: &str = "No GitHub Actions run for this PR head. Enable Actions and add a pull_request workflow on the default branch.";
const UNVERIFIED: &str = "Cannot verify private repository policy. Check the repository identity, branch protections and GitHub App permissions.";

impl Session<'_> {
    pub(in super::super) async fn private_checks(
        &self,
        pull_request: PullRequest,
        required: Option<&[String]>,
    ) -> GitHubResult<Checks> {
        let base = short_branch(&pull_request.base_branch)?;
        let head = commit_sha(&pull_request.head_sha)?;
        let repo: Value = self.call(ApiRequest::new(Method::GET, "")).await?;
        let branch: Value = self
            .call(ApiRequest::new(Method::GET, &format!("/branches/{base}")))
            .await?;
        let checks = &branch["protection"]["required_status_checks"];
        if repo["private"] != true
            || !repo["full_name"]
                .as_str()
                .is_some_and(|name| self.path.eq_ignore_ascii_case(&format!("/repos/{name}")))
            || branch["name"] != base
            || branch["protected"] != false
            || branch["protection"]["enabled"] != false
            || checks["enforcement_level"] != "off"
            || checks["contexts"] != json!([])
            || checks["checks"] != json!([])
        {
            return Err(GitHubApiError::ChecksUnavailable(UNVERIFIED));
        }
        if branch["commit"]["sha"] != commit_sha(&pull_request.base_sha)? {
            return Err(GitHubApiError::ChecksUnavailable(
                "The base moved. Refresh the pull request and rerun checks.",
            ));
        }
        let reports = self.read_checks(head, Evidence::PrivateCommit).await?;
        if !reports
            .values()
            .any(|apps| apps.contains_key(&Some(ACTIONS)))
        {
            return Err(GitHubApiError::ChecksUnavailable(NO_CHECKS));
        }
        // Keep every reported check, even with a caller-supplied list.
        let requirements: RequiredChecks = reports
            .keys()
            .chain(required.into_iter().flatten())
            .map(|k| (k.clone(), BTreeSet::new()))
            .collect();
        let (state, failed, required_progress) = evaluate(&requirements, &reports);
        Ok(Checks {
            state: unblocked(state, true, &pull_request),
            failed,
            required: requirements.into_keys().collect(),
            pull_request,
            merge_queue: false,
            required_progress,
        })
    }

    pub(in super::super) async fn private_merge_guard(
        &self,
        pull: &WirePull,
    ) -> GitHubResult<Option<MergeOutcome>> {
        match self.base_rules(short_branch(&pull.base.name)?).await {
            Ok(_) => return Ok(None),
            Err(GitHubApiError::RulesUnavailable) => {}
            Err(error) => return Err(error),
        }
        let pr = pull.pull()?;
        if pr.mergeability != Mergeability::Clean {
            return Ok(Some(if pr.mergeability == Mergeability::Behind {
                MergeOutcome::Behind
            } else {
                MergeOutcome::NotMergeable {
                    message: "The private PR is not ready to merge.".into(),
                }
            }));
        }
        let checks = self.private_checks(pr, None).await?;
        Ok(match checks.state {
            ChecksState::Passed => None,
            ChecksState::Pending => Some(MergeOutcome::ChecksPending {
                message: "Checks are pending on the private PR head.".into(),
            }),
            ChecksState::Failed => Some(MergeOutcome::ChecksFailed {
                names: checks.failed,
                merge_group: None,
            }),
        })
    }
}
