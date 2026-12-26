//! Host catalog 2.3.0 (Epic 0, spec 0016 section 6.2): `work.complete`,
//! `work.return`, `work.hold` and `supervisor.notify`, with the pure parts
//! and the rows in `aq_playbook_domain::delivery_decisions`.
//!
//! `work.complete` and `work.return` are two-phase: the `pending` intent row
//! commits, then the server's settlement runs (`complete_by_playbook`,
//! `return_by_playbook`: their fences, and claim release only on a validated
//! Graph receipt), then the decision and the final intent row. A lost answer
//! leaves the intent pending; a resumed dispatch replays the settlement,
//! which is idempotent per result. `work.hold` and `supervisor.notify` have
//! no external effect: their rows commit with the final intent row.
use super::*;
use aq_playbook_domain::{
    delivery_decisions::{self as decisions, Named, Settled},
    delivery_runs,
    delivery_store::Latest,
};
pub use decisions::DeliverySettlement;

/// Production port: the server's automatic settlement.
pub struct ServerSettlement(pub crate::AppState);
#[async_trait::async_trait]
impl DeliverySettlement for ServerSettlement {
    async fn complete(&self, result: Uuid) -> Result<Settled> {
        use crate::profiled_execution::settlement::complete_by_playbook as complete;
        let settled = complete(&self.0, result).await;
        settled.map_err(|e| pending("work.complete", result, e))
    }
    async fn send_back(&self, result: Uuid, reason: &str) -> Result<Settled> {
        if repair_return(reason)
            && super::delivery_repairs::supported(&self.0)
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM delivery_repairs WHERE original_result=$1)",
            )
            .bind(result)
            .fetch_one(&self.0.store.pool)
            .await?
        {
            return Ok(Settled::Stale);
        }
        use crate::profiled_execution::settlement::return_by_playbook as send_back;
        let settled = send_back(&self.0, result, reason).await;
        settled.map_err(|e| pending("work.return", result, e))
    }
    async fn unsettled_merge(&self, task: Uuid, result: Uuid, now_ms: i64) -> Result<()> {
        let mut tx = self.0.store.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,224))")
            .bind(result.to_string())
            .execute(&mut *tx)
            .await?;
        let (project, merge, reason): (Uuid, Uuid, String) = sqlx::query_as("SELECT m.project_id,m.operation_id,COALESCE(d.reason,'settlement pending') FROM delivery_merge_evidence m LEFT JOIN delivery_decisions d ON d.result_id=m.result_id WHERE m.result_id=$1 ORDER BY m.observed_at_ms LIMIT 1")
            .bind(result).fetch_one(&mut *tx).await?;
        let key = decisions::notify_key(&format!("verified_merge_unsettled/{result}"))?;
        if !decisions::told(&mut tx, project, &key).await? {
            // A merge that does not verify the retained result never settles
            // it: name what differs instead of an unexplained pending state.
            let body = match decisions::merge_mismatch(&mut tx, task, result).await? {
                Some(m) if m.retained_head.as_deref() != Some(m.merged_head.as_str()) => format!(
                    "Merge receipt {} of pull request #{} cannot settle task {task}, result {result}: the merged head {} does not match the retained result head {}. The result stays held (current delivery reason: {reason}); report the merge of the exact retained head, or decide the task as its owner.",
                    m.operation_id,
                    m.pull_request,
                    m.merged_head,
                    m.retained_head.as_deref().unwrap_or("(unknown)"),
                ),
                Some(m) => format!(
                    "Merge receipt {} of pull request #{} cannot settle task {task}, result {result}: it does not match the retained result's project, repository or protected target branch. The result stays held (current delivery reason: {reason}).",
                    m.operation_id, m.pull_request,
                ),
                None => format!(
                    "Verified merge receipt {merge} could not settle task {task}, result {result} (current delivery reason: {reason}). Inspect the current owner, scope or settlement gate; delivery reconciliation will retry."
                ),
            };
            let message = crate::agent_access::supervisor_conversation::system_message_in(
                &mut tx,
                Some(project),
                &body,
                now_ms as u64,
            )
            .await
            .map_err(|_| Error::Unknown)?;
            decisions::record_told(&mut tx, project, &key, message, now_ms).await?;
        }
        tx.commit().await?;
        Ok(())
    }
    async fn release_unavailable_source(&self, owner: Uuid) -> Result<Vec<Uuid>> {
        crate::profiled_execution::disposition::expire_unavailable(&self.0, owner)
            .await
            .map_err(|error| pending("source custody reconciliation", owner, error))
    }
    async fn repair_holds(&self) -> Result<Vec<Uuid>> {
        if !super::delivery_repairs::supported(&self.0) {
            return Ok(Vec::new());
        }
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT r.original_result FROM delivery_repairs r
             JOIN delivery_decisions d ON d.result_id=r.original_result AND d.decision='held'",
        )
        .fetch_all(&self.0.store.pool)
        .await?)
    }
    /// Task 706e4c5a: [`aq_delivery::commands::open_after_closed_pull_request`]
    /// for each held result, at its project's current target. One result's
    /// failure is logged and does not stop the others; the next pass retries it.
    async fn reopen_closed_pull_requests(&self, now_ms: i64) -> Result<Vec<Uuid>> {
        use super::delivery_commands::{DeliveryOps, ServerDelivery};
        use aq_delivery::commands::{closed_pull_request_holds, open_after_closed_pull_request};
        let pool = &self.0.store.pool;
        let holds = closed_pull_request_holds(pool, CLOSED_PULL_REQUEST_BATCH)
            .await
            .map_err(|error| {
                tracing::warn!(?error, "closed pull request holds not read");
                Error::Unknown
            })?;
        if holds.is_empty() {
            return Ok(Vec::new());
        }
        let operations = ServerDelivery::new(self.0.clone());
        let Some(delivery) = operations.commands().await else {
            return Ok(Vec::new());
        };
        let mut cleared = Vec::new();
        for hold in holds {
            let Ok(Some(target)) = operations.target(hold.project_id).await else {
                continue;
            };
            let identity = {
                let mut conn = pool.acquire().await?;
                aq_delivery::retained_publication::identity(
                    &mut conn,
                    hold.project_id,
                    hold.report_id,
                    &hold.revision,
                    hold.repository_id,
                )
                .await
            };
            let receipt = match identity {
                Ok(id) => {
                    open_after_closed_pull_request(
                        pool,
                        &delivery,
                        &target,
                        &id,
                        hold.previous_pull_request,
                        now_ms,
                    )
                    .await
                }
                Err(error) => Err(error),
            };
            match receipt {
                Ok(receipt) if receipt["state"] == "opened" => {
                    tracing::info!(result = %hold.report_id, previous = hold.previous_pull_request,
                        number = %receipt["number"], "fresh pull request opened for a closed one");
                    cleared.push(hold.report_id);
                }
                Ok(receipt) => tracing::info!(result = %hold.report_id,
                    previous = hold.previous_pull_request, reason = %receipt["reason"],
                    "no fresh pull request for a closed one"),
                Err(error) => tracing::warn!(result = %hold.report_id, ?error,
                    "fresh pull request for a closed one deferred"),
            }
        }
        Ok(cleared)
    }
}
/// Held results [`ServerSettlement::reopen_closed_pull_requests`] takes per pass.
const CLOSED_PULL_REQUEST_BATCH: i64 = 8;
fn repair_return(reason: &str) -> bool {
    matches!(reason, "checks_failed" | "merge_conflict")
}

