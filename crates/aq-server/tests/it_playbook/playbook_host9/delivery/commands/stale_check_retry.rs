//! Task d5ee42e1: `task.retry` of a result held for failed required checks
//! that ran before main moved (task 2730928f, PR #1027: the LFS smoke test
//! failed on 23 Dec and was fixed on main since). The retry's check wait does
//! not answer the old failure again: it merges current main into the task
//! branch as a new commit (GitHub's branch update, the host's recorded branch
//! refresh) and waits for the required checks on that exact new head. Green
//! checks go on to the merge and the settlement; failed ones hold the result
//! naming the new head; a content conflict goes back to the agent with the
//! conflicting paths and main's head. The code path that decides this is
//! `aq_delivery::commands::Delivery::await_checks_step` (`poll_checks`, with
//! `Refresh::retried` frozen by `with_refresh` from `delivery_decisions.retried_at_ms`).
//!
//! Real here: the delivery database, the host's operation runner and a git
//! repository standing for the forge (`Forge`): comparisons, merge parents
//! and the branch update are real git. Synthetic: the forge's pull request
//! and check answers ([`super::Fake`]).
use super::*;
use aq_delivery::{CommitComparison, CommitOid};
use std::path::Path;

/// A forge repository: `forge.git` (bare) and a work clone that makes its commits.
pub(super) struct Forge {
    dir: tempfile::TempDir,
    /// The task branch, `refs/heads/aq/<task>`.
    branch: String,
    /// The commit both main and the task branch start from.
    base: String,
}
impl Forge {
    fn run(dir: &Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .output()
            .unwrap()
    }
    fn git(&self, args: &[&str]) -> String {
        let out = Self::run(&self.dir.path().join("work"), args);
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }
    fn new(task: Uuid) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let mut forge = Self {
            dir,
            branch: aq_delivery::commands::task_branch(task),
            base: String::new(),
        };
        forge.git(&["init", "--quiet", "--bare", "-b", "main", "../forge.git"]);
        forge.git(&["init", "--quiet", "-b", "main"]);
        forge.write("shared.txt", "one\ntwo\nthree\n");
        forge.write("README", "widgets\n");
        forge.git(&["add", "--all"]);
        forge.git(&["commit", "--quiet", "-m", "base"]);
        forge.git(&["push", "--quiet", "../forge.git", "HEAD:main"]);
        forge.base = forge.git(&["rev-parse", "HEAD"]);
        forge
    }
    fn write(&self, path: &str, text: &str) {
        std::fs::write(self.dir.path().join("work").join(path), text).unwrap();
    }
    /// Commits `path` = `text` on `from` and pushes it to `branch` (a fast-forward).
    fn commit(&self, from: &str, branch: &str, path: &str, text: &str) -> String {
        self.git(&["checkout", "--quiet", "--detach", from]);
        self.write(path, text);
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "-m", path]);
        self.git(&["push", "--quiet", "../forge.git", &format!("HEAD:{branch}")]);
        self.git(&["rev-parse", "HEAD"])
    }
    /// The retained result: the task branch's one commit on the base.
    fn result(&self, path: &str, text: &str) -> String {
        let branch = self.branch.clone();
        self.commit(&self.base.clone(), &branch, path, text)
    }
    /// Main moves on by one commit.
    fn main_moves(&self, path: &str, text: &str) -> String {
        let main = self.at("main");
        self.commit(&main, "refs/heads/main", path, text)
    }
    /// What the forge's `reference` points at.
    fn at(&self, reference: &str) -> String {
        let out = Self::run(
            &self.dir.path().join("forge.git"),
            &["rev-parse", reference],
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }
    fn head(&self) -> String {
        self.at(&self.branch)
    }
    fn is_ancestor(&self, ancestor: &str, of: &str) -> bool {
        let work = self.dir.path().join("work");
        Self::run(&work, &["merge-base", "--is-ancestor", ancestor, of])
            .status
            .success()
    }
    fn remote(&self) -> aq_delivery::migration_renumber::ForgeRemote {
        aq_delivery::migration_renumber::ForgeRemote {
            url: format!("file://{}", self.dir.path().join("forge.git").display()),
            header: None,
        }
    }
    /// GitHub's comparison of `base...head`.
    pub(super) fn compare(&self, base: &str, head: &str) -> CommitComparison {
        let count = |range: String| -> usize {
            self.git(&["rev-list", "--count", &range]).parse().unwrap()
        };
        CommitComparison {
            ahead_by: count(format!("{base}..{head}")),
            behind_by: count(format!("{head}..{base}")),
            merge_base_commit: CommitOid {
                sha: self.git(&["merge-base", base, head]),
            },
            commits: vec![],
        }
    }
    pub(super) fn parents(&self, sha: &str) -> Vec<String> {
        let line = self.git(&["rev-list", "--parents", "-n", "1", sha]);
        line.split_whitespace().skip(1).map(str::to_owned).collect()
    }
    /// GitHub's `update-branch` with `expected_head_sha`: main merged into the
    /// branch as a new commit and pushed without force, or the refusal.
    pub(super) fn update_branch(&self, expected: &str) -> std::result::Result<String, String> {
        if self.head() != expected {
            return Err("expected_head_sha does not match the head".into());
        }
        let main = self.at("main");
        self.git(&["checkout", "--quiet", "--detach", expected]);
        let merge = Self::run(
            &self.dir.path().join("work"),
            &["merge", "--quiet", "--no-ff", "--no-edit", &main],
        );
        if !merge.status.success() {
            self.git(&["merge", "--abort"]);
            return Err("merge conflict between base and head".into());
        }
        let branch = self.branch.clone();
        self.git(&["push", "--quiet", "../forge.git", &format!("HEAD:{branch}")]);
        Ok(self.git(&["rev-parse", "HEAD"]))
    }
}

