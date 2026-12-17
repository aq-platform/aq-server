//! A previous case run against a whole new family: the parent with its
//! sealed children installed and executed, not stubbed.
//!
//! When a playbook is first split into a parent and children, a case of the
//! previous playbook gives no `calls` results: it gives the returns of the
//! host commands. Run against the parent alone, every such case whose path
//! now goes through a child cannot pass, whatever the family does. What the
//! case proved is the host calls the run made, in order and with their
//! inputs, and the outcome it ended with; here the family is held to exactly
//! that. The host answers each command from the case, as the engine's case
//! runner does (an asynchronous answer is admitted as its completion event,
//! `{"pending": true}` never answers), and the clock moves on to each
//! deadline until nothing more can happen.
use aq_playbooks_model::{Artifact, ContractRef, EventEnvelope, Registry};
use aq_playbooks_runner::{
    Authority, DispatchResult, Engine, Host, InspectionKind, InspectionQuery, Intent,
    MemoryStorage, Pending, RunStatus, Storage,
};
use aq_playbooks_simulation::cases::{
    Call, Case, CaseReport, CaseReturn, CaseStart, MAX_CASE_TRANSITIONS,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Times the clock may move on to a deadline in one case, as for the
/// engine's own case runner.
const MAX_ROUNDS: usize = 256;

type CaseEngine = Engine<MemoryStorage>;

/// A parent and the children it calls, sealed together.
#[derive(Clone, Copy)]
pub(crate) struct Family<'a> {
    pub(crate) parent: &'a Artifact,
    pub(crate) children: &'a [Artifact],
}

impl<'a> Family<'a> {
    fn members(self) -> impl Iterator<Item = &'a Artifact> {
        self.children.iter().chain([self.parent])
    }

    /// Every member runs under the parent's authority, which may use what
    /// any member needs.
    fn authority(&self) -> Authority {
        let capabilities = (self.members())
            .flat_map(|a| a.content.playbook.required_capabilities.iter().cloned())
            .collect();
        Authority {
            actor: "case".into(),
            scope: self.parent.content.playbook.scope.clone(),
            capabilities,
        }
    }

    fn engine(&self) -> Result<(CaseEngine, Authority), String> {
        let text = |e: aq_playbooks_runner::Error| e.to_string();
        let engine = Engine::new(MemoryStorage::default(), "case", "case-runner").map_err(text)?;
        let authority = self.authority();
        for member in self.members() {
            engine.install(member.clone()).map_err(text)?;
            let binding = &member.content.playbook.id;
            (engine.activate(binding, &member.digest, authority.clone())).map_err(text)?;
        }
        Ok((engine, authority))
    }
}

/// One case replayed on the family: its report and the transitions it took.
/// `Err` is a fault of the family or the engine, or `limit` reached below
/// the per-case cap (the caller's total budget ran out).
pub(crate) fn replay(
    family: Family<'_>,
    case: &Case,
    limit: usize,
    _differences: &mut Vec<Value>,
) -> Result<(CaseReport, usize), String> {
    let mut report = CaseReport {
        name: case.name.clone(),
        situation: case.situation.clone(),
        passed: false,
        outcome: None,
        calls: vec![],
        problems: vec![],
    };
    let (engine, authority) = family.engine()?;
    let mut host = FamilyHost::new(family, case, &engine);
    if let Err(problem) = start(&engine, family.parent, &case.start, authority) {
        report.problems.push(problem);
        return Ok((report, 0));
    }
    let (used, stopped) = drive(&engine, &mut host, limit)?;
    if stopped && limit < MAX_CASE_TRANSITIONS {
        return Err(format!(
            "the replayed cases ran out of their transition budget at case {:?}",
            case.name
        ));
    }
    report.calls = std::mem::take(&mut host.calls);
    report.problems = std::mem::take(&mut host.problems);
    if stopped {
        report.problems.push(format!(
            "the run took more than {MAX_CASE_TRANSITIONS} transitions; look for a loop that never ends."
        ));
    }
    outcome(&engine, &case.expect.outcome, &mut report)?;
    expected_calls(case, &report.calls, &mut report.problems);
    host.unused(case, &mut report.problems);
    report.passed = report.problems.is_empty();
    #[cfg(feature = "scoped_playbooks")]
    {
        _differences.extend(crate::library::differences::observed(
            &report,
            case,
            family.parent,
            &host.call_origins,
        ));
    }
    Ok((report, used))
}

