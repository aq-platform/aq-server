//! Trusted result-ready provenance and the preparation and dispatch of durable delivery operations.
use crate::host_rejection::RefusalCause;
use crate::{
    Error, Namespace, Result, delivery_decisions,
    delivery_store::DeliveryPort,
    digest,
    host_values::{HostResult, text},
    host10::ResultReady,
};
use aq_delivery::admission_holds::{Revision, Task};
use aq_delivery::commands::{self as delivery, Accepting, Completion, Delivery, DeliveryTarget};
use aq_delivery::retained_publication::HOST_REFUSAL_HOLD;
use aq_playbook_host::{model::EventEnvelope, runner::Intent};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

mod held_merge;
mod read_closures;
use held_merge::HeldMerge;
pub use read_closures::{
    HOLD_AFTER_RUNS, READ_FAILED_HOLD, ReadClosure, hold_detail, read_answered, step_name,
};

pub const RESULT_READY: &str = "aq.work.result_ready";
const BRIDGE: &str = "aq.host.bridge@1";

/// Bind the engine's actual fan-out run IDs to the original sealed result event.
/// Call only under the namespace's runtime lock.
pub async fn record_origins(
    db: &mut PgConnection,
    namespace: &Namespace,
    id: Uuid,
    event: &EventEnvelope,
    runs: &Value,
) -> Result<()> {
    if event.producer != BRIDGE || event.contract.name != RESULT_READY {
        return Err(Error::Invalid);
    }
    let ready: ResultReady = serde_json::from_value(event.payload.clone())?;
    let runs = runs.as_array().ok_or(Error::Invalid)?;
    // Receipts are bounded at 16 KiB. A delivery binding normally has one trigger.
    if runs.len() > 128
        || runs.iter().any(|run| {
            !run.as_str()
                .is_some_and(|id| id.starts_with("event-sha256:") && id.len() == 77)
        })
    {
        return Err(Error::Invalid);
    }
    let proof = json!({"result_ready": ready, "runs": runs});
    let changed = sqlx::query(
        "UPDATE playbook_outbox SET engine_receipt=engine_receipt || $5::jsonb
         WHERE namespace_id=$1 AND generation=$2 AND producer='aq.host.bridge@1'
         AND event_id=$3 AND event_digest=$4 AND status='engine_accepted'
         AND (NOT engine_receipt ? 'result_ready' OR engine_receipt->'result_ready'=$5::jsonb->'result_ready')",
    )
    .bind(namespace.namespace_id)
    .bind(namespace.generation)
    .bind(id)
    .bind(digest(event)?)
    .bind(proof)
    .execute(db)
    .await?;
    if changed.rows_affected() != 1 {
        return Err(Error::Conflict);
    }
    Ok(())
}

/// Manual runs have no event. An event run without a trusted delivery origin is refused.
pub async fn origin(
    db: &mut PgConnection,
    namespace: &Namespace,
    run: &str,
) -> Result<Option<ResultReady>> {
    if !run.starts_with("event-") {
        return Ok(None);
    }
    let ready: Option<Value> = sqlx::query_scalar(
        "SELECT engine_receipt->'result_ready' FROM playbook_outbox
         WHERE namespace_id=$1 AND generation=$2 AND producer='aq.host.bridge@1'
         AND engine_receipt ? 'result_ready' AND (engine_receipt->'runs') ? $3",
    )
    .bind(namespace.namespace_id)
    .bind(namespace.generation)
    .bind(run)
    .fetch_optional(db)
    .await?;
    Ok(Some(serde_json::from_value(
        ready.ok_or(Error::Forbidden)?,
    )?))
}

/// The sealed event and immutable receipt behind a scheduled external replay.
async fn external_replay_origin(
    db: &mut PgConnection,
    namespace: &Namespace,
    run: &str,
) -> Result<Option<(Uuid, ResultReady)>> {
    let replay = sqlx::query_as::<_, (Uuid, Value)>(
        "SELECT q.operation_id,o.engine_receipt->'result_ready' FROM playbook_outbox o
         JOIN delivery_external_merge_replays q USING(event_id)
         WHERE o.namespace_id=$1 AND o.generation=$2 AND o.producer='aq.host.bridge@1'
           AND (o.engine_receipt->'runs') ? $3",
    )
    .bind(namespace.namespace_id)
    .bind(namespace.generation)
    .bind(run)
    .fetch_optional(db)
    .await?;
    replay
        .map(|(operation, ready)| Ok((operation, serde_json::from_value(ready)?)))
        .transpose()
}

