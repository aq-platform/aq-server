//! Release receipts: whether one exact commit of a repository's release branch
//! has a successful push run of every required GitHub Actions workflow (for AQ
//! Server: `ci.yml` and `server-image.yml` on `main`).
//!
//! Read-only: the App's installation token for the one repository reads
//! `GET /actions/runs?head_sha=` and `GET /branches/{branch}`; nothing is
//! written and no credential leaves this module. Every filter that decides
//! qualification (repository, `push` event, branch, commit, workflow file) is
//! applied here to the records GitHub returns, so a green run for a pull
//! request, a merge queue group, another branch or another commit is reported
//! as ignored and can never qualify.
use super::{ApiRequest, Auth, GitHubApiError, GitHubApp, GitHubResult};
use super::{valid_login, valid_repository};
use reqwest::Method;
use serde::{Deserialize, Serialize};

/// GitHub protocol: the largest `per_page` list endpoints accept.
const PER_PAGE: usize = 100;
/// Runs on one commit are few; this bounds a misbehaving listing.
const MAX_PAGES: usize = 10;
/// The only event a release receipt accepts.
pub const PUSH: &str = "push";

/// The configured release: `owner/name`, its release branch and the workflow
/// files (`ci.yml`, under `.github/workflows/`) that must each succeed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReleaseTarget {
    pub owner: String,
    pub name: String,
    pub branch: String,
    pub workflows: Vec<String>,
}
impl ReleaseTarget {
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
    /// The run `path` GitHub reports for workflow file `file`.
    fn path_of(file: &str) -> String {
        format!(".github/workflows/{file}")
    }
}

/// A workflow run as `GET /repos/{o}/{r}/actions/runs` lists it (the fields
/// qualification reads). Unknown fields are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRun {
    pub id: u64,
    #[serde(default)]
    pub run_attempt: Option<u64>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub event: String,
    #[serde(default)]
    pub head_branch: Option<String>,
    #[serde(default)]
    pub head_sha: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub conclusion: Option<String>,
    #[serde(default)]
    pub html_url: Option<String>,
    #[serde(default, skip_serializing)]
    pub repository: Option<WireRepository>,
    #[serde(default, skip_serializing)]
    pub head_repository: Option<WireRepository>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRepository {
    pub full_name: String,
}

/// One required workflow's verdict on the commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The newest qualifying run completed with `success`.
    Passed,
    /// The newest qualifying run has not finished.
    Pending,
    /// No qualifying run exists (yet).
    Missing,
    /// Completed without success: tests or the build failed (`failure`,
    /// `timed_out`, `startup_failure`, `action_required`, `neutral`, `skipped`).
    Failed,
    /// Cancelled while the commit is still the branch head (or the head is unknown).
    Cancelled,
    /// Cancelled after the branch moved past the commit, or `stale`: a newer
    /// commit replaced it. Not a test failure.
    Superseded,
}

/// The commit's overall state. `Pending` until every required workflow has a
/// finished run; `Qualified` only when all of them passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseState {
    Qualified,
    Pending,
    Failed,
    Cancelled,
    Superseded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkflowCheck {
    /// The configured workflow file.
    pub workflow: String,
    pub verdict: Verdict,
    /// The newest qualifying run, when there is one.
    pub run: Option<WorkflowRun>,
}

/// Why a listed run on the commit did not count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IgnoredRun {
    pub id: u64,
    pub path: String,
    pub event: String,
    pub head_branch: Option<String>,
    pub head_sha: String,
    pub conclusion: Option<String>,
    pub reason: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReleaseChecks {
    pub repository: String,
    pub event: &'static str,
    pub branch: String,
    pub commit: String,
    /// The branch head when read, so a caller can see whether the commit is current.
    pub branch_head: Option<String>,
    pub state: ReleaseState,
    pub checks: Vec<WorkflowCheck>,
    pub ignored_runs: Vec<IgnoredRun>,
}