/// Answers each call of any member from the case and records it.
struct FamilyHost<'a> {
    registries: Vec<&'a Registry>,
    #[cfg(feature = "scoped_playbooks")]
    engine: &'a CaseEngine,
    scope: String,
    returns: BTreeMap<String, VecDeque<CaseReturn>>,
    calls: Vec<Call>,
    #[cfg(feature = "scoped_playbooks")]
    call_origins: Vec<String>,
    problems: Vec<String>,
    completions: Vec<EventEnvelope>,
    handles: usize,
}

impl<'a> FamilyHost<'a> {
    fn new(family: Family<'a>, case: &Case, _engine: &'a CaseEngine) -> Self {
        Self {
            registries: family.members().map(|a| &a.content.registry).collect(),
            scope: family.parent.content.playbook.scope.clone(),
            returns: (case.returns.iter())
                .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
                .collect(),
            calls: vec![],
            #[cfg(feature = "scoped_playbooks")]
            call_origins: vec![],
            #[cfg(feature = "scoped_playbooks")]
            engine: _engine,
            problems: vec![],
            completions: vec![],
            handles: 0,
        }
    }

    fn handle(&mut self) -> String {
        self.handles += 1;
        format!("case-{}", self.handles)
    }

    fn deliver(&mut self, engine: &CaseEngine, clock: i64) -> bool {
        let completions = std::mem::take(&mut self.completions);
        let any = !completions.is_empty();
        for event in completions {
            let producer = event.producer.clone();
            if let Err(e) = engine.admit_event(&producer, event, clock) {
                (self.problems).push(format!("an answer's completion event was refused: {e}."));
            }
        }
        any
    }

    fn unused(&self, case: &Case, problems: &mut Vec<String>) {
        for (command, left) in &self.returns {
            let given = case.returns.get(command).map_or(0, Vec::len);
            if !left.is_empty() {
                problems.push(format!(
                    "returns.{command:?}: {} of {given} never used: the family called {command} {} time(s).",
                    left.len(),
                    given - left.len()
                ));
            }
        }
    }

    fn accept(&mut self, intent: &Intent, outcome: String, output: Value) -> DispatchResult {
        let Some(asynchronous) = &intent.command.asynchronous else {
            return DispatchResult::Completed { outcome, output };
        };
        let handle = self.handle();
        let correlation =
            BTreeMap::from([(asynchronous.correlation_field.clone(), handle.clone())]);
        let payload = json!({"outcome": outcome, "output": output});
        let event = &asynchronous.completion_event;
        match envelope(
            &self.registries,
            &self.scope,
            event,
            &handle,
            correlation,
            payload,
        ) {
            Ok(event) => self.completions.push(event),
            Err(e) => self.problems.push(format!(
                "step {}: the answer for {} cannot be delivered: {e}.",
                intent.step, intent.command.name
            )),
        }
        DispatchResult::Accepted { handle }
    }
}

impl Host for FamilyHost<'_> {
    fn authorize(&self, a: &Authority, c: &aq_playbooks_model::CommandContract) -> bool {
        c.capabilities.is_subset(&a.capabilities) && c.scopes.contains(&a.scope)
    }

    fn dispatch(&mut self, intent: &Intent) -> DispatchResult {
        let command = intent.command.name.clone();
        let mut call = Call {
            step: intent.step.clone(),
            command: command.clone(),
            input: intent.input.clone(),
            outcome: None,
        };
        let given = self.returns.get_mut(&command).and_then(VecDeque::pop_front);
        let result = match given {
            None => {
                self.problems.push(format!(
                    "step {} called {command} but the case gives no return for it.",
                    intent.step
                ));
                DispatchResult::Rejected {
                    reason: "the case gives no return for this call".into(),
                }
            }
            Some(CaseReturn::Answer { outcome, output }) => {
                call.outcome = Some(outcome.clone());
                self.accept(intent, outcome, output)
            }
            Some(CaseReturn::AtOnce {
                outcome, output, ..
            }) => {
                call.outcome = Some(outcome.clone());
                DispatchResult::Completed { outcome, output }
            }
            Some(CaseReturn::Pending { .. }) => DispatchResult::Accepted {
                handle: self.handle(),
            },
        };
        self.calls.push(call);
        #[cfg(feature = "scoped_playbooks")]
        {
            let state = self.engine.snapshot().expect("case engine snapshot");
            let run = &state.runs[&intent.run];
            self.call_origins
                .push(state.artifacts[&run.artifact].content.playbook.id.clone());
        }
        result
    }

    fn reconcile(&mut self, _intent: &Intent) -> DispatchResult {
        DispatchResult::Unknown {
            reason: "a case answers each call once; it does not reconcile".into(),
        }
    }
}