pub enum MergeReadiness {
    Proceed,
    PendingEvidence,
    AlreadyDelivered,
    Held(&'static str),
}

/// What the delivery commands need of the server besides the recorded results.
#[async_trait::async_trait]
pub trait DeliveryOps: Send + Sync {
    /// Where a project delivers, if it is bound to a repository that AQ delivers to.
    async fn target(&self, project: Uuid) -> Result<Option<DeliveryTarget>>;
    /// Operations over the forge and central aq-git, if configured.
    async fn commands(&self) -> Option<Delivery>;
    /// An already delivered Home revision can reuse its publication even
    /// when the other repositories in the same task are retried, and a
    /// result whose pull request merged outside delivery replays that merge
    /// (`branch.publish`, `pull_request.open`, `pull_request.await_checks`).
    async fn replay_publication(
        &self,
        _tx: &mut Transaction<'_, Postgres>,
        _origin: &ResultReady,
        _command: &str,
    ) -> Result<Option<Completion>> {
        Ok(None)
    }
    /// A multi-repository result may have additional Home delivery fences.
    async fn merge_readiness(
        &self,
        _tx: &mut Transaction<'_, Postgres>,
        _origin: &ResultReady,
    ) -> Result<MergeReadiness> {
        Ok(MergeReadiness::Proceed)
    }
    async fn repair_pending(&self, _db: &mut PgConnection, _result: Uuid) -> Result<bool> {
        Ok(false)
    }
    /// The title and body of `task`'s pull request: the body is the
    /// conclusion of exactly `result`, the result whose head it publishes, or
    /// a check run's note without one ([`delivery::pull_request_text`]).
    async fn pull_request_text(
        &self,
        workspace: Uuid,
        task: Uuid,
        result: Option<Uuid>,
    ) -> Result<(String, String)>;
    /// Catalog 2.13.0 `input_revision` of `task`
    /// ([`crate::delivery_input`]), `None` where the Graph cannot be read.
    async fn task_input(
        &self,
        _db: &mut PgConnection,
        _workspace: Uuid,
        _task: Uuid,
    ) -> Result<Option<String>> {
        Ok(None)
    }
    /// The Setting `project.<id>.delivery.max_returns` (0 is no limit), `None`
    /// where it cannot be read.
    async fn max_returns(&self, _db: &mut PgConnection, _project: Uuid) -> Result<Option<u64>> {
        Ok(None)
    }
}

pub struct DeliveryRuns<'a> {
    pub pool: &'a PgPool,
    pub namespace: &'a Namespace,
    pub installation_routing: bool,
    pub results: &'a dyn DeliveryPort,
    pub operations: &'a dyn DeliveryOps,
}

struct Subject {
    id: String,
    project: Uuid,
    workspace: Uuid,
    result: Option<(Uuid, crate::delivery_store::Latest)>,
}

pub struct Prepared {
    subject_id: String,
    request: Value,
}

/// A delivery command the host refuses before any operation starts: the
/// catalog's answer the run gets, and why (task 76596966). The server keeps
/// the cause with the refused effect ([`crate::host_rejection::REFUSAL_CAUSE`])
/// so run inspection and the agent's `playbook.run.wait` name it.
#[derive(Clone, Debug)]
pub struct Refused {
    pub answer: HostResult,
    pub cause: RefusalCause,
}
impl Prepared {
    /// A request another command family (catalog 2.5.0's environments) froze.
    pub fn new(subject_id: String, request: Value) -> Self {
        Self {
            subject_id,
            request,
        }
    }

    /// The frozen operation request.
    pub fn request(&self) -> &Value {
        &self.request
    }

    /// Freeze the caller's execution project with the operation, just as for
    /// judgments and checks. The dispatcher's storage namespace may be shared.
    pub async fn enqueue(
        self,
        db: &mut PgConnection,
        execution: &Namespace,
        operation: Uuid,
        intent: &Intent,
        now: i64,
    ) -> Result<()> {
        crate::host_operations::Operations(execution)
            .record(
                db,
                operation,
                &intent.id,
                &intent.command.name,
                &json!({"id": self.subject_id, "revision": 0}),
                None,
                &self.request,
                now,
            )
            .await
    }
}

