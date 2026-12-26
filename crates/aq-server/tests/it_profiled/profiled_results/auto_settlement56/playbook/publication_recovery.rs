use super::*;
use aq_delivery::commands::{GitFailure, GitPort, RefDeletion, RefPublication, RetainedRef};
use aq_delivery::{
    BranchDeletion, Checks, GitHubAdapter, GitHubRepository, MergeMethod, MergeOutcome,
    PullRequest, QueueWait,
    github::{GitHubApiError, GitHubResult},
};
use aq_delivery::{
    commands::{Delivery, DeliveryTarget, FrozenCommand, GitTarget},
    retained_publication as publication,
};
use publication::Identity;
use std::collections::HashMap;

/// One push: its operation, lease and exact source commit.
type Push = (Uuid, Option<String>, Option<String>);
struct Journal {
    head: Mutex<Option<String>>,
    reads: AtomicUsize,
    refused: AtomicBool,
    unavailable: AtomicBool,
    /// The dispatch's journal is settled without landing (`failed`).
    terminal: AtomicBool,
    /// The dispatch's journal is settled and attests the push (`applied`).
    landed: AtomicBool,
    /// Whether `publish_ref` may be called at all; otherwise it panics.
    push_allowed: AtomicBool,
    /// Every push: its operation, lease and exact source commit.
    pushes: Mutex<Vec<Push>>,
    /// aq-git's own journal of one operation: `intent` or
    /// `lfs_range_validated` (pending, never dispatched), `dispatched`, `applied` or `absent` (no journal).
    journals: Mutex<HashMap<Uuid, &'static str>>,
    /// An operation without an entry in `journals` has no aq-git journal.
    absent_by_default: AtomicBool,
    /// Codes of the next Git LFS uploads that fail before the push. The
    /// operation stays at `lfs_range_validated`, and its journal does not name the code.
    upload_failures: Mutex<Vec<&'static str>>,
    /// One field of an `intent` journal that names something else.
    forged: Mutex<Option<(&'static str, Value)>>,
    checkpoint: Mutex<Option<(Uuid, Uuid)>>,
    publish_barriers: Mutex<Option<(Arc<tokio::sync::Barrier>, Arc<tokio::sync::Barrier>)>>,
}
impl Journal {
    fn set(&self, operation: Uuid, journal: &'static str) {
        self.journals.lock().unwrap().insert(operation, journal);
    }
    /// The journal aq-git answers for `operation`, echoing the exact request it binds.
    fn bound(
        &self,
        operation: Uuid,
        repo: &GitTarget,
        (reference, old, source): (&str, Option<&str>, &str),
    ) -> Option<std::result::Result<Value, GitFailure>> {
        let state = self.journals.lock().unwrap().get(&operation).copied();
        let state = match state {
            Some(state) => state,
            None if self.absent_by_default.load(Ordering::SeqCst) => "absent",
            None => return None,
        };
        let mut journal = json!({"operation_id":operation,"repository_id":repo.repository_id,
            "binding_generation":repo.binding_generation,"source_ref":reference,"target":reference,
            "expected_source":source,"expected_old":old});
        let fields = match state {
            "absent" => {
                return Some(Err(GitFailure {
                    code: "operation_not_found".into(),
                    message: "unknown operation".into(),
                    transient: false,
                    details: Value::Null,
                }));
            }
            "intent" => {
                json!({"generation":1,"status":"pending","phase":"intent","published":false})
            }
            "lfs_range_validated" => {
                json!({"generation":2,"status":"pending","phase":"lfs_range_validated","published":false})
            }
            "dispatched" => {
                json!({"generation":7,"status":"pending","phase":"dispatched","published":false})
            }
            "applied" => json!({"generation":3,"status":"complete","phase":"complete",
                "outcome":"applied","published":true,"receipt":{"outcome":"applied","target":reference}}),
            other => panic!("unknown journal {other}"),
        };
        for (key, value) in fields.as_object().unwrap() {
            journal[key] = value.clone();
        }
        if state == "intent"
            && let Some((field, value)) = self.forged.lock().unwrap().clone()
        {
            journal[field] = value;
        }
        Some(Ok(journal))
    }
}
#[async_trait::async_trait]
impl GitPort for Journal {
    async fn prepare_checkpoint(
        &self,
        candidate: Uuid,
        _: &GitTarget,
        head: &str,
        handle: Uuid,
    ) -> std::result::Result<(), GitFailure> {
        assert_eq!(*self.checkpoint.lock().unwrap(), Some((candidate, handle)));
        assert_eq!(self.head.lock().unwrap().as_deref(), Some(head));
        Err(GitFailure {
            code: "object_unavailable".into(),
            message: "commit is unavailable locally".into(),
            transient: false,
            details: Value::Null,
        })
    }

    async fn inspect_publication(
        &self,
        original: Uuid,
        repo: &GitTarget,
        reference: &str,
        old: Option<&str>,
        source: &str,
    ) -> std::result::Result<Value, GitFailure> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(GitFailure {
                code: "transport".into(),
                message: "aq-git did not answer".into(),
                transient: true,
                details: Value::Null,
            });
        }
        if let Some(journal) = self.bound(original, repo, (reference, old, source)) {
            return journal;
        }
        if self.refused.load(Ordering::SeqCst) {
            return Ok(
                json!({"operation_id":original,"generation":7,"status":"complete","phase":"complete","outcome":"rejected","reason":"remote_rejected","rejection_class":"hook_declined","published":false}),
            );
        }
        if self.landed.load(Ordering::SeqCst) {
            return Ok(
                json!({"operation_id":original,"generation":7,"status":"complete","phase":"complete","outcome":"applied","published":true}),
            );
        }
        if self.terminal.load(Ordering::SeqCst) {
            return Ok(
                json!({"operation_id":original,"generation":7,"status":"failed","phase":"terminal","outcome":"indeterminate","error_code":"remote_unreachable","published":false}),
            );
        }
        Ok(
            json!({"operation_id":original,"generation":7,"status":"pending","phase":"indeterminate","published":false}),
        )
    }
    async fn reconcile_publication(
        &self,
        _: Uuid,
        _: &GitTarget,
        _: Uuid,
        generation: u64,
        source: &str,
    ) -> std::result::Result<Value, GitFailure> {
        assert_eq!(generation, 7, "generation is frozen from original journal");
        self.reads.fetch_add(1, Ordering::SeqCst);
        let head = self.head.lock().unwrap();
        Ok(if head.as_deref() == Some(source) {
            json!({"state":"published","head":source,"caused_by_this_operation":false})
        } else {
            json!({"state":"held","reason":"operation_indeterminate"})
        })
    }
    async fn retain_ref(
        &self,
        _: Uuid,
        _: &GitTarget,
        _: &str,
    ) -> std::result::Result<RetainedRef, GitFailure> {
        panic!("recovery must not retain a substitute")
    }
    async fn publish_ref(
        &self,
        operation: Uuid,
        _: &GitTarget,
        _: &str,
        expected_old: Option<&str>,
        expected_source: Option<&str>,
    ) -> std::result::Result<RefPublication, GitFailure> {
        let journal = self.journals.lock().unwrap().get(&operation).copied();
        assert_ne!(
            journal,
            Some("dispatched"),
            "a dispatched operation is never sent again"
        );
        if let Some(code) = self.upload_failures.lock().unwrap().pop() {
            self.set(operation, "lfs_range_validated");
            return Err(GitFailure {
                code: code.into(),
                message: "private upstream response".into(),
                transient: true,
                details: Value::Null,
            });
        }
        if matches!(journal, Some("intent" | "lfs_range_validated")) {
            // aq-git goes on with the original request it journaled: the same
            // operation UUID, source and lease, never forced.
            self.set(operation, "applied");
        } else {
            assert!(
                self.push_allowed.load(Ordering::SeqCst),
                "recovery must never publish or force"
            );
        }
        let barriers = self.publish_barriers.lock().unwrap().clone();
        if let Some((entered, resume)) = barriers {
            entered.wait().await;
            resume.wait().await;
        }
        self.pushes.lock().unwrap().push((
            operation,
            expected_old.map(str::to_owned),
            expected_source.map(str::to_owned),
        ));
        Ok(RefPublication::Published {
            head: expected_source.unwrap().to_owned(),
        })
    }
    async fn delete_ref(
        &self,
        _: Uuid,
        _: &GitTarget,
        _: &str,
        _: Option<&str>,
    ) -> std::result::Result<RefDeletion, GitFailure> {
        panic!("recovery must not delete")
    }
    async fn delete_central_ref(
        &self,
        _: Uuid,
        _: &GitTarget,
        _: &str,
        _: Option<&str>,
    ) -> std::result::Result<RefDeletion, GitFailure> {
        panic!("recovery must not release source")
    }
}
/// The forge's task branch as the host reads it: `None` cannot be read,
/// `Some(None)` is absent and `Some(Some(head))` is at `head`.
#[derive(Default)]
struct Forge {
    fresh_old: Mutex<Option<PullRequest>>,
    fresh_main: Mutex<Option<String>>,
    fresh_existing: Mutex<Option<PullRequest>>,
    branch: Mutex<Option<Option<String>>>,
    /// The ancestor and descendant of a branch advanced outside publication.
    ancestry: Mutex<Option<(String, String)>>,
    /// The head branch of each pull request the forge created.
    opened: Mutex<Vec<String>>,
    green_queue: AtomicBool,
    merge_observation: Mutex<Option<aq_delivery::TaskPullRequest>>,
    merge_reads: AtomicUsize,
    enqueues: Mutex<Vec<String>>,
    /// Pull requests withdrawn from the merge queue (task 5b1f3e0e).
    dequeues: Mutex<Vec<u64>>,
    /// The head of the live merge queue entry (task daa6cfd5).
    queued: Mutex<Option<String>>,
    /// When the last withdrawal took the entry out, on the test clock.
    removed_at_ms: Mutex<Option<i64>>,
    /// The test clock, when the case set one.
    clock: Mutex<Option<Arc<std::sync::atomic::AtomicI64>>>,
}
impl Forge {
    fn pull_request(number: u64, head: &str) -> PullRequest {
        PullRequest {
            number,
            url: format!("https://example.invalid/pull/{number}"),
            head_sha: head.into(),
            base_branch: "main".into(),
            base_sha: "c".repeat(40),
            state: aq_delivery::PullRequestState::Open,
            mergeability: aq_delivery::Mergeability::Unknown,
        }
    }
    fn now(&self) -> i64 {
        self.clock
            .lock()
            .unwrap()
            .as_ref()
            .map_or(NOW as i64, |clock| clock.load(Ordering::SeqCst))
    }
}
fn unread<T>() -> GitHubResult<T> {
    Err(GitHubApiError::Unconfigured)
}
#[async_trait::async_trait]
impl GitHubAdapter for Forge {
    async fn delivery_pull_request(
        &self,
        _: &GitHubRepository,
        _: u64,
    ) -> GitHubResult<Option<aq_delivery::TaskPullRequest>> {
        self.merge_reads.fetch_add(1, Ordering::SeqCst);
        Ok(self.merge_observation.lock().unwrap().clone())
    }