fn is_commit(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Why `run` does not count, or `None` when it is a push run of a required
/// workflow on the target repository, branch and commit.
fn disqualified(target: &ReleaseTarget, commit: &str, run: &WorkflowRun) -> Option<&'static str> {
    let full = target.full_name();
    let same = |r: &Option<WireRepository>| {
        r.as_ref()
            .is_some_and(|r| r.full_name.eq_ignore_ascii_case(&full))
    };
    if !same(&run.repository) || (run.head_repository.is_some() && !same(&run.head_repository)) {
        return Some("other_repository");
    }
    if run.event != PUSH {
        return Some("not_a_push");
    }
    if run.head_branch.as_deref() != Some(target.branch.as_str()) {
        return Some("other_branch");
    }
    if run.head_sha != commit {
        return Some("other_commit");
    }
    let path = run.path.split('@').next().unwrap_or_default();
    if !target
        .workflows
        .iter()
        .any(|w| ReleaseTarget::path_of(w) == path)
    {
        return Some("not_required");
    }
    None
}

fn verdict(run: &WorkflowRun, commit: &str, branch_head: Option<&str>) -> Verdict {
    if run.status.as_deref() != Some("completed") {
        return Verdict::Pending;
    }
    match run.conclusion.as_deref() {
        Some("success") => Verdict::Passed,
        Some("stale") => Verdict::Superseded,
        Some("cancelled") if branch_head.is_some_and(|head| head != commit) => Verdict::Superseded,
        Some("cancelled") => Verdict::Cancelled,
        // A completed run always has a conclusion; treat its absence as unfinished.
        None => Verdict::Pending,
        Some(_) => Verdict::Failed,
    }
}

/// Qualification of `commit` from the runs GitHub listed for it. Pure: the
/// tests feed it representative run records.
pub fn evaluate(
    target: &ReleaseTarget,
    commit: &str,
    branch_head: Option<&str>,
    runs: &[WorkflowRun],
) -> ReleaseChecks {
    let mut ignored = Vec::new();
    let mut counted: Vec<&WorkflowRun> = Vec::new();
    for run in runs {
        match disqualified(target, commit, run) {
            Some(reason) => ignored.push(IgnoredRun {
                id: run.id,
                path: run.path.clone(),
                event: run.event.clone(),
                head_branch: run.head_branch.clone(),
                head_sha: run.head_sha.clone(),
                conclusion: run.conclusion.clone(),
                reason,
            }),
            None => counted.push(run),
        }
    }
    let checks: Vec<WorkflowCheck> = target
        .workflows
        .iter()
        .map(|workflow| {
            let path = ReleaseTarget::path_of(workflow);
            // A re-run keeps its id and GitHub lists its latest attempt; a
            // newer push run of the same commit has a higher id.
            let newest = counted
                .iter()
                .filter(|r| r.path.split('@').next() == Some(path.as_str()))
                .max_by_key(|r| (r.id, r.run_attempt));
            WorkflowCheck {
                workflow: workflow.clone(),
                verdict: newest.map_or(Verdict::Missing, |r| verdict(r, commit, branch_head)),
                run: newest.map(|r| (*r).clone()),
            }
        })
        .collect();
    let any = |v: Verdict| checks.iter().any(|c| c.verdict == v);
    let state = if checks.is_empty() || any(Verdict::Pending) || any(Verdict::Missing) {
        ReleaseState::Pending
    } else if checks.iter().all(|c| c.verdict == Verdict::Passed) {
        ReleaseState::Qualified
    } else if any(Verdict::Failed) {
        ReleaseState::Failed
    } else if any(Verdict::Cancelled) {
        ReleaseState::Cancelled
    } else {
        ReleaseState::Superseded
    };
    ReleaseChecks {
        repository: target.full_name(),
        event: PUSH,
        branch: target.branch.clone(),
        commit: commit.to_owned(),
        branch_head: branch_head.map(str::to_owned),
        state,
        checks,
        ignored_runs: ignored,
    }
}

#[derive(Deserialize)]
struct RunsPage {
    workflow_runs: Vec<WorkflowRun>,
}

