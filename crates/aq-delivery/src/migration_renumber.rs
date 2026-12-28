//! Task e8fd200b: renumber a task branch's migrations after the default
//! branch's newest, on the forge, without returning the task.
//!
//! Two results that each add migration N cannot both merge: the second fails
//! the migration catalog once the first is on main. The repository's own
//! `scripts/renumber-migrations.py` is the mechanical fix. This module runs it
//! for the host, in a scratch clone of the forge repository:
//!
//! 1. fetch the default branch and the task branch, and check that the task
//!    branch is at a head the caller accepts (its lease);
//! 2. merge the default branch into it (a content conflict ends here);
//! 3. use the default branch's version tool or legacy migration scripts.
//!    Check first, apply only when needed, then validate the resulting tree.
//! 4. commit the renumbering, with the operation in an `AQ-Operation:` trailer,
//!    and push it to the task branch under the lease.
//!
//! The tools come from the default branch, never from the task branch, so a
//! result cannot change the code the host runs. The forge credential reaches
//! git only through `GIT_CONFIG_*` in the environment of the git commands that
//! fetch or push, never through a file or the repository scripts. Mechanism
//! only: whether to renumber is the delivery playbook's decision.
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::Instant;
use uuid::Uuid;

/// One standalone tool may own multiple version sequences and linked stamps.
/// The legacy two-script convention is still supported for existing projects.
const VERSION_SCRIPT: &str = ".aq/prepare-versions.py";
pub const RENUMBER_SCRIPT: &str = "scripts/renumber-migrations.py";
pub const CATALOG_SCRIPT: &str = "scripts/migration_catalog.py";
/// The trailer naming the operation that made a renumbering commit, so that a
/// replay after a lost answer finds its own push instead of refusing it.
pub const OPERATION_TRAILER: &str = "AQ-Operation";
const AUTHOR_NAME: &str = "AQ delivery";
const AUTHOR_EMAIL: &str = "delivery@agent-q.invalid";

/// Where the forge repository is fetched from and pushed to. `header` is an
/// HTTP header for git (`Authorization: ...`): a secret, never printed.
#[derive(Clone)]
pub struct ForgeRemote {
    pub url: String,
    pub header: Option<String>,
}
impl std::fmt::Debug for ForgeRemote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForgeRemote")
            .field("url", &self.url)
            .field("header", &self.header.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// One renumbering of `branch` (a full ref, `refs/heads/aq/<task>`).
pub struct RenumberJob<'a> {
    pub remote: &'a ForgeRemote,
    /// Explicit per-project permission to run the general version hook.
    pub version_tool_enabled: bool,
    pub branch: &'a str,
    /// The default branch, a short name (`main`).
    pub default_branch: &'a str,
    /// The heads the forge branch may be at: the published result head, or
    /// the head a recorded refresh moved it to. The first one found is the lease.
    pub accepted: &'a [&'a str],
    pub operation: Uuid,
    /// The author and committer time of the commits made, in seconds.
    pub at_s: i64,
    /// A directory the scratch clone is made in (and removed from).
    pub scratch: &'a Path,
    /// The whole job's time, fetch and push included.
    pub timeout: Duration,
    /// The most bytes of a failed command's output kept in a failure.
    pub output_bytes: usize,
}

/// What a renumbering came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Renumbered {
    /// The task branch became a draft while the job prepared its commit.
    OwnerDraft,
    /// The branch is at `head` now: `from` with `main` merged in and its
    /// migrations renumbered (pushed now, or by this operation before).
    Pushed {
        from: String,
        main: String,
        head: String,
    },
    /// The branch's migrations already follow main's newest (or it adds
    /// none): nothing was pushed.
    Current { main: String },
    /// Main does not merge into the branch: a content conflict. Nothing was pushed.
    Conflict { main: String },
    /// Main does not merge in for another reason than a conflict
    /// (`merge_failed`), the repository has no renumbering tool on main
    /// (`no_tool`), the tool failed (`renumber_failed`), or the catalog fails
    /// after it (`catalog_failed`). `output` is the end of what the failing
    /// command printed, at most [`RenumberJob::output_bytes`]. Nothing was pushed.
    Failed {
        reason: &'static str,
        output: String,
    },
    /// The forge branch is at none of the accepted heads (nor at a push of
    /// this operation), or it moved under the push.
    Moved,
    /// The forge has no such branch.
    NoBranch,
}