/// The successful result of the fixture's task, retained at `retained` on
/// PR 7 and held for `checks_failed`, its check wait recorded failed on
/// `lint`. `retried`: `task.retry` reran it, as `rerun_held_delivery` leaves
/// a rerun (digest cleared, retry recorded). The forge shows the PR at
/// `retained` on main's current head with `lint` failed.
async fn held(
    h: &D,
    fake: &Fake,
    forge: &Arc<Forge>,
    retained: &str,
    retried: bool,
) -> (Uuid, Uuid) {
    let (attempt, task, result, _) = seed_recoverable_hold(h, "checks_failed").await;
    seed_held_pull_request(h, (attempt, task, result)).await;
    let pool = h.pool().await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE delivery_pushed_results SET head=$2 WHERE report_id=$1")
        .bind(result)
        .bind(retained)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE playbook_host_operations SET request=jsonb_set(request,'{result_head}',to_jsonb($1::text)),output=CASE WHEN command_name='branch.publish' THEN jsonb_build_object('head',$1::text) ELSE '{\"names\":[\"lint\"]}'::jsonb END,status=CASE WHEN command_name='branch.publish' THEN 'published' ELSE 'failed' END WHERE subject_id=$2")
        .bind(retained)
        .bind(task.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE delivery_pull_requests SET checks_head=$2,checks_failed='[\"lint\"]' WHERE task_id=$1")
        .bind(task)
        .bind(retained)
        .execute(&mut *tx)
        .await
        .unwrap();
    // Delivery announced the result before it held it.
    let decided: Value = sqlx::query_scalar(
        "DELETE FROM delivery_decisions WHERE result_id=$1 RETURNING to_jsonb(delivery_decisions)",
    )
    .bind(result)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let pending = Pending {
        task_id: task,
        workspace_id: h.scope.workspace_id,
        project_id: h.scope.project_id,
        attempt_id: attempt,
        result_id: result,
    };
    h.port.pending.lock().unwrap().push(pending);
    h.port.latest.lock().unwrap().insert(
        task,
        Latest {
            workspace_id: pending.workspace_id,
            project_id: pending.project_id,
            attempt_id: attempt,
            result_id: result,
            outcome: "success".into(),
            changed: true,
            head: retained.to_owned(),
            base: forge.base.clone(),
            conclusion: String::new(),
        },
    );
    h.port.known.lock().unwrap().insert((task, result));
    h.activated().await;
    h.asked().await;
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms,facts_digest,retried_at_ms)
         VALUES($1,$2,'held','checks_failed',($3->>'decided_at_ms')::bigint,$4,$5)",
    )
    .bind(result)
    .bind(task)
    .bind(&decided)
    .bind(retried.then_some(""))
    .bind(retried.then(|| h.clock()))
    .execute(&pool)
    .await
    .unwrap();
    *fake.pr_head.lock().unwrap() = retained.to_owned();
    *fake.pr_base.lock().unwrap() = forge.at("main");
    *fake.checks.lock().unwrap() = (ChecksState::Failed, vec!["lint".into()]);
    *fake.mergeability.lock().unwrap() = Mergeability::Clean;
    *fake.real.lock().unwrap() = Some(forge.clone());
    *fake.remote.lock().unwrap() = Some(forge.remote());
    (task, result)
}