/// Holds a refused return does not replace: each waits for its own server
/// condition or command.
const KEPT_HOLDS: [&str; 6] = [
    "supervisor_dequeued",
    decisions::NOT_DELIVERABLE,
    decisions::OWNER_DRAFT,
    decisions::PR_IN_MERGE_QUEUE,
    decisions::ACTORLESS_LINEAGE,
    aq_delivery::retained_publication::HOST_REFUSAL_HOLD,
];
fn pending(command: &str, result: Uuid, error: crate::error::AppError) -> Error {
    tracing::warn!(command, %result, ?error, "playbook decision remains pending");
    Error::Unknown
}

fn decision_subject(input: &Value) -> Result<(Uuid, Uuid)> {
    let id = |field| Uuid::parse_str(text(input, field)?).map_err(|_| Error::Invalid);
    Ok((id("task")?, id("result_id")?))
}

impl Service {
    /// What `input` names, with a resultless task told apart by the Graph.
    async fn named(&self, intent: &Intent) -> Result<std::result::Result<(Uuid, Latest), &str>> {
        let own = (self.workspace_id(), self.project_id());
        let routing = self.installation_routing || cfg!(feature = "scoped_playbooks");
        Ok(
            match decisions::named(&*self.delivery, &intent.input, own, routing).await? {
                Named::Latest { task, latest } => {
                    self.check_target(intent, (latest.workspace_id, latest.project_id))?;
                    Ok((task, latest))
                }
                Named::Refused(reason) => Err(reason),
                Named::Resultless(task) => match self.ports()?.graph.node(own.0, task).await? {
                    Some(_) => Err("unknown_result"),
                    None => Err("unknown_task"),
                },
            },
        )
    }