/// A step that could not be finished: the forge did not answer, git failed
/// for another reason than the ones above, or the time ran out.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("renumbering did not finish: {0}")]
pub struct RenumberError(pub String);

type Result<T> = std::result::Result<T, RenumberError>;

/// Runs `job` in a fresh directory under `job.scratch`, removed afterwards.
pub async fn renumber(
    job: &RenumberJob<'_>,
    owner_draft: impl Future<Output = Result<bool>>,
) -> Result<Renumbered> {
    let dir = job
        .scratch
        .join(format!("aq-renumber-{}-{}", job.operation, Uuid::new_v4()));
    std::fs::create_dir_all(&dir).map_err(|e| RenumberError(format!("scratch: {e}")))?;
    let deadline = Instant::now() + job.timeout;
    let scratch = Scratch {
        dir: dir.clone(),
        work: dir.join("work"),
        tools: dir.join("tools"),
        job,
        deadline,
    };
    let done = scratch.run(owner_draft).await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    done
}

/// The paths where `base` does not merge into `head`, as `git merge-tree`
/// reads them in a scratch clone of the forge repository (`branch` and the
/// default branch fetched, nothing committed or pushed), removed afterwards:
/// `Ok(None)` when they merge cleanly. Task d5ee42e1: a branch refresh GitHub
/// refused names the conflict it ran into this way, so that the task goes
/// back to its agent with the paths to resolve.
pub async fn conflicting_paths(
    remote: &ForgeRemote,
    (branch, default_branch): (&str, &str),
    (base, head): (&str, &str),
    scratch: &Path,
    timeout: Duration,
) -> Result<Option<Vec<String>>> {
    let accepted = [head];
    let job = RenumberJob {
        remote,
        version_tool_enabled: false,
        branch,
        default_branch,
        accepted: &accepted,
        operation: Uuid::new_v4(),
        at_s: 0,
        scratch,
        timeout,
        output_bytes: 2048,
    };
    let dir = scratch.join(format!("aq-conflicts-{}", job.operation));
    std::fs::create_dir_all(&dir).map_err(|e| RenumberError(format!("scratch: {e}")))?;
    let scratch = Scratch {
        dir: dir.clone(),
        work: dir.join("work"),
        tools: dir.join("tools"),
        job: &job,
        deadline: Instant::now() + timeout,
    };
    let done = scratch.conflicts(base, head).await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    done
}

struct Scratch<'a> {
    dir: PathBuf,
    work: PathBuf,
    tools: PathBuf,
    job: &'a RenumberJob<'a>,
    deadline: Instant,
}

/// One command's exit and its output.
struct Ran {
    ok: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Scratch<'_> {
    async fn run(&self, owner_draft: impl Future<Output = Result<bool>>) -> Result<Renumbered> {
        let job = self.job;
        let main_ref = format!("refs/remotes/origin/{}", job.default_branch);
        if !self.fetched().await? {
            return Ok(Renumbered::NoBranch);
        }
        let main = self.rev_parse(&main_ref).await?;
        let head = self.rev_parse("refs/remotes/origin/aq-task").await?;
        if !job.accepted.contains(&head.as_str()) {
            return self.replayed(&head, main).await;
        }
        self.renumbered(&head, &main, owner_draft).await
    }

