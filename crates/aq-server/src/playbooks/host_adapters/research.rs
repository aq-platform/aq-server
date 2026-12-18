//! Host catalog 2.11.0's research loop commands (epic research-loops, task
//! B8): `research.batch.start`, `research.round.start`, `research.loop.stop`
//! and `research.policy.revise`.
//!
//! `research.batch.start` is long-running on the `delivery_commands` pattern:
//! the batch is created (idempotently, under an id the run and the batch's
//! name fix), then one accepted intent and one running
//! `playbook_host_operations` row are recorded, and the handle stands for the
//! whole batch. Each driver pass finishes batches (`aq_research::finish`) and
//! completes each finished batch's operation once, by the sealed
//! `aq.research.batch_completed` ([`Service::collect_research_batches`]). The
//! other three answer at once. What a batch, a round or a score is, is
//! `aq_research`'s; the host gives stages, scores and stop rules no meaning.
use super::*;
use aq_playbook_domain::delivery_runs::Prepared;
use aq_playbook_host::RESEARCH_BATCH_START;
use aq_research::{
    output::{OutputError, parse_items, parse_policy},
    plan::{BatchSpec, PlanError, Template, batch_id},
    report,
    rounds::{self, Loop},
};

/// The refusal of a loop another project's playbook names, or none at all.
const LOOP_NOT_FOUND: &str = "loop_not_found";

fn refused(reason: &str) -> HostResult {
    host_result("refused", json!({"reason": reason}))
}

fn uuid(value: &Value) -> Option<Uuid> {
    value.as_str().and_then(|id| Uuid::parse_str(id).ok())
}

impl Service {
    fn research_state(&self) -> Result<&crate::AppState> {
        Ok(&self.ports()?.state)
    }

    /// The loop the command names, when it is the calling playbook's
    /// project's; any other is refused [`LOOP_NOT_FOUND`].
    async fn research_loop(&self, input: &Value) -> Result<Loop> {
        let id = uuid(&input["loop"]).ok_or(Error::Refused(LOOP_NOT_FOUND))?;
        let found = rounds::find(&self.pool, id).await?;
        found
            .filter(|found| found.project_id == self.project_id())
            .ok_or(Error::Refused(LOOP_NOT_FOUND))
    }

    /// Dispatches one research command. A replay answers what was retained
    /// before anything is read or created.
    pub(super) async fn research_command(
        &self,
        owner: &RuntimeOwner,
        command: HostIntent<'_>,
    ) -> Result<HostResult> {
        let intent = command.intent;
        let (tx, stage, _) = self.begin(Some(owner), command).await?;
        match stage.ok_or(Error::Unknown)? {
            Stage::Retained(result) => {
                tx.commit().await?;
                return Ok(result);
            }
            Stage::Pending(_) => return Err(Error::Unknown),
            Stage::Fresh => drop(tx),
        }
        let lp = self.research_loop(&intent.input).await?;
        let answer = match intent.command.name.as_str() {
            RESEARCH_BATCH_START => self.research_batch(intent, &lp).await?,
            aq_playbook_host::RESEARCH_ROUND_START => Err(self.research_round(intent, &lp).await?),
            aq_playbook_host::RESEARCH_LOOP_STOP => {
                let reason = text(&intent.input, "reason")?;
                match crate::research::stop_loop(self.research_state()?, lp.id, reason).await {
                    Ok(()) => Err(host_result("stopped", json!({}))),
                    Err(aq_research::start::StartRefusal::LoopStopped) => {
                        return Err(Error::Refused(LOOP_NOT_FOUND));
                    }
                    Err(_) => return Err(Error::Unknown),
                }
            }
            aq_playbook_host::RESEARCH_POLICY_REVISE => {
                Err(self.research_revise(intent, &lp).await?)
            }
            _ => return Err(Error::Invalid),
        };
        let (mut tx, stage, identity) = self.begin(Some(owner), command).await?;
        match stage.ok_or(Error::Unknown)? {
            Stage::Retained(result) => {
                tx.commit().await?;
                return Ok(result);
            }
            Stage::Pending(_) => return Err(Error::Unknown),
            Stage::Fresh => {}
        }
        let request = match answer {
            Ok(request) => request,
            Err(answer) => {
                return self
                    .settle_fresh(tx, command.retained(&identity), answer)
                    .await;
            }
        };
        let handle = self.operation(intent)?;
        let accepted = host_result("accepted", json!({"handle": handle.to_string()}));
        let receipt = EffectReceipt::new(&accepted.outcome, &accepted.output);
        self.record(&mut tx, command.retained(&identity), receipt)
            .await?;
        let batch = request["batch"].as_str().unwrap_or_default().to_owned();
        Prepared::new(batch, request)
            .enqueue(
                &mut tx,
                &self.execution_namespace(),
                handle,
                intent,
                self.now()?,
            )
            .await?;
        self.commit_fresh(tx, command.grant, intent).await?;
        Ok(accepted)
    }