/// The playbook's check wait for `task`, as a rerun asks for it.
async fn wait(h: &D, task: Uuid) -> String {
    h.accepted(
        "pull_request.await_checks",
        json!({"task": task, "required": ["lint"], "deadline_ms": 1_800_000}),
    )
    .await
}

/// The latest completion of `operation`, if any.
async fn completion(h: &D, operation: &str) -> Option<Value> {
    (h.completions().await.into_iter())
        .rfind(|(id, _)| id == operation)
        .map(|(_, payload)| payload)
}

/// One driver look, a GitHub poll interval after the last.
async fn look(h: &D) {
    h.later(DeliveryLimits::default().github_poll_interval_ms as i64);
    h.pass().await;
}

fn updates(fake: &Fake) -> Vec<String> {
    let log = fake.log.lock().unwrap();
    log.iter()
        .filter(|l| l.starts_with("update-branch"))
        .cloned()
        .collect()
}

async fn refresh(h: &D, task: Uuid) -> (String, Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT from_head,base_head,merged_head FROM delivery_branch_refreshes WHERE task_id=$1",
    )
    .bind(task)
    .fetch_one(&h.pool().await)
    .await
    .unwrap()
}

async fn checked(h: &D, task: Uuid) -> (String, Option<String>, Value) {
    sqlx::query_as("SELECT checks_state,checks_head,checks_failed FROM delivery_pull_requests WHERE task_id=$1")
        .bind(task)
        .fetch_one(&h.pool().await)
        .await
        .unwrap()
}

/// Brings the retried result's branch up to main: the wait asks GitHub for a
/// branch update instead of answering the old failure, and pins the merge
/// commit once its parents are [retained, main]. Returns it.
async fn refreshed(
    h: &D,
    fake: &Fake,
    forge: &Forge,
    (task, retained): (Uuid, &str),
    wait: &str,
) -> String {
    let main = forge.at("main");
    h.pass().await;
    assert_eq!(
        completion(h, wait).await,
        None,
        "the old failure is not answered"
    );
    assert_eq!(updates(fake), [format!("update-branch 7 {retained}")]);
    let merged = forge.head();
    assert_ne!(merged, retained);
    // A new head that contains both the retained commit and current main, made
    // by a merge commit: the retained commit is not rewritten and nothing forced.
    assert!(forge.is_ancestor(retained, &merged), "retained commit kept");
    assert!(forge.is_ancestor(&main, &merged), "current main merged in");
    assert_eq!(forge.parents(&merged), [retained.to_owned(), main.clone()]);
    assert_eq!(
        refresh(h, task).await,
        (retained.to_owned(), Some(main.clone()), None)
    );
    // The next look verifies the merge commit's parents and pins the wait to it:
    // the required checks are read for that exact head.
    let reads = *fake.check_reads.lock().unwrap();
    look(h).await;
    assert_eq!(
        completion(h, wait).await,
        None,
        "checks pending on the new head"
    );
    assert_eq!(
        refresh(h, task).await,
        (retained.to_owned(), Some(main), Some(merged.clone()))
    );
    assert!(*fake.check_reads.lock().unwrap() > reads);
    assert_eq!(
        checked(h, task).await,
        ("pending".into(), Some(merged.clone()), json!([]))
    );
    merged
}