impl DeliveryRuns<'_> {
    /// A permanent refusal can block automatic reannouncement of the result
    /// that triggered this run. Never hold an unrelated event's result.
    /// The receipt survives an operator lifting the hold.
    pub async fn hold_refused_publication(
        &self,
        db: &mut Transaction<'_, Postgres>,
        intent: &Intent,
        root: &str,
        cause: &crate::host_rejection::Rejection,
        now: i64,
    ) -> Result<()> {
        let Some(event) = origin(db, self.namespace, root).await? else {
            return Ok(());
        };
        if intent.input["task"] != event.task_id.to_string()
            || (event.project_id != self.namespace.project_id
                && !(self.installation_routing || cfg!(feature = "scoped_playbooks")))
            || !self.results.lock_current(db, &event).await?
        {
            return Ok(());
        }
        let recorded = sqlx::query(
            "UPDATE playbook_outbox
             SET engine_receipt=jsonb_set(engine_receipt,'{publication_refusal}',$4)
             WHERE namespace_id=$1 AND generation=$2 AND producer='aq.host.bridge@1'
             AND (engine_receipt->'runs') ? $3 AND NOT engine_receipt ? 'publication_refusal'",
        )
        .bind(self.namespace.namespace_id)
        .bind(self.namespace.generation)
        .bind(root)
        .bind(cause.receipt())
        .execute(&mut **db)
        .await?;
        if recorded.rows_affected() == 0 {
            return Ok(());
        }
        let detail = cause.detail(&intent.command.name);
        delivery_decisions::record(
            db,
            &delivery_decisions::Decision {
                task: event.task_id,
                result: event.result_id,
                decision: "held",
                reason: Some(HOST_REFUSAL_HOLD),
                detail: Some(&detail),
                update_from_main: None,
            },
            now,
        )
        .await?;
        // Keep the reannouncement blocker with the decision after outbox pruning.
        // Upgrade holds that could otherwise re-enter delivery automatically.
        sqlx::query(
            "UPDATE delivery_decisions SET reason=$2,reannounced_refusal=$3,decided_at_ms=$4,detail=$6
             WHERE result_id=$1 AND decision='held'
             AND ((reason=$2 AND reannounced_refusal IS NULL)
               OR reason IN ('publish_conflict','returns_exhausted','not_mergeable','checks_timed_out','pull_request_closed',$5))",
        )
        .bind(event.result_id)
        .bind(HOST_REFUSAL_HOLD)
        .bind(cause.code)
        .bind(now)
        .bind(delivery::PR_HEAD_HOLD)
        .bind(detail)
        .execute(&mut **db)
        .await?;
        crate::host_rejection::notify_supervisor(
            db,
            now,
            (intent, Some(event.task_id), event.project_id),
            cause,
        )
        .await?;
        Ok(())
    }

    /// Resolve and lock the task's current result before freezing the operation request.
    /// A catalog refusal needs no operation row; it carries its cause.
    pub async fn prepare<F: Future<Output = Result<i64>>>(
        &self,
        db: &mut PgConnection,
        intent: &Intent,
        root: &str,
        task_version: impl FnOnce(Uuid, Uuid) -> F,
        now: impl FnOnce() -> Result<i64>,
    ) -> Result<std::result::Result<Prepared, Refused>> {
        let (name, input) = (intent.command.name.as_str(), &intent.input);
        // The sealed result event announces the root. A waiting sub-playbook
        // has its own run ID, absent from the outbox's list of destinations.
        let replay = if root.starts_with("event-") && name != "main.sync" {
            external_replay_origin(db, self.namespace, root).await?
        } else {
            None
        };
        let started_by = started_by_task(db, self.namespace, root).await?;
        if let Some(task) = started_by {
            return self.prepare_check_run(db, intent, task, now()?).await;
        }
        let subject = match self.resolve(name, input).await? {
            Ok(subject) => subject,
            Err(reason) => return Ok(Err(refusal(name, reason, catalog_cause(name, reason)))),
        };
        if intent.authority.scope != "project"
            && (subject.project != self.namespace.project_id
                || subject.workspace != self.namespace.workspace_id)
        {
            return Err(Error::Forbidden);
        }
        let (task, latest) = subject
            .result
            .as_ref()
            .map(|(task, facts)| (*task, facts))
            .unzip();
        let current = match &subject.result {
            Some((task, result)) => {
                // The branch and PR contracts name a task. Resolve it once, then
                // retain the exact attempt and report for every operation step.
                let version = task_version(result.workspace_id, *task).await?;
                let ready = result.ready(*task, version);
                if !self.results.lock_current(db, &ready).await? {
                    return Err(Error::Conflict);
                }
                if name == "branch.publish"
                    && sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM delivery_decisions
                         WHERE result_id=$1 AND decision='held' AND reason=$2)",
                    )
                    .bind(ready.result_id)
                    .bind(HOST_REFUSAL_HOLD)
                    .fetch_one(&mut *db)
                    .await?
                {
                    return Err(Error::PublicationHeld);
                }
                Some(ready)
            }
            None => None,
        };
        if let Some((_, announced)) = replay
            && !current.is_some_and(|r| {
                r.task_id == announced.task_id
                    && r.project_id == announced.project_id
                    && r.attempt_id == announced.attempt_id
                    && r.result_id == announced.result_id
            })
        {
            return Err(Error::Conflict);
        }
        // Task 312c8c59: the body describes exactly the result this
        // operation delivers, never the task's latest report of any attempt.
        let text = match (name, task, &current) {
            ("pull_request.open", Some(task), Some(ready)) => Some(
                self.operations
                    .pull_request_text(subject.workspace, task, Some(ready.result_id))
                    .await?,
            ),
            _ => None,
        };
        let limits = if matches!(
            name,
            "pull_request.await_checks"
                | "pull_request.merge"
                | aq_playbook_host::RENUMBER_MIGRATIONS
        ) {
            let (limits, _) = aq_role_settings::delivery_limits(self.pool)
                .await
                .map_err(|_| Error::Unknown)?;
            Some(limits)
        } else {
            None
        };
        let waits = |wanted: &str| limits.filter(|_| name == wanted);
        let target = if matches!(
            name,
            "branch.publish"
                | "pull_request.merge"
                | "pull_request.await_checks"
                | "pull_request.close"
                | aq_playbook_host::RENUMBER_MIGRATIONS
        ) {
            self.operations.target(subject.project).await?
        } else {
            None
        };
        let head = latest.map_or("", |record| record.head.as_str());
        // Task 5e6ef613: an earlier result's finished pull request is retired
        // when the publication is frozen, read from the forge.
        let retired = match (name, task, &target) {
            ("branch.publish", Some(task), Some(target)) if replay.is_none() => {
                match self.operations.commands().await {
                    Some(commands) => {
                        delivery::retirement(self.pool, &commands, target, task, head)
                            .await
                            .map_err(delivery_error)?
                    }
                    None => None,
                }
            }
            _ => None,
        };
        let accepting = Accepting {
            command: name,
            project: subject.project,
            task,
            head,
            subject: crate::host_values::subject(&subject.id, 0),
            text,
            longest_check_wait_ms: waits("pull_request.await_checks")
                .map(|l| l.longest_check_wait_ms),
            pr_head_owner_id: limits.and_then(|l| l.pr_head_owner_id),
            check_log_bytes: limits.map(|l| l.check_log_bytes),
            longest_merge_queue_wait_ms: waits("pull_request.merge")
                .map(|l| l.longest_merge_queue_wait_ms),
            target,
            result_ids: current.map(|r| (r.attempt_id, r.result_id)),
            retired,
            checks_run: false,
        };
        let mut request = match delivery::frozen_request(self.pool, accepting, input, now()?)
            .await
            .map_err(delivery_error)?
        {
            Ok(request) => request,
            Err(reason) => return Ok(Err(refusal(name, reason, catalog_cause(name, reason)))),
        };
        if let Some(ready) = current {
            request["result_ready"] = json!(ready);
        }
        if let Some((operation, _)) = replay {
            request["external_merge_replay"] = json!(operation);
        }
        Ok(Ok(Prepared {
            subject_id: subject.id,
            request,
        }))
    }

    /// A delivery command of a playbook run the task's own agent started
    /// (P34, `playbook_admissions.started_by_task`): it may name only that
    /// task, and is refused while a retained result of the task is still
    /// its to deliver ([`delivery::CheckRunRefusal`] has the rule). `branch.publish` publishes the task
    /// branch's current head, `pull_request.open` opens a draft and
    /// `pull_request.await_checks` waits for the checks of the pull request
    /// head; an accepted wait counts one check run for the task (`work.read`
    /// `check_runs`) unless the last counted run waited on the same published
    /// head. Nothing else is served to such a run.
    async fn prepare_check_run(
        &self,
        db: &mut PgConnection,
        intent: &Intent,
        task: Uuid,
        now: i64,
    ) -> Result<std::result::Result<Prepared, Refused>> {
        let name = intent.command.name.as_str();
        let named = text(&intent.input, "task")?;
        if Uuid::parse_str(named).ok() != Some(task)
            || !matches!(
                name,
                "branch.publish" | "pull_request.open" | "pull_request.await_checks"
            )
        {
            let cause = RefusalCause {
                class: crate::FailureClass::Permanent,
                code: "check_run_unserved",
                detail: format!(
                    "a check run of task {task} may only publish, open a pull request for and \
                     wait on the checks of that task; {name} naming task {named} is not served"
                ),
                required_action: "start the checks playbook with the task's own id; it \
                    serves only branch.publish, pull_request.open and pull_request.await_checks"
                    .into(),
            };
            return Ok(Err(refusal(name, "unknown_task", cause)));
        }
        // Tasks 312c8c59 and 76596966: a retained result that is still the
        // task's to deliver owns its branch and pull request. A check run of
        // the attempt running after it would publish that attempt's head,
        // open a pull request under it and wait on its checks; nothing of it
        // is started, and the refusal names the result and what clears it.
        if let Some(refused) = delivery::check_run_refusal(db, task).await? {
            tracing::warn!(%task, command = name, code = refused.code(), ?refused,
                "a check run is refused: the task has a retained result");
            let class = match refused {
                delivery::CheckRunRefusal::DeliveryRunning { .. } => {
                    crate::FailureClass::Unavailable
                }
                delivery::CheckRunRefusal::RetainedResult { .. } => crate::FailureClass::Permanent,
            };
            let cause = RefusalCause {
                class,
                code: refused.code(),
                detail: refused.detail(),
                required_action: refused.required_action(),
            };
            return Ok(Err(refusal(name, refused.reason(), cause)));
        }
        let (project, workspace) = (self.namespace.project_id, self.namespace.workspace_id);
        let text = match name {
            "pull_request.open" => Some(
                self.operations
                    .pull_request_text(workspace, task, None)
                    .await?,
            ),
            _ => None,
        };
        let limits = match name {
            "pull_request.await_checks" => Some(
                aq_role_settings::delivery_limits(self.pool)
                    .await
                    .map_err(|_| Error::Unknown)?
                    .0,
            ),
            _ => None,
        };
        let accepting = Accepting {
            command: name,
            project,
            task: Some(task),
            head: "",
            subject: crate::host_values::subject(task.to_string(), 0),
            text,
            longest_check_wait_ms: limits.as_ref().map(|l| l.longest_check_wait_ms),
            pr_head_owner_id: limits.as_ref().and_then(|l| l.pr_head_owner_id),
            check_log_bytes: limits.as_ref().map(|l| l.check_log_bytes),
            longest_merge_queue_wait_ms: None,
            target: self.operations.target(project).await?,
            result_ids: None,
            retired: None,
            checks_run: true,
        };
        let request = match delivery::frozen_request(self.pool, accepting, &intent.input, now)
            .await
            .map_err(delivery_error)?
        {
            Ok(request) => request,
            Err(reason) => return Ok(Err(refusal(name, reason, catalog_cause(name, reason)))),
        };
        if name == "pull_request.await_checks" {
            // One run per head: a second wait on the head the last counted
            // run published (a wait that timed out, say) is the same run,
            // until its failed checks are rerun (`pull_request.rerun_checks`
            // clears `check_runs_head`). A wait with no publication on record
            // is counted.
            let head = delivery::published_head(&mut *db, task).await?;
            sqlx::query(
                "UPDATE delivery_pull_requests SET check_runs=check_runs+1,check_runs_head=$2 \
                 WHERE task_id=$1 AND ($2::text IS NULL OR check_runs_head IS DISTINCT FROM $2)",
            )
            .bind(task)
            .bind(head)
            .execute(&mut *db)
            .await?;
        }
        Ok(Ok(Prepared {
            subject_id: task.to_string(),
            request,
        }))
    }

    async fn resolve(
        &self,
        name: &str,
        input: &Value,
    ) -> Result<std::result::Result<Subject, &'static str>> {
        if name == "main.sync" {
            let Ok(project) = Uuid::parse_str(text(input, "project")?) else {
                return Ok(Err("unknown_project"));
            };
            if (project != self.namespace.project_id
                && !(self.installation_routing || cfg!(feature = "scoped_playbooks")))
                || self.operations.target(project).await?.is_none()
            {
                return Ok(Err("unknown_project"));
            }
            return Ok(Ok(Subject {
                id: project.to_string(),
                project,
                workspace: self.namespace.workspace_id,
                result: None,
            }));
        }
        let id = text(input, "task")?;
        if let Ok(task) = Uuid::parse_str(id)
            && let Some(result) = self.results.latest(task).await?
            && (result.project_id == self.namespace.project_id
                || self.installation_routing
                || cfg!(feature = "scoped_playbooks"))
        {
            return Ok(Ok(Subject {
                id: task.to_string(),
                project: result.project_id,
                workspace: result.workspace_id,
                result: Some((task, result)),
            }));
        }
        // These commands lack a refusal outcome. With no known result they do
        // no forge work and complete as closed.
        if matches!(name, "pull_request.await_checks" | "pull_request.close") {
            return Ok(Ok(Subject {
                id: id.to_owned(),
                project: self.namespace.project_id,
                workspace: self.namespace.workspace_id,
                result: None,
            }));
        }
        Ok(Err("unknown_task"))
    }

    /// Probe an existing queue hold before opening the transaction. Reads
    /// against GitHub must not block the task, PR or attempt locks.
    pub async fn dispatch(
        &self,
        operation: Uuid,
        command: &str,
        request: &Value,
        now: impl Fn() -> Result<i64>,
    ) -> Result<Option<Completion>> {
        let probe = self
            .observe_held_merge(operation, command, request, now()?)
            .await?;
        let mut db = crate::bridge_tx(self.pool).await?;
        let answer = self
            .step_probed(&mut db, operation, command, request, probe, now)
            .await?;
        db.commit().await?;
        Ok(answer)
    }

    /// Check the frozen provenance under the attempt lock the result writer uses.
    /// The caller holds the transaction open until this quantum's operation returns.
    pub async fn step(
        &self,
        db: &mut Transaction<'_, Postgres>,
        operation: Uuid,
        command: &str,
        request: &Value,
        now: impl FnOnce() -> Result<i64>,
    ) -> Result<Option<Completion>> {
        self.step_probed(db, operation, command, request, None, now)
            .await
    }

    async fn step_probed(
        &self,
        db: &mut Transaction<'_, Postgres>,
        operation: Uuid,
        command: &str,
        request: &Value,
        probe: Option<HeldMerge>,
        now: impl FnOnce() -> Result<i64>,
    ) -> Result<Option<Completion>> {
        let project = request["project"]
            .as_str()
            .and_then(|p| Uuid::parse_str(p).ok())
            .ok_or(Error::Unknown)?;
        let admission = request["task"]
            .as_str()
            .and_then(|task| task.parse().ok())
            .map(|task| Task { project, task });
        if let Some(task) = admission {
            task.lock(db).await?;
        }
        if let Some(number) = request["pull_request"].as_u64()
            && let Some(completion) = aq_delivery::pull_request_interventions::complete_wait(
                db, project, number, operation, command,
            )
            .await?
        {
            return Ok(Some(completion));
        }
        if command == "pull_request.merge"
            && let Some(detail) = request["obsolete_merge_wait"].as_str()
        {
            return Ok(Some(held_merge::completion(detail.to_owned())));
        }
        let target = self.operations.target(project).await?;
        let commands = self.operations.commands().await;
        let now = now()?;

        let result_required = command != "main.sync"
            && request["started_by_task"].is_null()
            && !(request["task"].is_null()
                && matches!(command, "pull_request.await_checks" | "pull_request.close"));
        let mut guarded_merge = false;
        let mut deferred = false;
        let mut requeue = false;
        if result_required {
            let Ok(origin) = serde_json::from_value::<ResultReady>(request["result_ready"].clone())
            else {
                return Ok(Some(stale_completion(command)));
            };
            // Task a013e310: a merge whose recorded merge already settled its
            // result has nothing left to do, whatever its cleanup still waits on.
            if command == "pull_request.merge"
                && (delivery_decisions::merge_settled(db, operation, origin.result_id).await?
                    || delivery_decisions::merged_elsewhere_settled(db, request, origin.result_id)
                        .await?)
            {
                return Ok(Some(Completion::new("merged", json!({}))));
            }
            let recovered = if command == "pull_request.merge" {
                self.waiting_child_replay(db, operation, request, target.as_ref())
                    .await?
            } else {
                None
            };
            let replay_id = request["external_merge_replay"]
                .as_str()
                .or(recovered.as_deref());
            if let Some(task) = admission {
                if (task.project, task.task) != (origin.project_id, origin.task_id) {
                    return Ok(Some(stale_completion(command)));
                }
                let merging = command == "pull_request.merge";
                let mut revision = Revision {
                    result_id: Some(origin.result_id),
                    ..Revision::default()
                };
                let (mut blocked, queue_hold) = task.gate(db, &revision, merging).await?;
                if merging && queue_hold {
                    if let Some((number, head)) =
                        task.published_revision(db, origin.result_id).await?
                    {
                        revision.pull_request = Some(number);
                        revision.published_head = Some(head);
                    } else if let Some(replay) = replay_id
                        && let Some(proof) =
                            task.external_revision(db, origin.result_id, None).await?
                        && proof.receipt.merge_operation_id.to_string() == replay
                    {
                        // This path can only replay a receipt, never submit a merge.
                        revision.pull_request = Some(proof.receipt.pull_request);
                        revision.published_head = Some(proof.identity.head);
                    }
                    // A queue approval always pins the exact PR and head the
                    // operation will submit, including an AQ refresh.
                    let (active, _) = task.gate(db, &revision, true).await?;
                    blocked = active || revision.published_head.is_none();
                    guarded_merge = !blocked;
                    if guarded_merge
                        && (revision.pull_request != request["pull_request"].as_i64()
                            || revision.published_head.as_deref()
                                != request["pull_request_head"]
                                    .as_str()
                                    .or_else(|| request["expected_head_sha"].as_str()))
                    {
                        return Ok(Some(stale_completion(command)));
                    }
                }
                if blocked {
                    if !self.results.lock_current(db, &origin).await? {
                        return Ok(Some(stale_completion(command)));
                    }
                    if merging
                        && queue_hold
                        && let Some(probe) = probe
                        && probe.matches(&revision, target.as_ref())
                    {
                        return probe.retire(db, operation, &origin, now).await;
                    }
                    if merging
                        && queue_hold
                        && revision.published_head.is_none()
                        && request["delivery_admission_waited"] == true
                        && let Some(target) = &target
                    {
                        return self
                            .retire_external_wait(db, operation, request, target)
                            .await;
                    }
                    if merging && request["delivery_admission_waited"] != true {
                        sqlx::query("UPDATE playbook_host_operations
                                     SET request=request || jsonb_build_object('delivery_admission_waited',true)
                                     WHERE operation_id=$1 AND status='running'")
                            .bind(operation).execute(&mut **db).await?;
                    }
                    return Ok(None);
                }
                deferred = merging
                    && request["delivery_admission_waited"] == true
                    && request["delivery_admission_started"].is_null();
            }
            if let Some(operation) = replay_id {
                if !self.results.lock_current(db, &origin).await? {
                    return Ok(Some(stale_completion(command)));
                }
                let Some(target) = &target else {
                    return Ok(Some(stale_completion(command)));
                };
                let ids = (
                    origin.project_id,
                    origin.task_id,
                    origin.attempt_id,
                    origin.result_id,
                );
                let receipt = aq_delivery::external_merge::replay(db, ids, target)
                    .await
                    .map_err(delivery_error)?;
                // A replay is read-only. The verified merge answers even if
                // the audit still forbids re-enqueueing this head.
                return Ok(Some(
                    receipt
                        .filter(|r| r.operation_id.to_string() == operation)
                        .and_then(|r| {
                            if command == "pull_request.merge" {
                                (request["expected_head_sha"] == r.result_head
                                    && request["pull_request"].as_u64() == Some(r.pull_request))
                                .then(|| Completion::new("merged", json!({})))
                            } else if command == aq_playbook_host::RENUMBER_MIGRATIONS {
                                // Migration preparation is a pre-merge operation.
                                // Never rewrite a branch for an already landed result.
                                (request["result_head"] == r.result_head)
                                    .then(|| Completion::new("passed", json!({})))
                            } else {
                                aq_delivery::external_merge::replay_completion(command, &r)
                            }
                        })
                        .unwrap_or_else(|| stale_completion(command)),
                ));
            }
            // The workspace port loads retained owner facts under the common
            // node→attempt lock order. Fence below before exposing any answer.
            let replay = if matches!(
                command,
                "branch.publish" | "pull_request.open" | "pull_request.await_checks"
            ) {
                self.operations
                    .replay_publication(db, &origin, command)
                    .await?
            } else {
                None
            };
            let enqueue_head = request["pull_request_head"]
                .as_str()
                .or_else(|| request["expected_head_sha"].as_str());
            let merge = if command == "pull_request.merge" {
                // Task 5b1f3e0e: a result whose completion Graph refused is
                // held for its owner. No merge lands it on the target, however
                // the run reached this step (a re-announcement after its
                // facts moved, a replayed or recovered run).
                if let Some(reason) =
                    delivery_decisions::settlement_conflict(db, origin.result_id).await?
                {
                    MergeReadiness::Held(reason)
                } else if let Some(number) = request["pull_request"].as_u64()
                    && aq_delivery::pull_request_interventions::enqueue_blocked(
                        db,
                        project,
                        number,
                        origin.task_id,
                        enqueue_head,
                    )
                    .await?
                {
                    MergeReadiness::Held("supervisor_dequeued")
                } else {
                    self.operations.merge_readiness(db, &origin).await?
                }
            } else {
                MergeReadiness::Proceed
            };
            if !self.results.lock_current(db, &origin).await? {
                return Ok(Some(stale_completion(command)));
            }
            if let Some(receipt) = replay {
                return Ok(Some(receipt));
            }
            match merge {
                MergeReadiness::Proceed => {
                    // Task daa6cfd5: the hold this operation withdrew its
                    // entry for has cleared, at the head it pins.
                    requeue = request["queue_withdrawal"].is_object();
                }
                MergeReadiness::PendingEvidence => return Ok(None),
                MergeReadiness::Held(reason) => {
                    use aq_delivery::queue_withdrawals;
                    // Task 5b1f3e0e: a hold that appears after this operation
                    // enqueued the pull request must take it back out, or the
                    // forge's merge queue lands the held result anyway. Until
                    // the forge confirms, the merge stays pending.
                    if reason != "supervisor_dequeued"
                        && request["queue_enqueue"].is_object()
                        && let Some(pr) = request["pull_request"].as_u64()
                    {
                        let (Some(target), Some(commands)) = (&target, &commands) else {
                            return Ok(None);
                        };
                        if commands.withdraw_from_queue(target, pr).await.is_err() {
                            return Ok(None);
                        }
                        // Task daa6cfd5: GitHub reports the withdrawal as a
                        // manual removal. Record it for supervisors.
                        let enqueue = &request["queue_enqueue"];
                        queue_withdrawals::record(
                            db,
                            &queue_withdrawals::Withdrawal {
                                operation,
                                enqueued_at_ms: enqueue["enqueued_at_ms"].as_i64().unwrap_or(0),
                                project,
                                task: origin.task_id,
                                attempt: origin.attempt_id,
                                result: origin.result_id,
                                task_version: origin.version,
                                pull_request: pr,
                                head: enqueue["head"]
                                    .as_str()
                                    .or(enqueue_head)
                                    .unwrap_or("unknown"),
                                reason,
                                now_ms: now,
                            },
                        )
                        .await?;
                        if queue_withdrawals::transient(reason) {
                            // The operation keeps its pinned head and waits
                            // for the hold to clear. Its withdrawn entry no
                            // longer counts as its own enqueue.
                            sqlx::query(
                                "UPDATE playbook_host_operations
                                 SET request=(request - 'queue_enqueue')
                                     || jsonb_build_object('queue_withdrawal',request->'queue_enqueue')
                                 WHERE operation_id=$1 AND status='running'",
                            )
                            .bind(operation)
                            .execute(&mut **db)
                            .await?;
                            return Ok(None);
                        }
                    } else if request["queue_withdrawal"].is_object() {
                        if queue_withdrawals::transient(reason) {
                            return Ok(None);
                        }
                        if reason != "supervisor_dequeued" {
                            queue_withdrawals::escalate(db, operation, reason).await?;
                        }
                    }
                    delivery_decisions::record(
                        db,
                        &delivery_decisions::Decision {
                            task: origin.task_id,
                            result: origin.result_id,
                            decision: "held",
                            reason: Some(reason),
                            detail: None,
                            update_from_main: None,
                        },
                        now,
                    )
                    .await?;
                    // The catalog's merge outcomes have no hold of their
                    // own; the diagnostic and detail name the real reason.
                    let detail = (reason == "supervisor_dequeued").then(|| {
                        format!(
                            "{}; head {} stays out of the merge queue until a confirmed task.retry requests enqueue",
                            aq_delivery::pull_request_interventions::DEQUEUE_DETAIL,
                            enqueue_head.unwrap_or("unknown"),
                        )
                    });
                    return Ok(Some(Completion {
                        diagnostic: Some(reason),
                        detail,
                        ..Completion::new("not_mergeable", json!({}))
                    }));
                }
                MergeReadiness::AlreadyDelivered => {
                    return Ok(Some(Completion::new("merged", json!({}))));
                }
            }
        }

        let mut timing = Value::Null;
        if deferred
            && let (Some(since), Some(deadline)) = (
                request["queued_since_ms"].as_i64(),
                request["queue_deadline_at_ms"].as_i64(),
            )
        {
            let marker = json!({
                "delivery_admission_waited": false,
                "queued_since_ms": now,
                "queue_deadline_at_ms": now.saturating_add(deadline.saturating_sub(since)),
            });
            sqlx::query(
                "UPDATE playbook_host_operations SET request=request || $2
                         WHERE operation_id=$1 AND status='running'",
            )
            .bind(operation)
            .bind(&marker)
            .execute(self.pool)
            .await?;
            timing = request.clone();
            timing["queued_since_ms"] = marker["queued_since_ms"].clone();
            timing["queue_deadline_at_ms"] = marker["queue_deadline_at_ms"].clone();
        }
        if requeue {
            // Task daa6cfd5: the merge gate's transient hold cleared. Queue
            // events count from now, after the withdrawal, so the next look
            // enqueues the same pinned head once, with a fresh queue wait.
            let mut marker = json!({"queued_since_ms": now});
            if let (Some(since), Some(deadline)) = (
                request["queued_since_ms"].as_i64(),
                request["queue_deadline_at_ms"].as_i64(),
            ) {
                marker["queue_deadline_at_ms"] =
                    json!(now.saturating_add(deadline.saturating_sub(since)));
            }
            let mut tx = self.pool.begin().await?;
            let moved = sqlx::query(
                "UPDATE playbook_host_operations SET request=(request - 'queue_withdrawal') || $2
                 WHERE operation_id=$1 AND status='running' AND request?'queue_withdrawal'",
            )
            .bind(operation)
            .bind(&marker)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if moved == 0 {
                return Ok(None);
            }
            aq_delivery::queue_withdrawals::re_enqueued(&mut tx, operation, now).await?;
            tx.commit().await?;
            if timing.is_null() {
                timing = request.clone();
            }
            if let Some(fields) = timing.as_object_mut() {
                fields.remove("queue_withdrawal");
                fields.remove("queue_enqueue");
            }
            for (key, value) in marker.as_object().into_iter().flatten() {
                timing[key] = value.clone();
            }
        }
        if matches!(
            command,
            "branch.publish" | "branch.renumber_migrations" | "pull_request.open"
        ) && request["delivery_admission_started"].is_null()
        {
            // Commit before any mutation. The task lock still excludes a hold
            // writer, including between the forge reply and host completion.
            sqlx::query("UPDATE playbook_host_operations SET request=request || $2
                         WHERE operation_id=$1 AND status='running' AND NOT request?'delivery_admission_started'")
                .bind(operation).bind(json!({"delivery_admission_started": now})).execute(self.pool).await?;
        }
        let request = if timing.is_null() { request } else { &timing };
        let completion = delivery::run_step(
            self.pool,
            db,
            delivery::DeliveryRuntime {
                service: commands.as_ref(),
                target: target.as_ref(),
            },
            delivery::FrozenCommand::new(operation, command, request)
                .with_hold_approval(guarded_merge),
            now,
        )
        .await
        .map_err(delivery_error)?;
        if completion
            .as_ref()
            .is_some_and(|c| c.diagnostic == Some(delivery::PR_HEAD_HOLD))
            && let Ok(origin) =
                serde_json::from_value::<ResultReady>(request["result_ready"].clone())
        {
            let held = delivery_decisions::record(
                db,
                &delivery_decisions::Decision {
                    task: origin.task_id,
                    result: origin.result_id,
                    decision: "held",
                    reason: Some(delivery::PR_HEAD_HOLD),
                    detail: None,
                    update_from_main: None,
                },
                now,
            )
            .await?;
            if !held {
                // A replay can encounter another head change while recovering
                // an earlier delivery hold. Preserve unrelated owner holds.
                sqlx::query(
                    "UPDATE delivery_decisions SET reason=$2,decided_at_ms=$3
                     WHERE result_id=$1 AND decision='held'
                     AND reason IN ('publish_conflict','returns_exhausted','not_mergeable','checks_timed_out','pull_request_closed')",
                )
                .bind(origin.result_id)
                .bind(delivery::PR_HEAD_HOLD)
                .bind(now)
                .execute(&mut **db)
                .await?;
            }
        }
        Ok(completion)
    }
}

/// The task whose agent started the playbook run `root` (`None` for an event
/// or owner run).
pub async fn started_by_task(
    db: &mut PgConnection,
    namespace: &Namespace,
    root: &str,
) -> Result<Option<Uuid>> {
    if root.starts_with("event-") {
        return Ok(None);
    }
    Ok(sqlx::query_scalar::<_, Option<Uuid>>(
        "SELECT started_by_task FROM playbook_admissions
         WHERE namespace_id=$1 AND generation=$2 AND receipt->>'run_id'=$3",
    )
    .bind(namespace.namespace_id)
    .bind(namespace.generation)
    .bind(root)
    .fetch_optional(db)
    .await?
    .flatten())
}

/// The answer to a command that cannot start, and why. Waiting for checks
/// and closing have no refusal in any catalog: there is nothing to wait for
/// or close, and only the cause tells why.
fn refusal(command: &str, reason: &str, cause: RefusalCause) -> Refused {
    let answer = match command {
        "pull_request.await_checks" | "pull_request.close" => HostResult {
            outcome: "closed".into(),
            output: json!({}),
        },
        _ => delivery_decisions::refused(reason),
    };
    Refused { answer, cause }
}

/// The cause of a catalog refusal `reason` the host gave `command` before
/// any operation started, other than a check run's own refusals.
fn catalog_cause(command: &str, reason: &'static str) -> RefusalCause {
    let required_action = match reason {
        "unknown_task" => {
            "none for this run: delivery serves a task once an attempt that holds it retained \
             a result in this project; check task.delivery.show and the task's latest result"
        }
        "unknown_project" => {
            "bind the project to a delivery target (project.<id>.binding), or name a project \
             this namespace delivers"
        }
        "no_branch" => {
            "none for this run: the task's result has no pushed head to publish; delivery \
             publishes the next result that has one"
        }
        _ => "read the command's refusal reason in the delivery catalog; no operation was started",
    };
    RefusalCause {
        class: crate::FailureClass::Permanent,
        code: reason,
        detail: format!("{command} was refused with {reason} before any operation started"),
        required_action: required_action.into(),
    }
}

fn stale_completion(command: &str) -> Completion {
    match command {
        "pull_request.await_checks" => Completion::new("timeout", json!({})),
        "pull_request.close" => Completion::closed(),
        "branch.publish" => Completion::refused("no_branch"),
        "pull_request.open" => Completion::refused("unknown_task"),
        _ => Completion::refused("head_changed"),
    }
}

fn delivery_error(error: aq_delivery::DeliveryError) -> Error {
    match error {
        aq_delivery::DeliveryError::InvalidInput(_) => Error::Invalid,
        _ => Error::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_playbook_host::{ASYNC_DELIVERY_COMMANDS, model::Registry};

    /// An answer outside its command's contract becomes an unknown outcome,
    /// and the run waits on it. Reads the refusal reasons out of the delivery
    /// adapters' source, so a new one is checked without being listed here.
    #[test]
    fn every_delivery_refusal_is_in_every_vendored_catalog() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let catalogs: Vec<Registry> = std::fs::read_dir(format!("{root}/vendor"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.starts_with("aq-host-catalog-") && path.is_dir()
            })
            .map(|path| std::fs::read(path.join("registry.json")).unwrap())
            .map(|bytes| serde_json::from_slice(&bytes).unwrap())
            .collect();
        let fits = |command: &str, outcome: &str, output: &Value| {
            let mut contracts = (catalogs.iter())
                .filter_map(|catalog| catalog.commands.get(command))
                .peekable();
            assert!(contracts.peek().is_some(), "{command} is in no catalog");
            contracts.all(|contract| {
                (contract.outcomes.get(outcome)).is_some_and(|o| o.validate(output).is_ok())
            })
        };

        for command in ASYNC_DELIVERY_COMMANDS {
            let reason = match command {
                "main.sync" => "unknown_project",
                _ => "unknown_task",
            };
            let early = refusal(command, reason, catalog_cause(command, reason)).answer;
            assert!(fits(command, &early.outcome, &early.output), "{command}");
            let mut answers = vec![delivery::without_target(command)];
            answers.extend(delivery::without_delivery(command));
            if command != "main.sync" {
                answers.push(delivery::Step::Done(stale_completion(command)));
            }
            for answer in answers {
                if let delivery::Step::Done(c) = answer {
                    assert!(fits(command, c.outcome, &c.output), "{command}: {c:?}");
                }
            }
        }

        let decisions = ["work.complete", "work.return"].as_slice();
        let forge = [&ASYNC_DELIVERY_COMMANDS[..], &["pull_request.rerun_checks"]].concat();
        let adapters = "aq-server/src/playbooks/host_adapters";
        for (file, commands) in [
            ("aq-playbook-domain/src/delivery_decisions.rs", decisions),
            (&format!("{adapters}/delivery_decisions.rs"), decisions),
            (&format!("{adapters}/routing.rs"), &["work.read"]),
            (&format!("{adapters}/delivery_commands.rs"), &forge),
            (&format!("{adapters}/delivery_repairs.rs"), &forge),
            ("aq-playbook-domain/src/delivery_runs.rs", &forge),
            ("aq-delivery/src/commands.rs", &forge),
            ("aq-delivery/src/commands/host.rs", &forge),
            ("aq-delivery/src/commands/renumber.rs", &forge),
            ("aq-delivery/src/commands/requeue.rs", &forge),
            ("aq-delivery/src/commands/run.rs", &forge),
            ("aq-delivery/src/pull_request_interventions.rs", &forge),
            ("aq-delivery/src/result_guard.rs", &forge),
            ("aq-delivery/src/retained_publication.rs", &forge),
        ] {
            let source = std::fs::read_to_string(format!("{root}/crates/{file}")).unwrap();
            let reasons: Vec<&str> = ["efused(", "Err("]
                .iter()
                .flat_map(|call| source.split(call).skip(1))
                .filter_map(|rest| rest.trim_start().strip_prefix('"')?.split('"').next())
                .filter(|r| r.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
                .collect();
            assert!(
                !reasons.is_empty(),
                "{file} has no refusal: update this list"
            );
            for reason in reasons {
                let output = &json!({"reason": reason, "reference": "t",
                    "subject": {"id": "t", "revision": 1}});
                let bare = &json!({"reason": reason});
                assert!(
                    (commands.iter())
                        .any(|c| fits(c, "refused", bare) || fits(c, "refused", output)),
                    "{file}: no catalog contract of {commands:?} allows {reason:?}"
                );
            }
        }
    }
}