    /// Creates the batch: `Ok` is the request of the operation that stands
    /// for it, `Err` an immediate answer (a refusal).
    async fn research_batch(
        &self,
        intent: &Intent,
        lp: &Loop,
    ) -> Result<std::result::Result<Value, HostResult>> {
        let input = &intent.input;
        let state = self.research_state()?;
        if !lp.running {
            return Ok(Err(refused("loop_stopped")));
        }
        let template = |field: &str| -> Option<Option<Template>> {
            match input.get(field) {
                None => Some(None),
                Some(value) => serde_json::from_value(value.clone()).ok().map(Some),
            }
        };
        let (Some(Some(run)), Some(score)) = (template("run"), template("score")) else {
            return Ok(Err(refused("invalid_spec")));
        };
        let base_task = match input.get("base_task") {
            None => None,
            Some(task) => match uuid(task) {
                Some(task) => Some(task),
                None => return Ok(Err(refused("invalid_spec"))),
            },
        };
        // The policy's list, cut to its own `max_items`: the server has no cap.
        let (items, dropped) = match input.get("items_from") {
            None => (Vec::new(), 0),
            Some(from) => {
                let Some(max) = input["max_items"].as_u64() else {
                    return Ok(Err(refused("invalid_spec")));
                };
                let Some(mut items) = self.research_items(lp, from).await? else {
                    return Ok(Err(refused("items_unreadable")));
                };
                let keep = usize::try_from(max).unwrap_or(usize::MAX);
                let dropped = items.len().saturating_sub(keep);
                items.truncate(keep);
                (items, u32::try_from(dropped).unwrap_or(u32::MAX))
            }
        };
        let stage = text(input, "stage")?.to_owned();
        let name = text(input, "batch")?;
        let root = self.execution_root.as_deref().unwrap_or(&intent.run);
        let id = batch_id(lp.id, root, name);
        let deadline_ms = input["deadline_ms"].as_i64().ok_or(Error::Invalid)?;
        let deadline_at = (state.clock)() + chrono::TimeDelta::milliseconds(deadline_ms);
        let request = crate::research::StartBatch {
            loop_id: lp.id,
            batch_id: id,
            spec: BatchSpec {
                stage,
                run,
                score,
                items,
                base_task,
            },
            deadline_at,
        };
        use crate::research::StartRefusal;
        match crate::research::start_batch(state, request).await {
            Ok(batch) => {
                let subject = json!({"id": batch.to_string(), "revision": 0});
                let request = json!({"batch": batch.to_string(), "loop": lp.id,
                    "dropped": dropped, "subject": subject});
                Ok(Ok(request))
            }
            Err(StartRefusal::LoopStopped) => Ok(Err(refused("loop_stopped"))),
            Err(StartRefusal::BatchOpen) => Ok(Err(refused("batch_open"))),
            Err(StartRefusal::InvalidSpec(PlanError::Unavailable)) => Err(Error::Unknown),
            Err(StartRefusal::InvalidSpec(error)) => {
                tracing::info!(%error, "research batch spec refused");
                Ok(Err(refused("invalid_spec")))
            }
        }
    }

