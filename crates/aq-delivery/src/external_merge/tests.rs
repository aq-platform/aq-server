//! An externally opened and merged pull request (task d5ea8d9f), over a
//! scripted forge and a real scratch Git repository standing in for central
//! aq-git: `git merge-base --is-ancestor` and `git diff --binary --full-index`.
use super::*;
use crate::{
    BaseProtection, BranchDeletion, Checks, GitHubAdapter, GitHubRepository, MergeMethod,
    MergeOutcome, PullRequest, QueueWait, TaskPullRequest,
    commands::{GitFailure, GitPort, RefDeletion, RefPublication, RetainedRef},
    github::{GitHubApiError, GitHubResult},
    policy::Mergeability,
};
use sha2::{Digest, Sha256};
use std::{
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

fn git(dir: &Path, args: &[&str]) -> std::result::Result<Vec<u8>, i32> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .output()
        .unwrap();
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(out.status.code().unwrap_or(-1))
    }
}
pub(crate) fn run(dir: &Path, args: &[&str]) -> String {
    let out = git(dir, args).unwrap_or_else(|code| panic!("{args:?}: {code}"));
    String::from_utf8(out).unwrap().trim().into()
}

/// A scratch repository: `main` and the task branch `aq/<task>`.
pub(crate) struct Repo(tempfile::TempDir);
impl Repo {
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        run(dir.path(), &["init", "-q", "--initial-branch=main"]);
        Self(dir)
    }
    pub(crate) fn path(&self) -> &Path {
        self.0.path()
    }
    pub(crate) fn on(&self, branch: &str) -> &Self {
        run(self.path(), &["checkout", "-q", "-B", branch]);
        self
    }
    pub(crate) fn switch(&self, branch: &str) -> &Self {
        run(self.path(), &["checkout", "-q", branch]);
        self
    }
    pub(crate) fn write(&self, name: &str, content: &str) -> &Self {
        std::fs::write(self.path().join(name), content).unwrap();
        self
    }
    pub(crate) fn commit(&self) -> String {
        run(self.path(), &["add", "-A"]);
        run(self.path(), &["commit", "-q", "--allow-empty", "-m", "c"]);
        run(self.path(), &["rev-parse", "HEAD"])
    }
    /// A merge commit of `other` into the current branch.
    pub(crate) fn merge(&self, other: &str) -> String {
        run(self.path(), &["merge", "-q", "--no-ff", "--no-edit", other]);
        run(self.path(), &["rev-parse", "HEAD"])
    }
}
#[async_trait::async_trait]
impl Lineage for Repo {
    async fn contains(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        let args = ["merge-base", "--is-ancestor", ancestor, descendant];
        match git(self.path(), &args) {
            Ok(_) => Ok(true),
            Err(1) => Ok(false),
            Err(_) => Err(DeliveryError::Transport),
        }
    }
    async fn patch(&self, base: &str, target: &str) -> std::result::Result<Patch, PatchError> {
        let args = ["diff", "--binary", "--full-index", "-M", base, target];
        let bytes = git(self.path(), &args).map_err(|_| PatchError::ObjectUnavailable)?;
        Ok(Patch {
            base: base.into(),
            target: target.into(),
            size: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(&bytes)),
            bytes,
        })
    }
}
/// No central Git read is allowed.
struct NoLineage;
#[async_trait::async_trait]
impl Lineage for NoLineage {
    async fn contains(&self, _: &str, _: &str) -> Result<bool> {
        panic!("an exact merge needs no central Git read")
    }
    async fn patch(&self, _: &str, _: &str) -> std::result::Result<Patch, PatchError> {
        panic!("an exact merge needs no central Git read")
    }
}