    async fn branch_open_pull_request(
        &self,
        _: &GitHubRepository,
        _: &str,
    ) -> GitHubResult<Option<PullRequest>> {
        Ok(self.fresh_existing.lock().unwrap().clone())
    }
    async fn open_fresh_or_find(
        &self,
        _: Uuid,
        _: &GitHubRepository,
        (head, _): (&str, &str),
        _: (&str, &str),
    ) -> GitHubResult<PullRequest> {
        let mut existing = self.fresh_existing.lock().unwrap();
        if let Some(pr) = existing.as_ref() {
            return Ok(pr.clone());
        }
        let sha = self.branch.lock().unwrap().clone().flatten().unwrap();
        self.opened.lock().unwrap().push(head.into());
        let pr = Self::pull_request(422, &sha);
        *existing = Some(pr.clone());
        Ok(pr)
    }
    async fn branch_has_draft(&self, _: &GitHubRepository, _: &str) -> GitHubResult<bool> {
        Ok(false)
    }

    /// Finds the open pull request of `head`, or creates it once the branch is published.
    async fn open_or_find(
        &self,
        _: &GitHubRepository,
        head: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> GitHubResult<PullRequest> {
        let Some(Some(sha)) = self.branch.lock().unwrap().clone() else {
            return unread();
        };
        let mut opened = self.opened.lock().unwrap();
        let number = match opened.iter().position(|branch| branch == head) {
            Some(index) => index + 1,
            None => {
                opened.push(head.into());
                opened.len()
            }
        };
        Ok(Self::pull_request(number as u64, &sha))
    }
    async fn pull_request(&self, _: &GitHubRepository, number: u64) -> GitHubResult<PullRequest> {
        if let Some(pr) = self
            .fresh_old
            .lock()
            .unwrap()
            .as_ref()
            .filter(|pr| pr.number == number)
        {
            return Ok(pr.clone());
        }
        if let Some(pr) = self
            .fresh_existing
            .lock()
            .unwrap()
            .as_ref()
            .filter(|pr| pr.number == number)
        {
            return Ok(pr.clone());
        }
        let Some(Some(sha)) = self.branch.lock().unwrap().clone() else {
            return unread();
        };
        if number == 0 || number as usize > self.opened.lock().unwrap().len() {
            return unread();
        }
        Ok(Self::pull_request(number, &sha))
    }
    async fn checks(
        &self,
        repo: &GitHubRepository,
        number: u64,
        _: Option<&[String]>,
    ) -> GitHubResult<Checks> {
        if !self.green_queue.load(Ordering::SeqCst) {
            return unread();
        }
        let mut pull = self.pull_request(repo, number).await?;
        pull.mergeability = aq_delivery::Mergeability::Clean;
        Ok(Checks {
            state: aq_delivery::ChecksState::Passed,
            failed: vec![],
            required: vec!["checks".into()],
            pull_request: pull,
            merge_queue: true,
            required_progress: None,
        })
    }
    async fn merge(
        &self,
        repo: &GitHubRepository,
        number: u64,
        _: MergeMethod,
        head: &str,
        _: &str,
        queue: QueueWait<'_>,
    ) -> GitHubResult<MergeOutcome> {
        let checks = self.checks(repo, number, None).await?;
        assert_eq!(checks.pull_request.head_sha, head);
        let mut queued = self.queued.lock().unwrap();
        if queued.as_deref() == Some(head) {
            return Ok(MergeOutcome::Queued);
        }
        // As GitHub's timeline does: a removal at or after the operation's
        // bound is the last queue event the operation sees.
        if let Some(removed_at_ms) = *self.removed_at_ms.lock().unwrap() {
            let bound = queue
                .enqueued_at_ms
                .map_or(queue.since_ms, |at| at.saturating_sub(1000));
            if removed_at_ms >= bound {
                return Ok(MergeOutcome::QueueRemovedManually {
                    removal: aq_delivery::QueueRemoval {
                        actor: Some("aq-app".into()),
                        actor_id: None,
                        removed_at_ms,
                        provenance: aq_delivery::RemovalProvenance::Unknown,
                    },
                });
            }
        }
        self.enqueues.lock().unwrap().push(head.into());
        *queued = Some(head.into());
        Ok(MergeOutcome::Enqueued {
            enqueued_at_ms: self.now(),
        })
    }
    async fn dequeue(&self, _: &GitHubRepository, number: u64) -> GitHubResult<bool> {
        self.dequeues.lock().unwrap().push(number);
        *self.queued.lock().unwrap() = None;
        *self.removed_at_ms.lock().unwrap() = Some(self.now());
        Ok(true)
    }
    async fn close(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        unread()
    }
    async fn branch_head(
        &self,
        _: &GitHubRepository,
        branch: &str,
    ) -> GitHubResult<Option<String>> {
        if branch == "main"
            && let Some(main) = self.fresh_main.lock().unwrap().clone()
        {
            return Ok(Some(main));
        }
        self.branch.lock().unwrap().clone().map_or_else(unread, Ok)
    }
    async fn compare_commits(
        &self,
        _: &GitHubRepository,
        base: &str,
        head: &str,
        _: bool,
    ) -> GitHubResult<aq_delivery::CommitComparison> {
        match self.ancestry.lock().unwrap().as_ref() {
            Some((ancestor, descendant)) if ancestor == base && descendant == head => {
                Ok(aq_delivery::CommitComparison {
                    ahead_by: 1,
                    behind_by: 0,
                    merge_base_commit: aq_delivery::CommitOid { sha: base.into() },
                    commits: vec![],
                })
            }
            _ if self.fresh_main.lock().unwrap().is_some() => Ok(aq_delivery::CommitComparison {
                ahead_by: 1,
                behind_by: 1,
                merge_base_commit: aq_delivery::CommitOid {
                    sha: "b".repeat(40),
                },
                commits: vec![],
            }),
            _ => unread(),
        }
    }
    async fn delete_branch(&self, _: &GitHubRepository, _: &str) -> GitHubResult<BranchDeletion> {
        unread()
    }
}
/// The host retains only a completion its catalog contract accepts; any other
/// stays running forever.
fn retainable(step: &aq_delivery::commands::Completion) {
    let registry = aq_server::playbooks::review_domain::CatalogProfile::Host10.registry();
    let contract = registry.commands["branch.publish"]
        .asynchronous
        .clone()
        .unwrap();
    contract
        .completion
        .validate(&json!({"outcome": step.outcome, "output": step.output}))
        .unwrap();
}
struct Case {
    env: AutoEnv,
    pool: sqlx::PgPool,
    id: Identity,
    target: DeliveryTarget,
    delivery: Delivery,
    journal: Arc<Journal>,
    forge: Arc<Forge>,
    ns: Uuid,
}
impl Case {
    async fn new() -> Self {
        let env = Box::pin(auto_env("not_required", axum::http::StatusCode::OK)).await;
        Self::of(env).await
    }
    /// The publication recovery case of `env`'s result.
    async fn of(env: AutoEnv) -> Self {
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
            github: aq_delivery::GitHubRepository {
                owner: "example".into(),
                name: "retained".into(),
            },
            default_branch: "main".into(),
        };
        let journal = Arc::new(Journal {
            head: Mutex::new(Some(id.head.clone())),
            reads: AtomicUsize::new(0),
            refused: AtomicBool::new(false),
            unavailable: AtomicBool::new(false),
            terminal: AtomicBool::new(false),
            landed: AtomicBool::new(false),
            push_allowed: AtomicBool::new(false),
            pushes: Mutex::new(vec![]),
            journals: Mutex::new(HashMap::new()),
            absent_by_default: AtomicBool::new(false),
            upload_failures: Mutex::default(),
            forged: Mutex::new(None),
            checkpoint: Mutex::new(None),
            publish_barriers: Mutex::default(),
        });
        let forge = Arc::new(Forge::default());
        *forge.clock.lock().unwrap() = Some(env.f.time.clone());
        let delivery = Delivery::new(journal.clone(), forge.clone());
        let ns = Uuid::new_v4();
        sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest) VALUES($1,1,'recovery',$2,$3,$4,repeat('a',64),repeat('b',64))")
            .bind(ns).bind(env.f.selection.lineage.workspace_id).bind(project).bind(env.f.actor).execute(&pool).await.unwrap();
        Self {
            env,
            pool,
            id,
            target,
            delivery,
            journal,
            forge,
            ns,
        }
    }
    fn request(&self) -> Value {
        let id = &self.id;
        json!({"project":id.project_id,"task":id.task_id,"result_head":id.head,"publication_target":self.target,
            "expected_old":null,"answer_note":"remote_rejected",
            "result_ready":{"project_id":id.project_id,"task_id":id.task_id,"attempt_id":id.attempt_id,"result_id":id.report_id}})
    }
    async fn original(&self) -> Uuid {
        self.original_with(self.request(), json!({"reason":"unreachable"}))
            .await
    }
    async fn original_with(&self, request: Value, output: Value) -> Uuid {
        let op = Uuid::new_v4();
        sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms) VALUES($1,$2,1,$3,'branch.publish',$4,0,$5,'refused',$6,$7,$7)")
            .bind(op).bind(self.ns).bind(op.to_string()).bind(self.id.task_id.to_string()).bind(request).bind(output).bind(NOW as i64).execute(&self.pool).await.unwrap();
        op
    }
    async fn recover(
        &self,
        op: Uuid,
        original: Uuid,
    ) -> std::result::Result<Value, aq_delivery::DeliveryError> {
        publication::reconcile(
            &self.pool,
            &self.delivery,
            &self.target,
            &self.id,
            op,
            original,
            self.env.f.actor,
        )
        .await
    }
    async fn recover_step(&self, frozen: &Value) -> aq_delivery::commands::Completion {
        let op = Uuid::new_v4();
        publication::recover_step(
            &self.pool,
            &mut self.pool.acquire().await.unwrap(),
            &self.delivery,
            &self.target,
            FrozenCommand::new(op, "branch.publish", frozen),
            NOW as i64,
        )
        .await
        .unwrap()
    }
    /// A later delivery run's `branch.publish` for the same result, stepped in a
    /// transaction that holds the attempt lock as the host's step does.
    async fn duplicate(&self) -> aq_delivery::commands::Completion {
        self.duplicate_with_id().await.0
    }
    /// [`Self::duplicate`] and the operation ID of that later `branch.publish`.
    async fn duplicate_with_id(&self) -> (aq_delivery::commands::Completion, Uuid) {
        let request = self.request();
        let duplicate = self.original().await;
        (self.step(duplicate, &request).await, duplicate)
    }
    async fn step(&self, operation: Uuid, request: &Value) -> aq_delivery::commands::Completion {
        let mut tx = self.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL lock_timeout='10s'")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("SELECT 1 FROM execution_attempts WHERE attempt_id=$1 FOR UPDATE")
            .bind(self.id.attempt_id)
            .execute(&mut *tx)
            .await
            .unwrap();
        let step = aq_delivery::commands::run_step(
            &self.pool,
            &mut tx,
            aq_delivery::commands::DeliveryRuntime {
                service: Some(&self.delivery),
                target: Some(&self.target),
            },
            FrozenCommand::new(operation, "branch.publish", request),
            NOW as i64,
        )
        .await
        .unwrap()
        .unwrap();
        tx.commit().await.unwrap();
        step
    }
    /// Settings `delivery-limits.publication_refusal_limit`.
    async fn refusal_limit(&self, limit: u64) {
        aq_role_settings::save_delivery_limits(
            aq_role_settings::Writer::new(&self.pool, self.env.f.actor, NOW as i64)
                .edit(0, Uuid::new_v4()),
            &aq_role_settings::delivery::DeliveryLimits {
                publication_refusal_limit: limit,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    /// The delivery decision recorded on the result, if any.
    async fn decision(&self) -> Option<(String, Option<String>)> {
        sqlx::query_as("SELECT decision,reason FROM delivery_decisions WHERE result_id=$1")
            .bind(self.id.report_id)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }
    /// The re-dispatch a later publication recorded: what it replaced, why and on whose authority.
    async fn redispatch(&self, operation: Uuid) -> (Uuid, String, Option<Uuid>) {
        sqlx::query_as("SELECT previous_operation_id,cause,authorization_id FROM retained_publication_redispatches WHERE operation_id=$1")
            .bind(operation)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    fn pushes(&self) -> Vec<Push> {
        self.journal.pushes.lock().unwrap().clone()
    }
    /// The first run's dispatch, as `reserve` commits it before calling Git.
    async fn dispatch(&self) -> Uuid {
        let original = self.original().await;
        let request = self.request();
        assert!(
            publication::reserve(
                &self.pool,
                FrozenCommand::new(original, "branch.publish", &request),
                &self.target
            )
            .await
            .unwrap()
        );
        original
    }
    async fn recoveries(&self) -> Vec<Value> {
        sqlx::query_scalar("SELECT r.evidence || jsonb_build_object('actor',r.request->'actor_id','journal',q.publisher) FROM retained_publication_recoveries r JOIN retained_publication_recovery_requests q USING(operation_id) WHERE r.report_id=$1 ORDER BY r.recorded_at")
            .bind(self.id.report_id)
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }
}
#[tokio::test]
async fn owner_publication_command_reads_retained_outcome_only_for_its_repository() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let c = Box::pin(Case::new()).await;
    let original = c.original().await;
    // The receipt remains readable after the originating outbox row is gone.
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,reannounced_refusal,decided_at_ms)
         VALUES($1,$2,'held',$3,'identity_conflict',1)",
    )
    .bind(c.id.report_id)
    .bind(c.id.task_id)
    .bind(publication::HOST_REFUSAL_HOLD)
    .execute(&c.pool)
    .await
    .unwrap();
    let git = tempfile::tempdir().unwrap();
    let socket = git.path().join("git.sock");
    let calls = super::super::git_peer::silent_git(&socket);
    let config = aq_server::source_retention::SourceRetentionConfig {
        keep_per_task: 2,
        max_age: 30 * 86400,
        staging_root: git.path().join("staging"),
        git_root: git.path().join("git"),
        git_socket: socket,
        bulk_concurrency: 2,
        incomplete_ttl_secs: 60,
        git_deadline_ms: 30_000,
    };
    let mut state = c.env.f.state.clone();
    state.source_retention = Some(Arc::new(
        aq_server::source_retention::Runtime::new(config).unwrap(),
    ));
    let app = aq_server::build_admin_router(state);
    let params = json!({"project_id":c.id.project_id,"report_id":c.id.report_id,
        "revision":c.id.revision,"repository_id":c.id.repository_id});
    // Go through the mounted registry endpoint, including query construction
    // and the handler's retained-result authorization, rather than inspect().
    for repository in [c.id.repository_id, Uuid::new_v4()] {
        let mut params = params.clone();
        params["repository_id"] = json!(repository);
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/commands/result.publication.show")
                    .header("x-aq-dev-email", "owner@localhost")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"params":params}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 262144).await.unwrap()).unwrap();
        if repository == c.id.repository_id {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["identity"], json!(c.id));
            let operations = body["operations"].as_array().unwrap();
            assert_eq!(operations.len(), 1, "{body}");
            assert_eq!(operations[0]["operation_id"], json!(original));
            assert_eq!(operations[0]["status"], "refused");
            assert_eq!(operations[0]["diagnostic"], "remote_rejected");
            assert_eq!(operations[0]["reason"], "unreachable");
            assert_eq!(body["host_refusal"]["class"], "permanent");
            assert_eq!(body["host_refusal"]["code"], "identity_conflict");
            assert_eq!(
                body["delivery_decision"]["reason"],
                publication::HOST_REFUSAL_HOLD
            );
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(
                body.get("identity").is_none()
                    && body.get("operations").is_none()
                    && body.get("host_refusal").is_none(),
                "{body}"
            );
        }
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "inspection sends nothing to aq-git"
    );
    // Inspection cannot create a publication dispatch or mutate the retained outcome.
    let dispatches: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retained_publication_dispatches WHERE report_id=$1",
    )
    .bind(c.id.report_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(dispatches, 0);
    let status: String =
        sqlx::query_scalar("SELECT status FROM playbook_host_operations WHERE operation_id=$1")
            .bind(original)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(status, "refused");
}