    /// `work.complete` and `work.return`.
    pub(in crate::playbooks) async fn work_decide(
        &self,
        owner: &RuntimeOwner,
        command: HostIntent<'_>,
        retained_only: bool,
    ) -> Result<HostResult> {
        let id = command.grant;
        let intent = command.intent;
        let input = &intent.input;
        let (mut tx, stage, identity) = self.begin(Some(owner), command).await?;
        let subject = match stage.ok_or(Error::Unknown)? {
            Stage::Retained(result) => {
                tx.commit().await?;
                return Ok(result);
            }
            // The same input as the pending row's (the identity binds it).
            Stage::Pending(_) => {
                tx.commit().await?;
                decision_subject(input)?
            }
            Stage::Fresh if retained_only => return Err(Error::Unknown),
            Stage::Fresh => {
                let early = self.pending_decision(&mut tx, intent).await?;
                let named = match early {
                    Ok(named) => named,
                    Err(answer) => {
                        let settled = self.settle_fresh(tx, command.retained(&identity), answer);
                        return settled.await;
                    }
                };
                self.record(
                    &mut tx,
                    command.retained(&identity),
                    EffectReceipt::new(PENDING, input),
                )
                .await?;
                self.commit_fresh(tx, id, intent).await?;
                named
            }
        };
        let answer = decisions::settle(
            &*self.settlement,
            &self.pool,
            || self.now(),
            &intent.command.name,
            input,
            subject,
        )
        .await?;
        self.finish(intent, &identity, answer).await
    }