/// Criteria 1-3: green checks on the new head go on to the merge, pinned to
/// that head, and the settlement.
#[tokio::test]
async fn a_retry_merges_main_under_stale_failed_checks_and_delivers_the_new_head() {
    let (h, fake) = harness().await;
    let forge = Arc::new(Forge::new(h.f.selection.lineage.task_id));
    let retained = forge.result("feature.txt", "the task's change\n");
    // The failure's cause is fixed on main after the checks ran.
    forge.main_moves("lfs-smoke.txt", "fixed\n");
    let (task, result) = held(&h, &fake, &forge, &retained, true).await;
    let wait = wait(&h, task).await;
    let merged = refreshed(&h, &fake, &forge, (task, &retained), &wait).await;

    *fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    look(&h).await;
    assert_eq!(
        completion(&h, &wait).await,
        Some(json!({"outcome": "passed", "output": {}}))
    );
    let merge = h
        .accepted(
            "pull_request.merge",
            json!({"task": task, "method": "merge", "expected_head_sha": retained}),
        )
        .await;
    h.pass().await;
    assert_eq!(
        completion(&h, &merge).await,
        Some(json!({"outcome": "merged", "output": {}}))
    );
    assert!(
        fake.log
            .lock()
            .unwrap()
            .contains(&format!("merge merge {merged}")),
        "{:?}",
        fake.log.lock().unwrap()
    );
    let completed = h
        .run(
            "complete-retried",
            "work.complete",
            json!({"task": task, "result_id": result}),
        )
        .await;
    assert_eq!(completed.outcome, "completed", "{}", completed.output);
    let decision: String =
        sqlx::query_scalar("SELECT decision FROM delivery_decisions WHERE result_id=$1")
            .bind(result)
            .fetch_one(&h.pool().await)
            .await
            .unwrap();
    assert_eq!(decision, "completed");
    assert_eq!(updates(&fake).len(), 1, "one branch update");
}

/// Criteria 2-3: failed checks on the new head answer `failed`, and the hold
/// names that head and the failed check.
#[tokio::test]
async fn failed_checks_on_the_merged_head_hold_it_naming_the_head_and_the_check() {
    let (h, fake) = harness().await;
    let forge = Arc::new(Forge::new(h.f.selection.lineage.task_id));
    let retained = forge.result("feature.txt", "the task's change\n");
    forge.main_moves("lfs-smoke.txt", "fixed\n");
    let (task, result) = held(&h, &fake, &forge, &retained, true).await;
    let wait = wait(&h, task).await;
    let merged = refreshed(&h, &fake, &forge, (task, &retained), &wait).await;

    *fake.checks.lock().unwrap() = (ChecksState::Failed, vec!["unit".into()]);
    look(&h).await;
    assert_eq!(
        completion(&h, &wait).await,
        Some(json!({"outcome": "failed", "output": {"names": ["unit"]}}))
    );
    assert_eq!(
        checked(&h, task).await,
        ("failed".into(), Some(merged.clone()), json!(["unit"]))
    );
    assert_eq!(
        updates(&fake).len(),
        1,
        "a current failure asks for no other update"
    );
    let mut db = h.pool().await.acquire().await.unwrap();
    let evidence = aq_playbook_domain::delivery_store::held_pr_evidence(&mut db, result)
        .await
        .unwrap()
        .unwrap();
    for named in [merged.as_str(), "unit", "failed"] {
        assert!(evidence.contains(named), "{named} not in {evidence}");
    }
}

