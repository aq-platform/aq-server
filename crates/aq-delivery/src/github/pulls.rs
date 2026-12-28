//! [`GitHubAdapter`] over the GitHub App (spec 0016 §6.3): pull requests,
//! checks, mergeability, merge, close and branch deletion. Each call uses an
//! installation token for the one repository it touches. Every refusal comes
//! back as a typed outcome or [`GitHubApiError`]; nothing retries or waits.
use super::{
    ApiRequest, Auth, GitHubApiError, GitHubApp, GitHubResult, InstallationToken, valid_login,
    valid_repository,
};
use super::{log_excerpt, log_tail};
use crate::policy::{
    BaseProtection, BranchDeletion, Checks, ChecksState, CommitComparison, CommitPullRequest,
    GitHubAdapter, GitHubRepository, InvalidQueueRemoval, MergeMethod, MergeObservation,
    MergeOutcome, MergeRefusal, Mergeability, PullRequest, PullRequestState, QueueAction,
    QueueEntry, QueueWait, TaskPullRequest,
};
use reqwest::Method;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

mod checks;
pub use checks::ProtectedChecks;
mod merge;
mod migrations;
mod queue;

/// GitHub protocol: the largest `per_page` list endpoints accept.
const GITHUB_MAX_PER_PAGE: usize = 100;

#[derive(Deserialize)]
struct WireRef {
    sha: String,
    #[serde(default)]
    repo: Option<PullRepository>,
    #[serde(rename = "ref")]
    name: String,
}
#[derive(Deserialize)]
struct PullRepository {
    full_name: String,
    private: Option<bool>,
}
#[derive(Deserialize)]
struct WireGitRef {
    #[serde(rename = "ref")]
    name: String,
    object: WireGitObject,
}
#[derive(Deserialize)]
struct WireGitObject {
    #[serde(rename = "type")]
    kind: String,
    sha: String,
}
#[derive(Deserialize)]
struct WirePull {
    number: u64,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    node_id: Option<String>,
    html_url: String,
    state: String,
    #[serde(default)]
    draft: Option<bool>,
    #[serde(default)]
    merged: Option<bool>,
    #[serde(default)]
    merged_at: Option<String>,
    #[serde(default)]
    merge_commit_sha: Option<String>,
    #[serde(default)]
    mergeable: Option<bool>,
    #[serde(default)]
    mergeable_state: Option<String>,
    head: WireRef,
    base: WireRef,
}
impl WirePull {
    fn state(&self) -> GitHubResult<PullRequestState> {
        match self.state.as_str() {
            "open" => Ok(PullRequestState::Open),
            "closed" if self.merged == Some(true) || self.merged_at.is_some() => {
                Ok(PullRequestState::Merged)
            }
            "closed" => Ok(PullRequestState::Closed),
            _ => Err(GitHubApiError::Protocol(
                "unknown pull request state".into(),
            )),
        }
    }
    fn pull(&self) -> GitHubResult<PullRequest> {
        let state = self.state()?;
        Ok(PullRequest {
            number: self.number,
            url: self.html_url.clone(),
            head_sha: self.head.sha.clone(),
            base_branch: self.base.name.clone(),
            base_sha: self.base.sha.clone(),
            state,
            mergeability: self.mergeability(state),
        })
    }
    fn delivery_pull(&self) -> GitHubResult<TaskPullRequest> {
        Ok(TaskPullRequest {
            pull_request: self.pull()?,
            head_branch: self.head.name.clone(),
            merge_sha: self
                .merge_commit_sha
                .as_deref()
                .and_then(|sha| commit_sha(sha).ok())
                .map(str::to_owned),
        })
    }
    fn mergeability(&self, state: PullRequestState) -> Mergeability {
        if state != PullRequestState::Open || self.draft == Some(true) {
            return Mergeability::Blocked;
        }
        match (self.mergeable, self.mergeable_state.as_deref()) {
            (Some(false), _) | (_, Some("dirty")) => Mergeability::Conflict,
            (Some(true), Some("clean" | "unstable" | "has_hooks")) => Mergeability::Clean,
            (Some(true), Some("behind")) => Mergeability::Behind,
            (Some(true), Some("blocked" | "draft")) => Mergeability::Blocked,
            // `null` while GitHub computes it lazily, or a state we do not know.
            _ => Mergeability::Unknown,
        }
    }
}