    /// Preserve an active repair's recheck. Another refused return holds the
    /// result for policy under its current facts: delivery decides again when
    /// they move, or on `task.retry`. Record the wake on the refusing effect.
    pub(super) async fn hold_refused_return(
        &self,
        db: &mut PgConnection,
        input: &Value,
        receipt: &mut Value,
    ) -> Result<()> {
        let (task, result) = decision_subject(input)?;
        if input["reason"].as_str().is_some_and(repair_return)
            && self.host.as_ref().is_some_and(|host| super::delivery_repairs::supported(&host.state))
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM delivery_repairs WHERE original_result=$1 AND original_task=$2)",
            ).bind(result).bind(task).fetch_one(&mut *db).await?
        {
            receipt["return_hold"] = json!({
                "task_id": task,
                "result_id": result,
                "wake_condition": "checks recover or an owner resolves the delivery hold",
            });
            return Ok(());
        }
        let latest = self.delivery.latest_in(db, task).await?;
        let facts = match latest.filter(|l| l.result_id == result) {
            Some(l) => {
                let at = (l.workspace_id, l.project_id, task);
                let ops = self.ports()?.delivery_ops.as_ref();
                aq_playbook_domain::delivery_store::hold_digest(db, ops, at, "policy").await?
            }
            None => String::new(),
        };
        let held = sqlx::query(
            "INSERT INTO delivery_decisions AS d (result_id,task_id,decision,reason,decided_at_ms,facts_digest)
             VALUES ($1,$2,'held','policy',$3,$5)
             ON CONFLICT (result_id) DO UPDATE SET reason='policy',facts_digest=EXCLUDED.facts_digest,
               decided_at_ms=CASE WHEN d.reason='policy' THEN d.decided_at_ms ELSE EXCLUDED.decided_at_ms END
             WHERE d.task_id=EXCLUDED.task_id AND d.decision='held'
               AND (d.reason=ANY($4)) IS NOT TRUE",
        )
        .bind(result)
        .bind(task)
        .bind(self.now()?)
        .bind(&KEPT_HOLDS[..])
        .bind(facts)
        .execute(db)
        .await?;
        if held.rows_affected() == 1 {
            receipt["return_hold"] = json!({
                "task_id": task,
                "result_id": result,
                "owner_user_id": self.namespace.owner_user_id,
                "wake_condition": "its facts change or task.retry",
            });
        }
        Ok(())
    }

    /// The answer to a lost `work.complete` or `work.return` that needs no
    /// settlement: its result is decided already (a recorded merge can
    /// complete the task first), or is not the task's latest. It changes
    /// nothing, so recovery gives it whatever the command's deadline.
    pub(super) async fn decided(
        &self,
        db: &mut PgConnection,
        intent: &Intent,
    ) -> Result<Option<HostResult>> {
        let name = intent.command.name.as_str();
        if !matches!(name, "work.complete" | "work.return") {
            return Ok(None);
        }
        match self.named(intent).await {
            Ok(Ok((_, latest))) => {
                let decided = decisions::decision(db, latest.result_id).await?;
                Ok(decisions::already(name, decided.as_deref()))
            }
            Ok(Err(reason)) => Ok(Some(decisions::refused(reason))),
            // Not this grant's target: the command is closed at its deadline.
            Err(Error::Forbidden) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn pending_decision(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        intent: &Intent,
    ) -> Result<std::result::Result<(Uuid, Uuid), HostResult>> {
        let (task, latest) = match self.named(intent).await? {
            Ok(named) => named,
            Err(reason) => return Ok(Err(decisions::refused(reason))),
        };
        let decided = decisions::decision(tx, latest.result_id).await?;
        if let Some(answer) = decisions::already(&intent.command.name, decided.as_deref()) {
            return Ok(Err(answer));
        }
        if !self.lock_named_result(tx, task, &latest).await? {
            return Ok(Err(decisions::refused("stale_result")));
        }
        Ok(Ok((task, latest.result_id)))
    }
    async fn lock_named_result(
        &self,
        tx: &mut PgConnection,
        task: Uuid,
        latest: &Latest,
    ) -> Result<bool> {
        let version = self
            .delivery_task_version(latest.workspace_id, task)
            .await?;
        self.delivery
            .lock_current(tx, &latest.ready(task, version))
            .await
    }

    /// `work.hold`: the hold on the task's latest result, unless a decision
    /// is on it already. A stale hold fails through the host error path:
    /// reporting `held` would allow its following notification to run.
    pub(super) async fn work_hold(
        &self,
        owner: &RuntimeOwner,
        command: HostIntent<'_>,
        detail: Option<&str>,
    ) -> Result<HostResult> {
        let intent = command.intent;
        let (mut tx, stage, identity) = self.begin(Some(owner), command).await?;
        if let Some(retained) = Self::single_phase(stage)? {
            tx.commit().await?;
            return Ok(retained);
        }
        let (task, latest) = match self.named(intent).await? {
            Ok(named) => named,
            Err("stale_result") => return Err(Error::Conflict),
            Err(_) => return Err(Error::Invalid),
        };
        if !self.lock_named_result(&mut tx, task, &latest).await? {
            return Err(Error::Conflict);
        }
        #[cfg(feature = "scoped_playbooks")]
        let detail = detail.or_else(|| intent.input["detail"].as_str());
        let at = (latest.workspace_id, latest.project_id, task);
        let ops = self.ports()?.delivery_ops.as_ref();
        let reason = intent.input["reason"].as_str().unwrap_or_default();
        let facts =
            aq_playbook_domain::delivery_store::hold_digest(&mut tx, ops, at, reason).await?;
        decisions::hold(
            &mut tx,
            (task, latest.result_id),
            (&intent.input, &facts),
            detail,
            self.now()?,
        )
        .await?;
        use crate::routing::result_reviews::{NOT_MET, PARTIAL, record};
        let reason = text(&intent.input, "reason")?;
        if matches!(reason, PARTIAL | NOT_MET) {
            record(
                &mut tx,
                latest.result_id,
                reason,
                self.operation(intent)?,
                self.now()?,
            )
            .await?;
        }
        (self.settle_fresh(tx, command.retained(&identity), decisions::held())).await
    }

    /// `supervisor.notify`: `text` to the project's supervisor conversation
    /// (the global one when the project has none), as the fixed system
    /// sender, once per (project, identity). The once-only row and the
    /// message commit with the final intent row. The project is the
    /// namespace's, or any bound project with installation routing.
    pub(super) async fn supervisor_notify(
        &self,
        owner: &RuntimeOwner,
        command: HostIntent<'_>,
    ) -> Result<HostResult> {
        let intent = command.intent;
        let (mut tx, stage, identity) = self.begin(Some(owner), command).await?;
        if let Some(retained) = Self::single_phase(stage)? {
            tx.commit().await?;
            return Ok(retained);
        }
        let input = &intent.input;
        let project = Uuid::parse_str(text(input, "project")?).map_err(|_| Error::Invalid)?;
        self.check_target(intent, (self.workspace_id(), project))?;
        self.authorize_notification_project(project).await?;
        let origin = delivery_runs::origin(&mut tx, &self.namespace, &intent.run).await?;
        let (key, body) =
            decisions::notification(&mut tx, self.delivery.as_ref(), origin, project, input)
                .await?;
        let told = decisions::told(&mut tx, project, &key).await?;
        if !told {
            let now = self.now()?;
            let at = u64::try_from(now).map_err(|_| Error::Invalid)?;
            use crate::agent_access::supervisor_conversation::{system_message_in, system_wait_in};
            let wakes = decisions::notification_wakes(&mut tx, origin).await?;
            let message = if wakes {
                system_message_in(&mut tx, Some(project), &body, at).await
            } else {
                system_wait_in(&mut tx, Some(project), &body, at).await
            };
            let message = message.map_err(|error| match error {
                crate::error::AppError::BadRequest(_) => Error::Invalid,
                crate::error::AppError::Maintenance(_) => Error::Overloaded,
                _ => Error::Unknown,
            })?;
            decisions::record_told(&mut tx, project, &key, message, now).await?;
        }
        let answer = decisions::notified(told);
        (self.settle_fresh(tx, command.retained(&identity), answer)).await
    }

    async fn authorize_notification_project(&self, project: Uuid) -> Result<()> {
        if project == self.project_id() {
            return Ok(());
        }
        if (self.installation_routing || cfg!(feature = "scoped_playbooks"))
            && self.delivery.bound(project).await?
        {
            return Ok(());
        }
        Err(Error::Forbidden)
    }

    /// A single-phase command's retained answer, or `None` for a fresh one.
    /// It never leaves a pending row.
    pub(super) fn single_phase(stage: Option<Stage>) -> Result<Option<HostResult>> {
        match stage.ok_or(Error::Unknown)? {
            Stage::Retained(result) => Ok(Some(result)),
            Stage::Pending(_) => Err(Error::Unknown),
            Stage::Fresh => Ok(None),
        }
    }
}
