//! Integrations through another pull request's branch (task 27bbf312), over
//! a scripted forge and a real scratch Git repository standing in for
//! central aq-git (`git merge-base --is-ancestor`, `git diff --binary`).
//! The shapes are aq-server PR 438 (a verification branch carrying the
//! retained head of task c7a1e3f0) and PR 441 (another task's branch
//! carrying the retained head of task 81dec455).
use super::*;
use crate::{
    BaseProtection, BranchDeletion, Checks, GitHubAdapter, GitHubRepository, MergeMethod,
    MergeOutcome, PullRequest, QueueWait, TaskPullRequest,
    commands::GitTarget,
    default_branch_checks::HeadChecks,
    external_merge::tests::{NoGit, Repo, run},
    github::GitHubResult,
    policy::Mergeability,
    reviewed_revision,
};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const FILE: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n";
const CHANGED: &str = "one\nTWO\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n";
const EDITED: &str = "one\nTwo, again\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n";

/// The forge: commit association, protection and check reads only.
struct Forge {
    listed: Vec<CommitPullRequest>,
    prior_task_head: Option<String>,
    protected: bool,
    pull_ci: ChecksState,
    main_ci: ChecksState,
    main: String,
    /// The commits whose pull requests were read.
    asked: Mutex<Vec<String>>,
}
impl Forge {
    fn new(listed: Vec<CommitPullRequest>, main: &str) -> Self {
        Self {
            listed,
            prior_task_head: None,
            protected: true,
            pull_ci: ChecksState::Passed,
            main_ci: ChecksState::Passed,
            main: main.into(),
            asked: Mutex::default(),
        }
    }
}
fn write<T>() -> GitHubResult<T> {
    panic!("recovery makes no forge write")
}
fn failed(state: ChecksState) -> Vec<String> {
    match state {
        ChecksState::Failed => vec!["tests".into()],
        _ => Vec::new(),
    }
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
        panic!("recovery reads the commit's pull requests")
    }
    async fn checks(
        &self,
        _: &GitHubRepository,
        pr: u64,
        required: Option<&[String]>,
    ) -> GitHubResult<Checks> {
        assert_eq!(required, Some(&["tests".to_owned()][..]));
        let found = self
            .listed
            .iter()
            .find(|p| p.pull_request.number == pr)
            .expect("checks of a listed pull request");
        Ok(Checks {
            state: self.pull_ci,
            failed: failed(self.pull_ci),
            required: vec!["tests".into()],
            pull_request: found.pull_request.clone(),
            merge_queue: false,
            required_progress: None,
        })
    }
    async fn protected_branch_checks(
        &self,
        _: &GitHubRepository,
        branch: &str,
    ) -> GitHubResult<HeadChecks> {
        assert_eq!(branch, "main");
        Ok(HeadChecks {
            head: self.main.clone(),
            state: self.main_ci,
            failing: failed(self.main_ci),
        })
    }
    async fn merge(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: MergeMethod,
        _: &str,
        _: &str,
        _: QueueWait<'_>,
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
        _: &GitHubRepository,
        branch: &str,
        _: &str,
    ) -> GitHubResult<Option<TaskPullRequest>> {
        Ok(self.prior_task_head.as_ref().map(|head| TaskPullRequest {
            pull_request: pull(442, branch, head, head).pull_request,
            head_branch: branch.into(),
            merge_sha: Some(head.clone()),
        }))
    }
    async fn commit_pull_requests(
        &self,
        repo: &GitHubRepository,
        sha: &str,
        base: &str,
    ) -> GitHubResult<Vec<CommitPullRequest>> {
        assert_eq!((repo, base), (&target().github, "main"));
        self.asked.lock().unwrap().push(sha.into());
        Ok(self.listed.clone())
    }
    async fn base_protection(
        &self,
        _: &GitHubRepository,
        branch: &str,
    ) -> GitHubResult<BaseProtection> {
        assert_eq!(branch, "main");
        Ok(BaseProtection {
            protected: self.protected,
            required_checks: vec!["tests".into()],
        })
    }
}