    /// See [`conflicting_paths`]: both commits must be in what was fetched.
    async fn conflicts(&self, base: &str, head: &str) -> Result<Option<Vec<String>>> {
        if !self.fetched().await? {
            return Err(RenumberError("the forge has no task branch".into()));
        }
        for commit in [base, head] {
            self.rev_parse(commit).await?;
        }
        let merged = self
            .git(
                &self.work,
                true,
                &[
                    "merge-tree",
                    "--write-tree",
                    "--name-only",
                    "--no-messages",
                    base,
                    head,
                ],
            )
            .await?;
        match merged.code {
            Some(0) => Ok(None),
            // The merged tree's id, then one conflicted path per line.
            Some(1) => Ok(Some(
                merged
                    .stdout
                    .lines()
                    .skip(1)
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned)
                    .collect(),
            )),
            _ => Err(self.failed("merge-tree", &merged)),
        }
    }

    /// Clones the default branch and fetches the task branch as
    /// `refs/remotes/origin/aq-task`; `false` when the forge has no such branch.
    async fn fetched(&self) -> Result<bool> {
        let job = self.job;
        let clone = self
            .git(
                &self.dir,
                true,
                &[
                    "clone",
                    "--quiet",
                    "--no-checkout",
                    "--no-tags",
                    "--filter=blob:none",
                    "--single-branch",
                    "--branch",
                    job.default_branch,
                    "--",
                    &job.remote.url,
                    "work",
                ],
            )
            .await?;
        if !clone.ok {
            return Err(self.failed("clone", &clone));
        }
        let fetch = self
            .git(
                &self.work,
                true,
                &[
                    "fetch",
                    "--quiet",
                    "--no-tags",
                    "origin",
                    &format!("+{}:refs/remotes/origin/aq-task", job.branch),
                ],
            )
            .await?;
        if !fetch.ok {
            // A missing remote ref is the one failure that proves something.
            if fetch.stderr.contains("couldn't find remote ref") {
                return Ok(false);
            }
            return Err(self.failed("fetch", &fetch));
        }
        Ok(true)
    }

    /// A forge head none of the accepted ones: this operation's own push, a
    /// commit carrying its trailer on top of an accepted head, or a move.
    async fn replayed(&self, head: &str, main: String) -> Result<Renumbered> {
        let message = self
            .git(&self.work, false, &["log", "-1", "--format=%B", head])
            .await?;
        let trailer = format!("{OPERATION_TRAILER}: {}", self.job.operation);
        if !message.ok || !message.stdout.lines().any(|line| line.trim() == trailer) {
            return Ok(Renumbered::Moved);
        }
        for from in self.job.accepted {
            let ancestor = self
                .git(
                    &self.work,
                    true,
                    &["merge-base", "--is-ancestor", from, head],
                )
                .await?;
            if ancestor.ok {
                return Ok(Renumbered::Pushed {
                    from: (*from).to_owned(),
                    main,
                    head: head.to_owned(),
                });
            }
        }
        Ok(Renumbered::Moved)
    }

    async fn renumbered(
        &self,
        from: &str,
        main: &str,
        owner_draft: impl Future<Output = Result<bool>>,
    ) -> Result<Renumbered> {
        let job = self.job;
        let checkout = self
            .git(&self.work, true, &["checkout", "--quiet", "--detach", from])
            .await?;
        if !checkout.ok {
            return Err(self.failed("checkout", &checkout));
        }
        let message = format!("Merge {} into {}", job.default_branch, short(job.branch));
        let merge = self
            .git(
                &self.work,
                true,
                &[
                    "merge",
                    "--no-ff",
                    "--no-edit",
                    "--quiet",
                    "-m",
                    &message,
                    main,
                ],
            )
            .await?;
        if !merge.ok {
            let unmerged = self
                .git(&self.work, false, &["ls-files", "--unmerged"])
                .await?;
            return Ok(if unmerged.ok && !unmerged.stdout.trim().is_empty() {
                Renumbered::Conflict {
                    main: main.to_owned(),
                }
            } else {
                self.fail("merge_failed", &merge)
            });
        }
        let scripts = self.preparation_scripts(main).await?;
        if let Some(missing) = self.copy_tools(main, scripts).await? {
            return Ok(self.fail("no_tool", &missing));
        }
        let script = scripts[0];
        // The scripts diff the tree against main (their merge base now): fetch
        // both sides' blobs while the credential is in the environment, not
        // theirs. `--numstat` reads the contents; `--quiet` compared only ids.
        let prefetch = self
            .git(
                &self.work,
                true,
                &["diff", "--numstat", "--no-renames", main, "HEAD"],
            )
            .await?;
        if !prefetch.ok {
            return Err(self.failed("diff", &prefetch));
        }
        let check = self.script(script, &["--base", main, "--check"]).await?;
        match check.code {
            Some(0) => {
                return Ok(Renumbered::Current {
                    main: main.to_owned(),
                });
            }
            Some(1) => {}
            _ => return Ok(self.fail("renumber_failed", &check)),
        }
        let renumber = self.script(script, &["--base", main]).await?;
        if !renumber.ok {
            return Ok(self.fail("renumber_failed", &renumber));
        }
        let catalog = if script == VERSION_SCRIPT {
            // Never publish a partial update. A second check must see a fixed point.
            self.script(script, &["--base", main, "--check"]).await?
        } else {
            self.script(CATALOG_SCRIPT, &[]).await?
        };
        if !catalog.ok {
            return Ok(self.fail("catalog_failed", &catalog));
        }
        let head = self.commit(main, script).await?;
        if owner_draft.await? {
            return Ok(Renumbered::OwnerDraft);
        }
        self.push(from, main, head).await
    }

    /// Read scripts only from the pinned target, outside the candidate tree.
    /// Probe the tree rather than treating a failed fetch as an absent hook.
    async fn preparation_scripts(&self, main: &str) -> Result<&'static [&'static str]> {
        if !self.job.version_tool_enabled {
            return Ok(&[RENUMBER_SCRIPT, CATALOG_SCRIPT]);
        }
        let files = self
            .git(
                &self.work,
                false,
                &["ls-tree", "--name-only", main, "--", VERSION_SCRIPT],
            )
            .await?;
        if !files.ok {
            return Err(self.failed("list tools", &files));
        }
        if files.stdout.trim() == VERSION_SCRIPT {
            Ok(&[VERSION_SCRIPT])
        } else {
            Ok(&[RENUMBER_SCRIPT, CATALOG_SCRIPT])
        }
    }

    async fn copy_tools(&self, main: &str, scripts: &[&str]) -> Result<Option<Ran>> {
        std::fs::create_dir_all(&self.tools).map_err(|e| RenumberError(format!("tools: {e}")))?;
        for script in scripts {
            let shown = self
                .git(&self.work, true, &["show", &format!("{main}:{script}")])
                .await?;
            if !shown.ok {
                return Ok(Some(shown));
            }
            let name = Path::new(script).file_name().unwrap_or_default();
            std::fs::write(self.tools.join(name), shown.stdout)
                .map_err(|e| RenumberError(format!("tools: {e}")))?;
        }
        Ok(None)
    }

    async fn commit(&self, main: &str, script: &str) -> Result<String> {
        let add = self.git(&self.work, false, &["add", "--all"]).await?;
        if !add.ok {
            return Err(self.failed("add", &add));
        }
        let action = if script == VERSION_SCRIPT {
            "Prepare versions"
        } else {
            "Renumber migrations"
        };
        let message = format!(
            "{action} after {}'s newest\n\nMerged {} at {main} and ran its {script}.\n\n{OPERATION_TRAILER}: {}\n",
            self.job.default_branch, self.job.default_branch, self.job.operation
        );
        let commit = self
            .git(
                &self.work,
                false,
                &["commit", "--quiet", "--no-verify", "-m", &message],
            )
            .await?;
        if !commit.ok {
            return Err(self.failed("commit", &commit));
        }
        self.rev_parse("HEAD").await
    }

    async fn push(&self, from: &str, main: &str, head: String) -> Result<Renumbered> {
        let branch = self.job.branch;
        let push = self
            .git(
                &self.work,
                true,
                &[
                    "push",
                    "--porcelain",
                    &format!("--force-with-lease={branch}:{from}"),
                    "origin",
                    &format!("HEAD:{branch}"),
                ],
            )
            .await?;
        if push.ok {
            return Ok(Renumbered::Pushed {
                from: from.to_owned(),
                main: main.to_owned(),
                head,
            });
        }
        // The lease did not hold: the branch is not where it was fetched.
        if push.stdout.contains("[rejected]") || push.stdout.contains("stale info") {
            return Ok(Renumbered::Moved);
        }
        Err(self.failed("push", &push))
    }

    async fn rev_parse(&self, reference: &str) -> Result<String> {
        let parsed = self
            .git(
                &self.work,
                false,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{reference}^{{commit}}"),
                ],
            )
            .await?;
        let head = parsed.stdout.trim();
        if !parsed.ok || !crate::commands::object_id(head) {
            return Err(RenumberError(format!("{reference} is not a commit")));
        }
        Ok(head.to_owned())
    }

    /// A git command; `remote` hands it the forge credential.
    async fn git(&self, dir: &Path, remote: bool, args: &[&str]) -> Result<Ran> {
        let mut command = Command::new("git");
        command.arg("-C").arg(dir).args(args);
        self.environment(&mut command, remote);
        self.output(command).await
    }

    /// One of main's scripts, on the work tree, with no forge credential: a
    /// blob it lacks is not fetched (`GIT_NO_LAZY_FETCH`).
    async fn script(&self, script: &str, args: &[&str]) -> Result<Ran> {
        let name = Path::new(script).file_name().unwrap_or_default();
        let mut command = Command::new("python3");
        command
            .arg("-I")
            .arg(self.tools.join(name))
            .arg("--root")
            .arg(&self.work)
            .args(args)
            .current_dir(&self.work);
        self.environment(&mut command, false);
        command.env("GIT_NO_LAZY_FETCH", "1");
        self.output(command).await
    }

    fn environment(&self, command: &mut Command, remote: bool) {
        let date = format!("@{} +0000", self.job.at_s);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.dir)
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
            .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
            .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
            .env("GIT_COMMITTER_DATE", &date);
        let mut config = vec![
            ("core.hooksPath", "/dev/null".to_owned()),
            ("commit.gpgSign", "false".to_owned()),
            ("gc.auto", "0".to_owned()),
            ("merge.renames", "true".to_owned()),
        ];
        if remote && let Some(header) = &self.job.remote.header {
            config.push(("http.extraHeader", header.clone()));
        }
        command.env("GIT_CONFIG_COUNT", config.len().to_string());
        for (i, (key, value)) in config.into_iter().enumerate() {
            command
                .env(format!("GIT_CONFIG_KEY_{i}"), key)
                .env(format!("GIT_CONFIG_VALUE_{i}"), value);
        }
    }

    async fn output(&self, mut command: Command) -> Result<Ran> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = command
            .spawn()
            .map_err(|e| RenumberError(format!("spawn: {e}")))?;
        let out = tokio::time::timeout_at(self.deadline, child.wait_with_output())
            .await
            .map_err(|_| RenumberError("the renumbering ran out of time".into()))?
            .map_err(|e| RenumberError(format!("wait: {e}")))?;
        Ok(Ran {
            ok: out.status.success(),
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    fn failed(&self, step: &str, ran: &Ran) -> RenumberError {
        RenumberError(format!(
            "git {step}: {}",
            tail(&ran.stderr, self.job.output_bytes)
        ))
    }

    fn fail(&self, reason: &'static str, ran: &Ran) -> Renumbered {
        let output = tail(
            &format!("{}{}", ran.stdout, ran.stderr),
            self.job.output_bytes,
        )
        .to_owned();
        tracing::warn!(
            operation = %self.job.operation,
            reason,
            output,
            "migration renumbering failed"
        );
        Renumbered::Failed { reason, output }
    }
}

fn short(reference: &str) -> &str {
    reference.strip_prefix("refs/heads/").unwrap_or(reference)
}

/// The end of `text`, at most `bytes`, at a character boundary.
fn tail(text: &str, bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].trim()
}

#[cfg(test)]
mod tests;
