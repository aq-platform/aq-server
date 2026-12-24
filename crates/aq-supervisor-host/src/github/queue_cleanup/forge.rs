//! Fresh, complete GitHub inventories for the queue cleanup decision.
use super::*;
use anyhow::{Context, bail};
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, BTreeSet};

// Full repository objects make even ten Actions runs exceed 100 KB. Keep
// each response below that upstream body cap without lowering the search bound.
const PAGE_SIZE: usize = 5;
const RUN_MAX_PAGES: usize = 1000 / PAGE_SIZE;
const MAX_PAGES: usize = 10;
pub(super) const QUEUE_PREFIX: &str = "gh-readonly-queue/";
pub(super) const FRESHNESS: std::time::Duration = std::time::Duration::from_secs(30);
const ACTIVE: [&str; 5] = ["queued", "in_progress", "waiting", "requested", "pending"];

pub(super) trait Gh {
    async fn call(&self, args: Vec<String>) -> Result<Reply>;
}

pub(super) struct Forge<G> {
    pub gh: G,
    pub repo: String,
}

impl<G: Gh> Forge<G> {
    async fn api(&self, method: &str, path: &str, fields: &[(&str, &str)]) -> Result<Http> {
        let mut args = vec![
            "api",
            "--hostname",
            "github.com",
            "--include",
            "--method",
            method,
            "--header",
            "Cache-Control: no-cache",
            path,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        for (name, value) in fields {
            args.extend(["--raw-field".into(), format!("{name}={value}")]);
        }
        let reply = self.gh.call(args).await?;
        Http::from_reply(reply)
    }

    async fn get(&self, endpoint: &str) -> Result<Http> {
        let path = format!("repos/{}/{endpoint}", self.repo);
        let http = self.api("GET", &path, &[]).await?;
        http.check_read()?;
        Ok(http)
    }

    pub async fn heads(&self) -> Result<Heads> {
        let mut heads = BTreeMap::new();
        let mut cursors = BTreeSet::new();
        let mut after = None::<String>;
        let mut identity = None;
        let (owner, name) = self.repo.split_once('/').context("expected OWNER/REPO")?;
        for _ in 0..MAX_PAGES {
            let mut fields = vec![("query", HEADS_QUERY), ("owner", owner), ("name", name)];
            if let Some(after) = &after {
                fields.push(("after", after));
            }
            let http = self.api("POST", "graphql", &fields).await?;
            http.check_read()?;
            let page: GraphReply = http.decode("GraphQL ref inventory")?;
            ensure!(page.errors.is_empty(), "GitHub GraphQL returned errors");
            let repo = page.data.repository;
            ensure!(
                repo.name_with_owner.eq_ignore_ascii_case(&self.repo) && repo.database_id > 0,
                "GitHub returned a different repository"
            );
            let current = (
                repo.database_id,
                repo.default_branch_ref,
                repo.refs.total_count,
            );
            ensure!(
                identity.get_or_insert_with(|| current.clone()) == &current,
                "GitHub ref inventory changed between pages"
            );
            for head in repo.refs.nodes {
                ensure!(
                    !head.name.is_empty()
                        && commit_id(&head.target.oid)
                        && heads.insert(head.name, head.target.oid).is_none(),
                    "GitHub ref inventory contains an invalid or duplicate ref"
                );
            }
            let (repository_id, base, total) = current;
            if !repo.refs.page_info.has_next_page {
                ensure!(
                    heads.len() == total && heads.contains_key(&base.name),
                    "GitHub ref inventory is incomplete"
                );
                let result = Heads {
                    repository_id,
                    base: base.name,
                    refs: heads,
                };
                self.verify_queue_refs(&result).await?;
                return Ok(result);
            }
            ensure!(
                heads.len() < total,
                "GitHub ref cursor disagrees with total"
            );
            let cursor = repo
                .refs
                .page_info
                .end_cursor
                .context("missing GitHub ref cursor")?;
            ensure!(
                !cursor.is_empty() && cursors.insert(cursor.clone()),
                "repeated GitHub ref cursor"
            );
            after = Some(cursor);
        }
        bail!("GitHub ref inventory exceeded the page limit")
    }

    // Check the synthetic refs against the Git refs API as well. A partial or
    // contradictory view is unsafe even if GraphQL reported a complete page.
    async fn verify_queue_refs(&self, heads: &Heads) -> Result<()> {
        let http = self
            .get("git/matching-refs/heads/gh-readonly-queue")
            .await?;
        ensure!(
            !http.has_next(),
            "GitHub matching refs inventory is paginated"
        );
        let refs: Vec<GitRef> = http.decode("matching refs inventory")?;
        let mut queue = BTreeMap::new();
        for entry in refs {
            let name = entry
                .reference
                .strip_prefix("refs/heads/")
                .context("unexpected GitHub matching ref")?;
            if !name.starts_with(QUEUE_PREFIX) {
                continue;
            }
            ensure!(
                entry.object.kind == "commit"
                    && commit_id(&entry.object.sha)
                    && queue.insert(name.to_owned(), entry.object.sha).is_none(),
                "GitHub matching refs contains an invalid or duplicate ref"
            );
        }
        ensure!(
            queue == heads.queue(),
            "GitHub queue ref inventories disagree"
        );
        Ok(())
    }

    pub async fn runs(&self) -> Result<Vec<Run>> {
        let mut runs = BTreeMap::new();
        for status in ACTIVE {
            let mut seen = BTreeSet::new();
            let mut total = None;
            for page in 1..=RUN_MAX_PAGES {
                let http = self.get(&format!(
                    "actions/runs?event=merge_group&status={status}&per_page={PAGE_SIZE}&page={page}"
                )).await?;
                let reply: RunsPage =
                    http.decode(&format!("{status} workflow run inventory page {page}"))?;
                // Filtered Actions searches return at most 1,000 records.
                ensure!(
                    reply.total_count < PAGE_SIZE * RUN_MAX_PAGES
                        && *total.get_or_insert(reply.total_count) == reply.total_count,
                    "GitHub workflow run inventory is capped or changed between pages"
                );
                for run in reply.workflow_runs {
                    ensure!(
                        seen.insert(run.key.id),
                        "duplicate GitHub workflow run on pages"
                    );
                    match runs.entry(run.key.id) {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(run);
                        }
                        std::collections::btree_map::Entry::Occupied(entry) => {
                            ensure!(
                                entry.get() == &run,
                                "GitHub workflow run changed during inventory"
                            );
                        }
                    }
                }
                ensure!(
                    seen.len() <= reply.total_count,
                    "GitHub workflow run total is inconsistent"
                );
                if seen.len() == reply.total_count {
                    ensure!(
                        !http.has_next(),
                        "GitHub workflow run inventory has unexpected next page"
                    );
                    break;
                }
                ensure!(
                    http.has_next() && page < RUN_MAX_PAGES && seen.len() == page * PAGE_SIZE,
                    "GitHub workflow run inventory is incomplete"
                );
            }
        }
        Ok(runs.into_values().collect())
    }