fn identity(task: u128, head: &str) -> Identity {
    Identity {
        project_id: Uuid::from_u128(1),
        repository_id: Uuid::from_u128(2),
        binding_generation: 3,
        task_id: Uuid::from_u128(task),
        attempt_id: Uuid::from_u128(task + 1),
        report_id: Uuid::from_u128(task + 2),
        revision: "d".repeat(64),
        head: head.into(),
        checkpoint: None,
        pin_candidate: None,
    }
}
const ORIGINAL: u128 = 0xc7a1_e3f0;
const OTHER: u128 = 0x81de_c455;

fn target() -> DeliveryTarget {
    DeliveryTarget {
        git: GitTarget {
            repository_id: Uuid::from_u128(2),
            binding_generation: 3,
        },
        github: GitHubRepository {
            owner: "aq".into(),
            name: "aq-server".into(),
        },
        default_branch: "main".into(),
    }
}
fn pull(number: u64, branch: &str, head: &str, merge: &str) -> CommitPullRequest {
    CommitPullRequest {
        pull_request: PullRequest {
            number,
            url: format!("https://github.com/aq/aq-server/pull/{number}"),
            head_sha: head.into(),
            base_branch: "main".into(),
            base_sha: "c".repeat(40),
            state: PullRequestState::Merged,
            mergeability: Mergeability::Blocked,
        },
        head_branch: branch.into(),
        head_repository: Some("aq/aq-server".into()),
        merge_sha: Some(merge.into()),
    }
}

async fn verify(
    forge: Arc<Forge>,
    id: &Identity,
    target: &DeliveryTarget,
    (base, main): (&str, &str),
    repo: &Repo,
) -> Result<Integration> {
    let delivery = Delivery::new(Arc::new(NoGit), forge);
    observe(&delivery, target, id, base, main, repo).await
}
fn refusal(result: Result<Integration>) -> &'static str {
    match result {
        Err(DeliveryError::InvalidInput(reason)) => reason,
        other => panic!("not refused: {other:?}"),
    }
}

/// PR 438: `main` gained an unrelated commit, the verification branch
/// merged main into the exact retained head and was merged into main.
struct Pr438 {
    repo: Repo,
    initial: String,
    retained: String,
    verify: String,
    merge: String,
}
fn pr438() -> Pr438 {
    let repo = Repo::new();
    let initial = repo.on("main").write("host_rejection.rs", FILE).commit();
    let retained = repo
        .on("aq/task")
        .write("host_rejection.rs", CHANGED)
        .commit();
    repo.switch("main")
        .write("other.rs", "unrelated\n")
        .commit();
    repo.switch("aq/task").on("verify/449148a");
    let verify = repo.merge("main");
    repo.switch("main");
    let merge = repo.merge("verify/449148a");
    Pr438 {
        repo,
        initial,
        retained,
        verify,
        merge,
    }
}

#[tokio::test]
async fn an_earlier_merged_task_pr_does_not_hide_the_retained_integration() {
    let c = pr438();
    let id = identity(ORIGINAL, &c.retained);
    let mut forge = Forge::new(
        vec![pull(557, "recover/later", &c.verify, &c.merge)],
        &c.merge,
    );
    forge.prior_task_head = Some(c.initial.clone());
    let delivery = Delivery::new(Arc::new(NoGit), Arc::new(forge));
    let candidate =
        reviewed_revision::observe(&delivery, &target(), &id, &c.initial, &c.merge, &c.repo)
            .await
            .unwrap();
    assert_eq!(candidate.evidence["pull_request"], 557);
    assert_eq!(candidate.evidence["retained_head"], c.retained);
}

#[tokio::test]
async fn a_task_pr_from_before_the_attempt_base_cannot_hide_a_recovery_pr() {
    let repo = Repo::new();
    repo.write("file.rs", FILE).commit();
    let earlier = repo
        .on("original-task")
        .write("earlier.rs", "earlier\n")
        .commit();
    let base = repo.switch("main").write("base.rs", "base\n").commit();
    let retained = repo.on("recover").write("file.rs", CHANGED).commit();
    repo.switch("main");
    repo.merge("original-task");
    let main = repo.merge("recover");
    let mut forge = Forge::new(vec![pull(564, "recover", &retained, &main)], &main);
    forge.prior_task_head = Some(earlier);
    let delivery = Delivery::new(Arc::new(NoGit), Arc::new(forge));
    let id = identity(ORIGINAL, &retained);
    let candidate = reviewed_revision::observe(&delivery, &target(), &id, &base, &main, &repo)
        .await
        .unwrap();
    assert_eq!(candidate.evidence["pull_request"], 564);
    assert_eq!(candidate.evidence["retained_head"], retained);
}

