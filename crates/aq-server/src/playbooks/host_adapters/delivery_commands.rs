//! Host catalog 2.3.0 asynchronous delivery commands (Epic 0, spec 0016
//! section 6.2): `main.sync`, `branch.publish`, `pull_request.open`,
//! `pull_request.await_checks`, `pull_request.merge` and `pull_request.close`.
//!
//! Each command records one durable intent (`playbook_effects` row `accepted`
//! plus one `playbook_host_operations` row `running`) and answers
//! `accepted {handle}`. The driver runs the operations off the dispatch path
//! (`collect_delivery_operations`), and each completes exactly once, by the
//! sealed `aq.delivery.completed` event committed with its retained completion
//! (`complete_operation`). Every effect is idempotent under the operation's id
//! (aq-git) or its expected head (GitHub). The mechanism, the frozen request
//! and the facts it records are `aq_delivery::commands`; this module only does
//! the operation bookkeeping and decides nothing about a result.
use super::*;
use aq_delivery::commands::{self as delivery, Delivery, DeliveryTarget, GitTarget};
use aq_playbook_domain::{
    delivery_runs::{self, DeliveryRuns},
    review_domain::DELIVERY_COMMANDS,
};
pub use delivery_runs::DeliveryOps;

/// Production port: the project bindings, the onboarding record, the
/// configured GitHub App and the aq-git socket.
pub struct ServerDelivery {
    state: crate::AppState,
    commands: tokio::sync::OnceCell<Option<Delivery>>,
}
impl ServerDelivery {
    pub fn new(state: crate::AppState) -> Self {
        Self {
            state,
            commands: Default::default(),
        }
    }
}
impl ServerDelivery {
    /// The merge of exactly `origin`'s result that an owner or the project
    /// supervisor recorded after it merged outside delivery
    /// (`result.delivery.merged`), at the project's current target.
    async fn external_merge(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        origin: &aq_playbook_domain::host10::ResultReady,
    ) -> Result<Option<aq_delivery::external_merge::Recorded>> {
        let Some(target) = self.target(origin.project_id).await? else {
            return Ok(None);
        };
        let result = (
            origin.project_id,
            origin.task_id,
            origin.attempt_id,
            origin.result_id,
        );
        aq_delivery::external_merge::replay(tx, result, &target)
            .await
            .map_err(|_| Error::Unknown)
    }
}

#[async_trait::async_trait]
impl DeliveryOps for ServerDelivery {
    async fn task_input(
        &self,
        db: &mut PgConnection,
        workspace: Uuid,
        task: Uuid,
    ) -> Result<Option<String>> {
        use aq_playbook_domain::delivery_input;
        let Some(runtime) = self.state.agent_access.clone() else {
            return Ok(None);
        };
        let graph = super::GatewayGraph(runtime);
        let (Ok(Some(node)), Ok(context)) = (
            super::WorkGraph::node(&graph, workspace, task).await,
            super::WorkGraph::dependencies(&graph, workspace, task).await,
        ) else {
            return Ok(None);
        };
        let blockers = delivery_input::blockers(&context, task);
        delivery_input::revision(db, task, &node, &blockers)
            .await
            .map(Some)
    }

    #[cfg(feature = "scoped_playbooks")]
    async fn max_returns(&self, db: &mut PgConnection, project: Uuid) -> Result<Option<u64>> {
        aq_playbook_authoring::scoped_settings::max_returns(db, project)
            .await
            .map_err(|_| Error::Unknown)
    }

    async fn target(&self, project: Uuid) -> Result<Option<DeliveryTarget>> {
        let binding = match crate::project_bindings::current(&self.state, project).await {
            Ok(record) if record.binding.enabled => record.binding,
            Ok(_) | Err(crate::error::AppError::NotFound(_)) => return Ok(None),
            Err(_) => return Err(Error::Unknown),
        };
        let git = GitTarget {
            repository_id: binding.repository_id,
            binding_generation: binding.repository_binding_generation,
        };
        Ok(delivery::onboarded_target(&self.state.store.pool, project, git).await?)
    }

