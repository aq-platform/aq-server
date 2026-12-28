//! Task d5ea8d9f: a Git-granted result whose original dispatch was lost, then
//! restored to its task branch and merged outside delivery (aq-git PR 32,
//! merge 42c80caf, task 95e78df1). AQ held no publication, pull request or
//! merge, so the task waited as result_ready and its dependents with it.
//! `result.delivery.merged` verifies the forge's merge against the exact
//! retained identity, records it once, and the playbook's replayed delivery
//! completes the task through the ordinary settlement.
use super::*;
use aq_delivery::{
    BaseProtection, BranchDeletion, Checks, GitHubAdapter, GitHubRepository, MergeMethod,
    MergeOutcome, Mergeability, PullRequest, PullRequestState, QueueWait, TaskPullRequest,
    commands::{
        Delivery, DeliveryTarget, GitFailure, GitPort, GitTarget, RefDeletion, RefPublication,
        RetainedRef,
    },
    diff_patch::{Patch, PatchError},
    external_merge::{self as merge, Claim, Fit, Lineage, Verdict},
    github::GitHubResult,
    retained_publication::{self as publication, Identity},
};
use std::collections::BTreeMap;

/// aq-git: recovery never pushes, retains or deletes.
struct NoGit;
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
        panic!("recovery never pushes")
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

/// The forge after the external merge: protected main and the task branch's
/// one merged pull request. Every write panics.
struct Forge {
    merged: TaskPullRequest,
    alternate: Option<TaskPullRequest>,
}
fn no_write<T>() -> GitHubResult<T> {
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
        no_write()
    }
    async fn pull_request(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        Ok(self.merged.pull_request.clone())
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
        _: QueueWait<'_>,
    ) -> GitHubResult<MergeOutcome> {
        no_write()
    }
    async fn close(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        no_write()
    }
    async fn delete_branch(&self, _: &GitHubRepository, _: &str) -> GitHubResult<BranchDeletion> {
        no_write()
    }
    async fn merged_task_pull_request(
        &self,
        _: &GitHubRepository,
        head: &str,
        base: &str,
    ) -> GitHubResult<Option<TaskPullRequest>> {
        assert_eq!(base, "main");
        Ok((head == self.merged.head_branch).then(|| self.merged.clone()))
    }
    async fn base_protection(&self, _: &GitHubRepository, _: &str) -> GitHubResult<BaseProtection> {
        Ok(BaseProtection {
            protected: true,
            required_checks: vec!["tests".into()],
        })
    }
}

/// Central aq-git over a scratch repository: `alias` maps the fixture's
/// object IDs to the scratch commits that stand for them.
struct Scratch {
    dir: tempfile::TempDir,
    alias: Mutex<BTreeMap<String, String>>,
}
fn git(dir: &std::path::Path, args: &[&str]) -> std::result::Result<Vec<u8>, i32> {
    let out = std::process::Command::new("git")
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
    match out.status.success() {
        true => Ok(out.stdout),
        false => Err(out.status.code().unwrap_or(-1)),
    }
}
impl Scratch {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "--initial-branch=main"]).unwrap();
        Self {
            dir,
            alias: Mutex::new(BTreeMap::new()),
        }
    }
    /// Commits `files` and lets `name` stand for the commit.
    fn commit(&self, name: &str, files: &[(&str, &str)]) {
        for (file, content) in files {
            std::fs::write(self.dir.path().join(file), content).unwrap();
        }
        git(self.dir.path(), &["add", "-A"]).unwrap();
        git(
            self.dir.path(),
            &["commit", "-q", "--allow-empty", "-m", name],
        )
        .unwrap();
        let sha = git(self.dir.path(), &["rev-parse", "HEAD"]).unwrap();
        let sha = String::from_utf8(sha).unwrap().trim().to_owned();
        self.alias.lock().unwrap().insert(name.into(), sha);
    }
    fn real(&self, name: &str) -> String {
        self.alias.lock().unwrap()[name].clone()
    }
}
#[async_trait::async_trait]
impl Lineage for Scratch {
    async fn contains(
        &self,
        a: &str,
        d: &str,
    ) -> std::result::Result<bool, aq_delivery::DeliveryError> {
        let args = ["merge-base", "--is-ancestor", &self.real(a), &self.real(d)];
        Ok(git(self.dir.path(), &args).is_ok())
    }
    async fn patch(&self, base: &str, target: &str) -> std::result::Result<Patch, PatchError> {
        let (b, t) = (self.real(base), self.real(target));
        let bytes = git(
            self.dir.path(),
            &["diff", "--binary", "--full-index", &b, &t],
        )
        .map_err(|_| PatchError::ObjectUnavailable)?;
        Ok(Patch {
            base: base.into(),
            target: target.into(),
            size: bytes.len() as u64,
            sha256: "0".repeat(64),
            bytes,
        })
    }
}

