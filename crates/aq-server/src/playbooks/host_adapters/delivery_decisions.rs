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
        use crate::profiled_execution::settlement::return_by_playbook as send_back;
        let settled = send_back(&self.0, result, reason).await;
        settled.map_err(|e| pending("work.return", result, e))
    }
    async fn merged_elsewhere(&self, result: Uuid, owner: Uuid) -> Result<bool> {
        crate::profiled_execution::human_results::record_task_branch_merge(&self.0, result, owner)
            .await
            .map_err(|e| pending("hold expiry", result, e))
    }
    async fn release_unavailable_source(&self, owner: Uuid) -> Result<Vec<Uuid>> {
        crate::profiled_execution::disposition::expire_unavailable(&self.0, owner)
            .await
            .map_err(|error| pending("source custody reconciliation", owner, error))
    }
    async fn release_stopped(&self, owner: Uuid, cutoff_ms: i64) -> Result<Vec<Uuid>> {
        crate::profiled_execution::disposition::expire(&self.0, owner, cutoff_ms)
            .await
            .map_err(|error| {
                tracing::warn!(?error, "expired stopped attempts not released");
                Error::Unknown
            })
    }
}
fn pending(command: &str, result: Uuid, error: crate::error::AppError) -> Error {
    tracing::warn!(command, %result, ?error, "playbook decision remains pending");
    Error::Unknown
}

impl Service {
    /// What `input` names, with a resultless task told apart by the Graph.
    async fn named(&self, input: &Value) -> Result<std::result::Result<(Uuid, Uuid), &str>> {
        let own = (self.workspace_id(), self.project_id());
        let routing = self.installation_routing || cfg!(feature = "scoped_playbooks");
        Ok(
            match decisions::named(&*self.delivery, input, own, routing).await? {
                Named::Latest { task, result } => Ok((task, result)),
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
                let id = |field| Uuid::parse_str(text(input, field)?).map_err(|_| Error::Invalid);
                (id("task")?, id("result_id")?)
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
        if intent.command.name == "work.return" && answer.outcome == "refused" {
            // A refused return cannot release this attempt. Hand it to the owner
            // once; the policy hold also removes it from result-ready dispatch
            // and from automatic hold expiry. Preserve final decisions.
            let mut tx = self.tx().await?;
            let detail = format!(
                "work.return refused: {}. Owner: {}. Wake condition: owner task.retry authorized.",
                answer.output["reason"].as_str().unwrap_or("unknown"),
                self.namespace.owner_user_id,
            );
            decisions::record(
                &mut tx,
                &decisions::Decision {
                    task: subject.0,
                    result: subject.1,
                    decision: "held",
                    reason: Some("policy"),
                    detail: Some(&detail),
                    update_from_main: None,
                },
                self.now()?,
            )
            .await?;
            // A prior temporary hold must not keep its automatic wake after a
            // refused return. Promote it once; replays retain the first detail.
            sqlx::query("UPDATE delivery_decisions SET reason='policy',detail=$2,decided_at_ms=$3 WHERE result_id=$1 AND task_id=$4 AND decision='held' AND ((reason=ANY($5)) IS NOT TRUE OR reason='returns_exhausted' OR (reason='policy' AND detail IS NULL))")
                .bind(subject.1).bind(&detail).bind(self.now()?).bind(subject.0)
                .bind(&decisions::OWNER_GATED_HOLDS[..])
                .execute(&mut *tx).await?;
            tx.commit().await?;
        }
        self.finish(intent, &identity, answer).await
    }

    async fn pending_decision(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        intent: &Intent,
    ) -> Result<std::result::Result<(Uuid, Uuid), HostResult>> {
        let input = &intent.input;
        let origin = delivery_runs::origin(tx, &self.namespace, &intent.run).await?;
        if origin.is_some_and(|o| !o.names_result(input)) {
            return Ok(Err(decisions::refused("stale_result")));
        }
        let named = match self.named(input).await? {
            Ok(named) => named,
            Err(reason) => return Ok(Err(decisions::refused(reason))),
        };
        let decided = decisions::decision(tx, named.1).await?;
        Ok(decisions::already(&intent.command.name, decided.as_deref()).map_or(Ok(named), Err))
    }

    /// `work.hold`: the hold on the task's latest result, unless a decision
    /// is on it already. A stale hold fails through the host error path:
    /// reporting `held` would allow its following notification to run.
    pub(super) async fn work_hold(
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
        let origin = delivery_runs::origin(&mut tx, &self.namespace, &intent.run).await?;
        decisions::fence_hold(&mut tx, self.delivery.as_ref(), origin, &intent.input).await?;
        let named = self.named(&intent.input).await?;
        decisions::hold(&mut tx, named, &intent.input, self.now()?).await?;
        let held = decisions::held();
        (self.settle_fresh(tx, command.retained(&identity), held)).await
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
        self.authorize_notification_project(project).await?;
        let origin = delivery_runs::origin(&mut tx, &self.namespace, &intent.run).await?;
        let (key, body) =
            decisions::notification(&mut tx, self.delivery.as_ref(), origin, project, input)
                .await?;
        let told = decisions::told(&mut tx, project, &key).await?;
        if !told {
            let now = self.now()?;
            let at = u64::try_from(now).map_err(|_| Error::Invalid)?;
            use crate::agent_access::supervisor_conversation::system_message_in;
            let message = system_message_in(&mut tx, Some(project), &body, at);
            let message = message.await.map_err(|error| match error {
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
    fn single_phase(stage: Option<Stage>) -> Result<Option<HostResult>> {
        match stage.ok_or(Error::Unknown)? {
            Stage::Retained(result) => Ok(Some(result)),
            Stage::Pending(_) => Err(Error::Unknown),
            Stage::Fresh => Ok(None),
        }
    }
}