    async fn commands(&self) -> Option<Delivery> {
        let config = &self.state.source_retention.as_ref()?.config;
        let socket = &config.git_socket;
        let init = || async {
            let app = self.state.config.delivery.as_ref();
            // `branch.renumber_migrations` clones under the server's own
            // staging directory: the server's root file system is read-only.
            Some(
                Delivery::configured(socket, app.and_then(|d| d.github.as_ref()))
                    .with_scratch(config.staging_root.join("renumber")),
            )
        };
        let commands = self.commands.get_or_init(init).await.clone()?;
        // Read for each step, so an owner's change applies to the next aq-git call.
        let (limits, _) = aq_role_settings::delivery_limits(&self.state.store.pool)
            .await
            .ok()?;
        Some(commands.git_waiting(
            socket,
            std::time::Duration::from_millis(limits.git_transfer_timeout_ms),
        ))
    }

    async fn replay_publication(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        origin: &aq_playbook_domain::host10::ResultReady,
        command: &str,
    ) -> Result<Option<delivery::Completion>> {
        use crate::task_workspace_delivery as workspaces;
        if let Some(recorded) = self.external_merge(tx, origin).await? {
            return Ok(aq_delivery::external_merge::replay_completion(
                command, &recorded,
            ));
        }
        if super::delivery_repairs::supported(&self.state)
            && let Some(repaired) =
                super::delivery_repairs::replay(self, tx, origin, command).await?
        {
            return Ok(Some(repaired));
        }
        if command == "pull_request.await_checks" {
            return Ok(None);
        }
        if !workspaces::has_scope(
            &self.state,
            tx,
            origin.attempt_id,
            origin.project_id,
            origin.task_id,
        )
        .await
        .map_err(|_| Error::Unknown)?
        {
            return Ok(None);
        }
        let result =
            crate::profiled_execution::results::load_locked(&self.state, tx, origin.result_id)
                .await
                .map_err(|_| Error::Unknown)?;
        workspaces::replay_home_publication(&self.state, tx, &result, command)
            .await
            .map_err(|_| Error::Unknown)
    }

    async fn merge_readiness(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        origin: &aq_playbook_domain::host10::ResultReady,
    ) -> Result<delivery_runs::MergeReadiness> {
        use crate::task_workspace_delivery as workspaces;
        if self.external_merge(tx, origin).await?.is_some() {
            return Ok(delivery_runs::MergeReadiness::AlreadyDelivered);
        }
        if super::delivery_repairs::supported(&self.state)
            && super::delivery_repairs::unfinished(tx, origin.result_id).await?
        {
            return Ok(delivery_runs::MergeReadiness::Held(
                "task_dependencies_unmet",
            ));
        }
        let binding = crate::project_bindings::current(&self.state, origin.project_id)
            .await
            .map_err(|_| Error::Unknown)?
            .binding;
        let runtime = self.state.agent_access.as_ref().ok_or(Error::Unknown)?;
        let revision = aq_admission::TaskRevision {
            workspace_id: binding.graph_workspace_id,
            task_id: origin.task_id,
            version: u64::try_from(origin.version).map_err(|_| Error::Unknown)?,
            content_revision: 1,
        };
        let readiness = runtime
            .scheduling_readiness(&revision)
            .await
            .map_err(|_| Error::Unknown)?;
        if readiness.unsatisfied_count() > 0 {
            return Ok(delivery_runs::MergeReadiness::Held(
                "task_dependencies_unmet",
            ));
        }
        if !workspaces::has_scope(
            &self.state,
            tx,
            origin.attempt_id,
            origin.project_id,
            origin.task_id,
        )
        .await
        .map_err(|_| Error::Unknown)?
        {
            return Ok(delivery_runs::MergeReadiness::Proceed);
        }
        let result =
            crate::profiled_execution::results::load_locked(&self.state, tx, origin.result_id)
                .await
                .map_err(|_| Error::Unknown)?;
        workspaces::merge_readiness(&self.state, tx, &result)
            .await
            .map_err(|_| Error::Unknown)
    }

    async fn repair_pending(&self, db: &mut PgConnection, result: Uuid) -> Result<bool> {
        if !super::delivery_repairs::supported(&self.state) {
            return Ok(false);
        }
        super::delivery_repairs::unfinished(db, result).await
    }

    async fn pull_request_text(
        &self,
        workspace: Uuid,
        task: Uuid,
        result: Option<Uuid>,
    ) -> Result<(String, String)> {
        let node = match &self.state.agent_access {
            Some(runtime) => crate::agent_access::settlement_node(runtime, workspace, task)
                .await
                .map_err(|_| Error::Unknown)?,
            None => None,
        };
        let title = node.as_ref().and_then(|n| n["title"].as_str());
        Ok(delivery::pull_request_text(&self.state.store.pool, task, result, title).await?)
    }
}