#[tokio::test]
async fn a_verification_branch_integration_of_the_retained_head_is_verified() {
    let c = pr438();
    let id = identity(ORIGINAL, &c.retained);
    let listed = vec![pull(438, "verify/449148a", &c.verify, &c.merge)];
    let forge = Arc::new(Forge::new(listed, &c.merge));
    let found = verify(
        forge.clone(),
        &id,
        &target(),
        (&c.initial, &c.merge),
        &c.repo,
    )
    .await
    .unwrap();
    let e = &found.evidence;
    assert_eq!(e["route"], ROUTE);
    assert_eq!(
        (e["pull_request"].as_u64(), e["head_branch"].as_str()),
        (Some(438), Some("verify/449148a"))
    );
    assert_eq!(e["retained_head"], c.retained.as_str());
    assert_eq!(e["pull_request_head"], c.verify.as_str());
    assert_eq!(e["merge_sha"], c.merge.as_str());
    assert_eq!(e["main_head"], c.merge.as_str());
    assert_eq!(e["later_edits"]["state"], "intact");
    assert!(e["carried_patch_sha256"].is_string());
    assert_eq!(
        (e["pull_request_ci"].as_str(), e["main_ci"].as_str()),
        (Some("passed"), Some("passed"))
    );
    assert!(found.review.is_empty());
    assert_eq!(e["original_patch_sha256"], found.original.sha256.as_str());
    assert_eq!(e["later_patch_sha256"], found.later.sha256.as_str());
    // Candidates come from the exact retained commit.
    assert_eq!(
        *forge.asked.lock().unwrap(),
        std::slice::from_ref(&c.retained)
    );

    // The reviewed correction falls back to it when the task branch never merged.
    let delivery = Delivery::new(Arc::new(NoGit), forge);
    let candidate =
        reviewed_revision::observe(&delivery, &target(), &id, &c.initial, &c.merge, &c.repo)
            .await
            .unwrap();
    assert_eq!(candidate.evidence, found.evidence);
    assert_eq!(candidate.change.sha256, found.original.sha256);
    assert_eq!(candidate.correction.sha256, found.later.sha256);
}

const ORIGINAL_PATHS: [&str; 3] = ["host_rejection.rs", "integration_tests.rs", "routing.md"];

struct LimitedRepo<'a> {
    fixture: &'a Pr438,
    supports_selection: bool,
}

#[async_trait::async_trait]
impl Lineage for LimitedRepo<'_> {
    async fn contains(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        self.fixture.repo.contains(ancestor, descendant).await
    }

    async fn patch(&self, base: &str, target: &str) -> std::result::Result<Patch, PatchError> {
        let patch = self.fixture.repo.patch(base, target).await?;
        let limit = crate::diff_patch::MAX_PATCH_BYTES;
        if patch.size > limit {
            return Err(PatchError::LimitExceeded { limit });
        }
        Ok(patch)
    }

    async fn original_paths_patch(
        &self,
        original: &Patch,
        target: &str,
    ) -> std::result::Result<(Patch, String), PatchError> {
        use sha2::{Digest, Sha256};
        if !self.supports_selection {
            return Err(PatchError::Unsupported);
        }
        let fixture = self.fixture;
        assert_eq!(
            original,
            &fixture
                .repo
                .patch(&fixture.initial, &fixture.retained)
                .await?
        );
        let mut paths = ORIGINAL_PATHS;
        paths.sort_unstable();
        assert_eq!(
            crate::delivered_ancestry::changed_paths(&original.bytes).unwrap(),
            paths.map(|path| path.as_bytes().to_vec())
        );
        let diff = std::process::Command::new("git")
            .current_dir(fixture.repo.path())
            .args([
                "--literal-pathspecs",
                "diff",
                "--binary",
                "--full-index",
                "--no-ext-diff",
                "--no-textconv",
                &original.target,
                target,
                "--",
            ])
            .args(paths)
            .output()
            .unwrap();
        assert!(diff.status.success());
        assert!(diff.stdout.len() as u64 <= crate::diff_patch::MAX_PATCH_BYTES);
        Ok((
            Patch {
                base: original.target.clone(),
                target: target.into(),
                size: diff.stdout.len() as u64,
                sha256: hex::encode(Sha256::digest(&diff.stdout)),
                bytes: diff.stdout,
            },
            hex::encode(Sha256::digest(
                b"host_rejection.rs\0integration_tests.rs\0routing.md\0",
            )),
        ))
    }
}

