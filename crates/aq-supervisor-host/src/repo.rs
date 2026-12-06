//! `repo sync`: a read-only project checkout through the supervisor git route.
//! The bearer reaches git only through GIT_CONFIG_* on the child's environment.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

/// Clones or fetches the project's repository and prints `<path> <main head>`.
pub async fn sync(project: Uuid, workspace: &Path) -> Result<PathBuf> {
    let (origin, token) = crate::tool::machine()?;
    let (name, repository, remote) = project_remote(&origin, &token, project).await?;
    let dir = checkout_dir(workspace, &name, repository);
    let head = sync_from(remote.as_str(), std::str::from_utf8(&token)?, &dir)?;
    println!("{} {head}", dir.display());
    Ok(dir)
}

async fn project_remote(
    origin: &reqwest::Url,
    token: &[u8],
    project: Uuid,
) -> Result<(String, Uuid, reqwest::Url)> {
    let token = std::str::from_utf8(token)?;
    ensure!(
        !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()),
        "invalid supervisor bearer"
    );
    let response = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(60))
        .build()?
        .post(origin.join("api/v1/commands/project.show")?)
        .bearer_auth(token)
        .json(&json!({"params":{"project_id":project}}))
        .send()
        .await
        .context("project.show transport failed")?;
    if !response.status().is_success() {
        let status = response.status();
        // AQ's refusal body says why (for example, a refused project scope).
        let why = crate::tool::bounded_json(response, 65_536)
            .await
            .ok()
            .and_then(|v| v["message"].as_str().map(|m| m.chars().take(512).collect()))
            .unwrap_or_else(|| "no reason given".to_owned());
        anyhow::bail!("AQ refused project.show ({status}): {why}");
    }
    let record = crate::tool::bounded_json(response, 2_097_152).await?;
    let name = record["binding"]["name"].as_str().context("project name")?;
    let repository: Uuid = record["binding"]["repository_id"]
        .as_str()
        .context("project repository")?
        .parse()?;
    let remote = origin.join(&format!("v1/supervisor/git/{repository}"))?;
    Ok((name.to_owned(), repository, remote))
}

/// What `repo_sync` tells the supervisor: the failing step and its cause, as the
/// error chain names them. Errors here never carry the bearer: git's stderr is
/// redacted where it is read and the other causes name paths, statuses or limits.
pub(crate) fn sync_failure(error: &anyhow::Error) -> String {
    let cause: String = format!("{error:#}").chars().take(1024).collect();
    format!("AQ could not sync the project repository: {cause}")
}

/// The three entries that hand git the bearer as an `http.extraHeader`.
pub fn git_env(token: &str) -> Vec<(String, String)> {
    vec![
        ("GIT_CONFIG_COUNT".into(), "1".into()),
        ("GIT_CONFIG_KEY_0".into(), "http.extraHeader".into()),
        (
            "GIT_CONFIG_VALUE_0".into(),
            format!("Authorization: Bearer {token}"),
        ),
    ]
}

/// `workspace/repos/<name>-<repository id prefix>`: the name reduced to one safe
/// path segment, the id making the folder unique to the repository.
pub fn checkout_dir(workspace: &Path, project_name: &str, repository: Uuid) -> PathBuf {
    let mut name: String = project_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name.trim_matches('.').is_empty() {
        name = "_".into();
    }
    let id = &repository.simple().to_string()[..8];
    workspace.join("repos").join(format!("{name}-{id}"))
}

const REFSPECS: [&str; 2] = [
    "+refs/heads/main:refs/remotes/origin/main",
    "+refs/heads/aq/*:refs/remotes/origin/aq/*",
];