    pub async fn run(&self, key: &RunKey, exact_attempt: bool) -> Result<Run> {
        let mut endpoint = format!("actions/runs/{}", key.id);
        if exact_attempt {
            endpoint.push_str(&format!("/attempts/{}", key.run_attempt));
        }
        self.get(&endpoint)
            .await?
            .decode(&format!("workflow run {}", key.id))
    }

    pub async fn reachable(&self, candidate: &str, head: &str) -> Result<bool> {
        // GitHub includes file patches only on the first comparison page,
        // regardless of per_page. Page two retains the status and merge base
        // even when there are no more commits; ancestry needs no file list.
        let comparison: Comparison = self
            .get(&format!("compare/{candidate}...{head}?per_page=1&page=2"))
            .await?
            .decode(&format!("comparison {candidate}...{head}"))?;
        ensure!(
            comparison.base_commit.sha == candidate && commit_id(&comparison.merge_base_commit.sha),
            "GitHub comparison did not identify the expected commits"
        );
        let ancestor = comparison.merge_base_commit.sha == candidate;
        ensure!(
            matches!(
                comparison.status.as_str(),
                "ahead" | "identical" | "behind" | "diverged"
            ) && ancestor == matches!(comparison.status.as_str(), "ahead" | "identical"),
            "GitHub comparison status is inconsistent"
        );
        Ok(ancestor)
    }