fn field<'v>(value: &'v Value, dotted: &str) -> Option<&'v Value> {
    dotted.split('.').try_fold(value, |v, key| v.get(key))
}

/// An envelope for `event`, built from its contract in any member's
/// registry, as the engine's case runner builds it.
fn envelope(
    registries: &[&Registry],
    scope: &str,
    event: &str,
    id: &str,
    correlation: BTreeMap<String, String>,
    payload: Value,
) -> Result<EventEnvelope, String> {
    let contract = (registries.iter())
        .find_map(|r| r.events.get(event))
        .ok_or_else(|| format!("the family knows no event {event}"))?;
    let producer = (contract.trusted_producers.iter().next())
        .ok_or_else(|| format!("{event} names no producer"))?
        .clone();
    let subject = match &contract.subject_field {
        Some(at) => Some(
            (field(&payload, at).and_then(Value::as_str))
                .ok_or_else(|| format!("payload.{at}: {event} carries its subject here"))?
                .to_owned(),
        ),
        None => None,
    };
    let revision = match &contract.revision_field {
        Some(at) => Some(
            (field(&payload, at).and_then(Value::as_u64))
                .ok_or_else(|| format!("payload.{at}: {event} carries its revision here"))?,
        ),
        None => None,
    };
    Ok(EventEnvelope {
        producer,
        event_id: id.to_owned(),
        contract: ContractRef {
            name: event.into(),
            fingerprint: contract.fingerprint().map_err(|e| e.to_string())?,
        },
        scope: scope.into(),
        correlation,
        subject,
        revision,
        causation: None,
        occurred_at_ms: None,
        observed_at_ms: None,
        payload,
    })
}

fn start(
    engine: &CaseEngine,
    parent: &Artifact,
    start: &CaseStart,
    authority: Authority,
) -> Result<(), String> {
    let playbook = &parent.content.playbook;
    match start {
        CaseStart::Entry { entry, input } => engine
            .admit(&playbook.id, entry, input.clone(), authority, 0)
            .map(|_| ())
            .map_err(|e| format!("start.input: the entry {entry} refused it: {e}.")),
        CaseStart::Event {
            event,
            payload,
            correlation,
        } => {
            let registries = [&parent.content.registry];
            let event = envelope(
                &registries,
                &playbook.scope,
                event,
                "case-0",
                correlation.clone(),
                payload.clone(),
            )
            .map_err(|e| format!("start.{e}"))?;
            let producer = event.producer.clone();
            let accepted = (engine.admit_event(&producer, event, 0))
                .map_err(|e| format!("start.payload: the event was refused: {e}."))?;
            (engine.fanout(&accepted.key, 100, 0))
                .map(|_| ())
                .map_err(|e| format!("start: the event started no run: {e}."))
        }
    }
}

fn drive(
    engine: &CaseEngine,
    host: &mut FamilyHost<'_>,
    limit: usize,
) -> Result<(usize, bool), String> {
    let text = |e: aq_playbooks_runner::Error| e.to_string();
    let (mut clock, mut used) = (0, 0);
    for _ in 0..MAX_ROUNDS {
        used += engine.drive(host, clock, limit - used).map_err(text)?;
        if host.deliver(engine, clock) {
            continue;
        }
        if used >= limit {
            return Ok((used, true));
        }
        // Single-playbook cases accept a held return while external work
        // remains unsettled. Project the same business result through calls.
        if let Some(caller) = returned_caller(engine)? {
            if limit - used < 2 {
                return Ok((used, true));
            }
            resume_return(engine, &caller, clock)?;
            used += 2; // The projected call branch and the engine transition.
            continue;
        }
        let snapshot = engine.snapshot().map_err(text)?;
        match snapshot.indexes.due.keys().find(|at| **at > clock) {
            Some(at) => clock = *at,
            None => break,
        }
    }
    Ok((used, false))
}

/// The engine correctly keeps a child Finishing until its external work
/// settles. Cases judge its held business return, as they do for the root.
fn returned_caller(engine: &CaseEngine) -> Result<Option<String>, String> {
    let state = engine.snapshot().map_err(|e| e.to_string())?;
    Ok(state.runs.values().find_map(|run| {
        let Some(Pending::Child { child, .. }) = &run.pending else {
            return None;
        };
        let child = state.runs.get(child)?;
        (run.status == RunStatus::Waiting
            && child.status == RunStatus::Finishing
            && !child.pending_failure
            && child.pending_return.is_some())
        .then(|| run.id.clone())
    }))
}