    /// The items `from` names: the output file of a task of the loop, or of
    /// each finished run task of a batch of the loop, in item order (see
    /// `rounds::named_tasks`). `None` when it names no such task, or one has
    /// no readable output file with items.
    async fn research_items(&self, lp: &Loop, from: &Value) -> Result<Option<Vec<Value>>> {
        let state = self.research_state()?;
        let Some(from) = uuid(from) else {
            return Ok(None);
        };
        let tasks = rounds::named_tasks(&self.pool, lp.id, from).await?;
        let Some(tasks) = tasks.filter(|tasks| !tasks.is_empty()) else {
            return Ok(None);
        };
        let mut items = Vec::new();
        for task in tasks {
            let read = crate::research::read_output(state, task).await;
            match read.and_then(|bytes| parse_items(&bytes)) {
                Ok(read) => items.extend(read),
                Err(OutputError::Unavailable) => return Err(Error::Unknown),
                Err(error) => {
                    tracing::info!(%task, %error, "research batch items unreadable");
                    return Ok(None);
                }
            }
        }
        Ok(Some(items))
    }

    /// Starts the loop's next round; its event is sent by the driver.
    async fn research_round(&self, intent: &Intent, lp: &Loop) -> Result<HostResult> {
        let state = self.research_state()?;
        let operation = self.operation(intent)?;
        match rounds::start(&self.pool, lp.id, operation, (state.clock)()).await {
            Ok(round) => Ok(host_result("started", json!({"round": round}))),
            Err(aq_research::start::StartRefusal::LoopStopped) => Ok(refused("loop_stopped")),
            Err(_) => Err(Error::Unknown),
        }
    }

    /// Submits the review task's policy, if it wrote one, as the document of
    /// the loop's source at its current revision. Authoring runs on its own:
    /// the command does not wait for it, and authoring checks the document
    /// against the source's registered commands and events.
    async fn research_revise(&self, intent: &Intent, lp: &Loop) -> Result<HostResult> {
        let state = self.research_state()?;
        let named = uuid(&intent.input["review_task"]).ok_or(Error::Invalid)?;
        // A review batch stands for its first finished run task.
        let Some(tasks) = rounds::named_tasks(&self.pool, lp.id, named).await? else {
            return Err(Error::Invalid);
        };
        let submitted = |submitted: bool| host_result("completed", json!({"submitted": submitted}));
        let Some(&task) = tasks.first() else {
            return Ok(submitted(false));
        };
        let policy = match crate::research::read_output(state, task).await {
            Ok(bytes) => parse_policy(&bytes),
            Err(error) => Err(error),
        };
        let markdown = match policy {
            Ok(markdown) => markdown,
            Err(OutputError::Unavailable) => return Err(Error::Unknown),
            Err(error) => {
                tracing::info!(%task, %error, "research review task proposed no policy");
                return Ok(submitted(false));
            }
        };
        use aq_playbook_authoring as authoring;
        let refusal = |error: authoring::Error| match error {
            authoring::Error::Invalid(_) | authoring::Error::NotFound(_) => Error::Invalid,
            _ => Error::Unknown,
        };
        let (_, revision) = authoring::stored_markdown(&self.pool, &lp.source_id)
            .await
            .map_err(refusal)?
            .ok_or(Error::Invalid)?;
        let operation = self.operation(intent)?;
        authoring::store::set_markdown(
            &self.pool,
            &lp.source_id,
            &markdown,
            revision,
            Some(operation),
            None,
        )
        .await
        .map_err(refusal)?;
        if let Err(error) = authoring::complete::author(state, &lp.source_id).await {
            // The document is saved; authoring of it is started again later.
            tracing::warn!(source = %lp.source_id, %error, "research policy revision saved; authoring not started");
        }
        Ok(submitted(true))
    }