#[tokio::test]
async fn exact_result_refusal_and_uncertain_success_recover_an_idempotent_receipt_without_republication()
 {
    let c = Box::pin(Case::new()).await;
    let original = c.original().await;
    let later = c.original().await;
    let operation = Uuid::new_v4();
    let receipt = c.recover(operation, original).await.unwrap();
    assert_eq!(receipt["observation"]["state"], "published");
    assert_eq!(receipt["observation"]["caused_by_this_operation"], false);
    assert_eq!(receipt["publication"]["diagnostic"], "remote_rejected");
    assert_eq!(
        receipt["publisher"]["status"], "pending",
        "original journal is bound"
    );
    assert_eq!(c.recover(operation, original).await.unwrap(), receipt);
    assert_eq!(c.journal.reads.load(Ordering::SeqCst), 1);
    assert!(matches!(
        c.recover(operation, later).await,
        Err(aq_delivery::DeliveryError::IdempotencyConflict)
    ));
    assert!(c.recover(original, original).await.is_err());
    // Every original and subsequent operation remains available and refused.
    let page = publication::inspect(&c.pool, &c.id, None).await.unwrap();
    assert_eq!(page["operations"].as_array().unwrap().len(), 2);
    assert!(
        page["operations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|o| o["status"] == "refused")
    );
    let new = c.original().await;
    let frozen = c.request();
    assert!(
        !publication::reserve(
            &c.pool,
            FrozenCommand::new(new, "branch.publish", &frozen),
            &c.target
        )
        .await
        .unwrap()
    );
    let completion = c.recover_step(&frozen).await;
    assert_eq!(completion.outcome, "published");
    retainable(&completion);
    assert!(
        c.env.holds_task().await,
        "recovery does not release or accept"
    );
    assert_eq!(
        aq_delivery::commands::published_head(&c.pool, c.id.task_id)
            .await
            .unwrap(),
        Some(c.id.head.clone())
    );
    assert!(
        sqlx::query("DELETE FROM retained_publication_recoveries WHERE operation_id=$1")
            .bind(operation)
            .execute(&c.pool)
            .await
            .is_err()
    );
}
#[tokio::test]
async fn absent_or_moved_remote_retains_rejection_and_requires_a_new_observation_after_correction()
{
    let c = Box::pin(Case::new()).await;
    let original = c.original().await;
    for head in [None, Some("b".repeat(40))] {
        *c.journal.head.lock().unwrap() = head.clone();
        let op = Uuid::new_v4();
        let refused = c.recover(op, original).await.unwrap();
        assert_eq!(refused["observation"]["state"], "held");
        assert_eq!(refused["observation"]["reason"], "operation_indeterminate");
        assert!(refused["publication"]["expected_old"].is_null());
        *c.journal.head.lock().unwrap() = Some(c.id.head.clone());
        assert_eq!(
            c.recover(op, original).await.unwrap(),
            refused,
            "same ID freezes the original observation"
        );
    }
    assert_eq!(
        c.recover(Uuid::new_v4(), original).await.unwrap()["observation"]["state"],
        "published"
    );
    assert_eq!(c.journal.reads.load(Ordering::SeqCst), 3);
    assert!(c.env.holds_task().await);
}
#[tokio::test]
async fn wrong_project_repository_result_revision_binding_and_cancelled_claim_are_refused() {
    let c = Box::pin(Case::new()).await;
    let original = c.original().await;
    for (project, report, revision, repo) in [
        (
            Uuid::new_v4(),
            c.id.report_id,
            c.id.revision.clone(),
            c.id.repository_id,
        ),
        (
            c.id.project_id,
            Uuid::new_v4(),
            c.id.revision.clone(),
            c.id.repository_id,
        ),
        (
            c.id.project_id,
            c.id.report_id,
            "f".repeat(64),
            c.id.repository_id,
        ),
        (
            c.id.project_id,
            c.id.report_id,
            c.id.revision.clone(),
            Uuid::new_v4(),
        ),
    ] {
        assert!(
            publication::identity(
                &mut c.pool.acquire().await.unwrap(),
                project,
                report,
                &revision,
                repo
            )
            .await
            .is_err()
        );
    }
    let mut wrong = c.target.clone();
    wrong.git.binding_generation += 1;
    assert!(
        publication::reconcile(
            &c.pool,
            &c.delivery,
            &wrong,
            &c.id,
            Uuid::new_v4(),
            original,
            c.env.f.actor
        )
        .await
        .is_err()
    );
    let mut tx = c.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(c.id.attempt_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(c.recover(Uuid::new_v4(), original).await.is_err());
    assert_eq!(c.journal.reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn definitive_rejection_is_evidence_not_permission_to_retry_or_release() {
    let c = Box::pin(Case::new()).await;
    let original = c.original().await;
    c.journal.refused.store(true, Ordering::SeqCst);
    let receipt = c.recover(Uuid::new_v4(), original).await.unwrap();
    assert_eq!(receipt["publisher"]["reason"], "remote_rejected");
    assert_eq!(receipt["publisher"]["rejection_class"], "hook_declined");
    assert_eq!(receipt["observation"]["state"], "held");
    assert_eq!(
        c.journal.reads.load(Ordering::SeqCst),
        0,
        "definitive rejection cannot call operation.reconcile"
    );
    let request = c.request();
    let replay = c.recover_step(&request).await;
    assert_eq!(replay.outcome, "refused");
    assert!(c.env.holds_task().await);
}
#[tokio::test]
async fn original_operation_history_is_bounded_and_can_be_read_without_dropping_identities() {
    let c = Box::pin(Case::new()).await;
    let mut ids = Vec::new();
    for _ in 0..27 {
        ids.push(c.original().await);
    }
    ids.sort();
    let first = publication::inspect(&c.pool, &c.id, None).await.unwrap();
    assert_eq!(first["operations"].as_array().unwrap().len(), 25);
    let cursor = first["next_after"].as_str().unwrap().parse().unwrap();
    let last = publication::inspect(&c.pool, &c.id, Some(cursor))
        .await
        .unwrap();
    assert_eq!(last["operations"].as_array().unwrap().len(), 2);
    assert!(last["next_after"].is_null());
    let read: Vec<Uuid> = first["operations"]
        .as_array()
        .unwrap()
        .iter()
        .chain(last["operations"].as_array().unwrap())
        .map(|o| o["operation_id"].as_str().unwrap().parse().unwrap())
        .collect();
    assert_eq!(read, ids);
}
#[tokio::test]
async fn a_lost_receipt_reuses_the_durably_frozen_publisher_generation() {
    let c = Box::pin(Case::new()).await;
    let original = c.original().await;
    let operation = Uuid::new_v4();
    let request = json!({"identity":c.id,"target":c.target,"publication_operation_id":original,"actor_id":c.env.f.actor});
    let publisher = json!({"operation_id":original,"generation":7,"status":"pending","phase":"indeterminate","published":false});
    sqlx::query("INSERT INTO retained_publication_recovery_requests(operation_id,publication_operation_id,report_id,request,publisher) VALUES($1,$2,$3,$4,$5)")
        .bind(operation).bind(original).bind(c.id.report_id).bind(&request).bind(publisher).execute(&c.pool).await.unwrap();
    // Even if a later journal read would be a definitive rejection, the already
    // frozen request replays its original observation, under generation seven.
    c.journal.refused.store(true, Ordering::SeqCst);
    let receipt = c.recover(operation, original).await.unwrap();
    assert_eq!(receipt["publisher"]["generation"], 7);
    assert_eq!(receipt["observation"]["state"], "published");
    assert_eq!(c.recover(operation, original).await.unwrap(), receipt);
    assert_eq!(c.journal.reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn committed_dispatch_marker_prevents_repeated_or_substitute_push_after_a_crash() {
    let c = Box::pin(Case::new()).await;
    let original = c.original().await;
    let request = c.request();
    let frozen = FrozenCommand::new(original, "branch.publish", &request);
    assert!(
        publication::reserve(&c.pool, frozen, &c.target)
            .await
            .unwrap()
    );
    assert!(
        !publication::reserve(&c.pool, frozen, &c.target)
            .await
            .unwrap()
    );
    // Simulate a driver restart with a committed dispatch but no completion,
    // and a remote that does not hold the head. Any publish would panic.
    *c.journal.head.lock().unwrap() = None;
    let mut db = c.pool.acquire().await.unwrap();
    let step = aq_delivery::commands::run_step(
        &c.pool,
        &mut db,
        aq_delivery::commands::DeliveryRuntime {
            service: Some(&c.delivery),
            target: Some(&c.target),
        },
        frozen,
        NOW as i64,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(step.outcome, "refused");
    let substitute = c.original().await;
    assert!(
        !publication::reserve(
            &c.pool,
            FrozenCommand::new(substitute, "branch.publish", &request),
            &c.target
        )
        .await
        .unwrap()
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retained_publication_dispatches WHERE report_id=$1",
    )
    .bind(c.id.report_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
    assert_eq!(
        c.journal.reads.load(Ordering::SeqCst),
        1,
        "only an observation"
    );
    assert!(c.env.holds_task().await);
}

#[tokio::test]
async fn a_read_only_preflight_failure_does_not_consume_the_publication_dispatch() {
    let c = Box::pin(Case::new()).await;
    let original = c.original().await;
    let mut request = c.request();
    request["pull_request"] = json!(7);
    let frozen = FrozenCommand::new(original, "branch.publish", &request);
    for _ in 0..2 {
        let mut db = c.pool.acquire().await.unwrap();
        let result = aq_delivery::commands::run_step(
            &c.pool,
            &mut db,
            aq_delivery::commands::DeliveryRuntime {
                service: Some(&c.delivery),
                target: Some(&c.target),
            },
            frozen,
            NOW as i64,
        )
        .await
        .unwrap();
        assert!(
            result.is_none(),
            "unavailable PR observation remains retryable before dispatch"
        );
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retained_publication_dispatches WHERE report_id=$1",
    )
    .bind(c.id.report_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(
        count, 0,
        "only the actual Git call consumes the dispatch marker"
    );
    assert!(
        publication::reserve(&c.pool, frozen, &c.target)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_proven_preflight_refusal_does_not_fence_a_fresh_request_but_a_dispatch_still_does() {
    let c = Box::pin(Case::new()).await;
    let mut preflight = c.request();
    preflight["answer_note"] = json!("publication_not_dispatched");
    c.original_with(preflight.clone(), json!({"reason":"no_branch"}))
        .await;
    let next = c.original().await;
    assert!(
        publication::reserve(
            &c.pool,
            FrozenCommand::new(next, "branch.publish", &c.request()),
            &c.target,
        )
        .await
        .unwrap()
    );
    // Even a proven non-dispatch cannot erase a committed dispatch fence.
    let substitute = c
        .original_with(preflight.clone(), json!({"reason":"no_branch"}))
        .await;
    assert!(
        !publication::reserve(
            &c.pool,
            FrozenCommand::new(substitute, "branch.publish", &preflight),
            &c.target,
        )
        .await
        .unwrap()
    );
    assert!(c.env.holds_task().await);
}

#[tokio::test]
async fn inherited_checkpoint_publication_requests_reupload_before_dispatch() {
    let (f, _, report) = Box::pin(prepare_with_policy_checks(
        true,
        true,
        None,
        false,
        Some(default_policy("not_required")),
        true,
    ))
    .await;
    // The successor reports its inherited head unchanged and supplies a source
    // receipt under its own assignment. It never pushes a central task ref.
    let head = f.profiled.source.base.hex.clone();
    let receipt = Uuid::new_v4();
    retained_checkpoint_at(&f, &report, receipt, &head).await;
    let env = Box::pin(finish_auto_env(
        f,
        report,
        axum::http::StatusCode::OK,
        ReportSource::UnverifiedReceipt(receipt),
    ))
    .await;
    let c = Case::of(env).await;
    let checkpoint = c.id.checkpoint.as_ref().unwrap();
    assert_eq!(checkpoint.receipt_id, receipt);
    assert_eq!(c.id.head, head);
    *c.journal.checkpoint.lock().unwrap() = Some((
        Uuid::new_v5(&c.id.report_id, b"aq.retained-publication.checkpoint.v1"),
        checkpoint.retention_handle,
    ));

    let old = "b".repeat(40);
    *c.forge.branch.lock().unwrap() = Some(Some(old.clone()));
    let mut request = c.request();
    request["expected_old"] = json!(old);
    let operation = c.original().await;
    let step = c.step(operation, &request).await;
    retainable(&step);
    assert_eq!(step.outcome, "refused");
    request["answer_note"] = json!(format!(
        "{}: {}",
        step.diagnostic.unwrap(),
        step.detail.unwrap()
    ));
    sqlx::query("UPDATE playbook_host_operations SET request=$2,output=$3 WHERE operation_id=$1")
        .bind(operation)
        .bind(&request)
        .bind(step.output)
        .execute(&c.pool)
        .await
        .unwrap();
    assert!(c.pushes().is_empty());
    assert!(
        !publication::dispatched(&c.pool, Uuid::nil(), c.id.report_id)
            .await
            .unwrap()
    );

    let evidence = c.recover(Uuid::new_v4(), operation).await.unwrap();
    assert_eq!(evidence["publisher"]["state"], "not_dispatched");
    assert_eq!(evidence["observation"]["reason"], "object_unavailable");
    assert!(
        evidence["observation"]["required_action"]
            .as_str()
            .unwrap()
            .contains("re-upload")
    );
    assert_eq!(evidence["identity"]["head"], head);
}

#[tokio::test]
async fn a_duplicate_publication_recovers_the_proven_original_head_without_another_push() {
    let c = Box::pin(Case::new()).await;
    let original = c.dispatch().await;
    // Journal's publish_ref panics: any second push fails this test.
    let step = c.duplicate().await;
    assert_eq!(step.outcome, "published");
    retainable(&step);
    assert_eq!(step.output, json!({"head": c.id.head}));
    let recoveries = c.recoveries().await;
    assert_eq!(recoveries.len(), 1);
    let receipt = &recoveries[0];
    assert_eq!(receipt["publication"]["operation_id"], json!(original));
    assert_eq!(receipt["observation"]["state"], "published");
    assert_eq!(receipt["identity"]["head"], json!(c.id.head));
    assert_eq!(receipt["actor"], json!(Uuid::nil()), "the host observed it");
    assert_eq!(receipt["journal"]["generation"], 7);
    // A later run replays the recorded receipt without reading Git again.
    assert_eq!(c.duplicate().await.outcome, "published");
    assert_eq!(c.journal.reads.load(Ordering::SeqCst), 1);
    assert_eq!(c.recoveries().await.len(), 1);
    // The owner endpoint still observes under its own ID after the host did.
    let owner = c.recover(Uuid::new_v4(), original).await.unwrap();
    assert_eq!(owner["observation"]["state"], "published");
    assert!(
        c.env.holds_task().await,
        "recovery does not release or accept"
    );
    assert_eq!(
        aq_delivery::commands::published_head(&c.pool, c.id.task_id)
            .await
            .unwrap(),
        Some(c.id.head.clone())
    );
}

#[tokio::test]
async fn a_duplicate_without_journal_proof_still_requires_reconciliation_until_proven() {
    let c = Box::pin(Case::new()).await;
    c.dispatch().await;
    c.journal.unavailable.store(true, Ordering::SeqCst);
    let unavailable = c.duplicate().await;
    *c.journal.head.lock().unwrap() = Some("b".repeat(40));
    c.journal.unavailable.store(false, Ordering::SeqCst);
    let moved = c.duplicate().await;
    for step in [&unavailable, &moved] {
        retainable(step);
        assert_eq!(step.outcome, "refused");
        assert_eq!(step.output["reason"], "unreachable");
        assert_eq!(step.diagnostic, Some("reconciliation_required"));
    }
    let held = c.recoveries().await;
    assert_eq!(held.len(), 2, "each observation is recorded");
    assert_eq!(held[0]["journal"]["state"], "unavailable");
    assert!(held.iter().all(|r| r["observation"]["state"] == "held"));
    assert!(c.env.holds_task().await);
    // A later announcement observes again and heals once the head is proven.
    *c.journal.head.lock().unwrap() = Some(c.id.head.clone());
    assert_eq!(c.duplicate().await.outcome, "published");
}

/// Live 2026-11-30 (museum M02): the first dispatch failed before it landed, and
/// every later publication of the result was refused as a duplicate for 14 hours.
#[tokio::test]
async fn a_dispatch_that_never_landed_is_pushed_again_under_the_same_lease() {
    let c = Box::pin(Case::new()).await;
    let original = c.dispatch().await;
    c.journal.terminal.store(true, Ordering::SeqCst);
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    // A settled journal alone proves nothing while the forge cannot be read,
    // nor when the forge branch is off the lease.
    let unread = c.duplicate().await;
    *c.forge.branch.lock().unwrap() = Some(Some("b".repeat(40)));
    let moved = c.duplicate().await;
    for step in [&unread, &moved] {
        retainable(step);
        assert_eq!(step.outcome, "refused");
        assert_eq!(step.diagnostic, Some("reconciliation_required"));
    }
    assert!(c.pushes().is_empty());
    // Settled without landing and the forge branch still at the lease (absent).
    *c.forge.branch.lock().unwrap() = Some(None);
    let (step, later) = c.duplicate_with_id().await;
    retainable(&step);
    assert_eq!(step.outcome, "published");
    assert_eq!(step.output, json!({"head": c.id.head}));
    assert_eq!(
        c.pushes(),
        [(later, None, Some(c.id.head.clone()))],
        "the same exact commit, under the same lease, as the later operation"
    );
    assert_eq!(
        c.redispatch(later).await,
        (original, "not_landed".into(), None)
    );
    assert_eq!(
        c.journal.reads.load(Ordering::SeqCst),
        0,
        "nothing to reconcile"
    );
    assert_eq!(c.decision().await, None, "no hold");
    assert!(
        c.env.holds_task().await,
        "publication does not release or accept"
    );
}

#[tokio::test]
async fn a_settled_dispatch_that_landed_is_recovered_without_a_second_push() {
    let c = Box::pin(Case::new()).await;
    c.dispatch().await;
    // The forge is even still at the lease; the journal's receipt decides.
    c.journal.landed.store(true, Ordering::SeqCst);
    *c.forge.branch.lock().unwrap() = Some(None);
    // publish_ref panics: any push fails this test.
    let step = c.duplicate().await;
    retainable(&step);
    assert_eq!(step.outcome, "published");
    assert_eq!(c.recoveries().await[0]["observation"]["state"], "published");
    assert!(c.pushes().is_empty());
}

#[tokio::test]
async fn identical_refusals_stop_at_the_settings_limit_and_hold_the_result_for_the_supervisor() {
    let c = Box::pin(Case::new()).await;
    c.refusal_limit(3).await;
    c.dispatch().await;
    c.journal.unavailable.store(true, Ordering::SeqCst);
    for refusal in 1..=3 {
        let step = c.duplicate().await;
        retainable(&step);
        assert_eq!(step.diagnostic, Some("reconciliation_required"));
        assert_eq!(
            c.decision().await.is_some(),
            refusal == 3,
            "refusal {refusal}"
        );
    }
    assert_eq!(
        c.decision().await,
        Some(("held".into(), Some("publication_stuck".into())))
    );
    // The hold is the project supervisor's, naming the exact result.
    let seen: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM supervisor_hold_waits WHERE task_id=$1 AND identity=$2 AND reason='publication_stuck')")
        .bind(c.id.task_id)
        .bind(c.id.report_id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert!(seen);
    assert!(c.pushes().is_empty());
    assert!(c.env.holds_task().await);
}

#[tokio::test]
async fn an_owner_redispatch_lifts_the_hold_and_the_next_publication_pushes_once() {
    let c = Box::pin(Case::new()).await;
    c.refusal_limit(1).await;
    let original = c.dispatch().await;
    c.journal.unavailable.store(true, Ordering::SeqCst);
    assert_eq!(c.duplicate().await.outcome, "refused");
    assert!(c.decision().await.is_some(), "held after one refusal");
    let operation = Uuid::new_v4();
    let authorize =
        |operation| publication::authorize_redispatch(&c.pool, &c.id, operation, c.env.f.actor);
    let receipt = authorize(operation).await.unwrap();
    assert_eq!(receipt["state"], "authorized");
    assert_eq!(receipt["publication_operation_id"], json!(original));
    assert_eq!(receipt["hold_cleared"], true);
    assert_eq!(
        c.decision().await,
        None,
        "delivery announces the result again"
    );
    assert_eq!(authorize(operation).await.unwrap(), receipt, "a replay");
    assert!(matches!(
        authorize(Uuid::new_v4()).await,
        Err(aq_delivery::DeliveryError::IdempotencyConflict)
    ));
    assert!(c.pushes().is_empty(), "the command itself never pushes");
    // Nothing more is proven, but the authorization lets the next publication push.
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    let (step, later) = c.duplicate_with_id().await;
    retainable(&step);
    assert_eq!(step.outcome, "published");
    assert_eq!(c.pushes(), [(later, None, Some(c.id.head.clone()))]);
    assert_eq!(
        c.redispatch(later).await,
        (original, "operator".into(), Some(operation))
    );
    // One authorization is one push: the next unproven refusal holds again.
    assert_eq!(c.duplicate().await.outcome, "refused");
    assert_eq!(c.pushes().len(), 1);
    assert!(c.decision().await.is_some());
    assert!(c.env.holds_task().await);
}

/// Incident 2026-12-07 (aq-worker cd1a4561): aq-git's transport was down, the
/// publish landed on the forge while its client saw a transport failure, every
/// duplicate was refused `unreachable` until the result was held
/// `publication_stuck`, and the original journal stayed unreadable. Reconcile
/// now observes the forge branch at the exact commit, records the receipt and
/// lifts the hold; redispatch agrees that it is already published.
#[tokio::test]
async fn a_push_that_landed_during_a_transport_outage_settles_on_reconcile() {
    let c = Box::pin(Case::new()).await;
    c.refusal_limit(1).await;
    // The dispatch is committed; its client saw only a transport failure.
    let original = c.dispatch().await;
    c.journal.unavailable.store(true, Ordering::SeqCst);
    // During the outage neither aq-git nor the forge can be read: held.
    let step = c.duplicate().await;
    assert_eq!(step.diagnostic, Some("reconciliation_required"));
    assert_eq!(
        c.decision().await,
        Some(("held".into(), Some("publication_stuck".into())))
    );
    let held = c.recover(Uuid::new_v4(), original).await.unwrap();
    assert_eq!(held["observation"]["state"], "held");
    assert_eq!(held["publisher"]["state"], "unavailable");
    assert_eq!(held["publisher"]["failure"], "git_transport");
    assert!(
        c.decision().await.is_some(),
        "an unproven observation keeps the hold"
    );
    // The push had landed: the forge branch is at the exact retained commit,
    // while the publisher journal is still unreadable.
    *c.forge.branch.lock().unwrap() = Some(Some(c.id.head.clone()));
    let operation = Uuid::new_v4();
    let receipt = c.recover(operation, original).await.unwrap();
    assert_eq!(receipt["publisher"]["state"], "unavailable");
    assert_eq!(receipt["observation"]["state"], "published");
    assert_eq!(receipt["observation"]["receipt"], "forge_branch");
    assert_eq!(receipt["observation"]["head"], json!(c.id.head));
    assert_eq!(receipt["observation"]["caused_by_this_operation"], false);
    assert_eq!(c.decision().await, None, "the publication hold is lifted");
    assert_eq!(c.recover(operation, original).await.unwrap(), receipt);
    // Redispatch agrees: the exact result is already published.
    assert!(matches!(
        publication::authorize_redispatch(&c.pool, &c.id, Uuid::new_v4(), c.env.f.actor).await,
        Err(aq_delivery::DeliveryError::InvalidInput(
            "the exact result is already published"
        ))
    ));
    // The next announcement reuses the receipt: published, nothing pushed.
    let step = c.duplicate().await;
    retainable(&step);
    assert_eq!(step.outcome, "published");
    assert!(c.pushes().is_empty());
    assert_eq!(
        c.journal.reads.load(Ordering::SeqCst),
        0,
        "nothing to reconcile in aq-git"
    );
    assert_eq!(
        aq_delivery::commands::published_head(&c.pool, c.id.task_id)
            .await
            .unwrap(),
        Some(c.id.head.clone())
    );
    assert!(
        c.env.holds_task().await,
        "recovery does not release or accept"
    );
}

/// Whenever redispatch refuses "already published", reconcile of a refused
/// operation records the receipt from that same evidence and lifts the hold,
/// even with the journal and the forge unreadable.
#[tokio::test]
async fn reconcile_settles_whatever_redispatch_refuses_as_already_published() {
    let c = Box::pin(Case::new()).await;
    c.refusal_limit(1).await;
    let original = c.dispatch().await;
    c.journal.unavailable.store(true, Ordering::SeqCst);
    assert_eq!(c.duplicate().await.outcome, "refused");
    assert!(c.decision().await.is_some(), "held");
    // A later publication of the exact commit completed after the hold.
    let late = Uuid::new_v4();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms) VALUES($1,$2,1,$3,'branch.publish',$4,0,$5,'published',$6,$7,$7)")
        .bind(late).bind(c.ns).bind(late.to_string()).bind(c.id.task_id.to_string())
        .bind(c.request()).bind(json!({"head":c.id.head})).bind(NOW as i64)
        .execute(&c.pool).await.unwrap();
    assert!(matches!(
        publication::authorize_redispatch(&c.pool, &c.id, Uuid::new_v4(), c.env.f.actor).await,
        Err(aq_delivery::DeliveryError::InvalidInput(
            "the exact result is already published"
        ))
    ));
    let receipt = c.recover(Uuid::new_v4(), original).await.unwrap();
    assert_eq!(receipt["publisher"]["state"], "unavailable");
    assert_eq!(receipt["observation"]["state"], "published");
    assert_eq!(receipt["observation"]["receipt"], "aq_receipt");
    assert_eq!(
        receipt["observation"]["journal_observation"]["reason"],
        "publisher_inspection_required"
    );
    assert_eq!(c.decision().await, None, "the publication hold is lifted");
    assert!(c.pushes().is_empty());
    assert!(c.env.holds_task().await);
}

#[path = "publication_recovery/claim.rs"]
mod claim;
#[path = "publication_recovery/followthrough.rs"]
mod followthrough;
#[path = "publication_recovery/intent.rs"]
mod intent;

#[tokio::test]
async fn abandoned_attempt_leaves_result_ready_dispatch() {
    use aq_playbook_domain::{delivery_store, host10::DELIVERY_BINDING};
    use aq_server::playbooks::host_adapters::ServerDelivery;
    use tower::ServiceExt;

    let c = Box::pin(Case::new()).await;
    sqlx::query("INSERT INTO playbook_engine_bindings VALUES($1,1,$2,'fixture',$3)")
        .bind(c.ns)
        .bind(DELIVERY_BINDING)
        .bind(NOW as i64)
        .execute(&c.pool)
        .await
        .unwrap();
    let state = &c.env.f.state;
    let port = delivery_store::PgDelivery(c.env.f.db.pool().await);
    let operations = ServerDelivery::new(state.clone());
    let limits = aq_role_settings::delivery::DeliveryLimits::default();
    let plan = async |db: &mut sqlx::PgConnection, now| {
        let plan = delivery_store::plan(
            db,
            (c.ns, 1),
            (&port, &operations),
            Some(c.id.project_id),
            1,
            now,
            &limits,
        )
        .await
        .unwrap();
        assert!(plan.failed.is_empty(), "{plan:?}");
        plan.due
    };
    let mut db = c.pool.begin().await.unwrap();
    let due = plan(&mut db, NOW as i64).await.pop().unwrap();
    let attempt = due.pending.attempt_id;
    assert_eq!(due.pending.result_id, c.id.report_id);
    delivery_store::sent(&mut db, &due, NOW as i64, Uuid::new_v4())
        .await
        .unwrap();
    db.commit().await.unwrap();

    let later = NOW as i64 + limits.decision_repeat_ms as i64 + 1;
    let mut db = c.pool.begin().await.unwrap();
    assert_eq!(plan(&mut db, later).await.len(), 1);
    db.rollback().await.unwrap();

    // An abandon holding the attempt lock can win before a redispatch claims it.
    let mut locking = c.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM execution_attempts WHERE attempt_id=$1 FOR UPDATE")
        .bind(attempt)
        .execute(&mut *locking)
        .await
        .unwrap();
    let mut db = c.pool.begin().await.unwrap();
    assert!(plan(&mut db, later).await.is_empty());
    db.commit().await.unwrap();
    locking.rollback().await.unwrap();

    let response = aq_server::build_admin_router(state.clone())
        .oneshot(
            axum::http::Request::post(format!("/api/execution/attempts/{attempt}/disposition"))
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({
                        "operation_id":Uuid::new_v4(), "reason":"retire stopped result"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 16384)
        .await
        .unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    for now in [later, later + limits.decision_repeat_ms as i64] {
        let mut db = c.pool.begin().await.unwrap();
        assert!(plan(&mut db, now).await.is_empty());
        db.commit().await.unwrap();
    }
}

/// The server's operations with a fixed Graph node: the task's input is
/// what the server records of it. With the project's return limit.
struct Inputs(
    aq_server::playbooks::host_adapters::ServerDelivery,
    std::sync::atomic::AtomicU64,
);
#[async_trait::async_trait]
impl aq_playbook_domain::delivery_runs::DeliveryOps for Inputs {
    async fn target(&self, p: Uuid) -> aq_playbook_domain::Result<Option<DeliveryTarget>> {
        self.0.target(p).await
    }
    async fn commands(&self) -> Option<Delivery> {
        self.0.commands().await
    }
    async fn pull_request_text(
        &self,
        w: Uuid,
        t: Uuid,
        r: Option<Uuid>,
    ) -> aq_playbook_domain::Result<(String, String)> {
        self.0.pull_request_text(w, t, r).await
    }
    async fn task_input(
        &self,
        db: &mut sqlx::PgConnection,
        _: Uuid,
        task: Uuid,
    ) -> aq_playbook_domain::Result<Option<String>> {
        let node = json!({"title": "T", "body": "B"});
        aq_playbook_domain::delivery_input::revision(db, task, &node, &[])
            .await
            .map(Some)
    }
    async fn max_returns(
        &self,
        _: &mut sqlx::PgConnection,
        _: Uuid,
    ) -> aq_playbook_domain::Result<Option<u64>> {
        Ok(Some(self.1.load(std::sync::atomic::Ordering::SeqCst)))
    }
}

/// Catalog 2.13.0: a held result is announced again when what it is held
/// under moves (here an owner comment on its task), once, and not again until
/// it moves once more. An agent's own comment or a status note is not new
/// input; there is no timer.
#[tokio::test]
async fn a_held_result_is_announced_again_when_its_input_changes() {
    held_result_is_announced_again("needs_input").await;
}
/// R8: a result held because its returns are used up is announced again on new
/// input, and once when its count is under the current limit.
#[tokio::test]
async fn a_returns_exhausted_result_is_announced_again_on_input_or_room_under_the_limit() {
    held_result_is_announced_again("returns_exhausted").await;
}
async fn held_result_is_announced_again(reason: &str) {
    use aq_playbook_domain::{delivery_decisions, delivery_store, host10::DELIVERY_BINDING};
    use aq_server::playbooks::host_adapters::ServerDelivery;

    let c = Box::pin(Case::new()).await;
    sqlx::query("INSERT INTO playbook_engine_bindings VALUES($1,1,$2,'fixture',$3)")
        .bind(c.ns)
        .bind(DELIVERY_BINDING)
        .bind(NOW as i64)
        .execute(&c.pool)
        .await
        .unwrap();
    let port = delivery_store::PgDelivery(c.pool.clone());
    let operations = Inputs(ServerDelivery::new(c.env.f.state.clone()), 3.into());
    let limits = aq_role_settings::delivery::DeliveryLimits::default();
    let repeat = limits.decision_repeat_ms as i64;
    let plan = async |db: &mut sqlx::PgConnection, now| {
        let plan = delivery_store::plan(
            db,
            (c.ns, 1),
            (&port, &operations),
            Some(c.id.project_id),
            4,
            now,
            &limits,
        )
        .await
        .unwrap();
        assert!(plan.failed.is_empty(), "{plan:?}");
        plan.due
    };
    let mut db = c.pool.acquire().await.unwrap();
    let first = plan(&mut db, NOW as i64).await.pop().unwrap();
    assert_eq!(first.hold_digest, None);
    delivery_store::sent(&mut db, &first, NOW as i64, Uuid::new_v4())
        .await
        .unwrap();
    let (workspace, project, task) = (first.pending.workspace_id, c.id.project_id, c.id.task_id);
    sqlx::query("UPDATE delivery_tasks SET returns=3 WHERE task_id=$1")
        .bind(task)
        .execute(&c.pool)
        .await
        .unwrap();
    let facts =
        delivery_store::hold_digest(&mut db, &operations, (workspace, project, task), reason)
            .await
            .unwrap();
    assert!(!facts.is_empty());
    delivery_decisions::hold(
        &mut db,
        (task, c.id.report_id),
        (&json!({"reason": reason}), &facts),
        Some("blocked"),
        NOW as i64,
    )
    .await
    .unwrap();
    // Nothing moved: no announcement, however long it is held.
    let mut now = NOW as i64;
    for _ in 0..3 {
        now += 10 * repeat;
        assert!(plan(&mut db, now).await.is_empty());
    }
    let thread = aq_task_comments::Thread {
        project_id: project,
        task_id: task,
    };
    let comment = async |author: aq_task_comments::Author| {
        aq_task_comments::add(
            &c.pool,
            Uuid::new_v4(),
            thread,
            &author,
            "Use v2.",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    };
    comment(aq_task_comments::Author::Agent {
        session_id: Uuid::new_v4(),
        attempt_id: c.id.attempt_id,
    })
    .await;
    now += repeat;
    assert!(
        plan(&mut db, now).await.is_empty(),
        "an agent comment is not input"
    );
    let owner = aq_task_comments::Author::Owner {
        user_id: c.env.f.actor,
    };
    let note = aq_task_comments::AddComment {
        operation_id: Uuid::new_v4(),
        project_id: project,
        body: "Hold kept, no change.".into(),
        input: Some(false),
    };
    aq_task_comments::apply(&c.pool, &note, task, &owner, true, chrono::Utc::now())
        .await
        .unwrap();
    now += repeat;
    assert!(
        plan(&mut db, now).await.is_empty(),
        "a status note is not input"
    );
    comment(owner).await;
    now += repeat;
    let again = plan(&mut db, now).await.pop().unwrap();
    assert_eq!(again.pending, first.pending);
    let moved = again.hold_digest.clone().unwrap();
    assert_ne!(moved, facts);
    assert_ne!(again.facts, first.facts, "a fresh event");
    delivery_store::sent(&mut db, &again, now, Uuid::new_v4())
        .await
        .unwrap();
    let stored: Option<String> =
        sqlx::query_scalar("SELECT facts_digest FROM delivery_decisions WHERE result_id=$1")
            .bind(c.id.report_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(stored, Some(moved));
    now += 10 * repeat;
    assert!(plan(&mut db, now).await.is_empty(), "announced once");

    // The return limit, raised and restored between two looks, moves nothing.
    let limit = |n| operations.1.store(n, std::sync::atomic::Ordering::SeqCst);
    limit(9);
    limit(3);
    now += repeat;
    assert!(plan(&mut db, now).await.is_empty());
    limit(4);
    now += repeat;
    let room = plan(&mut db, now).await.pop();
    assert_eq!(room.is_some(), reason == "returns_exhausted");
    if let Some(room) = room {
        delivery_store::sent(&mut db, &room, now, Uuid::new_v4())
            .await
            .unwrap();
    }
    now += 10 * repeat;
    assert!(plan(&mut db, now).await.is_empty(), "announced once");

    // Input newer than the result's attempt starts the count again; the same input does not.
    let latest = delivery_store::DeliveryPort::latest(&port, task)
        .await
        .unwrap()
        .unwrap();
    let node = json!({"version": 1, "title": "T", "body": "B"});
    // A launch is immutable: write the fixture's revision past its trigger.
    let mut tx = c.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_launches SET input_revision='before' WHERE attempt_id=$1")
        .bind(c.id.attempt_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    for (input, returns) in [("before", 3), ("after", 0), ("", 3)] {
        let read = delivery_store::observed(
            &mut db,
            task,
            (workspace, project),
            Some(&latest),
            &node,
            ((false, 0, 1), input),
        )
        .await
        .unwrap();
        assert_eq!(read["facts"]["returns"], returns, "{input}");
    }
}

/// R7: every workspace grant is part of a task's input: a source and the commit
/// it is pinned at, a service and what the task was created with.
#[tokio::test]
async fn workspace_grants_are_task_input() {
    let c = Box::pin(Case::new()).await;
    let (task, project) = (c.id.task_id, c.id.project_id);
    let mut tx = c.pool.begin().await.unwrap();
    // Synthetic grants, without the projects and operations they name.
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let node = json!({"title": "T", "body": "B"});
    let mut seen = Vec::new();
    for grant in [
        "SELECT $1::uuid,$2::uuid",
        "INSERT INTO task_workspace_services(home_project_id,task_id,service) VALUES($1,$2,'postgres')",
        "INSERT INTO task_workspace_creations(home_project_id,task_id,requirements) VALUES($1,$2,'[{}]')",
        "INSERT INTO task_workspace_sources(home_project_id,task_id,target_project_id,project_revision,repository_id,binding_generation,commit_oid,access,state)
         VALUES($1,$2,gen_random_uuid(),1,gen_random_uuid(),1,repeat('a',40),'read','approved')",
        "UPDATE task_workspace_sources SET commit_oid=repeat('b',40) WHERE home_project_id=$1 AND task_id=$2",
    ] {
        sqlx::query(grant)
            .bind(project)
            .bind(task)
            .execute(&mut *tx)
            .await
            .unwrap();
        let revision = aq_playbook_domain::delivery_input::revision(&mut tx, task, &node, &[])
            .await
            .unwrap();
        assert!(!seen.contains(&revision), "{grant}");
        seen.push(revision);
    }
}

#[tokio::test]
async fn redispatch_requeues_a_result_with_no_publication_and_pushes_once() {
    use aq_playbook_domain::{delivery_store, host10::DELIVERY_BINDING};
    use aq_server::playbooks::host_adapters::ServerDelivery;

    let c = Box::pin(Case::new()).await;
    let page = publication::inspect(&c.pool, &c.id, None).await.unwrap();
    assert_eq!(page["operations"], json!([]));
    sqlx::query("INSERT INTO playbook_engine_bindings VALUES($1,1,$2,'fixture',$3)")
        .bind(c.ns)
        .bind(DELIVERY_BINDING)
        .bind(NOW as i64)
        .execute(&c.pool)
        .await
        .unwrap();
    let port = delivery_store::PgDelivery(c.pool.clone());
    let operations = ServerDelivery::new(c.env.f.state.clone());
    let limits = aq_role_settings::delivery::DeliveryLimits::default();
    let plan = async |db: &mut sqlx::PgConnection| {
        delivery_store::plan(
            db,
            (c.ns, 1),
            (&port, &operations),
            Some(c.id.project_id),
            1,
            NOW as i64,
            &limits,
        )
        .await
        .unwrap()
        .due
    };
    let mut db = c.pool.acquire().await.unwrap();
    let old = plan(&mut db).await.pop().unwrap();
    delivery_store::sent(&mut db, &old, NOW as i64, Uuid::new_v4())
        .await
        .unwrap();
    assert!(plan(&mut db).await.is_empty());

    let operation = Uuid::new_v4();
    let authorize =
        |operation| publication::authorize_redispatch(&c.pool, &c.id, operation, c.env.f.actor);
    let receipt = authorize(operation).await.unwrap();
    assert_eq!(receipt["state"], "queued");
    assert!(receipt["publication_operation_id"].is_null(), "{receipt}");
    assert_eq!(authorize(operation).await.unwrap(), receipt);
    assert!(matches!(
        authorize(Uuid::new_v4()).await,
        Err(aq_delivery::DeliveryError::IdempotencyConflict)
    ));
    let fresh = plan(&mut db).await.pop().unwrap();
    assert_eq!(fresh.pending, old.pending);
    assert_ne!(fresh.facts, old.facts, "the new event has a distinct ID");
    assert_eq!(fresh.redispatch, Some(operation));
    assert_eq!(old.redispatch, None);
    delivery_store::sent(&mut db, &fresh, NOW as i64, Uuid::new_v4())
        .await
        .unwrap();
    assert!(plan(&mut db).await.is_empty());
    drop(db);
    assert!(c.pushes().is_empty(), "the request only queues delivery");

    c.journal.push_allowed.store(true, Ordering::SeqCst);
    let (step, first) = c.duplicate_with_id().await;
    retainable(&step);
    assert_eq!(step.outcome, "published");
    assert_eq!(authorize(operation).await.unwrap(), receipt);
    c.journal.push_allowed.store(false, Ordering::SeqCst);
    assert_eq!(c.duplicate().await.outcome, "published");
    assert_eq!(c.pushes(), [(first, None, Some(c.id.head.clone()))]);
    // `result.publication.show` names the operation that carried out the request.
    let page = publication::inspect(&c.pool, &c.id, None).await.unwrap();
    assert_eq!(page["redispatches"][0]["operation_id"], json!(operation));
    assert_eq!(page["redispatches"][0]["state"], "dispatched");
    assert_eq!(
        page["redispatches"][0]["publication_operation_id"],
        json!(first)
    );
}

#[tokio::test]
async fn project_supervisor_publication_recovery_is_scoped_to_its_own_result() {
    use crate::common::supervisor::{supervised, supervisor_token};
    use axum::http::StatusCode;

    let c = Box::pin(Case::new()).await;
    let original = c.dispatch().await;
    sqlx::query("INSERT INTO repository_onboardings(operation_id,actor_id,request_digest,project_id,repository_id,step,state,created_at_ms,updated_at_ms) VALUES($1,$2,repeat('b',64),$3,$4,'bound',$5,$6,$6)")
        .bind(Uuid::new_v4()).bind(c.env.f.actor).bind(c.id.project_id).bind(c.id.repository_id)
        .bind(json!({"binding_generation":c.id.binding_generation,"request":{"github":c.target.github},
            "default_branch":c.target.default_branch}))
        .bind(NOW as i64).execute(&c.pool).await.unwrap();
    let state = &c.env.f.state;
    let token = supervisor_token(state, &c.pool, Some(c.id.project_id)).await;
    let owner = aq_server::build_admin_router(state.clone());
    let machine = aq_server::build_worker_router_with_owner_app(state.clone(), owner);
    for kind in ["redispatch", "reconcile", "open-pull-request"] {
        let command = if kind == "open-pull-request" {
            "result.pull_request.open".into()
        } else {
            format!("result.publication.{kind}")
        };
        let operation = Uuid::new_v4();
        let mut params = json!({"project_id":c.id.project_id,"report_id":c.id.report_id,
            "revision":c.id.revision,"repository_id":c.id.repository_id,"operation_id":operation});
        let receipt = if kind == "reconcile" {
            params["publication_operation_id"] = json!(original);
            Some(c.recover(operation, original).await.unwrap())
        } else if kind == "open-pull-request" {
            Some(
                aq_delivery::commands::open_retained_pull_request(
                    &c.pool,
                    &c.delivery,
                    &c.target,
                    &c.id,
                    operation,
                    c.env.f.actor,
                    NOW as i64,
                )
                .await
                .unwrap(),
            )
        } else {
            None
        };
        let mut other = params.clone();
        other["project_id"] = json!(Uuid::new_v4());
        let (status, out) = supervised(&machine, &token, &command, other).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
        assert_eq!(
            out["message"],
            "Project supervisor can act only on its own project"
        );
        let (status, out) = supervised(&machine, &token, &command, params).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        if let Some(receipt) = receipt {
            assert_eq!(out, receipt, "recovery replays the retained receipt");
        } else {
            assert_eq!(out["publication_operation_id"], json!(original));
        }
    }
    assert!(c.pushes().is_empty());
}

#[path = "publication_recovery/admission_holds.rs"]
mod admission_holds;

#[path = "publication_recovery/fresh_pr.rs"]
mod fresh_pr;

#[path = "publication_recovery/binding_refs.rs"]
mod binding_refs;
