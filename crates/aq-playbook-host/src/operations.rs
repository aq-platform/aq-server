use super::*;
use Request::*;

mod binding_set;
pub(crate) use binding_set::publish_bindings;

fn event_status<S: Storage>(engine: &Engine<S>, event_key: &str) -> Result<Value, Error> {
    let snapshot = engine.snapshot().map_err(engine_error)?;
    let event = snapshot.events.get(event_key).ok_or(Error::Invalid)?;
    let runs: Vec<_> = event
        .destinations
        .iter()
        .filter_map(|d| d.run.as_deref())
        .collect();
    Ok(
        serde_json::json!({"destinations":event.destinations.len(),"pending":event.destinations.len() - runs.len(),"runs":runs}),
    )
}
fn interval_events<S: Storage>(engine: &Engine<S>, now_ms: i64) -> Result<Value, Error> {
    let count = engine
        .collect_interval_events(now_ms, 2, |schedule, contract, occurrence| EventEnvelope {
            producer: "aq.host.bridge@1".into(),
            event_id: occurrence.id.clone(),
            contract,
            scope: occurrence.scope,
            correlation: [("operation".into(), occurrence.id)].into(),
            subject: Some(occurrence.schedule_id.clone()),
            revision: Some(occurrence.index),
            causation: None,
            occurred_at_ms: Some(occurrence.scheduled_at_ms),
            observed_at_ms: Some(now_ms),
            payload: serde_json::json!({
                "outcome": "reported", "reference": schedule.reference(),
                "subject": {"id": occurrence.schedule_id, "revision": occurrence.index}
            }),
        })
        .map_err(runner_error)?;
    Ok(serde_json::json!(count))
}
/// The operations in the engine's recovery queue (dispatched or unknown, or
/// a cancellation whose answer was lost) that a run waits on.
fn waiting(state: &runner::State) -> BTreeSet<String> {
    let Some(scopes) = state.indexes.effects.get(EffectQueueKind::Recovery.key()) else {
        return BTreeSet::new();
    };
    scopes
        .values()
        .flatten()
        .filter(|id| matches!(recovered(state, id), Recovered::Waiting(_)))
        .cloned()
        .collect()
}
/// The most unresolved operations a recovery report names.
const UNRESOLVED_LISTED: usize = 8;
/// What recovery did to each operation a run waited on before it ran
/// (`before`, from [`waiting`]), judged on the engine state after it.
fn recovery_report(before: &BTreeSet<String>, after: &runner::State, attempted: usize) -> Value {
    let (mut reconciled, mut requeued, mut waiting) = (0, 0, 0);
    let mut unresolved = Vec::new();
    for id in before {
        match recovered(after, id) {
            Recovered::Advanced => reconciled += 1,
            Recovered::Requeued => requeued += 1,
            Recovered::Waiting(intent) => {
                waiting += 1;
                if unresolved.len() < UNRESOLVED_LISTED {
                    let reason = intent.reason.as_deref().unwrap_or("no outcome recorded");
                    unresolved.push(serde_json::json!({
                        "operation": intent.id,
                        "run": intent.run,
                        "command": intent.command.name,
                        "status": intent.status,
                        "reason": reason.chars().take(200).collect::<String>(),
                    }));
                }
            }
        }
    }
    serde_json::json!({"reconciled":reconciled,"requeued":requeued,"attempted":attempted,
        "unresolved_count":waiting,"unresolved":unresolved})
}
enum Recovered<'a> {
    /// Answered, accepted with a live handle, retired, or its completion is
    /// ready for the next drive: its run moves on.
    Advanced,
    /// Prepared again: the next drive dispatches it once more.
    Requeued,
    /// Still dispatched or unknown, and its run still waits on it.
    Waiting(&'a Intent),
}
fn recovered<'a>(state: &'a runner::State, id: &str) -> Recovered<'a> {
    let Some(intent) = state.intents.get(id) else {
        return Recovered::Advanced;
    };
    let waits = state.runs.get(&intent.run).is_some_and(|run| {
        !run.status.terminal()
            && matches!(&run.pending, Some(runner::Pending::Effect { intent: pending }) if pending == id)
    });
    match intent.status {
        IntentStatus::Prepared => Recovered::Requeued,
        IntentStatus::Dispatched | IntentStatus::Unknown
            if waits && !state.indexes.completion_ready.contains(id) =>
        {
            Recovered::Waiting(intent)
        }
        _ => Recovered::Advanced,
    }
}
fn retryable_plugin(intent: &Intent, now_ms: i64) -> bool {
    intent.deadline_at_ms > now_ms
        && !intent.cancel_requested
        && matches!(
            intent.status,
            IntentStatus::Dispatched | IntentStatus::Unknown
        )
        && plugins::command_plugin(&intent.command.name).is_some()
}
fn pending_plugin<S: Storage>(engine: &Engine<S>, now_ms: i64) -> Result<bool, Error> {
    Ok(engine
        .snapshot()
        .map_err(engine_error)?
        .intents
        .values()
        .any(|intent| retryable_plugin(intent, now_ms)))
}
/// What one tick may do: the run transitions it may start, and (for the
/// driver) the time after which it starts no more and hands each command a
/// transition created to the host at once.
struct TickBound {
    transitions: usize,
    budget: Option<std::time::Duration>,
}
/// The most commands one transition's follow-up hands to the host.
const FOLLOW_UP_DISPATCHES: usize = 16;