/// aq-git: recovery never pushes, deletes or retains.
pub(crate) struct NoGit;
#[async_trait::async_trait]
impl GitPort for NoGit {
    async fn retain_ref(
        &self,
        _: Uuid,
        _: &GitTarget,
        _: &str,
    ) -> std::result::Result<RetainedRef, GitFailure> {
        panic!("no retention")
    }
    async fn publish_ref(
        &self,
        _: Uuid,
        _: &GitTarget,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> std::result::Result<RefPublication, GitFailure> {
        panic!("no push")
    }
    async fn delete_ref(
        &self,
        _: Uuid,
        _: &GitTarget,
        _: &str,
        _: Option<&str>,
    ) -> std::result::Result<RefDeletion, GitFailure> {
        panic!("no deletion")
    }
    async fn delete_central_ref(
        &self,
        _: Uuid,
        _: &GitTarget,
        _: &str,
        _: Option<&str>,
    ) -> std::result::Result<RefDeletion, GitFailure> {
        panic!("no deletion")
    }
}

/// The forge: only the two reads recovery makes; every write panics.
#[derive(Default)]
struct Forge {
    protected: Option<BaseProtection>,
    merged: Option<TaskPullRequest>,
    alternate: Option<TaskPullRequest>,
    /// (repository, head branch, base branch) of each merged-PR read.
    asked: Mutex<Vec<(String, String, String)>>,
}
fn write<T>() -> GitHubResult<T> {
    panic!("recovery makes no forge write")
}
#[async_trait::async_trait]
impl GitHubAdapter for Forge {
    async fn open_or_find(
        &self,
        _: &GitHubRepository,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> GitHubResult<PullRequest> {
        write()
    }
    async fn pull_request(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        panic!("recovery reads the task branch's merged pull request")
    }
    async fn delivery_pull_request(
        &self,
        _: &GitHubRepository,
        number: u64,
    ) -> GitHubResult<Option<TaskPullRequest>> {
        Ok(self
            .alternate
            .clone()
            .filter(|pr| pr.pull_request.number == number))
    }
    async fn checks(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: Option<&[String]>,
    ) -> GitHubResult<Checks> {
        panic!("no checks read")
    }
    async fn merge(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: MergeMethod,
        _: &str,
        _: &str,
        _: QueueWait,
    ) -> GitHubResult<MergeOutcome> {
        write()
    }
    async fn close(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        write()
    }
    async fn delete_branch(&self, _: &GitHubRepository, _: &str) -> GitHubResult<BranchDeletion> {
        write()
    }
    async fn merged_task_pull_request(
        &self,
        repo: &GitHubRepository,
        head: &str,
        base: &str,
    ) -> GitHubResult<Option<TaskPullRequest>> {
        let asked = (
            format!("{}/{}", repo.owner, repo.name),
            head.into(),
            base.into(),
        );
        self.asked.lock().unwrap().push(asked);
        Ok(self.merged.clone())
    }
    async fn base_protection(
        &self,
        _: &GitHubRepository,
        branch: &str,
    ) -> GitHubResult<BaseProtection> {
        assert_eq!(branch, "main");
        self.protected.clone().ok_or(GitHubApiError::Unconfigured)
    }
}

const TASK: Uuid = Uuid::from_u128(0x95e7_8df1);

fn identity(head: &str) -> Identity {
    Identity {
        project_id: Uuid::from_u128(1),
        repository_id: Uuid::from_u128(2),
        binding_generation: 3,
        task_id: TASK,
        attempt_id: Uuid::from_u128(4),
        report_id: Uuid::from_u128(5),
        revision: "d".repeat(64),
        head: head.into(),
        checkpoint: None,
    }
}
fn target() -> DeliveryTarget {
    DeliveryTarget {
        git: GitTarget {
            repository_id: Uuid::from_u128(2),
            binding_generation: 3,
        },
        github: GitHubRepository {
            owner: "aq".into(),
            name: "aq-git".into(),
        },
        default_branch: "main".into(),
    }
}
fn branch() -> String {
    format!("aq/{TASK}")
}
fn merged(number: u64, head: &str, merge: &str) -> TaskPullRequest {
    TaskPullRequest {
        pull_request: PullRequest {
            number,
            url: format!("https://github.com/aq/aq-git/pull/{number}"),
            head_sha: head.into(),
            base_branch: "main".into(),
            base_sha: "c".repeat(40),
            state: PullRequestState::Merged,
            mergeability: Mergeability::Blocked,
        },
        head_branch: branch(),
        merge_sha: Some(merge.into()),
    }
}
fn protected() -> Option<BaseProtection> {
    Some(BaseProtection {
        protected: true,
        required_checks: vec!["tests".into()],
    })
}
fn forge(merged: Option<TaskPullRequest>) -> Arc<Forge> {
    Arc::new(Forge {
        protected: protected(),
        merged,
        ..Forge::default()
    })
}
async fn judge(
    forge: Arc<Forge>,
    id: &Identity,
    (base, main, pinned): (&str, Option<&str>, Option<u64>),
    lineage: &dyn Lineage,
) -> Result<Verdict> {
    let delivery = Delivery::new(Arc::new(NoGit), forge);
    let claim = Claim {
        identity: id,
        source_base: Some(base),
        synced_main: main,
        pull_request: pinned,
        head_changed: false,
    };
    verify(&delivery, &target(), &claim, lineage).await
}
fn reason(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Refused { reason, .. } => reason,
        Verdict::Merged(m) => panic!("unexpectedly merged: {m:?}"),
    }
}
fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

#[tokio::test]
async fn d1bdd28e_recovers_pr_555_instead_of_task_branch_pr_488() {
    let repo = Repo::new();
    let base = repo.write("file", "base\n").commit();
    let old = repo.on("aq/task").write("old", "first result\n").commit();
    let old_merge = repo.switch("main").merge("aq/task");
    let retained = repo
        .on("recover/d1bdd28e")
        .write("file", "retained\n")
        .commit();
    let recovery_head = repo.write("extra", "recovery\n").commit();
    let recovery_merge = repo.switch("main").merge("recover/d1bdd28e");
    let main = repo.write("file", "later edit\n").commit();
    let id = identity(&retained);
    let mut alternate = merged(555, &recovery_head, &recovery_merge);
    alternate.head_branch = "recover/d1bdd28e".into();
    let forge_for = |alternate| {
        Arc::new(Forge {
            protected: protected(),
            merged: Some(merged(488, &old, &old_merge)),
            alternate: Some(alternate),
            ..Forge::default()
        })
    };
    let Verdict::Merged(verified) = judge(
        forge_for(alternate.clone()),
        &id,
        (&base, Some(&main), Some(555)),
        &repo,
    )
    .await
    .unwrap() else {
        panic!("#555 should deliver the retained head")
    };
    assert_eq!(verified.pull_request, 555);
    assert_eq!(verified.fit, Fit::AlternateBranch);
    assert_eq!(verified.merge_sha, recovery_merge);
    assert_eq!(verified.pull_request_head, recovery_head);

    let verdict = judge(
        forge_for(alternate.clone()),
        &id,
        (&base, Some(&old_merge), Some(555)),
        &repo,
    )
    .await
    .unwrap();
    assert_eq!(reason(verdict), NOT_IN_SYNCED_MAIN);
    let unrelated = identity(&repo.on("unmerged").write("file", "unmerged\n").commit());
    let verdict = judge(
        forge_for(alternate.clone()),
        &unrelated,
        (&base, Some(&main), Some(555)),
        &repo,
    )
    .await
    .unwrap();
    assert_eq!(reason(verdict), WRONG_CHANGE);
    alternate.pull_request.state = PullRequestState::Open;
    let verdict = judge(
        forge_for(alternate),
        &id,
        (&base, Some(&main), Some(555)),
        &NoLineage,
    )
    .await
    .unwrap();
    assert_eq!(reason(verdict), NO_MERGED_PULL_REQUEST);
}

/// aq-git PR 32: the exact retained commit, restored to its task branch,
/// merged into protected main. GitHub's merge at that head is the evidence.
#[tokio::test]
async fn the_exact_retained_head_merged_into_protected_main_is_delivered() {
    let id = identity(&sha('a'));
    let forge = forge(Some(merged(32, &sha('a'), &sha('e'))));
    let verdict = judge(forge.clone(), &id, (&sha('b'), None, Some(32)), &NoLineage).await;
    let Verdict::Merged(m) = verdict.unwrap() else {
        panic!("not merged")
    };
    assert_eq!(
        (m.pull_request, m.fit, m.merge_sha.as_str()),
        (32, Fit::Exact, sha('e').as_str())
    );
    assert_eq!(m.required_checks, ["tests"]);
    assert_eq!(
        *forge.asked.lock().unwrap(),
        [("aq/aq-git".into(), branch(), "main".into())]
    );
}

#[tokio::test]
async fn a_wrong_target_or_an_unprotected_base_is_refused() {
    let id = identity(&sha('a'));
    let cases: Vec<(Arc<Forge>, Option<u64>, &str)> = vec![
        (forge(None), None, NO_MERGED_PULL_REQUEST),
        (
            forge(Some(merged(32, &sha('a'), &sha('e')))),
            Some(31),
            PULL_REQUEST_DIFFERS,
        ),
        (
            Arc::new(Forge {
                protected: Some(BaseProtection::default()),
                merged: Some(merged(32, &sha('a'), &sha('e'))),
                ..Forge::default()
            }),
            None,
            BASE_NOT_PROTECTED,
        ),
        (
            {
                let mut other = merged(32, &sha('a'), &sha('e'));
                other.pull_request.base_branch = "release".into();
                forge(Some(other))
            },
            None,
            WRONG_TARGET,
        ),
        (
            {
                let mut other = merged(32, &sha('a'), &sha('e'));
                other.head_branch = "feature".into();
                forge(Some(other))
            },
            None,
            WRONG_TARGET,
        ),
        (
            {
                let mut open = merged(32, &sha('a'), &sha('e'));
                open.pull_request.state = PullRequestState::Closed;
                forge(Some(open))
            },
            None,
            NO_MERGED_PULL_REQUEST,
        ),
        (
            {
                let mut squashed = merged(32, &sha('a'), &sha('e'));
                squashed.merge_sha = None;
                forge(Some(squashed))
            },
            None,
            NO_MERGE_COMMIT,
        ),
    ];
    for (forge, pinned, expected) in cases {
        let verdict = judge(forge, &id, (&sha('b'), None, pinned), &NoLineage).await;
        assert_eq!(reason(verdict.unwrap()), expected);
    }
    // Another repository binding is not this result's delivery target.
    let mut moved = id.clone();
    moved.binding_generation = 4;
    let forge = forge(Some(merged(32, &sha('a'), &sha('e'))));
    let error = judge(forge, &moved, (&sha('b'), None, None), &NoLineage).await;
    assert!(matches!(error, Err(DeliveryError::InvalidInput(_))));
}

#[tokio::test]
async fn an_unreadable_forge_is_an_error_not_a_verdict() {
    let forge = Arc::new(Forge::default());
    let id = identity(&sha('a'));
    let error = judge(forge, &id, (&sha('b'), None, None), &NoLineage).await;
    assert!(matches!(error, Err(DeliveryError::Transport)));
}

/// The history of aq-playbooks PR 22: the retained commit on its task
/// branch, main moving on, main merged into the branch, then the merge.
struct Updated {
    repo: Repo,
    base: String,
    retained: String,
}
impl Updated {
    fn new() -> Self {
        let repo = Repo::new();
        let base = repo
            .on("main")
            .write("lib.rs", "one\n")
            .write("doc.md", "x\n")
            .commit();
        let retained = repo.on("aq/task").write("lib.rs", "two\n").commit();
        repo.switch("main").write("other.rs", "new\n").commit();
        Self {
            repo,
            base,
            retained,
        }
    }
    /// The task branch updated with main (and `extra` committed on it),
    /// then merged into main: (pull request head, merge commit).
    fn merged(&self, extra: Option<(&str, &str)>) -> (String, String) {
        self.repo.switch("aq/task");
        let mut head = self.repo.merge("main");
        if let Some((name, content)) = extra {
            head = self.repo.write(name, content).commit();
        }
        self.repo.switch("main");
        (head, self.repo.merge("aq/task"))
    }
    /// PR #566 at `head`, merged by `merge` (the synced main); `held`: the
    /// result is held `pull_request_head_changed`.
    async fn judge_held(&self, head: &str, merge: &str, held: bool) -> Verdict {
        let id = identity(&self.retained);
        let delivery = Delivery::new(Arc::new(NoGit), forge(Some(merged(566, head, merge))));
        let claim = Claim {
            identity: &id,
            source_base: Some(&self.base),
            synced_main: Some(merge),
            pull_request: None,
            head_changed: held,
        };
        verify(&delivery, &target(), &claim, &self.repo)
            .await
            .unwrap()
    }
    async fn judge(&self, head: &str, merge: &str, main: Option<&str>) -> Result<Verdict> {
        let id = identity(&self.retained);
        let forge = forge(Some(merged(22, head, merge)));
        judge(forge, &id, (&self.base, main, None), &self.repo).await
    }
}

#[tokio::test]
async fn a_branch_updated_with_main_is_delivered_when_the_change_survived() {
    let u = Updated::new();
    let (head, merge) = u.merged(None);
    let Verdict::Merged(m) = u.judge(&head, &merge, Some(&merge)).await.unwrap() else {
        panic!("not merged")
    };
    assert_eq!(
        (m.fit, m.pull_request_head.as_str()),
        (Fit::Updated, head.as_str())
    );
    let patches = m.patches.unwrap();
    assert_eq!(patches["source_base"], json!(u.base));
    assert_eq!(patches["original_sha256"].as_str().unwrap().len(), 64);
    // A later unrelated change on main does not matter; the synced main must
    // contain the merge, so central aq-git holds the commits.
    let later = u.repo.write("doc.md", "y\n").commit();
    assert!(matches!(
        u.judge(&head, &merge, Some(&later)).await.unwrap(),
        Verdict::Merged(_)
    ));
    for main in [None, Some(u.base.as_str())] {
        let verdict = u.judge(&head, &merge, main).await.unwrap();
        assert_eq!(reason(verdict), NOT_IN_SYNCED_MAIN);
    }
}

#[tokio::test]
async fn a_change_reverted_on_the_updated_branch_is_refused() {
    let u = Updated::new();
    let (head, merge) = u.merged(Some(("lib.rs", "one\n")));
    let verdict = u.judge(&head, &merge, Some(&merge)).await.unwrap();
    assert_eq!(reason(verdict), REVERTED);
    // A different later edit of the same file cannot prove the change kept.
    let u = Updated::new();
    let (head, merge) = u.merged(Some(("lib.rs", "three\n")));
    let verdict = u.judge(&head, &merge, Some(&merge)).await.unwrap();
    assert_eq!(reason(verdict), UNVERIFIABLE);
}

/// Case 90c3ed77 (PR #566): the result is held `pull_request_head_changed`
/// and its branch edited an original file again before the merge. Proven
/// ancestry delivers it, with the later edit in the receipt; a revert, an
/// unmerged head and an unheld result are still refused.
#[tokio::test]
async fn task_90c3ed77_a_head_changed_hold_accepts_a_later_edit_of_an_original_path() {
    let u = Updated::new();
    let (head, merge) = u.merged(Some(("lib.rs", "three\n")));
    let verdict = u.judge_held(&head, &merge, false).await;
    assert_eq!(reason(verdict), UNVERIFIABLE);
    let Verdict::Merged(m) = u.judge_held(&head, &merge, true).await else {
        panic!("proven ancestry delivers a head-changed result")
    };
    assert_eq!(
        (m.fit, m.pull_request, m.pull_request_head.as_str()),
        (Fit::Updated, 566, head.as_str())
    );
    let patches = m.patches.unwrap();
    assert_eq!(patches["basis"], crate::commands::PR_HEAD_HOLD);
    assert_eq!(patches["later_edit"]["path"], "lib.rs");
    assert_eq!(patches["source_base"], json!(u.base));

    let u = Updated::new();
    let (head, merge) = u.merged(Some(("lib.rs", "one\n")));
    assert_eq!(reason(u.judge_held(&head, &merge, true).await), REVERTED);

    let u = Updated::new();
    u.repo.switch(&u.base);
    let wrong = u.repo.on("wrong").write("lib.rs", "deux\n").commit();
    u.repo.switch("main");
    let merge = u.repo.merge("wrong");
    assert_eq!(
        reason(u.judge_held(&wrong, &merge, true).await),
        WRONG_CHANGE
    );
}

#[tokio::test]
async fn a_merged_head_without_the_retained_commit_is_refused() {
    let u = Updated::new();
    // Another change on another branch from the same base, merged instead.
    u.repo.switch(&u.base);
    let wrong = u.repo.on("wrong").write("lib.rs", "deux\n").commit();
    u.repo.switch("main");
    let merge = u.repo.merge("wrong");
    let verdict = u.judge(&wrong, &merge, Some(&merge)).await.unwrap();
    assert_eq!(reason(verdict), WRONG_CHANGE);
}

#[test]
fn replays_answer_as_a_delivery_aq_made_itself() {
    let recorded = Recorded {
        operation_id: Uuid::from_u128(9),
        pull_request: 32,
        url: "https://github.com/aq/aq-git/pull/32".into(),
        result_head: sha('a'),
        merge_sha: sha('e'),
    };
    let published = replay_completion("branch.publish", &recorded).unwrap();
    assert_eq!(
        (published.outcome, published.output),
        ("published", json!({"head":sha('a')}))
    );
    let opened = replay_completion("pull_request.open", &recorded).unwrap();
    assert_eq!(
        (opened.outcome, opened.output),
        ("opened", json!({"number":32,"url":recorded.url}))
    );
    let checks = replay_completion("pull_request.await_checks", &recorded).unwrap();
    assert_eq!(checks.outcome, "passed");
    for other in ["pull_request.merge", "pull_request.close", "main.sync"] {
        assert!(replay_completion(other, &recorded).is_none(), "{other}");
    }
}