impl Service {
    pub(super) async fn delivery_task_version(&self, workspace: Uuid, task: Uuid) -> Result<i64> {
        let node = self
            .ports()?
            .graph
            .node(workspace, task)
            .await?
            .ok_or(Error::Conflict)?;
        node_version(&node)
    }

    pub(super) fn delivery_runs(&self) -> Result<DeliveryRuns<'_>> {
        Ok(DeliveryRuns {
            pool: &self.pool,
            namespace: &self.namespace,
            installation_routing: (self.installation_routing || cfg!(feature = "scoped_playbooks")),
            results: self.delivery.as_ref(),
            operations: self.ports()?.delivery_ops.as_ref(),
        })
    }

    /// Bind the engine's actual fan-out run IDs to the original sealed result event.
    pub async fn record_delivery_runs(
        &self,
        owner: &RuntimeOwner,
        id: Uuid,
        event: &EventEnvelope,
        runs: &Value,
    ) -> Result<()> {
        let mut tx = self.tx().await?;
        let ns = self.namespace_locked(&mut tx).await?;
        self.runtime(&ns, owner)?;
        delivery_runs::record_origins(&mut tx, &self.namespace, id, event, runs).await?;
        if cfg!(feature = "scoped_playbooks") {
            sqlx::query("UPDATE playbook_outbox SET engine_receipt=engine_receipt || $4::jsonb WHERE namespace_id=$1 AND generation=$2 AND event_id=$3")
                .bind(self.namespace.namespace_id).bind(self.namespace.generation).bind(id)
                .bind(json!({"project_id": event.payload["project_id"]})).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn publish_branch(
        &self,
        owner: &RuntimeOwner,
        command: HostIntent<'_>,
    ) -> Result<HostResult> {
        let result = self.delivery_command(owner, command).await;
        if let Err(error) = &result
            && error.class() == aq_playbook_domain::FailureClass::Permanent
            && *error != Error::PublicationHeld
        {
            let mut tx = self.tx().await?;
            self.runtime(&self.namespace_locked(&mut tx).await?, owner)?;
            let grant = GrantRevision::new(command.grant, command.revision);
            let scope = self.grant_locked(&mut tx, grant, false).await?;
            if !self.authority_matches(
                &scope,
                &self.grant_authority(command.grant, command.revision, &scope)?,
                &command.intent.authority,
            ) || !scope.capabilities.contains("branch.publish")
            {
                return Err(Error::Forbidden);
            }
            let cause = aq_playbook_domain::host_rejection::classify(Some(&error.to_string()));
            self.delivery_runs()?
                .hold_refused_publication(
                    &mut tx,
                    command.intent,
                    self.execution_root
                        .as_deref()
                        .unwrap_or(&command.intent.run),
                    &cause,
                    self.now()?,
                )
                .await?;
            tx.commit().await?;
        }
        result
    }

    /// Catalog 2.14.0 `pull_request.rerun_checks` (P36), answered at once:
    /// reruns the failed GitHub Actions runs of the head the task's open pull
    /// request has now. A run a task agent started may name only that task.
    /// shortcut: the forge calls run inside the effect transaction (a few
    /// seconds of GitHub); move them out if dispatch latency matters.
    pub(super) async fn rerun_checks(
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
        let refused = aq_playbook_domain::delivery_decisions::refused;
        let root = self.execution_root.as_deref().unwrap_or(&intent.run);
        let started_by = delivery_runs::started_by_task(&mut tx, &self.namespace, root).await?;
        let task = Uuid::parse_str(text(&intent.input, "task")?).ok();
        let answer = match task {
            Some(task) if started_by.is_none_or(|t| t == task) => {
                let project = match self.delivery.latest_in(&mut tx, task).await? {
                    Some(latest) => (latest.workspace_id, latest.project_id),
                    None => (self.workspace_id(), self.project_id()),
                };
                self.check_target(intent, project)?;
                self.rerun_task_checks(&mut tx, project.1, task).await?
            }
            _ => refused("unknown_task"),
        };
        self.settle_fresh(tx, command.retained(&identity), answer)
            .await
    }

    async fn rerun_task_checks(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        project: Uuid,
        task: Uuid,
    ) -> Result<HostResult> {
        let refused = aq_playbook_domain::delivery_decisions::refused;
        let number: Option<i64> = sqlx::query_scalar(
            "SELECT number FROM delivery_pull_requests WHERE task_id=$1 AND state='open'",
        )
        .bind(task)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(number) = number.and_then(|n| u64::try_from(n).ok()) else {
            return Ok(refused("no_pull_request"));
        };
        let ops = self.ports()?.delivery_ops.as_ref();
        let (Some(target), Some(commands)) = (ops.target(project).await?, ops.commands().await)
        else {
            return Ok(refused("unreachable"));
        };
        let completion = match commands.rerun_checks(&target, number).await {
            delivery::Step::Done(completion) => completion,
            delivery::Step::Retry(_) => return Err(Error::Unknown),
        };
        if let Some(seen) = &completion.pull_request {
            // The rerun head's checks are pending again: `failed_checks_head`
            // and `checks_log` clear until a wait reads the new run, and the
            // next agent wait on this head counts as a new check run.
            sqlx::query(
                "UPDATE delivery_pull_requests SET checks_state=$3,checks_failed='[]'::jsonb,
                 checks_head=$4,checks_log_head=NULL,checks_log_tail=NULL,check_runs_head=NULL
                 WHERE task_id=$1 AND number=$2",
            )
            .bind(task)
            .bind(i64::try_from(seen.number).unwrap_or(0))
            .bind(seen.checks_state)
            .bind(seen.checks_head.as_deref())
            .execute(&mut **tx)
            .await?;
        }
        Ok(host_result(completion.outcome, completion.output))
    }

    /// Dispatches one of the asynchronous delivery commands.
    pub(super) async fn delivery_command(
        &self,
        owner: &RuntimeOwner,
        command: HostIntent<'_>,
    ) -> Result<HostResult> {
        let id = command.grant;
        let intent = command.intent;
        let (mut tx, stage, identity) = self.begin(Some(owner), command).await?;
        match stage.ok_or(Error::Unknown)? {
            Stage::Retained(result) => {
                tx.commit().await?;
                return Ok(result);
            }
            Stage::Pending(_) => return Err(Error::Unknown),
            Stage::Fresh => {}
        }
        let namespace = self.execution_namespace();
        let runs = DeliveryRuns {
            namespace: &namespace,
            ..self.delivery_runs()?
        };
        let prepared = match runs
            .prepare(
                &mut tx,
                intent,
                self.execution_root.as_deref().unwrap_or(&intent.run),
                |workspace, task| self.delivery_task_version(workspace, task),
                || self.now(),
            )
            .await?
        {
            Ok(prepared) => prepared,
            Err(refused) => {
                return self
                    .settle_refused(tx, command.retained(&identity), refused)
                    .await;
            }
        };
        let operation = self.operation(intent)?;
        let accepted = host_result("accepted", json!({"handle": operation.to_string()}));
        let (outcome, output) = (&accepted.outcome, &accepted.output);
        self.record(
            &mut tx,
            command.retained(&identity),
            EffectReceipt::new(outcome, output),
        )
        .await?;
        prepared
            .enqueue(
                &mut tx,
                &self.execution_namespace(),
                operation,
                intent,
                self.now()?,
            )
            .await?;
        self.commit_fresh(tx, id, intent).await?;
        Ok(accepted)
    }

    /// One bounded pass over at most `limit` running delivery operations, the
    /// least recently looked at first: each is run one step, and completed
    /// (exactly once) when the command has its answer. Returns how many
    /// completed; the others run on in a later pass.
    pub async fn collect_delivery_operations(
        &self,
        owner: &RuntimeOwner,
        limit: u32,
    ) -> Result<usize> {
        if !self.profile.is_delivery() || self.host.is_none() {
            return Ok(0);
        }
        if !(1..=aq_role_settings::driver::DELIVERY_OPERATIONS_MAX).contains(&limit) {
            return Err(Error::Invalid);
        }
        let mut tx = self.tx().await?;
        let ns = self.namespace_locked(&mut tx).await?;
        self.runtime(&ns, owner)?;
        let (namespace, generation) = (self.namespace.namespace_id, self.namespace.generation);
        let now = self.now()?;
        let (limits, _) = aq_role_settings::delivery_limits(&self.pool)
            .await
            .map_err(|_| Error::Unknown)?;
        #[allow(unused_mut)]
        let mut commands = DELIVERY_COMMANDS.to_vec();
        #[cfg(feature = "project_environments")]
        commands.extend(aq_playbook_domain::review_domain::ENVIRONMENT_COMMANDS);
        let due = delivery::due_operations(
            &mut tx,
            delivery::DueOperations {
                namespace,
                generation,
                commands: &commands,
                limit,
                now_ms: now,
                github_poll_interval_ms: limits.github_poll_interval_ms,
            },
        )
        .await?;
        tx.commit().await?;
        use crate::platform_diagnostics::{DISPATCH_TARGET, DISPATCH_TICK_TARGET};
        let (claimed, mut completed, mut failed) = (due.len(), 0, 0);
        for operation in due {
            match self.run_delivery(operation).await {
                Ok(true) => {
                    tracing::info!(target: DISPATCH_TARGET, %namespace, %operation,
                        "delivery dispatch completed an operation");
                    completed += 1
                }
                Err(Error::Overloaded) => return Err(Error::Overloaded),
                Ok(false) => {}
                Err(error) => {
                    failed += 1;
                    tracing::warn!(target: DISPATCH_TARGET, %namespace, %operation, ?error,
                        "delivery step failed; retried next pass")
                }
            }
        }
        tracing::debug!(target: DISPATCH_TICK_TARGET, %namespace, claimed, completed, failed,
            "delivery dispatch tick: operations");
        Ok(completed)
    }

    /// Runs one step of a running delivery operation; `true` once completed.
    async fn run_delivery(&self, operation: Uuid) -> Result<bool> {
        let Some(op) = self.load_operation(&self.pool, operation).await? else {
            return Ok(false);
        };
        if op.status != "running" {
            return Ok(true);
        }
        #[cfg(feature = "project_environments")]
        if aq_playbook_domain::review_domain::ENVIRONMENT_COMMANDS.contains(&op.command.as_str()) {
            let Some(result) = self
                .environment_step(operation, &op.command, &op.request)
                .await?
            else {
                return Ok(false);
            };
            let key = OperationKey::new(operation, &op.command, &op.intent_id);
            self.complete_operation(key, result, None).await?;
            return Ok(true);
        }
        if !DELIVERY_COMMANDS.contains(&op.command.as_str()) {
            return Err(Error::Invalid);
        }
        if op.command == "branch.publish" && !super::delivery_lfs::due(&op.request, self.now()?) {
            return Ok(false);
        }
        let completion = self
            .delivery_runs()?
            .dispatch(operation, &op.command, &op.request, || self.now())
            .await?;
        let Some(completion) = completion else {
            return Ok(false);
        };
        if op.command == "branch.publish"
            && op.request["result_ready"].is_object()
            && completion.outcome == "refused"
            && completion.output["reason"] == "unreachable"
            && matches!(
                completion.diagnostic,
                Some("git_error" | "git_transport" | "git_protocol" | "reconciliation_required")
            )
            && let Some(runtime) = &self.ports()?.state.source_retention
            && let Some(project) = op.request["project"].as_str().and_then(|s| s.parse().ok())
            && let Some(target) = self.ports()?.delivery_ops.target(project).await?
        {
            let (limits, _) = aq_role_settings::delivery_limits(&self.pool)
                .await
                .map_err(|_| Error::Unknown)?;
            if super::delivery_lfs::retain_wait(
                &self.pool,
                &runtime.config.git_socket,
                &target,
                delivery::FrozenCommand::new(operation, &op.command, &op.request),
                completion.lfs_failure,
                self.now()?,
                limits.github_poll_interval_ms,
            )
            .await?
            {
                return Ok(false);
            }
        }
        // Task 2c3d4e5f: each delivery decision is visible to supervisors
        // (`platform.diagnostics`), by command, outcome and diagnostic code only.
        tracing::info!(target: crate::platform_diagnostics::DISPATCH_TARGET,
            namespace = %self.namespace.namespace_id, %operation, command = %op.command,
            outcome = completion.outcome, diagnostic = completion.diagnostic.unwrap_or("none"),
            "delivery operation answered");
        let note = match (completion.diagnostic, &completion.detail) {
            (Some(diagnostic), Some(detail)) => Some(format!("{diagnostic}: {detail}")),
            (diagnostic, _) => diagnostic.map(str::to_owned),
        };
        let result = host_result(completion.outcome, completion.output);
        self.complete_operation(
            OperationKey::new(operation, &op.command, &op.intent_id),
            result,
            note.as_deref(),
        )
        .await?;
        Ok(true)
    }
}