impl Shared {
    fn inspection_waiting(&self) -> bool {
        let queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        queues.work.iter().any(|envelope| {
            matches!(
                envelope,
                Envelope::Catalog { .. }
                    | Envelope::ActiveArtifacts { .. }
                    | Envelope::Operation {
                        request: Inspect { .. }
                            | Runs { .. }
                            | Binding { .. }
                            | InstalledArtifact { .. },
                        ..
                    }
            )
        })
    }
}

fn tick<S: Storage>(
    engine: &Engine<S>,
    host: &mut impl DomainHost,
    shared: &Shared,
    now_ms: i64,
    bound: TickBound,
) -> Result<Value, Error> {
    let started = std::time::Instant::now();
    let mut now_ms = now_ms.max(host.transition_time(now_ms));
    if shared.plugin_artifacts.load(Ordering::Acquire) && pending_plugin(engine, now_ms)? {
        host.set_mode(HostMode::RetryPlugins);
        let recovery = engine.recover(
            &mut PluginCatalogHost {
                engine,
                host,
                stale_artifacts: None,
            },
            now_ms,
        );
        host.set_mode(HostMode::Dispatch);
        recovery.map_err(engine_error)?;
    }
    let mut guarded = PluginCatalogHost {
        engine,
        host,
        stale_artifacts: shared
            .stale_artifacts
            .get()
            .filter(|stale| !stale.is_empty()),
    };
    // A slow host operation can use most of a tick. Start each new
    // command's deadline when its own transition runs and check an
    // existing deadline against the current time before dispatch.
    let (mut transitions, mut dispatched, mut more) = (0, 0, false);
    loop {
        let timed_out = bound
            .budget
            .is_some_and(|budget| started.elapsed() >= budget);
        // A driver tick can outlast an inspection's entire deadline. Yield to
        // the existing FIFO only after one transition and its follow-up dispatches.
        // The driver schedules another quantum as soon as it sees `more`.
        let yield_to_reader =
            transitions > 0 && bound.budget.is_some() && shared.inspection_waiting();
        if transitions >= bound.transitions || timed_out || yield_to_reader {
            more = true;
            break;
        }
        now_ms = now_ms.max(guarded.host.transition_time(now_ms));
        if engine
            .drive(&mut guarded, now_ms, 1)
            .map_err(engine_error)?
            == 0
        {
            break;
        }
        transitions += 1;
        if bound.budget.is_some() {
            // The command this transition created is dispatched in this
            // tick, ahead of the other runs' work, so the command's own
            // deadline is not spent waiting for the next quantum.
            for _ in 0..FOLLOW_UP_DISPATCHES {
                // The owner serializes engine work. When both queues are
                // empty, avoid opening the cancellation and dispatch commits.
                if !effect_queued(engine, EffectQueueKind::Dispatch)?
                    && !effect_queued(engine, EffectQueueKind::Cancel)?
                {
                    break;
                }
                now_ms = now_ms.max(guarded.host.transition_time(now_ms));
                match engine.dispatch_next(&mut guarded, now_ms) {
                    Ok(Some(_)) => dispatched += 1,
                    Ok(None) => break,
                    Err(error) => return Err(engine_error(error)),
                }
            }
        }
    }
    Ok(serde_json::json!({"transitions": transitions, "dispatched": dispatched, "more": more}))
}
fn install<S: Storage>(
    engine: &Engine<S>,
    shared: &Shared,
    artifact: Artifact,
) -> Result<Value, Error> {
    let registry = artifact.content.registry.clone();
    engine.install(artifact).map_err(engine_error)?;
    remember_contracts(shared, &registry);
    Ok(Value::Null)
}
fn json(value: impl Serialize) -> Result<Value, Error> {
    serde_json::to_value(value).map_err(engine_error)
}
impl Request {
    fn available(&self, shared: &Shared) -> bool {
        #[cfg(feature = "scoped_playbooks")]
        if let Request::AdmitScoped { artifacts, .. } = self {
            return shared.stale_artifacts.get().is_none_or(|stale| {
                artifacts
                    .iter()
                    .all(|artifact| !stale.contains(&artifact.digest))
            });
        }
        if let Request::PublishBindings { set } = self {
            return shared.stale_artifacts.get().is_none_or(|stale| {
                set.artifacts
                    .iter()
                    .all(|artifact| !stale.contains(&artifact.digest))
            });
        }
        if let Request::Activate { artifact, .. }
        | Request::ActivateAt { artifact, .. }
        | Request::RestoreActivate { artifact, .. }
        | Request::ConfigureBinding { artifact, .. } = self
            && shared
                .stale_artifacts
                .get()
                .is_some_and(|stale| stale.contains(artifact))
        {
            return false;
        }
        true
    }
    fn mode(&self) -> HostMode {
        match self {
            Request::Recover { .. } | Request::ReconcileDelivery { .. } => HostMode::Reconcile,
            Request::Cancel { .. } | Request::CancelEffects { .. } => HostMode::Cancel,
            _ => HostMode::Dispatch,
        }
    }
}