/// Only this private, in-memory replay projects a return before settlement.
/// Advance immediately after the projection so the engine checks the caller
/// and refreshes its indexes. The child and its operations stay owned and live.
fn resume_return(engine: &CaseEngine, caller: &str, clock: i64) -> Result<(), String> {
    let mut versioned = engine
        .store
        .load(&engine.namespace)
        .map_err(|e| e.to_string())?;
    let state = &mut versioned.state;
    let run = &state.runs[caller];
    let Some(Pending::Child { child, bind }) = &run.pending else {
        return Err("the replay caller is no longer waiting for its child".into());
    };
    let (outcome, output) = state.runs[child]
        .pending_return
        .clone()
        .ok_or("the replay child has no held return")?;
    let bind = bind.clone();
    let target = state.artifacts[&run.artifact].content.playbook.steps[&run.step]
        .edges
        .get(&outcome)
        .cloned()
        .ok_or_else(|| format!("unhandled child outcome {outcome}"))?;
    let run = state.runs.get_mut(caller).unwrap();
    run.variables.insert(bind, output);
    run.step = target;
    run.pending = None;
    run.status = RunStatus::Running;
    engine
        .store
        .compare_and_swap(&engine.namespace, &engine.owner, versioned.revision, state)
        .map_err(|e| e.to_string())?;
    engine.advance(caller, clock).map_err(|e| e.to_string())?;
    Ok(())
}

/// The outcome of the parent's run, the one run without a parent.
fn outcome(engine: &CaseEngine, expected: &str, report: &mut CaseReport) -> Result<(), String> {
    let text = |e: aq_playbooks_runner::Error| e.to_string();
    let mut runs = vec![];
    let mut after = None;
    loop {
        let query = InspectionQuery {
            kind: InspectionKind::Runs,
            run: None,
            after,
            limit: 1000,
        };
        let page = engine.inspect(&query).map_err(text)?;
        runs.extend(page.items);
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    let roots: Vec<&Value> = runs.iter().filter(|r| r["parent"].is_null()).collect();
    let [run] = roots.as_slice() else {
        report.problems.push(format!(
            "start: {} runs started; a case follows one run.",
            roots.len()
        ));
        return Ok(());
    };
    let step = run["step"].as_str().unwrap_or_default();
    let id = run["id"].as_str().unwrap_or_default();
    let live = engine.snapshot().map_err(text)?.runs.get(id).cloned();
    match run["status"].as_str() {
        Some("completed") => report.outcome = run["outcome"].as_str().map(String::from),
        Some("finishing") if live.as_ref().is_some_and(|r| r.pending_return.is_some()) => {
            report.outcome = live.and_then(|r| r.pending_return).map(|(o, _)| o);
        }
        status => {
            let reason = live.and_then(|r| r.reason);
            report.problems.push(format!(
                "the run did not finish: it is {} at step {step}{}.",
                status.unwrap_or("unknown"),
                reason.map(|r| format!(" ({r})")).unwrap_or_default()
            ));
        }
    }
    if let Some(outcome) = &report.outcome
        && outcome != expected
    {
        report.problems.push(format!(
            "expect.outcome: the case expects the run to end {expected:?}, but it ended {outcome:?} (at step {step})."
        ));
    }
    Ok(())
}

/// The family must make exactly the calls the case lists, in order, each
/// with exactly its input.
fn expected_calls(case: &Case, calls: &[Call], problems: &mut Vec<String>) {
    let expect = &case.expect.calls;
    for (i, (want, call)) in expect.iter().zip(calls).enumerate() {
        if want.command != call.command {
            problems.push(format!(
                "expect.calls[{i}]: the case expects a call to {} here, but the family called {} at step {}.",
                want.command, call.command, call.step
            ));
            return;
        }
        if want.input != call.input {
            problems.push(format!(
                "expect.calls[{i}].input: the call to {} at step {} differs from the case.",
                call.command, call.step
            ));
        }
    }
    if expect.len() != calls.len() {
        let made: BTreeSet<&str> = calls.iter().map(|c| c.command.as_str()).collect();
        problems.push(format!(
            "expect.calls: the case lists {} calls, the family made {} ({}).",
            expect.len(),
            calls.len(),
            made.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
}