/// `owner/name` checked against GitHub's naming, as the API path prefix.
fn repo_path(repo: &GitHubRepository) -> GitHubResult<String> {
    if !valid_login(&repo.owner) || !valid_repository(&repo.name) {
        return Err(GitHubApiError::InvalidInput("invalid owner or repository"));
    }
    Ok(format!("/repos/{}/{}", repo.owner, repo.name))
}
/// A short branch name, `refs/heads/` stripped. It must be a valid git branch,
/// not another full ref, and need no escaping in a URL path.
fn short_branch(branch: &str) -> GitHubResult<&str> {
    let short = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    let safe_path =
        short.len() <= 255 && !short.starts_with("refs/") && !short.contains(['%', '#']);
    if !safe_path || crate::branch(&format!("refs/heads/{short}")).is_err() {
        return Err(GitHubApiError::InvalidInput("invalid branch name"));
    }
    Ok(short)
}
fn pr_number(pr: u64) -> GitHubResult<u64> {
    if pr == 0 {
        return Err(GitHubApiError::InvalidInput("invalid pull request number"));
    }
    Ok(pr)
}
fn commit_sha(sha: &str) -> GitHubResult<&str> {
    let valid =
        matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !valid {
        return Err(GitHubApiError::InvalidInput(
            "expected head sha is not a lowercase hex object id",
        ));
    }
    Ok(sha)
}

/// One repository's API calls under one installation token.
struct Session<'a> {
    app: &'a GitHubApp,
    token: InstallationToken,
    path: String,
}
impl<'a> Session<'a> {
    async fn new(app: &'a GitHubApp, repo: &GitHubRepository) -> GitHubResult<Self> {
        let path = repo_path(repo)?;
        let token = app.installation_token(&repo.owner, &repo.name).await?;
        Ok(Self { app, token, path })
    }
    async fn call<T: DeserializeOwned>(&self, request: ApiRequest<'_>) -> GitHubResult<T> {
        self.app
            .client()
            .send(request.under(&self.path), Auth::Installation(&self.token))
            .await
    }
    async fn pull(&self, pr: u64) -> GitHubResult<WirePull> {
        let pull: WirePull = self
            .call(ApiRequest::new(
                Method::GET,
                &format!("/pulls/{}", pr_number(pr)?),
            ))
            .await?;
        if pull.number != pr {
            return Err(GitHubApiError::Protocol(
                "pull request number differs from the requested number".into(),
            ));
        }
        Ok(pull)
    }
    /// The task branch's unique pull request into `base`, apart from the
    /// `retired` ones (finished pull requests of the branch's earlier results).
    async fn find_pull(
        &self,
        (head_filter, head, base): (&str, &str, &str),
        retired: &[u64],
    ) -> GitHubResult<Option<PullRequest>> {
        let mut found: Vec<WirePull> = self
            .call(ApiRequest::new(Method::GET, "/pulls").query(&[
                ("state", "all"),
                ("head", head_filter),
                ("base", base),
            ]))
            .await?;
        found.retain(|pull| !retired.contains(&pull.number));
        match found.as_slice() {
            [] => Ok(None),
            [found] if found.head.name == head && found.base.name == base => {
                // The detail endpoint distinguishes closed from merged.
                Ok(Some(self.pull(found.number).await?.pull()?))
            }
            _ => Err(GitHubApiError::Protocol(
                "could not identify the task branch's unique pull request".into(),
            )),
        }
    }
    async fn fresh_pull(
        &self,
        filter: &str,
        head: &str,
        base: &str,
        marker: &str,
    ) -> GitHubResult<Option<PullRequest>> {
        for page in 1.. {
            let pulls: Vec<WirePull> = self
                .call(ApiRequest::new(Method::GET, "/pulls").query(&[
                    ("state", "all"),
                    ("head", filter),
                    ("base", base),
                    ("per_page", "100"),
                    ("page", &page.to_string()),
                ]))
                .await?;
            if let Some(pr) = pulls.iter().find(|pr| {
                pr.head.name == head
                    && pr.base.name == base
                    && pr.body.as_deref().is_some_and(|body| body.contains(marker))
            }) {
                return Ok(Some(self.pull(pr.number).await?.pull()?));
            }
            if pulls.len() < GITHUB_MAX_PER_PAGE {
                return Ok(None);
            }
        }
        unreachable!()
    }
    /// Every page of a list endpoint; `items` picks the page's entries.
    async fn pages(
        &self,
        rest: &str,
        items: impl Fn(Value) -> GitHubResult<Vec<Value>>,
    ) -> GitHubResult<Vec<Value>> {
        let per_page = GITHUB_MAX_PER_PAGE.to_string();
        let mut all = Vec::new();
        for page in 1.. {
            let page = page.to_string();
            let body: Value = self
                .call(
                    ApiRequest::new(Method::GET, rest)
                        .query(&[("per_page", &per_page), ("page", &page)]),
                )
                .await?;
            let entries = items(body)?;
            let full = entries.len() >= GITHUB_MAX_PER_PAGE;
            all.extend(entries);
            if !full {
                break;
            }
        }
        Ok(all)
    }
}