    pub async fn cancel(&self, id: u64, force: bool) -> Receipt {
        let action = if force { "force-cancel" } else { "cancel" };
        let endpoint = format!("repos/{}/actions/runs/{id}/{action}", self.repo);
        match self.api("POST", &endpoint, &[]).await {
            Ok(http) => Receipt {
                status: Some(http.status),
                request_id: http.header("x-github-request-id").map(str::to_owned),
                error: (http.status != 202 || http.exit_code != 0).then(|| http.diagnostic()),
                recorded_at: Utc::now(),
            },
            Err(err) => Receipt::unknown(&err.to_string()),
        }
    }
}

pub(super) struct Http {
    status: u16,
    headers: String,
    body: String,
    stderr: String,
    exit_code: i32,
}

impl Http {
    pub(super) fn from_reply(reply: Reply) -> Result<Self> {
        let Some((headers, body)) = reply
            .stdout
            .split_once("\r\n\r\n")
            .or_else(|| reply.stdout.split_once("\n\n"))
        else {
            bail!(
                "GitHub returned no HTTP receipt: {}",
                bounded(&reply.stderr)
            );
        };
        let status = headers
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .filter(|_| headers.starts_with("HTTP/"))
            .context("invalid GitHub HTTP status")?;
        Ok(Self {
            status,
            headers: headers.to_owned(),
            body: body.to_owned(),
            stderr: reply.stderr,
            exit_code: reply.code,
        })
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    }

    fn has_next(&self) -> bool {
        self.header("link")
            .is_some_and(|link| link.contains("rel=\"next\""))
    }

    fn check_read(&self) -> Result<()> {
        ensure!(
            self.status == 200 && self.exit_code == 0,
            "GitHub inventory read failed: {}",
            self.diagnostic()
        );
        let date = self
            .header("date")
            .and_then(|date| DateTime::parse_from_rfc2822(date).ok())
            .context("GitHub inventory read has no HTTP Date")?;
        let skew = Utc::now().signed_duration_since(date).abs();
        ensure!(
            skew <= chrono::Duration::from_std(FRESHNESS)?
                && self
                    .header("age")
                    .is_none_or(|age| age.parse::<u64>() == Ok(0)),
            "GitHub inventory read is stale"
        );
        Ok(())
    }

    fn diagnostic(&self) -> String {
        format!(
            "HTTP {} ({}): {}",
            self.status,
            self.header("x-github-request-id")
                .unwrap_or("no request id"),
            // The body is unscrubbed (see `Proxy`), so scrub what is kept.
            aq_server::platform_diagnostics::scrub(bounded(if self.stderr.is_empty() {
                &self.body
            } else {
                &self.stderr
            }))
        )
    }

    /// Decodes the body of the response named `what`. A refusal names the
    /// response and the field path, never a value: GitHub data can contain
    /// secrets, and the refusal is kept in the audit.
    pub(super) fn decode<T: DeserializeOwned>(&self, what: &str) -> Result<T> {
        let mut body = serde_json::Deserializer::from_str(&self.body);
        let value = serde_path_to_error::deserialize(&mut body)
            .map_err(|error| malformed(what, &error.path().to_string(), error.inner()))?;
        body.end()
            .map_err(|error| malformed(what, "after the document", &error))?;
        Ok(value)
    }
}

fn malformed(what: &str, path: &str, error: &serde_json::Error) -> anyhow::Error {
    use serde_json::error::Category;
    let message = error.to_string();
    let problem = match error.classify() {
        Category::Syntax => "invalid JSON",
        Category::Eof => "truncated JSON",
        Category::Io => "unreadable body",
        // serde names a missing field from our own schema; other data errors
        // can quote the received value, so only their kind is kept.
        Category::Data => match message.split_once(" at line ") {
            Some((missing, _)) if missing.starts_with("missing field `") => missing,
            _ => "unexpected value",
        },
    };
    anyhow::anyhow!(
        "malformed GitHub {what}: {problem} at `{path}` (line {}, column {})",
        error.line(),
        error.column()
    )
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Heads {
    pub repository_id: u64,
    pub base: String,
    pub refs: BTreeMap<String, String>,
}

impl Heads {
    pub fn queue(&self) -> BTreeMap<String, String> {
        self.refs
            .iter()
            .filter(|(name, _)| name.starts_with(QUEUE_PREFIX))
            .map(|(name, sha)| (name.clone(), sha.clone()))
            .collect()
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Clone)]
pub(super) struct RunKey {
    pub id: u64,
    pub run_attempt: u64,
    pub event: String,
    pub head_branch: Option<String>,
    pub head_sha: String,
    pub repository: RepositoryId,
    pub head_repository: Option<RepositoryId>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Clone)]