/// Returns the fetched `origin/main` commit.
fn sync_from(remote: &str, token: &str, dir: &Path) -> Result<String> {
    if !dir.join(".git").is_dir() {
        std::fs::create_dir_all(dir.parent().context("checkout parent")?)?;
        let target = dir.to_str().context("checkout path")?;
        git(
            token,
            None,
            &["clone", "-q", "--origin", "origin", remote, target],
        )?;
    }
    // The route can change between syncs; never fetch from a stored old URL.
    git(token, Some(dir), &["remote", "set-url", "origin", remote])?;
    let mut fetch = vec!["fetch", "-q", "--prune", "origin"];
    fetch.extend(REFSPECS);
    git(token, Some(dir), &fetch)?;
    // Untracked files never block the move; local edits to tracked files do.
    if git(
        token,
        Some(dir),
        &["status", "--porcelain", "--untracked-files=no"],
    )?
    .is_empty()
    {
        git(
            token,
            Some(dir),
            &["checkout", "-q", "--detach", "origin/main"],
        )?;
    } else {
        eprintln!("{} has local changes; left as it is", dir.display());
    }
    git(token, Some(dir), &["rev-parse", "origin/main"])
}

fn git(token: &str, dir: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut command = std::process::Command::new("git");
    command
        .env_clear()
        .envs(
            ["PATH", "HOME"]
                .iter()
                .filter_map(|k| Some((k, std::env::var_os(k)?))),
        )
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(git_env(token))
        .args(args)
        .stdin(std::process::Stdio::null());
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let output = command.output().context("git could not run")?;
    if !output.status.success() {
        // git does not echo http.extraHeader; the replace is belt and braces.
        let stderr = String::from_utf8_lossy(&output.stderr).replace(token, "***");
        let detail: String = stderr.trim().chars().take(2048).collect();
        anyhow::bail!("git {} failed: {detail}", args[0]);
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyncArguments {
    pub project_id: Uuid,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadArguments {
    project_id: Uuid,
    path: String,
    #[serde(rename = "ref", default)]
    reference: Option<String>,
}

pub(crate) const SESSION_REPOS_DIR: &str = ".aq-mcp-repos";
// A shallow fetch stores the whole pack as one file. aq-server's depth-1 pack is
// about 150 MiB (vendored archives that do not compress), so the old 128 MiB
// cap killed index-pack with SIGXFSZ and git only said "fetch-pack: invalid
// index-pack output".
const MAX_REPO_FILE_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_TURN_REPO_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
const FETCH_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Default)]
pub(crate) struct SessionRepositories {
    root: Option<PathBuf>,
    synced: HashSet<Uuid>,
}

impl Drop for SessionRepositories {
    fn drop(&mut self) {
        if let Some(root) = &self.root {
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

impl SessionRepositories {
    pub(crate) async fn sync(&mut self, project_id: Uuid) -> Result<Value> {
        let (origin, token) = crate::tool::machine().context("supervisor credential or origin")?;
        let (_, _, remote) = project_remote(&origin, &token, project_id).await?;
        let token = std::str::from_utf8(&token)?;
        if self.root.is_none() {
            let home = PathBuf::from(std::env::var_os("HOME").context("repository session home")?);
            let home_metadata = std::fs::symlink_metadata(&home)?;
            ensure!(
                home.is_absolute()
                    && home.canonicalize()? == home
                    && home_metadata.is_dir()
                    && home_metadata.mode() & 0o077 == 0
                    && home_metadata.uid() == unsafe { libc::geteuid() },
                "repository session needs a private turn home"
            );
            let parent = home.join(SESSION_REPOS_DIR);
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&parent)?;
            ensure!(
                parent.canonicalize()? == parent,
                "invalid repository session parent"
            );
            let root = parent.join(Uuid::new_v4().to_string());
            std::fs::DirBuilder::new().mode(0o700).create(&root)?;
            self.root = Some(root);
        }
        let root = self.root.as_ref().context("repository session root")?;
        let parent = root.parent().context("repository session parent")?;
        ensure!(
            repo_bytes(parent)? < MAX_TURN_REPO_BYTES,
            "repository session byte bound"
        );
        let dir = root.join(project_id.to_string());
        ensure!(
            dir.exists() || std::fs::read_dir(root)?.take(32).count() < 32,
            "repository session limit"
        );
        self.synced.remove(&project_id);
        let result = fetch_project(&dir, token, remote.as_str(), MAX_REPO_FILE_BYTES)
            .await
            .context("fetching the project repository from AQ")
            .and_then(|head| {
                ensure!(
                    repo_bytes(parent)? <= MAX_TURN_REPO_BYTES,
                    "repository session byte bound"
                );
                Ok(head)
            });
        if result.is_err() && dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        let head = result?;
        self.synced.insert(project_id);
        Ok(json!({"project_id":project_id,"head":head.trim()}))
    }

    pub(crate) async fn read(&self, arguments: ReadArguments) -> Result<Value> {
        ensure!(
            self.synced.contains(&arguments.project_id),
            "repository not synced"
        );
        let dir = self
            .root
            .as_ref()
            .context("repository session root")?
            .join(arguments.project_id.to_string());
        let reference = arguments.reference.as_deref().unwrap_or("main");
        let revision = match reference {
            "main" => "refs/remotes/origin/main".to_owned(),
            name => {
                let task = name
                    .strip_prefix("aq/")
                    .context("unsupported repository ref")?;
                ensure!(
                    Uuid::parse_str(task).is_ok_and(|id| id.to_string() == task),
                    "invalid task ref"
                );
                format!("refs/remotes/origin/aq/{task}")
            }
        };
        let path = arguments.path;
        ensure!(
            path.len() <= 4096
                && !path.chars().any(char::is_control)
                && (path.is_empty()
                    || path
                        .split('/')
                        .all(|part| { !part.is_empty() && !matches!(part, "." | ".." | ".git") })),
            "invalid repository path"
        );
        // Git reads only tracked objects at these refs. Symlink blobs are text
        // and no filesystem path from the caller is opened.
        let object = format!("{revision}:{path}");
        let kind = session_git(&dir, None, &["cat-file", "-t", &object]).await?;
        match kind.trim() {
            "tree" => {
                let entries =
                    session_git(&dir, None, &["ls-tree", "-z", "--name-only", &object]).await?;
                let entries: Vec<_> = entries.split_terminator('\0').collect();
                Ok(json!({"ref":reference,"path":path,"entries":entries}))
            }
            "blob" => {
                let text = session_git(&dir, None, &["cat-file", "blob", &object]).await?;
                ensure!(!text.contains('\0'), "repository blob is not text");
                Ok(json!({"ref":reference,"path":path,"text":text}))
            }
            _ => anyhow::bail!("unsupported repository object"),
        }
    }
}

async fn fetch_project(dir: &Path, token: &str, remote: &str, file_limit: u64) -> Result<String> {
    if !dir.exists() {
        std::fs::DirBuilder::new().mode(0o700).create(dir)?;
        session_git(dir, None, &["init", "--bare", "--template="]).await?;
    }
    let mut fetch = vec![
        "fetch",
        "--quiet",
        "--prune",
        "--depth=1",
        "--no-tags",
        "--no-auto-maintenance",
        "--",
        remote,
    ];
    fetch.extend(REFSPECS);
    if let Err(error) = git_command(dir, Some((token, file_limit)), FETCH_TIMEOUT, &fetch).await {
        return Err(explain_fetch_failure(dir, file_limit, error));
    }
    session_git(dir, None, &["rev-parse", "refs/remotes/origin/main"]).await
}

/// Turns git's bare "fetch-pack: invalid index-pack output" (index-pack died
/// before it named the pack) into a cause the supervisor can act on.
fn explain_fetch_failure(dir: &Path, file_limit: u64, error: anyhow::Error) -> anyhow::Error {
    if error
        .downcast_ref::<tokio::time::error::Elapsed>()
        .is_some()
    {
        return anyhow::anyhow!(
            "git fetch did not finish within {} s; the repository transfer from AQ is too slow \
             or stalled, retry repo_sync",
            FETCH_TIMEOUT.as_secs()
        );
    }
    if !format!("{error:#}").contains("index-pack") {
        return error;
    }
    let mib = file_limit / (1024 * 1024);
    // A killed index-pack leaves its partial tmp_pack_* file behind.
    let largest = std::fs::read_dir(dir.join("objects/pack"))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.metadata().ok())
        .map(|metadata| metadata.len())
        .max()
        .unwrap_or(0);
    if largest >= file_limit {
        anyhow::anyhow!(
            "git fetch failed: the repository pack from AQ is larger than the {mib} MiB \
             per-file limit for repo_sync, so git could not store it; the repository needs a \
             higher limit in aq-supervisor-host"
        )
    } else {
        anyhow::anyhow!(
            "git fetch failed: git could not index the pack AQ sent (it was cut off or corrupt; \
             the per-file limit is {mib} MiB); retry repo_sync, and if it fails again check \
             AQ's repository mirror and the git route"
        )
    }
}

fn repo_bytes(dir: &Path) -> Result<u64> {
    let mut bytes = 0u64;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        let len = if metadata.is_dir() {
            repo_bytes(&entry.path())?
        } else {
            metadata.len()
        };
        bytes = bytes.saturating_add(len);
    }
    Ok(bytes)
}

// Cap the largest pack Git can receive before the aggregate size check.
fn limit_git_file_size(max: libc::rlim_t) -> std::io::Result<()> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    limit.rlim_cur = limit.rlim_cur.min(max);
    if unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

async fn session_git(dir: &Path, token: Option<&str>, args: &[&str]) -> Result<String> {
    let token = token.map(|token| (token, MAX_REPO_FILE_BYTES));
    git_command(dir, token, GIT_TIMEOUT, args).await
}

/// Runs git in `dir`; with a token, under the given per-file size limit.
async fn git_command(
    dir: &Path,
    token: Option<(&str, u64)>,
    timeout: Duration,
    args: &[&str],
) -> Result<String> {
    use tokio::process::Command;

    let (token, file_limit) = token.unzip();
    tokio::time::timeout(timeout, async {
        let mut command = Command::new("git");
        command
            .env_clear()
            .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "http.followRedirects=false",
                "-c",
                "fetch.unpackLimit=1",
            ])
            .current_dir(dir)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let (Some(token), Some(limit)) = (token, file_limit) {
            command.envs(git_env(token));
            let limit = libc::rlim_t::try_from(limit).unwrap_or(libc::rlim_t::MAX);
            unsafe { command.pre_exec(move || limit_git_file_size(limit)) };
        }
        let mut child = command.spawn()?;
        let mut output = Vec::new();
        let mut stderr = child.stderr.take().context("git stderr")?;
        // Keep the start of stderr, then drain it so git never blocks on it.
        let stderr = tokio::spawn(async move {
            let mut detail = Vec::new();
            let _ = (&mut stderr).take(2048).read_to_end(&mut detail).await;
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            detail
        });
        child
            .stdout
            .take()
            .context("git stdout")?
            .take(131_073)
            .read_to_end(&mut output)
            .await?;
        ensure!(output.len() <= 131_072, "repository output byte bound");
        let status = child.wait().await?;
        if !status.success() {
            let detail = stderr.await.unwrap_or_default();
            let detail = String::from_utf8_lossy(&detail);
            let detail = match token {
                Some(token) => detail.replace(token, "***"),
                None => detail.into_owned(),
            };
            anyhow::bail!("git {} failed ({status}): {}", args[0], detail.trim());
        }
        Ok(String::from_utf8(output)?)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_env_carries_the_bearer_only_in_env() {
        let pair = |k: &str, v: &str| (k.to_owned(), v.to_owned());
        assert_eq!(
            git_env("tok"),
            [
                pair("GIT_CONFIG_COUNT", "1"),
                pair("GIT_CONFIG_KEY_0", "http.extraHeader"),
                pair("GIT_CONFIG_VALUE_0", "Authorization: Bearer tok"),
            ]
        );
    }

    #[test]
    fn checkout_dir_sanitizes_names() {
        let w = Path::new("/w");
        let id = Uuid::parse_str("0123abcd-0000-0000-0000-000000000000").unwrap();
        assert_eq!(
            checkout_dir(w, "aq-server", id),
            Path::new("/w/repos/aq-server-0123abcd")
        );
        let other = Uuid::parse_str("ffff0000-0000-0000-0000-000000000000").unwrap();
        assert_ne!(checkout_dir(w, "same", id), checkout_dir(w, "same", other));
        for bad in ["../x", "a/b", "..", ".", "", "/"] {
            let dir = checkout_dir(w, bad, id);
            assert_eq!(dir.parent(), Some(Path::new("/w/repos")), "{bad}");
            assert!(!matches!(
                dir.file_name().unwrap().to_str(),
                Some(".." | ".")
            ));
        }
    }

    fn run(dir: &Path, args: &[&str]) -> String {
        git("unused", Some(dir), args).unwrap()
    }

    #[test]
    fn sync_clones_then_fetches() {
        let root = tempfile::tempdir().unwrap();
        let (bare, work) = (root.path().join("bare.git"), root.path().join("src"));
        std::fs::create_dir_all(&work).unwrap();
        run(
            root.path(),
            &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()],
        );
        run(&work, &["init", "-q", "-b", "main"]);
        let commit = |message: &str| {
            run(
                &work,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    message,
                ],
            );
            run(&work, &["rev-parse", "HEAD"])
        };
        let first = commit("one");
        let url = format!("file://{}", bare.display());
        run(&work, &["push", "-q", &url, "main", "main:aq/task-1"]);
        let dir = checkout_dir(root.path(), "proj", Uuid::nil());
        assert_eq!(sync_from(&url, "unused", &dir).unwrap(), first);
        assert_eq!(run(&dir, &["rev-parse", "origin/aq/task-1"]), first);
        std::fs::write(dir.join("notes.txt"), "mine").unwrap();
        let second = commit("two");
        run(&work, &["push", "-q", &url, "main", "main:aq/task-2"]);
        assert_eq!(sync_from(&url, "unused", &dir).unwrap(), second);
        assert_eq!(run(&dir, &["rev-parse", "HEAD"]), second);
        assert_eq!(run(&dir, &["rev-parse", "origin/aq/task-2"]), second);
        assert_eq!(
            std::fs::read_to_string(dir.join("notes.txt")).unwrap(),
            "mine"
        );

        // A deleted aq/* branch is pruned on the next sync.
        run(&work, &["push", "-q", &url, ":aq/task-1"]);
        sync_from(&url, "unused", &dir).unwrap();
        assert!(!run(&dir, &["branch", "-r"]).contains("origin/aq/task-1"));
        assert!(run(&dir, &["branch", "-r"]).contains("origin/aq/task-2"));

        // A clone whose stored origin is stale is re-pointed before fetching.
        run(
            &dir,
            &["remote", "set-url", "origin", "file:///nonexistent"],
        );
        assert_eq!(sync_from(&url, "unused", &dir).unwrap(), second);
        assert_eq!(run(&dir, &["remote", "get-url", "origin"]), url);
    }

    #[tokio::test]
    async fn session_reads_only_tracked_objects_from_synced_projects() {
        let root = tempfile::tempdir().unwrap();
        let project_id = Uuid::new_v4();
        let dir = root.path().join(project_id.to_string());
        std::fs::create_dir(&dir).unwrap();
        run(&dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("readme"), "committed").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", dir.join("link")).unwrap();
        run(&dir, &["add", "readme", "link"]);
        run(
            &dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "test",
            ],
        );
        run(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        std::fs::write(dir.join("readme"), "local edit").unwrap();
        let repositories = SessionRepositories {
            root: Some(root.path().to_owned()),
            synced: HashSet::from([project_id]),
        };
        let read = |path: &str| {
            repositories.read(ReadArguments {
                project_id,
                path: path.to_owned(),
                reference: None,
            })
        };
        assert_eq!(
            read("").await.unwrap()["entries"],
            json!(["link", "readme"])
        );
        assert_eq!(read("readme").await.unwrap()["text"], "committed");
        assert_eq!(read("link").await.unwrap()["text"], "/etc/passwd");
        for path in ["../readme", "/etc/passwd", ".git/config", "link/passwd"] {
            assert!(read(path).await.is_err(), "{path}");
        }
        assert!(
            repositories
                .read(ReadArguments {
                    project_id: Uuid::new_v4(),
                    path: String::new(),
                    reference: None,
                })
                .await
                .is_err()
        );
    }

    #[test]
    fn failed_git_reports_stderr_without_the_token() {
        let root = tempfile::tempdir().unwrap();
        let dir = checkout_dir(root.path(), "p", Uuid::nil());
        let err = sync_from("file:///nonexistent/repo.git", "SECRETTOKEN", &dir)
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("git clone failed: "), "{err}");
        assert!(
            err.len() > "git clone failed: ".len() && err.len() < 2100,
            "{err}"
        );
        assert!(!err.contains("SECRETTOKEN"));
    }

    #[tokio::test]
    async fn session_git_failure_names_the_command_and_stderr_without_the_token() {
        let root = tempfile::tempdir().unwrap();
        let err = session_git(
            root.path(),
            Some("SECRETTOKEN"),
            &["fetch", "--", "SECRETTOKEN"],
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("git fetch failed ("), "{err}");
        assert!(
            err.len() > "git fetch failed ()".len() && err.len() < 2200,
            "{err}"
        );
        assert!(!err.contains("SECRETTOKEN"), "{err}");
    }

    /// A source repository whose depth-1 pack holds `bytes` of incompressible data
    /// on main and on one aq/* branch.
    fn large_pack_source(root: &Path, bytes: usize) -> (String, String) {
        let src = root.join("src");
        std::fs::create_dir(&src).unwrap();
        run(&src, &["init", "-q", "-b", "main"]);
        // xorshift: deterministic bytes that zlib cannot shrink.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let data: Vec<u8> = (0..bytes)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        std::fs::write(src.join("vendor.tar.gz"), data).unwrap();
        run(&src, &["add", "vendor.tar.gz"]);
        run(
            &src,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "vendor",
            ],
        );
        run(&src, &["branch", "aq/00000000-0000-0000-0000-000000000001"]);
        let head = run(&src, &["rev-parse", "HEAD"]);
        (format!("file://{}", src.display()), head)
    }

    #[tokio::test]
    async fn pack_larger_than_the_file_limit_reports_the_limit_not_index_pack_output() {
        let root = tempfile::tempdir().unwrap();
        let (remote, _) = large_pack_source(root.path(), 3 * 1024 * 1024);
        let dir = root.path().join("session");
        let err = fetch_project(&dir, "SECRETTOKEN", &remote, 1024 * 1024)
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(!err.contains("invalid index-pack output"), "{err}");
        assert!(!err.contains("SECRETTOKEN"), "{err}");
        assert!(
            err.contains("larger than the 1 MiB per-file limit for repo_sync"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn pack_within_the_file_limit_syncs_main_and_task_branches() {
        let root = tempfile::tempdir().unwrap();
        let (remote, head) = large_pack_source(root.path(), 3 * 1024 * 1024);
        let dir = root.path().join("session");
        let fetched = fetch_project(&dir, "unused", &remote, MAX_REPO_FILE_BYTES)
            .await
            .unwrap();
        assert_eq!(fetched.trim(), head);
        let task = run(
            &dir,
            &[
                "rev-parse",
                "refs/remotes/origin/aq/00000000-0000-0000-0000-000000000001",
            ],
        );
        assert_eq!(task, head);
        // aq-server's own depth-1 pack is about 150 MiB of vendored archives.
        const { assert!(MAX_REPO_FILE_BYTES >= 512 * 1024 * 1024) };
        const { assert!(MAX_TURN_REPO_BYTES >= 2 * MAX_REPO_FILE_BYTES) };
    }

    #[test]
    fn index_pack_failure_without_an_oversized_pack_is_reported_as_cut_off() {
        let root = tempfile::tempdir().unwrap();
        let raw = anyhow::anyhow!(
            "git fetch failed (exit status: 128): fatal: fetch-pack: invalid index-pack output"
        );
        let err = explain_fetch_failure(root.path(), MAX_REPO_FILE_BYTES, raw).to_string();
        assert!(!err.contains("invalid index-pack output"), "{err}");
        assert!(err.contains("cut off or corrupt"), "{err}");
        assert!(err.contains("retry repo_sync"), "{err}");
        let other = anyhow::anyhow!("git fetch failed (exit status: 128): fatal: not found");
        assert_eq!(
            explain_fetch_failure(root.path(), MAX_REPO_FILE_BYTES, other).to_string(),
            "git fetch failed (exit status: 128): fatal: not found"
        );
    }

    #[test]
    fn sync_failure_reports_the_cause_chain() {
        let cause = anyhow::anyhow!("AQ refused project.show (403 Forbidden): not your project");
        let error = cause.context("project lookup");
        assert_eq!(
            sync_failure(&error),
            "AQ could not sync the project repository: project lookup: \
             AQ refused project.show (403 Forbidden): not your project"
        );
    }
}