struct Case {
    env: AutoEnv,
    pool: sqlx::PgPool,
    id: Identity,
    target: DeliveryTarget,
}
impl Case {
    async fn new() -> Self {
        let env = Box::pin(auto_env("not_required", axum::http::StatusCode::OK)).await;
        Self::from_env(env).await
    }

    async fn from_env(env: AutoEnv) -> Self {
        let pool = env.f.db.pool().await;
        let report = env.report.report_id;
        let project = env.f.selection.lineage.project_id;
        let revision: String = sqlx::query_scalar(
            "SELECT report_digest FROM profiled_result_reports WHERE report_id=$1",
        )
        .bind(report)
        .fetch_one(&pool)
        .await
        .unwrap();
        let repo: Uuid =
            sqlx::query_scalar("SELECT repository_id FROM delivery_git_grants WHERE attempt_id=$1")
                .bind(env.report.binding.attempt_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let id = publication::identity(
            &mut pool.acquire().await.unwrap(),
            project,
            report,
            &revision,
            repo,
        )
        .await
        .unwrap();
        let target = DeliveryTarget {
            git: GitTarget {
                repository_id: repo,
                binding_generation: id.binding_generation,
            },
            github: GitHubRepository {
                owner: "aq".into(),
                name: "aq-git".into(),
            },
            default_branch: "main".into(),
        };
        Self {
            env,
            pool,
            id,
            target,
        }
    }
    fn task_pull(&self, head: &str) -> TaskPullRequest {
        TaskPullRequest {
            pull_request: PullRequest {
                number: 32,
                url: "https://github.com/aq/aq-git/pull/32".into(),
                head_sha: head.into(),
                base_branch: "main".into(),
                base_sha: "c".repeat(40),
                state: PullRequestState::Merged,
                mergeability: Mergeability::Blocked,
            },
            head_branch: format!("aq/{}", self.id.task_id),
            merge_sha: Some("42c80caf".repeat(5)),
        }
    }
    async fn verify(&self, head: &str, lineage: &dyn Lineage) -> Verdict {
        self.verify_at(head, &"42c80caf".repeat(5), lineage).await
    }
    async fn verify_at(&self, head: &str, synced: &str, lineage: &dyn Lineage) -> Verdict {
        let claim = Claim {
            identity: &self.id,
            source_base: Some("base"),
            synced_main: Some(synced),
            pull_request: Some(32),
        };
        let forge = Forge {
            merged: self.task_pull(head),
            alternate: None,
        };
        let delivery = Delivery::new(Arc::new(NoGit), Arc::new(forge));
        merge::verify(&delivery, &self.target, &claim, lineage)
            .await
            .unwrap()
    }
    async fn record(
        &self,
        operation: Uuid,
        merged: &merge::Merged,
    ) -> std::result::Result<Value, aq_delivery::DeliveryError> {
        let mut tx = self.pool.begin().await.unwrap();
        let receipt = merge::record(
            &mut tx,
            (&self.target, &self.id),
            (operation, self.env.f.actor),
            merged,
            NOW as i64,
        )
        .await;
        tx.commit().await.unwrap();
        receipt
    }
    async fn evidence(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM delivery_merge_evidence WHERE result_id=$1")
            .bind(self.id.report_id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    fn ids(&self) -> (Uuid, Uuid, Uuid, Uuid) {
        let id = &self.id;
        (id.project_id, id.task_id, id.attempt_id, id.report_id)
    }
}

#[tokio::test]
async fn d1bdd28e_records_recovery_pr_555_as_delivery_evidence() {
    let c = Box::pin(Case::new()).await;
    let mut older = c.task_pull(&"a".repeat(40));
    older.pull_request.number = 488;
    let mut recovery = c.task_pull(&c.id.head);
    recovery.pull_request.number = 555;
    recovery.pull_request.url = "https://github.com/aq/aq-git/pull/555".into();
    recovery.head_branch = "recover/d1bdd28e".into();
    let merge_sha = recovery.merge_sha.clone().unwrap();
    let delivery = Delivery::new(
        Arc::new(NoGit),
        Arc::new(Forge {
            merged: older,
            alternate: Some(recovery),
        }),
    );
    let repo = Scratch::new();
    repo.commit(&c.id.head, &[("file", "retained")]);
    repo.commit(&merge_sha, &[("other", "recovery")]);
    repo.commit("main", &[("file", "later edit")]);
    let claim = Claim {
        identity: &c.id,
        source_base: None,
        synced_main: Some("main"),
        pull_request: Some(555),
    };
    let Verdict::Merged(merged) = merge::verify(&delivery, &c.target, &claim, &repo)
        .await
        .unwrap()
    else {
        panic!("recovery PR should verify");
    };
    let receipt = c.record(Uuid::new_v4(), &merged).await.unwrap();
    assert_eq!(receipt["merged"]["fit"], "alternate_branch");
    assert_eq!(receipt["merged"]["pull_request"], 555);
    let replay = merge::replay(&mut c.pool.acquire().await.unwrap(), c.ids(), &c.target)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replay.pull_request, 555);
    assert_eq!(replay.result_head, c.id.head);
    assert_eq!(replay.merge_sha, merge_sha);
}

/// The exact merge needs no central Git read.
struct NoLineage;
#[async_trait::async_trait]
impl Lineage for NoLineage {
    async fn contains(
        &self,
        _: &str,
        _: &str,
    ) -> std::result::Result<bool, aq_delivery::DeliveryError> {
        panic!("an exact merge needs no central Git read")
    }
    async fn patch(&self, _: &str, _: &str) -> std::result::Result<Patch, PatchError> {
        panic!("an exact merge needs no central Git read")
    }
}

#[tokio::test]
async fn an_external_merge_of_the_exact_result_is_recorded_once_and_completes_its_task() {
    let c = Box::pin(Case::new()).await;
    // Before: the result waits; nothing completed the task or released it.
    assert!(c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 0);
    let Verdict::Merged(merged) = c.verify(&c.id.head.clone(), &NoLineage).await else {
        panic!("the exact retained head merged into protected main")
    };
    assert_eq!((merged.fit, merged.pull_request), (Fit::Exact, 32));

    // Without a receipt, the dependent must prove the pushed head's ancestry
    // against its selected base before admission.
    let dependent = Uuid::new_v4();
    let offer = || {
        aq_delivery::main_sync::OfferAncestry::of_completed(
            &c.pool,
            c.target.git.clone(),
            dependent,
            vec![c.id.task_id],
        )
    };
    assert!(matches!(
        offer().await.unwrap().pending_delivery(),
        Some(aq_role_settings::refusals::DeliveryAncestryWait::PrerequisiteNotDelivered {
            prerequisite
        }) if prerequisite == c.id.task_id
    ));

    let first = Uuid::new_v4();
    let receipt = c.record(first, &merged).await.unwrap();
    // The recorded merge is the delivery the dependent waited for; its base
    // is then checked for the merge commit like any delivered prerequisite.
    assert!(offer().await.unwrap().pending_delivery().is_none());
    assert_eq!(receipt["operation_id"], json!(first));
    assert_eq!(receipt["identity"], json!(c.id));
    assert_eq!(receipt["merged"]["merge_sha"], json!("42c80caf".repeat(5)));
    assert_eq!(c.evidence().await, 1);
    let (head, number, state): (String, i64, String) = sqlx::query_as(
        "SELECT m.expected_head_sha,p.number,p.state FROM delivery_merge_evidence m
         JOIN delivery_pull_requests p ON p.task_id=m.task_id WHERE m.operation_id=$1",
    )
    .bind(first)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(
        (head, number, state.as_str()),
        (c.id.head.clone(), 32, "merged")
    );

    // A supervisor replay after a restart, with the same or a fresh
    // operation ID, answers the first receipt and records nothing again.
    assert_eq!(c.record(first, &merged).await.unwrap(), receipt);
    assert_eq!(c.record(Uuid::new_v4(), &merged).await.unwrap(), receipt);
    assert_eq!(c.evidence().await, 1);
    // The receipt is immutable, and its operation ID is bound to its actor.
    let changed =
        sqlx::query("UPDATE delivery_external_merges SET actor_id=$2 WHERE operation_id=$1")
            .bind(first)
            .bind(Uuid::new_v4())
            .execute(&c.pool)
            .await;
    assert!(changed.is_err());
    let mut conn = c.pool.acquire().await.unwrap();
    let other = merge::recorded(&mut conn, &c.id, first, Uuid::new_v4()).await;
    assert!(matches!(
        other,
        Err(aq_delivery::DeliveryError::IdempotencyConflict)
    ));

    // The delivery playbook's commands replay the recorded merge at the
    // project's current target, and only there.
    let recorded = merge::replay(&mut conn, c.ids(), &c.target)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((recorded.operation_id, recorded.pull_request), (first, 32));
    let opened = merge::replay_completion("pull_request.open", &recorded).unwrap();
    assert_eq!(opened.output["number"], 32);
    let published = merge::replay_completion("branch.publish", &recorded).unwrap();
    assert_eq!(published.output["head"], json!(c.id.head));
    let mut moved = c.target.clone();
    moved.git.binding_generation += 1;
    assert!(
        merge::replay(&mut conn, c.ids(), &moved)
            .await
            .unwrap()
            .is_none()
    );
    drop(conn);

    // The playbook's work.complete settles once: Graph completes the task
    // (which readies its dependents) and the claim is released.
    assert_eq!(complete(&c.env).await, Settled::Completed);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    assert!(!c.env.holds_task().await);
    assert_eq!(complete(&c.env).await, Settled::Completed);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
}

/// An expired hold: the task's own pull request merged at a head that was
/// rewritten by hand. No central Git proof is asked for; the merge is the
/// delivery, and the playbook's work.complete completes the task.
#[tokio::test]
async fn a_task_branch_pull_request_merged_at_another_head_delivers_an_expired_hold() {
    let c = Box::pin(Case::new()).await;
    let rewritten = "d".repeat(40);
    let forge = Forge {
        merged: c.task_pull(&rewritten),
        alternate: None,
    };
    let delivery = Delivery::new(Arc::new(NoGit), Arc::new(forge));
    let Verdict::Merged(merged) = merge::task_branch_merge(&delivery, &c.target, &c.id)
        .await
        .unwrap()
    else {
        panic!("the task branch's merged pull request is the delivery")
    };
    assert_eq!((merged.fit, merged.pull_request), (Fit::TaskBranch, 32));
    assert_eq!(merged.pull_request_head, rewritten);
    c.record(Uuid::new_v4(), &merged).await.unwrap();
    assert_eq!(c.evidence().await, 1);
    assert_eq!(complete(&c.env).await, Settled::Completed);
    assert!(!c.env.holds_task().await);
}

/// aq-playbooks PR 22: the task branch was updated with main before it
/// merged. Only a change that survived the update is delivered; a reverted
/// or wrong change records nothing.
#[tokio::test]
async fn an_updated_branch_is_delivered_only_when_the_retained_change_survived() {
    let c = Box::pin(Case::new()).await;
    let head = c.id.head.clone();
    let main = "42c80caf".repeat(5);
    let branch = |later: &[(&str, &str)]| {
        let s = Scratch::new();
        s.commit("base", &[("lib.rs", "one\n"), ("doc.md", "x\n")]);
        s.commit(&head, &[("lib.rs", "two\n")]);
        s.commit(&"b".repeat(40), later);
        s.commit(&main, &[]);
        s
    };
    let updated = "b".repeat(40);
    // The change survived the update: delivered, at the merged head.
    let kept = branch(&[("other.rs", "from main\n")]);
    let Verdict::Merged(merged) = c.verify(&updated, &kept).await else {
        panic!("the retained change survived")
    };
    assert_eq!(
        (merged.fit, merged.pull_request_head.as_str()),
        (Fit::Updated, updated.as_str())
    );
    // A revert on the updated branch, or a different edit of the same file.
    for (later, reason) in [
        (("lib.rs", "one\n"), merge::REVERTED),
        (("lib.rs", "three\n"), merge::UNVERIFIABLE),
    ] {
        let scratch = branch(&[later]);
        match c.verify(&updated, &scratch).await {
            Verdict::Refused { reason: r, .. } => assert_eq!(r, reason),
            Verdict::Merged(m) => panic!("{m:?}"),
        }
    }
    // A merged head that does not contain the retained commit.
    let wrong = Scratch::new();
    wrong.commit("base", &[("lib.rs", "one\n")]);
    wrong.commit(&head, &[("lib.rs", "two\n")]);
    git(
        wrong.dir.path(),
        &["checkout", "-q", "-b", "other", "HEAD~1"],
    )
    .unwrap();
    wrong.commit(&updated, &[("lib.rs", "deux\n")]);
    wrong.commit(&main, &[]);
    match c.verify(&updated, &wrong).await {
        Verdict::Refused { reason, .. } => assert_eq!(reason, merge::WRONG_CHANGE),
        Verdict::Merged(m) => panic!("{m:?}"),
    }
    assert_eq!(c.evidence().await, 0, "a refusal records nothing");
    // An owner update can conflict with publication's lease before merging.
    // The verified merge still supplies delivery for ordinary settlement.
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','publish_conflict',$3)")
        .bind(c.id.report_id).bind(c.id.task_id).bind(NOW as i64)
        .execute(&c.pool).await.unwrap();
    c.record(Uuid::new_v4(), &merged).await.unwrap();
    assert_eq!(c.evidence().await, 1);
    assert_eq!(complete(&c.env).await, Settled::Completed);
    assert!(!c.env.holds_task().await);
}

/// A delayed first publication must never start a push after the protected
/// task branch has already merged. Retain both receipts for the supervisor.
#[tokio::test]
async fn external_merge_supersedes_an_unissued_first_publication() {
    let c = Box::pin(Case::new()).await;
    let retry = Uuid::new_v4();
    let queued = publication::authorize_redispatch(&c.pool, &c.id, retry, c.env.f.actor)
        .await
        .unwrap();
    assert_eq!(queued["state"], "queued");
    let Verdict::Merged(merged) = c.verify(&c.id.head, &NoLineage).await else {
        panic!("fixture PR did not merge")
    };
    let observed = Uuid::new_v4();
    let input = json!({
        "project": c.id.project_id, "task": c.id.task_id, "result_head": c.id.head,
        "result_ready": {"project_id": c.id.project_id, "task_id": c.id.task_id,
            "attempt_id": c.id.attempt_id, "result_id": c.id.report_id}
    });
    let late = aq_delivery::commands::FrozenCommand::new(Uuid::new_v4(), "branch.publish", &input);
    let mut tx = c.pool.begin().await.unwrap();
    merge::record(
        &mut tx,
        (&c.target, &c.id),
        (observed, c.env.f.actor),
        &merged,
        NOW as i64,
    )
    .await
    .unwrap();
    let reserve = publication::reserve(&c.pool, late, &c.target);
    tokio::pin!(reserve);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut reserve)
            .await
            .is_err(),
        "publication must wait for the concurrent merge observation"
    );
    tx.commit().await.unwrap();
    assert!(!reserve.await.unwrap());
    let status = publication::inspect(&c.pool, &c.id, None).await.unwrap();
    let request = &status["redispatches"][0];
    assert_eq!(request["operation_id"], json!(retry));
    assert_eq!(request["requested"], "queued");
    assert_eq!(request["state"], "superseded_by_external_merge");
    assert_eq!(request["merge_operation_id"], json!(observed));
    assert!(request["publication_operation_id"].is_null());

    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retained_publication_dispatches WHERE report_id=$1",
    )
    .bind(c.id.report_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(count, 0);
}

#[path = "external_merge/paused_merge.rs"]
mod paused_merge;
#[path = "external_merge/renumbered.rs"]
mod renumbered;
#[path = "external_merge/stuck_merge.rs"]
mod stuck_merge;

#[path = "external_merge/receipt_replay.rs"]
mod receipt_replay;
#[path = "external_merge/version_recovery.rs"]
mod version_recovery;