pub(super) struct RepositoryId {
    pub id: u64,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(from = "RunFields")]
pub(super) struct Run {
    #[serde(flatten)]
    pub key: RunKey,
    pub status: String,
    pub conclusion: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// `Run` as GitHub sends it. Deserializing without `flatten` keeps the field
/// path, so a refusal can name the malformed field.
#[derive(Deserialize)]
struct RunFields {
    id: u64,
    run_attempt: u64,
    event: String,
    head_branch: Option<String>,
    head_sha: String,
    repository: RepositoryId,
    head_repository: Option<RepositoryId>,
    status: String,
    conclusion: Option<String>,
    updated_at: DateTime<Utc>,
}

impl From<RunFields> for Run {
    fn from(run: RunFields) -> Self {
        Self {
            key: RunKey {
                id: run.id,
                run_attempt: run.run_attempt,
                event: run.event,
                head_branch: run.head_branch,
                head_sha: run.head_sha,
                repository: run.repository,
                head_repository: run.head_repository,
            },
            status: run.status,
            conclusion: run.conclusion,
            updated_at: run.updated_at,
        }
    }
}

impl Run {
    pub fn candidate(&self, heads: &Heads) -> bool {
        let prefix = format!("{QUEUE_PREFIX}{}/pr-", heads.base);
        let queue_branch = self
            .key
            .head_branch
            .as_deref()
            .and_then(|name| name.strip_prefix(&prefix));
        let synthetic = queue_branch
            .and_then(|suffix| suffix.split_once('-'))
            .is_some_and(|(pr, sha)| pr.parse::<u64>().is_ok_and(|n| n > 0) && commit_id(sha));
        self.key.event == "merge_group"
            && synthetic
            && commit_id(&self.key.head_sha)
            && self.key.id > 0
            && self.key.run_attempt > 0
            && self.key.repository.id == heads.repository_id
            && self.key.head_repository.as_ref() == Some(&self.key.repository)
            && ACTIVE.contains(&self.status.as_str())
            && self.conclusion.is_none()
    }

    pub fn terminal(&self) -> bool {
        self.status == "completed"
            && self
                .conclusion
                .as_ref()
                .is_some_and(|value| !value.is_empty())
    }
}

fn commit_id(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|ch| ch.is_ascii_digit() || (b'a'..=b'f').contains(&ch))
}

const HEADS_QUERY: &str = r#"
query($owner: String!, $name: String!, $after: String) {
  repository(owner: $owner, name: $name) {
    databaseId nameWithOwner defaultBranchRef { name }
    refs(refPrefix: "refs/heads/", first: 100, after: $after,
         orderBy: {field: ALPHABETICAL, direction: ASC}) {
      totalCount nodes { name target { oid } } pageInfo { hasNextPage endCursor }
    }
  }
}
"#;

#[derive(Deserialize)]
struct GraphReply {
    data: GraphData,
    #[serde(default)]
    errors: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct GraphData {
    repository: Repo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repo {
    database_id: u64,
    name_with_owner: String,
    default_branch_ref: NamedHead,
    refs: RefPage,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
struct NamedHead {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefPage {
    total_count: usize,
    nodes: Vec<Head>,
    page_info: PageInfo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Head {
    name: String,
    target: Target,
}
#[derive(Deserialize)]
struct Target {
    oid: String,
}
#[derive(Deserialize)]
struct GitRef {
    #[serde(rename = "ref")]
    reference: String,
    object: GitObject,
}
#[derive(Deserialize)]
struct GitObject {
    sha: String,
    #[serde(rename = "type")]
    kind: String,
}
#[derive(Deserialize)]
struct RunsPage {
    total_count: usize,
    workflow_runs: Vec<Run>,
}
#[derive(Deserialize)]
struct Comparison {
    status: String,
    base_commit: Commit,
    merge_base_commit: Commit,
}
#[derive(Deserialize)]
struct Commit {
    sha: String,
}