    /// One pass of research batches: resumes batches still being posted,
    /// finishes the batches whose tasks are all terminal or whose deadline
    /// passed, and completes each finished batch's operation in this
    /// namespace once, `timed_out` when the deadline closed it, else
    /// `finished`. An operation whose batch finished without it being
    /// completed (its report was lost, or the batch was started again under
    /// another intent) is completed from what is stored. Returns how many
    /// operations completed.
    pub async fn collect_research_batches(&self, owner: &RuntimeOwner) -> Result<usize> {
        if self.host.is_none()
            || aq_playbook_host::served_command(self.registry(), RESEARCH_BATCH_START).is_none()
        {
            return Ok(0);
        }
        let mut tx = self.tx().await?;
        self.runtime(&self.namespace_locked(&mut tx).await?, owner)?;
        tx.commit().await?;
        let state = self.research_state()?;
        for batch in aq_research::start::creating(&self.pool).await? {
            if let Err(error) = crate::research::drive_batch(state, batch).await {
                tracing::warn!(batch_id = %batch, error = %format!("{error:#}"),
                    "research batch creation will retry");
            }
        }
        let mut completed = 0;
        for finished in crate::research::sweep(state, (state.clock)()).await {
            completed += self.complete_research_batch(&finished).await?;
        }
        let orphans: Vec<(Uuid,)> = sqlx::query_as(
            "SELECT DISTINCT b.id FROM playbook_host_operations o
             JOIN research_batches b ON b.id::text=o.subject_id
             WHERE o.namespace_id=$1 AND o.generation=$2 AND o.command_name=$3
               AND o.status='running' AND b.state='finished'",
        )
        .bind(self.namespace.namespace_id)
        .bind(self.namespace.generation)
        .bind(RESEARCH_BATCH_START)
        .fetch_all(&self.pool)
        .await?;
        for (batch,) in orphans {
            let reported = aq_research::finish::reported(&self.pool, batch).await;
            match reported {
                Ok(Some(finished)) => {
                    completed += self.complete_research_batch(&finished).await?;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(batch_id = %batch, error = %format!("{error:#}"),
                        "research batch report will retry");
                }
            }
        }
        Ok(completed)
    }

    /// Completes every running operation of this namespace that stands for
    /// the finished batch.
    async fn complete_research_batch(&self, finished: &crate::research::Finished) -> Result<usize> {
        let batch = finished.batch_id;
        let operations: Vec<(Uuid, String, Value)> = sqlx::query_as(
            "SELECT operation_id,intent_id,request FROM playbook_host_operations
             WHERE namespace_id=$1 AND generation=$2 AND command_name=$3
               AND status='running' AND subject_id=$4",
        )
        .bind(self.namespace.namespace_id)
        .bind(self.namespace.generation)
        .bind(RESEARCH_BATCH_START)
        .bind(batch.to_string())
        .fetch_all(&self.pool)
        .await?;
        if operations.is_empty() {
            return Ok(0);
        }
        let tasks = aq_research::finish::task_count(&self.pool, batch)
            .await
            .map_err(|_| Error::Unknown)?;
        for (operation, intent_id, request) in &operations {
            let dropped = request["dropped"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0);
            let output = report::output(batch, tasks, dropped, &finished.summary, &finished.facts);
            let result = host_result(report::outcome(finished.timed_out), output);
            let key = OperationKey::new(*operation, RESEARCH_BATCH_START, intent_id);
            self.complete_operation(key, result, None).await?;
            tracing::info!(batch_id = %batch, %operation, stage = %finished.stage,
                timed_out = finished.timed_out, "research batch answered its playbook");
        }
        Ok(operations.len())
    }
}