#[tokio::test]
async fn oversized_history_preserves_review_and_refuses_a_revert() {
    let repo = Repo::new();
    let initial = repo
        .write("host_rejection.rs", FILE)
        .write("integration_tests.rs", FILE)
        .write("routing.md", FILE)
        .commit();
    let retained = repo
        .on("aq/task")
        .write("host_rejection.rs", CHANGED)
        .write("integration_tests.rs", CHANGED)
        .write("routing.md", CHANGED)
        .commit();
    repo.switch("main");
    let unrelated = "unrelated content\n".repeat(250);
    for index in 0..1169 {
        repo.write(&format!("unrelated-{index}"), &unrelated);
    }
    repo.commit();
    repo.switch("aq/task").on("verify/449148a");
    let verify = repo.merge("main");
    let merge = repo.switch("main").merge("verify/449148a");
    let c = Pr438 {
        repo,
        initial,
        retained,
        verify,
        merge,
    };
    let original = c.repo.patch(&c.initial, &c.retained).await.unwrap();
    assert!(
        c.repo.patch(&c.retained, &c.verify).await.unwrap().size
            > crate::diff_patch::MAX_PATCH_BYTES
    );

    let restored_with_other_edit = FILE.replace("ten", "different ten");
    for content in [EDITED, FILE, &restored_with_other_edit] {
        let main = c.repo.write("host_rejection.rs", content).commit();
        let forge = Arc::new(Forge::new(
            vec![pull(438, "verify/449148a", &c.verify, &c.merge)],
            &main,
        ));
        let delivery = Delivery::new(Arc::new(NoGit), forge);
        let result = observe(
            &delivery,
            &target(),
            &identity(ORIGINAL, &c.retained),
            &c.initial,
            &main,
            &LimitedRepo {
                fixture: &c,
                supports_selection: true,
            },
        )
        .await;
        if content == EDITED {
            let found = result.unwrap();
            assert_eq!(found.original, original);
            assert_eq!(found.review.len(), 1);
            assert_eq!(found.review[0].0, "host_rejection.rs");
            assert_eq!(found.evidence["head_branch"], "verify/449148a");
            assert_eq!(found.evidence["main_ci"], "passed");
            let selections = &found.evidence["original_paths_selection_sha256"];
            assert!(selections["later"].is_string());
            assert_eq!(selections["later"], selections["carried"]);
        } else {
            assert_eq!(refusal(result), REVERTED);
        }
    }

    let forge = Arc::new(Forge::new(
        vec![pull(438, "verify/449148a", &c.verify, &c.merge)],
        &c.merge,
    ));
    let delivery = Delivery::new(Arc::new(NoGit), forge);
    assert_eq!(
        refusal(
            observe(
                &delivery,
                &target(),
                &identity(ORIGINAL, &c.retained),
                &c.initial,
                &c.merge,
                &LimitedRepo {
                    fixture: &c,
                    supports_selection: false
                },
            )
            .await
        ),
        UNREADABLE
    );
}