/// Criterion 4: main does not merge into the retained commit. Nothing is
/// resolved: the wait answers `conflict` with the conflicting paths and
/// main's head, the playbook's conflict path returns the task to its agent,
/// and the retained result and branch stay as they were.
#[tokio::test]
async fn a_conflict_with_main_returns_the_task_with_its_paths_and_keeps_the_result() {
    let (h, fake) = harness().await;
    let forge = Arc::new(Forge::new(h.f.selection.lineage.task_id));
    let retained = forge.result("shared.txt", "one\nthe task's two\nthree\n");
    let main = forge.main_moves("shared.txt", "one\nmain's two\nthree\n");
    let (task, result) = held(&h, &fake, &forge, &retained, true).await;
    // The rerun's wait comes after the hold's own failed one.
    h.later(1_000);
    let wait = wait(&h, task).await;
    h.pass().await;
    assert_eq!(
        completion(&h, &wait).await,
        Some(json!({"outcome": "conflict", "output": {}}))
    );
    assert_eq!(updates(&fake), [format!("update-branch 7 {retained}")]);
    assert_eq!(forge.head(), retained, "nothing was merged or pushed");
    let note: String = sqlx::query_scalar(
        "SELECT request->>'answer_note' FROM playbook_host_operations WHERE operation_id=$1::uuid",
    )
    .bind(&wait)
    .fetch_one(&h.pool().await)
    .await
    .unwrap();
    assert!(note.starts_with("stale_checks_conflict: "), "{note}");
    for named in [
        "Conflicting paths: shared.txt.",
        main.as_str(),
        retained.as_str(),
        "lint",
    ] {
        assert!(note.contains(named), "{named} not in {note}");
    }

    *h.settle.answer.lock().unwrap() = Settled::Returned;
    let returned = h
        .run(
            "stale-conflict",
            "work.return",
            json!({"task": task, "result_id": result, "reason": "merge_conflict", "update_from_main": true}),
        )
        .await;
    assert_eq!(returned.outcome, "returned", "{}", returned.output);
    let pool = h.pool().await;
    let (decision, update_from_main, head): (String, bool, String) = sqlx::query_as(
        "SELECT d.decision,d.update_from_main,p.head FROM delivery_decisions d
         JOIN delivery_pushed_results p ON p.report_id=d.result_id WHERE d.result_id=$1",
    )
    .bind(result)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((decision.as_str(), update_from_main), ("returned", true));
    assert_eq!(head, retained, "the retained result keeps its commit");
    assert_eq!(forge.head(), retained);
    let mut db = pool.acquire().await.unwrap();
    let comment =
        aq_playbook_domain::delivery_store::stale_checks_conflict_comment(&mut db, result)
            .await
            .unwrap()
            .unwrap();
    for named in [
        "shared.txt",
        main.as_str(),
        retained.as_str(),
        result.to_string().as_str(),
    ] {
        assert!(comment.contains(named), "{named} not in {comment}");
    }
    let evidence = aq_playbook_domain::delivery_store::held_pr_evidence(&mut db, result)
        .await
        .unwrap()
        .unwrap();
    assert!(
        evidence.contains("Conflicting paths: shared.txt."),
        "{evidence}"
    );
}

/// Criterion 5: checks that ran on a head containing main's current head are
/// current, so a retry answers them as before; and without a retry a failure
/// on a head behind main is answered as before too. No branch update either way.
#[tokio::test]
async fn current_checks_or_no_retry_answer_the_recorded_failure_as_before() {
    for (main_moved, retried) in [(false, true), (true, false)] {
        let (h, fake) = harness().await;
        let forge = Arc::new(Forge::new(h.f.selection.lineage.task_id));
        let retained = forge.result("feature.txt", "the task's change\n");
        if main_moved {
            forge.main_moves("lfs-smoke.txt", "fixed\n");
        }
        let (task, _) = held(&h, &fake, &forge, &retained, retried).await;
        let wait = wait(&h, task).await;
        h.pass().await;
        assert_eq!(
            completion(&h, &wait).await,
            Some(json!({"outcome": "failed", "output": {"names": ["lint"]}})),
            "main moved {main_moved}, retried {retried}"
        );
        assert!(
            updates(&fake).is_empty(),
            "main moved {main_moved}, retried {retried}"
        );
        assert_eq!(forge.head(), retained);
        let refreshes: i64 =
            sqlx::query_scalar("SELECT count(*) FROM delivery_branch_refreshes WHERE task_id=$1")
                .bind(task)
                .fetch_one(&h.pool().await)
                .await
                .unwrap();
        assert_eq!(refreshes, 0);
    }
}