impl GitHubApp {
    async fn open_pull(
        &self,
        repo: &GitHubRepository,
        (head_branch, base_branch): (&str, &str),
        (title, body): (&str, &str),
        retired: &[u64],
        draft: bool,
    ) -> GitHubResult<PullRequest> {
        let head = short_branch(head_branch)?;
        let base = short_branch(base_branch)?;
        if title.trim().is_empty() {
            return Err(GitHubApiError::InvalidInput("pull request title is empty"));
        }
        let s = Session::new(self, repo).await?;
        let head_filter = format!("{}:{head}", repo.owner);
        if let Some(found) = s.find_pull((&head_filter, head, base), retired).await? {
            return Ok(found);
        }
        let mut body = json!({"title": title, "head": head, "base": base, "body": body});
        if draft {
            body["draft"] = json!(true);
        }
        match s
            .call::<WirePull>(ApiRequest::new(Method::POST, "/pulls").json(&body))
            .await
        {
            Ok(created) => created.pull(),
            // A PR created since the first read can also make GitHub answer 422.
            Err(error @ GitHubApiError::Invalid { .. }) => s
                .find_pull((&head_filter, head, base), retired)
                .await?
                .ok_or(error),
            Err(error) => Err(error),
        }
    }
}

#[async_trait::async_trait]
impl GitHubAdapter for GitHubApp {
    async fn branch_open_pull_request(
        &self,
        repo: &GitHubRepository,
        head: &str,
    ) -> GitHubResult<Option<PullRequest>> {
        let head = short_branch(head)?;
        let session = Session::new(self, repo).await?;
        let filter = format!("{}:{head}", repo.owner);
        let pulls: Vec<WirePull> = session
            .call(
                ApiRequest::new(Method::GET, "/pulls")
                    .query(&[("state", "open"), ("head", &filter)]),
            )
            .await?;
        match pulls.first() {
            None => Ok(None),
            Some(pr) if pr.head.name == head => Ok(Some(session.pull(pr.number).await?.pull()?)),
            _ => Err(GitHubApiError::Protocol(
                "open pull request branch differs".into(),
            )),
        }
    }