/// The production refusal: a later edit of a file the result changed. It is
/// named for a specific review, with the evidence, instead of being refused.
#[tokio::test]
async fn a_later_edit_of_a_changed_file_goes_to_a_specific_review() {
    let c = pr438();
    c.repo.write("host_rejection.rs", EDITED).commit();
    c.repo.write("results.rs", "a new file\n").commit();
    let main = c.repo.merge("aq/task");
    let id = identity(ORIGINAL, &c.retained);
    let listed = vec![pull(438, "verify/449148a", &c.verify, &c.merge)];
    let found = verify(
        Arc::new(Forge::new(listed, &main)),
        &id,
        &target(),
        (&c.initial, &main),
        &c.repo,
    )
    .await
    .unwrap();
    assert_eq!(
        found.review,
        [(
            "host_rejection.rs".to_owned(),
            "the same file changed again later"
        )]
    );
    let edits = &found.evidence["later_edits"];
    assert_eq!(edits["state"], "review_required");
    assert_eq!(edits["paths"][0]["path"], "host_rejection.rs");
    assert_eq!(found.evidence["main_head"], main.as_str());
}

#[tokio::test]
async fn a_later_edit_that_reverts_required_behavior_is_refused() {
    let c = pr438();
    let main = c.repo.write("host_rejection.rs", FILE).commit();
    let id = identity(ORIGINAL, &c.retained);
    let listed = vec![pull(438, "verify/449148a", &c.verify, &c.merge)];
    let result = verify(
        Arc::new(Forge::new(listed, &main)),
        &id,
        &target(),
        (&c.initial, &main),
        &c.repo,
    )
    .await;
    assert_eq!(refusal(result), REVERTED);
}

/// PR 441: another task's branch carries the retained head beside its own
/// change. Each task is proven alone: a later revert of the other task's
/// change refuses that task and leaves this one delivered.
#[tokio::test]
async fn another_tasks_branch_proves_each_original_task_independently() {
    let repo = Repo::new();
    let initial = repo.on("main").write("host_rejection.rs", FILE).commit();
    let retained = repo
        .on("aq/original")
        .write("host_rejection.rs", CHANGED)
        .commit();
    repo.switch("main");
    let other = repo
        .on("aq/other")
        .write("results.rs", "the other task\n")
        .commit();
    let head = repo.merge("aq/original");
    repo.switch("main");
    let merge = repo.merge("aq/other");
    let listed = vec![pull(441, "aq/other", &head, &merge)];

    for (task, retained) in [(ORIGINAL, &retained), (OTHER, &other)] {
        let id = identity(task, retained);
        let forge = Arc::new(Forge::new(listed.clone(), &merge));
        let found = verify(forge, &id, &target(), (&initial, &merge), &repo)
            .await
            .unwrap();
        assert_eq!(found.evidence["pull_request"], 441);
        assert_eq!(found.evidence["retained_head"], retained.as_str());
        assert_eq!(found.evidence["later_edits"]["state"], "intact");
        // The pull request carried more than this task's own commit.
        assert!(found.evidence["carried_patch_sha256"].is_string());
    }

    // A later commit on main deletes the other task's created file.
    std::fs::remove_file(repo.path().join("results.rs")).unwrap();
    let main = repo.commit();
    let original = identity(ORIGINAL, &retained);
    let forge = Arc::new(Forge::new(listed.clone(), &main));
    let found = verify(forge, &original, &target(), (&initial, &main), &repo)
        .await
        .unwrap();
    assert_eq!(found.evidence["later_edits"]["state"], "intact");
    let id = identity(OTHER, &other);
    let forge = Arc::new(Forge::new(listed, &main));
    let result = verify(forge, &id, &target(), (&initial, &main), &repo).await;
    assert_eq!(refusal(result), REVERTED);
}

/// The same patch committed again is not the retained commit.
#[tokio::test]
async fn a_coincidentally_similar_patch_is_not_an_integration() {
    let c = pr438();
    // Committed again from the source base, never from the retained commit.
    run(
        c.repo.path(),
        &["checkout", "-q", "-B", "similar", &c.initial],
    );
    let similar = c
        .repo
        .write("host_rejection.rs", CHANGED)
        .write("note.txt", "same patch, other commit\n")
        .commit();
    c.repo.switch("main");
    let merge = c.repo.merge("similar");
    let id = identity(ORIGINAL, &c.retained);
    let listed = vec![pull(500, "similar", &similar, &merge)];
    let result = verify(
        Arc::new(Forge::new(listed, &merge)),
        &id,
        &target(),
        (&c.initial, &merge),
        &c.repo,
    )
    .await;
    assert_eq!(refusal(result), NOT_CONTAINED);
}