struct Runtime<'a, S: Storage, H> {
    engine: &'a Engine<S>,
    host: &'a mut H,
    shared: &'a Shared,
}

struct Activation {
    binding: String,
    artifact: String,
    authority: Authority,
}
impl Activation {
    fn new(binding: String, artifact: String, authority: Authority) -> Self {
        Self {
            binding,
            artifact,
            authority,
        }
    }
}

struct Schedules {
    entries: Vec<model::schedules::BindingSchedule>,
    event: Option<model::ContractRef>,
}
impl Schedules {
    fn new(
        entries: Vec<model::schedules::BindingSchedule>,
        event: Option<model::ContractRef>,
    ) -> Self {
        Self { entries, event }
    }
}

impl<S: Storage, H: DomainHost> Runtime<'_, S, H> {
    fn inspect(&self, query: runner::InspectionQuery) -> Result<Value, Error> {
        json(
            self.engine
                .store
                .inspect(&self.engine.namespace, &query)
                .map_err(engine_error)?,
        )
    }
    fn binding(&self, name: &str) -> Result<Value, Error> {
        let state = self.engine.snapshot().map_err(engine_error)?;
        json(state.bindings.get(name).ok_or(Error::Invalid)?)
    }
    fn artifact(&self, digest: &str) -> Result<Value, Error> {
        let state = self.engine.snapshot().map_err(engine_error)?;
        json(state.artifacts.get(digest))
    }
    fn runs(&self, after: Option<String>, limit: usize) -> Result<Value, Error> {
        json(
            self.engine
                .query(&IndexQuery::Runs { after, limit })
                .map_err(engine_error)?,
        )
    }
    fn activate(&self, target: Activation, at: Option<i64>) -> Result<Value, Error> {
        let Activation {
            binding,
            artifact,
            authority,
        } = target;
        match at {
            Some(now_ms) => self
                .engine
                .activate_at(&binding, &artifact, authority, now_ms)
                .map_err(runner_error)?,
            None => self
                .engine
                .activate(&binding, &artifact, authority)
                .map_err(engine_error)?,
        };
        Ok(Value::Null)
    }
    /// Install `artifacts` and activate `target` in one owner step. The
    /// engine disposes of an unreferenced artifact outside its per-source
    /// rollback window in the install's own commit, and an artifact it
    /// disposed of before ranks below every recorded activation of its
    /// source; so the window is widened for this step and the stored policy
    /// written back after it, whatever the outcome. The activation makes the
    /// target the newest of its source, inside the window again. A stop in
    /// between leaves the wider window until the next open writes the
    /// configured `artifact_keep` back.
    fn restore(
        &self,
        artifacts: Vec<Artifact>,
        target: Activation,
        at: Option<i64>,
    ) -> Result<Value, Error> {
        let state = self.engine.snapshot().map_err(engine_error)?;
        let policy = state.retention.policy.clone();
        let keep = state.artifacts.len().saturating_add(artifacts.len()) + 1;
        let wide = runner::RetentionPolicy {
            artifact_keep: policy.artifact_keep.max(keep),
            ..policy.clone()
        };
        self.engine
            .set_retention_policy(wide)
            .map_err(engine_error)?;
        let result = artifacts
            .into_iter()
            .try_for_each(|a| install(self.engine, self.shared, a).map(|_| ()))
            .and_then(|()| self.activate(target, at));
        let restored = self.engine.set_retention_policy(policy);
        let value = result?;
        restored.map_err(engine_error)?;
        Ok(value)
    }
    fn configure(
        &self,
        target: Activation,
        schedules: Schedules,
        (may_activate, now_ms): (bool, i64),
    ) -> Result<Value, Error> {
        let result = self
            .engine
            .configure_binding(
                &target.binding,
                &target.artifact,
                target.authority,
                may_activate,
                &schedules.entries,
                schedules.event,
                now_ms,
            )
            .map_err(runner_error)?;
        Ok(Value::Bool(result))
    }
    fn deactivate(&self, binding: String, revision: u64, now_ms: i64) -> Result<Value, Error> {
        self.engine
            .deactivate_binding(&binding, revision, now_ms)
            .map(Value::Bool)
            .map_err(runner_error)
    }
    fn admit(
        &self,
        (binding, entry): (&str, &str),
        (input, authority): (Value, Authority),
        now_ms: i64,
    ) -> Result<Value, Error> {
        self.engine
            .admit(binding, entry, input, authority, now_ms)
            .map(Value::String)
            .map_err(engine_error)
    }
    fn admit_once(
        &self,
        request: KeyedAdmissionRequest,
        (requested, now): (Option<i64>, i64),
    ) -> Result<Value, Error> {
        json(
            self.engine
                .admit_once_at(request, requested, now)
                .map_err(runner_error)?,
        )
    }
    fn admission(&self, key: &str) -> Result<Value, Error> {
        json(self.engine.admission_receipt(key).map_err(engine_error)?)
    }
    fn event(
        &self,
        (producer, epoch): (&str, u64),
        event: EventEnvelope,
        (requested, now): (Option<i64>, i64),
    ) -> Result<Value, Error> {
        #[cfg(feature = "scoped_playbooks")]
        let event = {
            let mut event = event;
            if event.scope.starts_with("project:") {
                // A storage failure is unknown (delivered again), not a refusal (held).
                let state = self.engine.snapshot().map_err(runner_error)?;
                if crate::project_scopes::legacy_delivery(&state, producer, epoch, &event)
                    .map_err(engine_error)?
                {
                    event.scope = "project".into();
                } else {
                    crate::project_scopes::envelope(
                        &mut event,
                        state
                            .artifacts
                            .values()
                            .flat_map(|a| a.content.registry.events.values()),
                    )
                    .map_err(engine_error)?;
                }
            }
            event
        };
        json(
            self.engine
                .admit_event_at(producer, event, epoch, requested, now)
                .map_err(runner_error)?,
        )
    }
    fn fanout(&self, key: &str, limit: usize, now_ms: i64) -> Result<Value, Error> {
        Ok(
            serde_json::json!({"admitted":self.engine.fanout(key,limit,now_ms).map_err(runner_error)?}),
        )
    }
    fn cancel_effects(&mut self, now_ms: i64) -> Result<Value, Error> {
        Ok(serde_json::json!({"cancelled":cancel_effect(self.engine,self.host,now_ms)?}))
    }
    fn cancel(&mut self, run: &str, now_ms: i64) -> Result<Value, Error> {
        self.engine.cancel(run, now_ms).map_err(engine_error)?;
        cancel_effect(self.engine, self.host, now_ms)?;
        Ok(Value::Null)
    }
    /// The engine's own recovery of its dispatched and unknown operations.
    /// `reconciled` counts only the operations that recovery moved on: the
    /// engine's own count is of attempts, including one whose outcome stayed
    /// unknown (task 5d1e2f30). `requeued` are dispatched again by the next
    /// drive; `unresolved` names the first few still waiting and why.
    fn recover(&mut self, now_ms: i64) -> Result<Value, Error> {
        let before = waiting(&self.engine.snapshot().map_err(engine_error)?);
        let attempted = self
            .engine
            .recover(
                &mut PluginCatalogHost {
                    engine: self.engine,
                    host: self.host,
                    stale_artifacts: None,
                },
                now_ms,
            )
            .map_err(engine_error)?;
        let after = self.engine.snapshot().map_err(engine_error)?;
        Ok(recovery_report(&before, &after, attempted))
    }

    fn run(&mut self, request: Request) -> Result<Value, Error> {
        match request {
            Inspect { query } => self.inspect(query),
            Binding { binding } => self.binding(&binding),
            InstalledArtifact { digest } => self.artifact(&digest),
            Runs { after, limit } => self.runs(after, limit),
            EventStatus { event_key } => event_status(self.engine, &event_key),
            Admission { key } => self.admission(&key),
            CancelEffects { now_ms } => self.cancel_effects(now_ms),
            Recover { now_ms } => self.recover(now_ms),
            ReconcileDelivery {
                intents,
                scan_after,
                queue_after,
                now_ms,
            } => reconcile_delivery(
                self.engine,
                self.host,
                &intents,
                (scan_after.as_deref(), queue_after.as_deref()),
                now_ms,
            ),
            Cancel { run, now_ms } => self.cancel(&run, now_ms),
            Install { artifact } => install(self.engine, self.shared, *artifact),
            #[cfg(feature = "scoped_playbooks")]
            ReconcileProjects {
                artifacts,
                activations,
                legacy,
                now_ms,
            } => {
                binding_set::reconcile_projects(
                    self.engine,
                    &artifacts,
                    &activations,
                    &legacy,
                    now_ms,
                )
                .map_err(engine_error)?;
                for artifact in artifacts {
                    remember_contracts(self.shared, &artifact.content.registry);
                }
                Ok(Value::Null)
            }
            PublishBindings { set } => {
                publish_bindings(self.engine, &set).map_err(engine_error)?;
                for artifact in set.artifacts {
                    remember_contracts(self.shared, &artifact.content.registry);
                }
                Ok(Value::Null)
            }
            Activate {
                binding,
                artifact,
                authority,
            } => self.activate(Activation::new(binding, artifact, authority), None),
            ActivateAt {
                binding,
                artifact,
                authority,
                now_ms,
            } => self.activate(Activation::new(binding, artifact, authority), Some(now_ms)),
            RestoreActivate {
                artifacts,
                binding,
                artifact,
                authority,
                now_ms,
            } => self.restore(
                artifacts,
                Activation::new(binding, artifact, authority),
                now_ms,
            ),
            ConfigureBinding {
                binding,
                artifact,
                authority,
                may_activate,
                schedules,
                interval_event,
                now_ms,
            } => self.configure(
                Activation::new(binding, artifact, authority),
                Schedules::new(schedules, interval_event),
                (may_activate, now_ms),
            ),
            DeactivateBinding {
                binding,
                revision,
                now_ms,
            } => self.deactivate(binding, revision, now_ms),
            CollectIntervalEvents { now_ms } => interval_events(self.engine, now_ms),
            Admit {
                binding,
                entry,
                input,
                authority,
                now_ms,
            } => self.admit((&binding, &entry), (input, authority), now_ms),
            #[cfg(feature = "scoped_playbooks")]
            AdmitScoped {
                request,
                artifacts,
                now_ms,
            } => {
                let disposition =
                    binding_set::admit_scoped(self.engine, &artifacts, *request, now_ms)
                        .map_err(runner_error)?;
                for artifact in artifacts {
                    remember_contracts(self.shared, &artifact.content.registry);
                }
                json(disposition)
            }
            AdmitOnce {
                request,
                requested_at_ms,
                now_ms,
            } => self.admit_once(*request, (requested_at_ms, now_ms)),
            Event {
                authenticated_producer: producer,
                epoch,
                event,
                requested_at_ms,
                now_ms,
            } => self.event((&producer, epoch), *event, (requested_at_ms, now_ms)),
            Fanout {
                event_key,
                limit,
                now_ms,
            } => self.fanout(&event_key, limit, now_ms),
            Tick { now_ms } => {
                let bound = TickBound {
                    transitions: self.shared.limits.transitions,
                    budget: None,
                };
                tick(self.engine, self.host, self.shared, now_ms, bound)
            }
            Drive {
                now_ms,
                transitions,
                budget_ms,
            } => {
                let bound = TickBound {
                    transitions,
                    budget: Some(std::time::Duration::from_millis(budget_ms)),
                };
                tick(self.engine, self.host, self.shared, now_ms, bound)
            }
            // The owner acknowledges stop only after reaching this boundary.
            Stop => Ok(Value::Null),
        }
    }
}

pub(super) fn execute<S: Storage>(
    engine: &Engine<S>,
    host: &mut impl DomainHost,
    request: Request,
    shared: &Shared,
) -> Result<Value, Error> {
    if !request.available(shared) {
        return Err(Error::Invalid);
    }
    host.set_mode(request.mode());
    Runtime {
        engine,
        host,
        shared,
    }
    .run(request)
}