    async fn open_fresh_or_find(
        &self,
        operation: uuid::Uuid,
        repo: &GitHubRepository,
        (head, base): (&str, &str),
        (title, body): (&str, &str),
    ) -> GitHubResult<PullRequest> {
        let head = short_branch(head)?;
        let base = short_branch(base)?;
        let session = Session::new(self, repo).await?;
        let marker = format!("<!-- aq-retained-pr:{operation} -->");
        let filter = format!("{}:{head}", repo.owner);
        if let Some(pr) = session.fresh_pull(&filter, head, base, &marker).await? {
            return Ok(pr);
        }
        if self.branch_open_pull_request(repo, head).await?.is_some() {
            return Err(GitHubApiError::InvalidInput("open_pull_request_exists"));
        }
        let body = format!("{body}\n\n{marker}");
        let body = json!({"head":head,"base":base,"title":title,"body":body});
        match session
            .call::<WirePull>(ApiRequest::new(Method::POST, "/pulls").json(&body))
            .await
        {
            Ok(pr) => pr.pull(),
            Err(error @ GitHubApiError::Invalid { .. }) => {
                if let Some(pr) = session.fresh_pull(&filter, head, base, &marker).await? {
                    Ok(pr)
                } else if self.branch_open_pull_request(repo, head).await?.is_some() {
                    Err(GitHubApiError::InvalidInput("open_pull_request_exists"))
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn repair_finding(
        &self,
        repo: &GitHubRepository,
        pr: u64,
        repair: uuid::Uuid,
        body: &str,
    ) -> GitHubResult<()> {
        let session = Session::new(self, repo).await?;
        let path = format!("/issues/{pr}/comments");
        let marker = format!("<!-- aq-delivery-repair:{repair} -->");
        let comments = session
            .pages(&path, |value| {
                value
                    .as_array()
                    .cloned()
                    .ok_or_else(|| GitHubApiError::Protocol("invalid pull request comments".into()))
            })
            .await?;
        let body = format!("{marker}\n{body}");
        if !comments.iter().any(|comment| {
            comment["body"] == body
                && comment["performed_via_github_app"]["id"] == self.credentials.app_id()
        }) {
            let _: Value = session
                .call(ApiRequest::new(Method::POST, &path).json(&json!({"body": body})))
                .await?;
        }
        Ok(())
    }

    async fn branch_has_draft(
        &self,
        repo: &GitHubRepository,
        head_branch: &str,
    ) -> GitHubResult<bool> {
        let head = short_branch(head_branch)?;
        let head_filter = format!("{}:{head}", repo.owner);
        let repository = format!("{}/{}", repo.owner, repo.name);
        let s = Session::new(self, repo).await?;
        let per_page = GITHUB_MAX_PER_PAGE.to_string();
        for page in 1.. {
            let page = page.to_string();
            let pulls: Vec<WirePull> = s
                .call(ApiRequest::new(Method::GET, "/pulls").query(&[
                    ("state", "open"),
                    ("head", &head_filter),
                    ("per_page", &per_page),
                    ("page", &page),
                ]))
                .await?;
            for pull in &pulls {
                if pull.head.name != head || pull.state != "open" {
                    return Err(GitHubApiError::Protocol(
                        "unexpected task branch pull request".into(),
                    ));
                }
                if pull
                    .head
                    .repo
                    .as_ref()
                    .is_some_and(|head| !head.full_name.eq_ignore_ascii_case(&repository))
                {
                    continue;
                }
                match pull.draft {
                    Some(true) => return Ok(true),
                    Some(false) => {}
                    None => {
                        return Err(GitHubApiError::Protocol(
                            "pull request without draft state".into(),
                        ));
                    }
                }
            }
            if pulls.len() < GITHUB_MAX_PER_PAGE {
                break;
            }
        }
        Ok(false)
    }

    async fn default_branch_checks(
        &self,
        repo: &GitHubRepository,
        branch: &str,
    ) -> GitHubResult<crate::default_branch_checks::HeadChecks> {
        let s = Session::new(self, repo).await?;
        let branch = short_branch(branch)?;
        let value: Value = s
            .call(ApiRequest::new(Method::GET, &format!("/branches/{branch}")))
            .await?;
        let head = value["commit"]["sha"]
            .as_str()
            .ok_or_else(|| GitHubApiError::Protocol("branch without a head".into()))?;
        commit_sha(head)?;
        let reported = s.reported_checks(head).await?;
        let (state, failing, _) = checks::evaluate(&BTreeMap::new(), &reported);
        Ok(crate::default_branch_checks::HeadChecks {
            head: head.to_owned(),
            state,
            failing,
        })
    }
    async fn protected_branch_checks(
        &self,
        repo: &GitHubRepository,
        branch: &str,
    ) -> GitHubResult<crate::default_branch_checks::HeadChecks> {
        let s = Session::new(self, repo).await?;
        s.protected_branch_checks(short_branch(branch)?).await
    }

    async fn open_or_find(
        &self,
        repo: &GitHubRepository,
        head_branch: &str,
        base_branch: &str,
        title: &str,
        body: &str,
    ) -> GitHubResult<PullRequest> {
        self.open_or_find_after(repo, (head_branch, base_branch), (title, body), &[])
            .await
    }

    async fn open_or_find_after(
        &self,
        repo: &GitHubRepository,
        branches: (&str, &str),
        text: (&str, &str),
        retired: &[u64],
    ) -> GitHubResult<PullRequest> {
        self.open_pull(repo, branches, text, retired, false).await
    }

    async fn open_draft_or_find(
        &self,
        repo: &GitHubRepository,
        branches: (&str, &str),
        text: (&str, &str),
        retired: &[u64],
    ) -> GitHubResult<PullRequest> {
        self.open_pull(repo, branches, text, retired, true).await
    }

    async fn describe(&self, repo: &GitHubRepository, pr: u64, body: &str) -> GitHubResult<()> {
        let s = Session::new(self, repo).await?;
        s.call::<Value>(
            ApiRequest::new(Method::PATCH, &format!("/pulls/{}", pr_number(pr)?))
                .json(&json!({ "body": body })),
        )
        .await
        .map(drop)
    }

    async fn ready_for_review(&self, repo: &GitHubRepository, pr: u64) -> GitHubResult<()> {
        let s = Session::new(self, repo).await?;
        let pull = s.pull(pr).await?;
        if pull.draft != Some(true) {
            return Ok(());
        }
        let id = pull
            .node_id
            .ok_or_else(|| GitHubApiError::Protocol("pull request without node id".into()))?;
        s.graphql::<Value>(
            "mutation($id:ID!){markPullRequestReadyForReview(input:{pullRequestId:$id}){pullRequest{isDraft}}}",
            json!({"id": id}),
        )
        .await
        .map(drop)
    }

    async fn rerun_failed_jobs(
        &self,
        repo: &GitHubRepository,
        head_sha: &str,
    ) -> GitHubResult<crate::policy::Rerun> {
        use crate::policy::Rerun;
        let head = commit_sha(head_sha)?;
        let s = Session::new(self, repo).await?;
        let runs: Value = s
            .call(ApiRequest::new(Method::GET, "/actions/runs").query(&[
                ("head_sha", head),
                ("per_page", &GITHUB_MAX_PER_PAGE.to_string()),
            ]))
            .await?;
        let failed: Vec<u64> = checks::array(runs, Some("workflow_runs"))?
            .iter()
            .filter(|run| {
                run["head_sha"] == head
                    && run["status"] == "completed"
                    && matches!(
                        run["conclusion"].as_str(),
                        Some("failure" | "timed_out" | "cancelled" | "startup_failure")
                    )
            })
            .filter_map(|run| run["id"].as_u64())
            .collect();
        if failed.is_empty() {
            return Ok(Rerun::NothingToRerun);
        }
        for run in failed {
            s.call::<serde::de::IgnoredAny>(ApiRequest::new(
                Method::POST,
                &format!("/actions/runs/{run}/rerun-failed-jobs"),
            ))
            .await?;
        }
        Ok(Rerun::Requested)
    }

    async fn pull_request(&self, repo: &GitHubRepository, pr: u64) -> GitHubResult<PullRequest> {
        let s = Session::new(self, repo).await?;
        s.pull(pr).await?.pull()
    }

    async fn delivery_pull_request(
        &self,
        repo: &GitHubRepository,
        pr: u64,
    ) -> GitHubResult<Option<TaskPullRequest>> {
        let s = Session::new(self, repo).await?;
        let detail = match s.pull(pr).await {
            Ok(detail) => detail,
            Err(GitHubApiError::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        let full_name = format!("{}/{}", repo.owner, repo.name);
        if [&detail.head, &detail.base].iter().any(|endpoint| {
            endpoint
                .repo
                .as_ref()
                .is_none_or(|r| !r.full_name.eq_ignore_ascii_case(&full_name))
        }) {
            return Ok(None);
        }
        detail.delivery_pull().map(Some)
    }

    async fn merged_task_pull_request(
        &self,
        repo: &GitHubRepository,
        head_branch: &str,
        base_branch: &str,
    ) -> GitHubResult<Option<TaskPullRequest>> {
        /// More pull requests than this for one task branch are not a task's.
        const MOST: usize = 10;
        let head = short_branch(head_branch)?;
        let base = short_branch(base_branch)?;
        let s = Session::new(self, repo).await?;
        let head_filter = format!("{}:{head}", repo.owner);
        let found: Vec<WirePull> = s
            .call(ApiRequest::new(Method::GET, "/pulls").query(&[
                ("state", "closed"),
                ("head", &head_filter),
                ("base", base),
            ]))
            .await?;
        if found.len() > MOST {
            return Err(GitHubApiError::Protocol(
                "too many pull requests for one task branch".into(),
            ));
        }
        let full_name = format!("{}/{}", repo.owner, repo.name);
        let mut merged = None;
        for listed in found
            .iter()
            .filter(|p| p.head.name == head && p.base.name == base)
        {
            // The detail endpoint distinguishes closed from merged.
            let detail = s.pull(listed.number).await?;
            if detail.head.name != head
                || detail.base.name != base
                || [&detail.head, &detail.base].iter().any(|endpoint| {
                    endpoint
                        .repo
                        .as_ref()
                        .is_some_and(|r| !r.full_name.eq_ignore_ascii_case(&full_name))
                })
            {
                continue;
            }
            let pull = detail.delivery_pull()?;
            if pull.pull_request.state != PullRequestState::Merged {
                continue;
            }
            if merged.is_some() {
                return Err(GitHubApiError::Protocol(
                    "more than one merged pull request for the task branch".into(),
                ));
            }
            merged = Some(pull);
        }
        Ok(merged)
    }

    async fn commit_pull_requests(
        &self,
        repo: &GitHubRepository,
        sha: &str,
        base_branch: &str,
    ) -> GitHubResult<Vec<CommitPullRequest>> {
        /// More pull requests than this for one commit are no integration.
        const MOST: usize = 10;
        let sha = commit_sha(sha)?;
        let base = short_branch(base_branch)?;
        let s = Session::new(self, repo).await?;
        let listed: Vec<WirePull> = match s
            .call(ApiRequest::new(
                Method::GET,
                &format!("/commits/{sha}/pulls"),
            ))
            .await
        {
            Ok(listed) => listed,
            // GitHub does not know the commit: no pull request contains it.
            Err(GitHubApiError::NotFound | GitHubApiError::Invalid { .. }) => Vec::new(),
            Err(error) => return Err(error),
        };
        if listed.len() > MOST {
            return Err(GitHubApiError::Protocol(
                "too many pull requests contain the commit".into(),
            ));
        }
        let full_name = format!("{}/{}", repo.owner, repo.name);
        let mut merged = Vec::new();
        for listed in listed.iter().filter(|p| p.base.name == base) {
            // The detail endpoint distinguishes closed from merged.
            let detail = s.pull(listed.number).await?;
            let base_repository = detail.base.repo.as_ref().map(|r| r.full_name.as_str());
            if detail.base.name != base
                || base_repository.is_some_and(|name| !name.eq_ignore_ascii_case(&full_name))
            {
                continue;
            }
            let pull_request = detail.pull()?;
            if pull_request.state != PullRequestState::Merged {
                continue;
            }
            let merge_sha = detail
                .merge_commit_sha
                .as_deref()
                .and_then(|sha| commit_sha(sha).ok())
                .map(str::to_owned);
            merged.push(CommitPullRequest {
                pull_request,
                head_branch: detail.head.name.clone(),
                head_repository: detail.head.repo.as_ref().map(|r| r.full_name.clone()),
                merge_sha,
            });
        }
        Ok(merged)
    }

    async fn base_protection(
        &self,
        repo: &GitHubRepository,
        branch: &str,
    ) -> GitHubResult<BaseProtection> {
        let branch = short_branch(branch)?;
        let s = Session::new(self, repo).await?;
        s.protection(branch).await
    }

    async fn checks(
        &self,
        repo: &GitHubRepository,
        pr: u64,
        required: Option<&[String]>,
    ) -> GitHubResult<Checks> {
        let s = Session::new(self, repo).await?;
        let pull_request = s.pull(pr).await?.pull()?;
        let base = short_branch(&pull_request.base_branch)?;
        let head_sha = commit_sha(&pull_request.head_sha).map_err(|_| {
            GitHubApiError::Protocol("pull request head is not an object id".into())
        })?;
        let (mut requirements, merge_queue) = match s.base_rules(base).await {
            Err(GitHubApiError::RulesUnavailable) => {
                return s.private_checks(pull_request, required).await;
            }
            other => other?,
        };
        for name in required.into_iter().flatten() {
            requirements.entry(name.clone()).or_default();
        }
        let reported = s.reported_checks(head_sha).await?;
        let (state, failed, required_progress) = checks::evaluate(&requirements, &reported);
        let state = checks::unblocked(state, requirements.is_empty(), &pull_request);
        Ok(Checks {
            state,
            failed,
            required: requirements.into_keys().collect(),
            pull_request,
            merge_queue,
            required_progress,
        })
    }

    async fn failed_check_log(
        &self,
        repo: &GitHubRepository,
        head_sha: &str,
        failed: &[String],
        bytes: u64,
    ) -> GitHubResult<Option<String>> {
        let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
        if bytes == 0 || failed.is_empty() {
            return Ok(None);
        }
        let s = Session::new(self, repo).await?;
        let runs = s.failed_runs(commit_sha(head_sha)?, failed).await?;
        if runs.is_empty() {
            return Ok(None);
        }
        // The bound is for the whole record: the failed jobs share it.
        let share = bytes / runs.len();
        let mut sections = Vec::new();
        for (name, (job, page)) in runs {
            let title: String = name.chars().filter(|c| !c.is_control()).take(80).collect();
            let page: String = (page.iter().flat_map(|p| p.chars()))
                .take_while(|c| !c.is_control() && !c.is_whitespace())
                .take(200)
                .collect();
            let header = match page.is_empty() {
                true => format!("== {title} ==\n"),
                false => format!("== {title} ==\n{page}\n"),
            };
            let Some(room) = share.checked_sub(header.len() + 1).filter(|r| *r > 0) else {
                continue;
            };
            let mut excerpt = log_excerpt::Excerpt::new(room);
            // A log that cannot be read (no Actions read permission, gone)
            // leaves the check's name and page; one cut short, what it showed.
            let _ = (s.app.client())
                .send_text_lines(
                    &format!("{}/actions/jobs/{job}/logs", s.path),
                    Auth::Installation(&s.token),
                    room,
                    |line| excerpt.line(line),
                )
                .await;
            sections.push(
                match log_tail::log_tail(excerpt.finish().as_bytes(), room) {
                    Some(text) => format!("{header}{text}\n"),
                    None => header,
                },
            );
        }
        let joined = sections.concat();
        Ok((!joined.is_empty()).then(|| joined.trim_end().to_owned()))
    }

    async fn merge(
        &self,
        repo: &GitHubRepository,
        pr: u64,
        method: MergeMethod,
        expected_head_sha: &str,
        expected_base: &str,
        queue: QueueWait<'_>,
    ) -> GitHubResult<MergeOutcome> {
        self.merge_observed(
            repo,
            pr,
            method,
            expected_head_sha,
            expected_base,
            queue,
            &mut MergeObservation {
                verify_migrations: true,
                ..MergeObservation::default()
            },
        )
        .await
    }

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
        let expected = commit_sha(expected_head_sha)?;
        let s = Session::new(self, repo).await?;
        merge::MergeTarget {
            repo,
            head: expected,
            base: expected_base,
            queue,
        }
        .merge(&s, pr, method, observation)
        .await
    }

    async fn close(&self, repo: &GitHubRepository, pr: u64) -> GitHubResult<PullRequest> {
        let s = Session::new(self, repo).await?;
        let closed: WirePull = s
            .call(
                ApiRequest::new(Method::PATCH, &format!("/pulls/{}", pr_number(pr)?))
                    .json(&json!({"state": "closed"})),
            )
            .await?;
        closed.pull()
    }

    async fn dequeue(&self, repo: &GitHubRepository, pr: u64) -> GitHubResult<bool> {
        let s = Session::new(self, repo).await?;
        queue::dequeue(&s, repo, pr_number(pr)?).await
    }

    async fn queue_membership(
        &self,
        repo: &GitHubRepository,
        pull: &PullRequest,
    ) -> GitHubResult<Option<QueueEntry>> {
        let s = Session::new(self, repo).await?;
        let queued = s.queue_look(repo, pr_number(pull.number)?).await?;
        Ok(queued.membership(&pull.head_sha, &pull.base_branch))
    }

    async fn enqueue(
        &self,
        repo: &GitHubRepository,
        pr: u64,
        expected_head_sha: &str,
    ) -> GitHubResult<bool> {
        let head = commit_sha(expected_head_sha)?;
        let s = Session::new(self, repo).await?;
        s.enqueue(repo, pr_number(pr)?, head).await
    }

    async fn branch_head(
        &self,
        repo: &GitHubRepository,
        branch: &str,
    ) -> GitHubResult<Option<String>> {
        let branch = short_branch(branch)?;
        let reference = format!("heads/{branch}");
        let s = Session::new(self, repo).await?;
        let refs: Vec<WireGitRef> = s
            .call(ApiRequest::new(
                Method::GET,
                &format!("/git/matching-refs/{reference}"),
            ))
            .await?;
        // A successful listing can prove absence. A 404 can also mean lost access.
        let full = format!("refs/{reference}");
        let Some(reference) = refs.iter().find(|reference| reference.name == full) else {
            return Ok(None);
        };
        if reference.object.kind != "commit" {
            return Err(GitHubApiError::Protocol(
                "unexpected branch reference".into(),
            ));
        }
        let sha = commit_sha(&reference.object.sha)?;
        Ok(Some(sha.to_owned()))
    }

    async fn delete_branch(
        &self,
        repo: &GitHubRepository,
        branch: &str,
    ) -> GitHubResult<BranchDeletion> {
        let branch = short_branch(branch)?;
        let s = Session::new(self, repo).await?;
        let deleted: GitHubResult<()> = s
            .call(ApiRequest::new(
                Method::DELETE,
                &format!("/git/refs/heads/{branch}"),
            ))
            .await;
        match deleted {
            Ok(()) => Ok(BranchDeletion::Deleted),
            Err(GitHubApiError::NotFound) => Ok(BranchDeletion::AlreadyAbsent),
            // GitHub answers a delete of a missing ref with 422 and this message.
            Err(GitHubApiError::Invalid { message })
                if message.starts_with("Reference does not exist") =>
            {
                Ok(BranchDeletion::AlreadyAbsent)
            }
            Err(e) => Err(e),
        }
    }

    async fn update_branch(
        &self,
        repo: &GitHubRepository,
        pr: u64,
        expected_head_sha: &str,
    ) -> GitHubResult<()> {
        let body = json!({"expected_head_sha": commit_sha(expected_head_sha)?});
        let path = format!("/pulls/{}/update-branch", pr_number(pr)?);
        let s = Session::new(self, repo).await?;
        // 202: GitHub merges the base in later; the body only says so.
        s.call::<serde::de::IgnoredAny>(ApiRequest::new(Method::PUT, &path).json(&body))
            .await
            .map(drop)
    }

    async fn refresh_queue_branch(
        &self,
        repo: &GitHubRepository,
        pr: &PullRequest,
        branch: &str,
        removal: &InvalidQueueRemoval,
    ) -> GitHubResult<()> {
        let s = Session::new(self, repo).await?;
        let pull = s.pull(pr.number).await?;
        let repository = format!("{}/{}", repo.owner, repo.name);
        if pull.state()? != PullRequestState::Open
            || pull.head.sha != pr.head_sha
            || pull.head.name != short_branch(branch)?
            || !pull
                .head
                .repo
                .as_ref()
                .is_some_and(|r| r.full_name.eq_ignore_ascii_case(&repository))
            || pull.base.name != pr.base_branch
            || pull.base.sha != pr.base_sha
        {
            return Err(GitHubApiError::Invalid {
                message: "the approved pull request source or base changed before refresh".into(),
            });
        }
        match pull.mergeability(PullRequestState::Open) {
            Mergeability::Clean | Mergeability::Behind => {}
            Mergeability::Conflict => {
                return Err(GitHubApiError::Invalid {
                    message: "merge conflict".into(),
                });
            }
            _ => {
                return Err(GitHubApiError::Invalid {
                    message: "GitHub did not confirm a clean branch update".into(),
                });
            }
        }
        if !s
            .queue_look(repo, pr.number)
            .await?
            .can_refresh(pr, removal)
        {
            return Err(GitHubApiError::Invalid {
                message: "the queue changed before refresh".into(),
            });
        }
        self.update_branch(repo, pr.number, &pr.head_sha).await
    }

    async fn commit_parents(
        &self,
        repo: &GitHubRepository,
        sha: &str,
    ) -> GitHubResult<Vec<String>> {
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
            parents: Vec<WireSha>,
        }
        #[derive(Deserialize)]
        struct WireSha {
            sha: String,
        }
        let path = format!("/git/commits/{}", commit_sha(sha)?);
        let s = Session::new(self, repo).await?;
        let commit: Commit = s.call(ApiRequest::new(Method::GET, &path)).await?;
        if commit.sha != sha {
            return Err(GitHubApiError::Protocol(
                "commit differs from the requested sha".into(),
            ));
        }
        Ok(commit.parents.into_iter().map(|p| p.sha).collect())
    }

    async fn compare_commits(
        &self,
        repo: &GitHubRepository,
        base: &str,
        head: &str,
        include_commits: bool,
    ) -> GitHubResult<CommitComparison> {
        let path = format!("/compare/{}...{}", commit_sha(base)?, commit_sha(head)?);
        let session = Session::new(self, repo).await?;
        let read = |page: usize| {
            let session = &session;
            let path = &path;
            async move {
                let size = if include_commits { "100" } else { "1" };
                session
                    .call::<CommitComparison>(
                        ApiRequest::new(Method::GET, path)
                            .query(&[("per_page", size), ("page", &page.to_string())]),
                    )
                    .await
            }
        };
        let mut comparison = read(1).await?;
        commit_sha(&comparison.merge_base_commit.sha)?;
        if !include_commits {
            return Ok(comparison);
        }
        let invalid = || GitHubApiError::Protocol("incomplete commit comparison".into());
        let mut page = 1;
        while comparison.commits.len() < comparison.ahead_by {
            if comparison.commits.len() != page * GITHUB_MAX_PER_PAGE {
                return Err(invalid());
            }
            page += 1;
            let next = read(page).await?;
            if next.ahead_by != comparison.ahead_by
                || next.behind_by != comparison.behind_by
                || next.merge_base_commit.sha != comparison.merge_base_commit.sha
                || next.commits.is_empty()
            {
                return Err(invalid());
            }
            comparison.commits.extend(next.commits);
        }
        let mut unique = BTreeSet::new();
        for commit in &comparison.commits {
            if !unique.insert(commit_sha(&commit.sha)?) {
                return Err(invalid());
            }
            for parent in &commit.parents {
                commit_sha(&parent.sha)?;
            }
        }
        if unique.len() != comparison.ahead_by {
            return Err(invalid());
        }
        Ok(comparison)
    }
    /// The repository over git's smart HTTP on the forge's web host, with the
    /// installation token as git's HTTPS credential (`x-access-token`).
    async fn git_remote(
        &self,
        repo: &GitHubRepository,
    ) -> GitHubResult<crate::migration_renumber::ForgeRemote> {
        use base64::Engine;
        let s = Session::new(self, repo).await?;
        let credential = base64::engine::general_purpose::STANDARD
            .encode(format!("x-access-token:{}", s.token.secret()));
        Ok(crate::migration_renumber::ForgeRemote {
            url: format!(
                "{}/{}/{}.git",
                git_web_base(self.client().base()),
                repo.owner,
                repo.name
            ),
            header: Some(format!("Authorization: Basic {credential}")),
        })
    }
}

/// The web host git serves repositories on, for an API base: github.com for
/// `api.github.com`, and the same host without `/api/v3` for an Enterprise
/// server.
fn git_web_base(api: &reqwest::Url) -> String {
    let mut web = api.clone();
    if web.host_str() == Some("api.github.com") {
        let _ = web.set_host(Some("github.com"));
    }
    let path = web.path().trim_end_matches('/');
    let path = path.strip_suffix("/api/v3").unwrap_or(path).to_owned();
    web.set_path(&path);
    web.as_str().trim_end_matches('/').to_owned()
}

#[cfg(test)]
#[test]
fn the_git_host_follows_the_api_base() {
    let base = |s: &str| git_web_base(&reqwest::Url::parse(s).unwrap());
    assert_eq!(base("https://api.github.com"), "https://github.com");
    assert_eq!(base("https://api.github.com/"), "https://github.com");
    assert_eq!(
        base("https://ghe.example.test/api/v3"),
        "https://ghe.example.test"
    );
    assert_eq!(
        base("http://127.0.0.1:8080/api/v3/"),
        "http://127.0.0.1:8080"
    );
}