impl GitHubApp {
    /// Reads the runs on `commit` and the branch head, then [`evaluate`]s.
    pub async fn release_checks(
        &self,
        target: &ReleaseTarget,
        commit: &str,
    ) -> GitHubResult<ReleaseChecks> {
        if !valid_login(&target.owner) || !valid_repository(&target.name) {
            return Err(GitHubApiError::InvalidInput("invalid owner or repository"));
        }
        if !is_commit(commit) {
            return Err(GitHubApiError::InvalidInput(
                "commit is not a full lowercase commit id",
            ));
        }
        let branch_ok = !target.branch.is_empty()
            && crate::branch(&format!("refs/heads/{}", target.branch)).is_ok()
            && !target.branch.contains(['%', '#', '?']);
        if !branch_ok {
            return Err(GitHubApiError::InvalidInput("invalid branch name"));
        }
        let token = self.installation_token(&target.owner, &target.name).await?;
        let prefix = format!("/repos/{}/{}", target.owner, target.name);
        let per_page = PER_PAGE.to_string();
        let mut runs = Vec::new();
        for page in 1..=MAX_PAGES {
            let page = page.to_string();
            let query = [
                ("head_sha", commit),
                ("per_page", per_page.as_str()),
                ("page", page.as_str()),
            ];
            let listed: RunsPage = self
                .client()
                .send(
                    ApiRequest::new(Method::GET, "/actions/runs")
                        .query(&query)
                        .under(&prefix),
                    Auth::Installation(&token),
                )
                .await?;
            let full = listed.workflow_runs.len() >= PER_PAGE;
            runs.extend(listed.workflow_runs);
            if !full {
                break;
            }
        }
        let branch: serde_json::Value = self
            .client()
            .send(
                ApiRequest::new(Method::GET, &format!("/branches/{}", target.branch))
                    .under(&prefix),
                Auth::Installation(&token),
            )
            .await?;
        let head = branch["commit"]["sha"].as_str().filter(|s| is_commit(s));
        Ok(evaluate(target, commit, head, &runs))
    }
}

/// The workflow whose `CARGO_FEATURES` env entry is AQ Server's production
/// feature string. The host release adapter pins that string, so a release
/// whose string differs from the deployed one needs the owner's adapter
/// update before `server.deploy` (`docs/operations/host-control.md`).
pub const FEATURES_WORKFLOW: &str = ".github/workflows/server-image.yml";
/// A workflow file larger than this is not read.
const MAX_WORKFLOW_BYTES: usize = 256 * 1024;

/// The value of the single `CARGO_FEATURES:` entry in `text` (as
/// `scripts/release-pair.py check-workflow` reads it), or `None` when there
/// is none or more than one.
pub fn workflow_features(text: &str) -> Option<String> {
    let mut found = text.lines().filter_map(|line| {
        let rest = line.trim_start().strip_prefix("CARGO_FEATURES:")?;
        let rest = rest.split(" #").next().unwrap_or_default().trim();
        let value = rest.trim_matches(|c| c == '"' || c == '\'');
        (!value.is_empty() && !value.contains(char::is_whitespace)).then(|| value.to_owned())
    });
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

#[derive(Deserialize)]
struct FileContents {
    #[serde(default)]
    encoding: String,
    #[serde(default)]
    content: String,
}

impl GitHubApp {
    /// The production feature string at each of `commits`, read from
    /// [`FEATURES_WORKFLOW`] with `GET /contents` (one installation token).
    /// `None` for a commit without the workflow or without one entry.
    pub async fn production_features(
        &self,
        target: &ReleaseTarget,
        commits: &[&str],
    ) -> GitHubResult<Vec<Option<String>>> {
        use base64::Engine;
        if !valid_login(&target.owner) || !valid_repository(&target.name) {
            return Err(GitHubApiError::InvalidInput("invalid owner or repository"));
        }
        if !commits.iter().all(|c| is_commit(c)) {
            return Err(GitHubApiError::InvalidInput(
                "commit is not a full lowercase commit id",
            ));
        }
        let token = self.installation_token(&target.owner, &target.name).await?;
        let prefix = format!("/repos/{}/{}", target.owner, target.name);
        let path = format!("/contents/{FEATURES_WORKFLOW}");
        let mut out = Vec::with_capacity(commits.len());
        for commit in commits {
            let file: GitHubResult<FileContents> = self
                .client()
                .send(
                    ApiRequest::new(Method::GET, &path)
                        .query(&[("ref", *commit)])
                        .under(&prefix),
                    Auth::Installation(&token),
                )
                .await;
            let file = match file {
                Err(GitHubApiError::NotFound) => {
                    out.push(None);
                    continue;
                }
                other => other?,
            };
            if file.encoding != "base64" || file.content.len() > MAX_WORKFLOW_BYTES * 2 {
                return Err(GitHubApiError::Protocol(
                    "unexpected workflow file encoding or size".into(),
                ));
            }
            let packed: String = file.content.split_whitespace().collect();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(packed)
                .map_err(|_| GitHubApiError::Protocol("invalid workflow file content".into()))?;
            out.push(workflow_features(&String::from_utf8_lossy(&bytes)));
        }
        Ok(out)
    }
}