#[tokio::test]
async fn wrong_repository_stale_generation_and_forks_are_refused() {
    let c = pr438();
    let listed = vec![pull(438, "verify/449148a", &c.verify, &c.merge)];
    let id = identity(ORIGINAL, &c.retained);
    let mut other = target();
    other.git.repository_id = Uuid::from_u128(9);
    let mut stale = identity(ORIGINAL, &c.retained);
    stale.binding_generation = 2;
    for (id, target) in [(&id, &other), (&stale, &target())] {
        let forge = Arc::new(Forge::new(listed.clone(), &c.merge));
        let result = verify(forge.clone(), id, target, (&c.initial, &c.merge), &c.repo).await;
        assert_eq!(refusal(result), WRONG_REPOSITORY);
        assert!(forge.asked.lock().unwrap().is_empty());
    }
    let mut fork = listed[0].clone();
    fork.head_repository = Some("someone/aq-server".into());
    let forge = Arc::new(Forge::new(vec![fork], &c.merge));
    let result = verify(forge, &id, &target(), (&c.initial, &c.merge), &c.repo).await;
    assert_eq!(refusal(result), OTHER_REPOSITORY);
}

#[tokio::test]
async fn two_merged_pull_requests_carrying_the_commit_are_ambiguous() {
    let c = pr438();
    c.repo.switch("aq/task").on("verify/again");
    let again = c.repo.write("again.rs", "again\n").commit();
    c.repo.switch("main");
    let main = c.repo.merge("verify/again");
    let id = identity(ORIGINAL, &c.retained);
    let listed = vec![
        pull(438, "verify/449148a", &c.verify, &c.merge),
        pull(441, "verify/again", &again, &main),
    ];
    let result = verify(
        Arc::new(Forge::new(listed, &main)),
        &id,
        &target(),
        (&c.initial, &main),
        &c.repo,
    )
    .await;
    assert_eq!(refusal(result), AMBIGUOUS);
}

#[tokio::test]
async fn failing_ci_a_moved_main_and_an_unsynced_merge_are_refused() {
    let c = pr438();
    let id = identity(ORIGINAL, &c.retained);
    let listed = vec![pull(438, "verify/449148a", &c.verify, &c.merge)];
    let run = |forge: Forge, main: String| {
        let id = id.clone();
        let (repo, initial) = (&c.repo, c.initial.clone());
        async move {
            let delivery = Delivery::new(Arc::new(NoGit), Arc::new(forge));
            observe(&delivery, &target(), &id, &initial, &main, repo).await
        }
    };
    let mut forge = Forge::new(listed.clone(), &c.merge);
    forge.pull_ci = ChecksState::Failed;
    assert_eq!(refusal(run(forge, c.merge.clone()).await), CI_REQUIRED);
    let mut forge = Forge::new(listed.clone(), &c.merge);
    forge.main_ci = ChecksState::Failed;
    assert_eq!(refusal(run(forge, c.merge.clone()).await), CI_REQUIRED);
    let mut forge = Forge::new(listed.clone(), &c.merge);
    forge.main_ci = ChecksState::Pending;
    assert_eq!(refusal(run(forge, c.merge.clone()).await), CI_REQUIRED);
    let forge = Forge::new(listed.clone(), &"f".repeat(40));
    assert_eq!(refusal(run(forge, c.merge.clone()).await), MAIN_MOVED);
    // Synced main still before the merge.
    let forge = Forge::new(listed.clone(), &c.initial);
    assert_eq!(refusal(run(forge, c.initial.clone()).await), NOT_IN_MAIN);
    let mut forge = Forge::new(listed, &c.merge);
    forge.protected = false;
    assert_eq!(refusal(run(forge, c.merge.clone()).await), NOT_PROTECTED);
    let forge = Forge::new(Vec::new(), &c.merge);
    let none = refusal(run(forge, c.merge.clone()).await);
    assert_eq!(none, NOT_INTEGRATED);
    assert!(none.contains("no scoped pull request merged into the protected branch"));
}
