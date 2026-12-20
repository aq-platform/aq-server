//! Supervisor follow-through on stalled work (task 8d3cdc30). Attempt,
//! publication, CI and deployment transitions carry the deadline by which AQ
//! expects them to move on. [`step`] is level-triggered: it reads one
//! [`Observation`] of the transitions still in flight, the dependency edges
//! and the downstream tasks' states, so a missed event or a restart costs at
//! most one reconciliation interval, never the finding.
//!
//! An overdue transition opens a [`Finding`] that groups the tasks waiting on
//! it under the first actionable cause, names its owner (the cause project's
//! supervisor, else the global supervisor), its evidence, next action and next
//! check, and is kept in the serializable [`Ledger`] until the downstream
//! tasks are ready and picked up. Recovery runs the [`catalog`] paths with
//! stable action IDs and bounded backoff, skips every path that shares the
//! stalled or an already failed mechanism, keeps each command in its scope,
//! and escalates to the owner only when a required permission or decision is
//! missing. Nothing here touches a task outside a finding, so unrelated
//! eligible work keeps moving. Neither [`step`] nor [`drive`] reads a clock.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub mod catalog;
mod group;
pub mod holds;
#[cfg(test)]
mod tests;

/// The ledger's stored format.
pub const FORMAT: u32 = 1;
const FINDING_NAMESPACE: Uuid = Uuid::from_bytes(*b"aq-stall-finding");
/// Resolved findings kept as evidence after their downstream was picked up.
const RESOLVED_KEPT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Attempt,
    Publication,
    Merge,
    Ci,
    Deployment,
}

/// Who acts on, or is told about, a finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "project", rename_all = "snake_case")]
pub enum Actor {
    ProjectSupervisor(Uuid),
    GlobalSupervisor,
    Owner,
}

/// A transition in flight and the deadline by which it should have moved on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transition {
    pub project: Uuid,
    pub task: Uuid,
    pub stage: Stage,
    /// The attempt, result, operation or deployment in transition.
    pub subject: Uuid,
    /// The state it sits in, for example `result_ready`.
    pub state: String,
    /// The mechanism it waits on, for example `forge_publication`.
    pub mechanism: String,
    pub since_ms: u64,
    pub expected_by_ms: u64,
    /// Short lines of evidence, for example the attempt and task row states.
    pub evidence: Vec<String>,
    /// Facts that make a conditional path apply ([`catalog::HEAD_IN_MAIN`]).
    pub facts: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// Not currently eligible, for example waiting on a dependency.
    Waiting,
    /// Eligible to be offered.
    Ready,
    /// An attempt holds it or has started on it.
    PickedUp,
    Completed,
    Canceled,
}

/// What was read of a waiting task, for [`TaskState::of`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaiterFacts {
    pub completed: bool,
    pub canceled: bool,
    /// A current holding attempt started after the cause began.
    pub started: bool,
    /// An attempt holds the task.
    pub held: bool,
    /// Active, not retired or deleted: a draft is not open.
    pub open: bool,
    /// An owner gate or decision keeps it from being offered.
    pub gated: bool,
    /// Graph reports no unsatisfied blocker. Only read for an open,
    /// unheld, ungated task.
    pub unblocked: bool,
}

impl TaskState {
    /// Only a genuinely ready and unplaced task is [`TaskState::Ready`]; a
    /// draft, a gated task or one with another blocker is waiting.
    pub fn of(f: WaiterFacts) -> Self {
        if f.completed {
            Self::Completed
        } else if f.canceled {
            Self::Canceled
        } else if f.started {
            Self::PickedUp
        } else if f.open && !f.held && !f.gated && f.unblocked {
            Self::Ready
        } else {
            Self::Waiting
        }
    }

    /// Whether [`WaiterFacts::unblocked`] decides the state.
    pub fn needs_readiness(f: WaiterFacts) -> bool {
        !f.completed && !f.canceled && !f.started && f.open && !f.held && !f.gated
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskView {
    pub project: Uuid,
    pub task: Uuid,
    pub state: TaskState,
}

/// `downstream` waits on `upstream` (a Graph `blocks` edge).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edge {
    pub upstream: Uuid,
    pub downstream: Uuid,
}

/// A command an actor may run. A project supervisor's grant applies to its
/// own project only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub actor: Actor,
    pub command: String,
}

/// One moment of the world, read at each reconciliation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub now_ms: u64,
    pub transitions: Vec<Transition>,
    pub edges: Vec<Edge>,
    pub tasks: Vec<TaskView>,
    /// Open, ungated tasks with a current claim but neither a start nor stop receipt.
    #[serde(default)]
    pub awaiting_start: BTreeSet<Uuid>,
    /// Projects with an enabled supervisor of their own.
    pub supervised: BTreeSet<Uuid>,
    pub grants: Vec<Grant>,
    /// Cause tasks whose own work is not settled: an attempt still holds the
    /// task (a held result, an active or replacement attempt) or the task is
    /// still open. Their waiting tasks cannot be expected to be picked up.
    #[serde(default)]
    pub unsettled: BTreeSet<Uuid>,
    /// Cause tasks of retained findings that Graph reports completed or
    /// canceled (or retired or deleted). A resolved finding of such a task
    /// is never reopened for recovery: whatever its retained result still
    /// shows, for example a delivery ancestry refusal, cannot stall it.
    #[serde(default)]
    pub terminal: BTreeSet<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub version: u32,
    pub backoff_base_ms: u64,
    pub backoff_max_ms: u64,
    /// Runs of one path before its mechanism counts as failed.
    pub attempts_per_path: u32,
    /// Time for downstream tasks to become ready and be picked up.
    pub pickup_ms: u64,
}

const MINUTE: u64 = 60_000;
impl Policy {
    pub fn v1() -> Self {
        Self {
            version: 1,
            backoff_base_ms: 5 * MINUTE,
            backoff_max_ms: 60 * MINUTE,
            attempts_per_path: 2,
            pickup_ms: 30 * MINUTE,
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version == 0 || self.backoff_base_ms == 0 || self.pickup_ms == 0 {
            return Err("followthrough_policy_invalid_window");
        }
        if self.backoff_max_ms < self.backoff_base_ms {
            return Err("followthrough_policy_invalid_backoff");
        }
        if !(1..=5).contains(&self.attempts_per_path) {
            return Err("followthrough_policy_invalid_attempts");
        }
        Ok(())
    }

    /// The wait after the `n`th (0-based) action of a finding.
    pub fn backoff(&self, n: u32) -> u64 {
        let factor = 1u64.checked_shl(n.min(63)).unwrap_or(u64::MAX);
        self.backoff_base_ms
            .saturating_mul(factor)
            .min(self.backoff_max_ms)
    }
}

/// The cause a finding is about: the earliest-due overdue transition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cause {
    pub project: Uuid,
    pub task: Uuid,
    pub stage: Stage,
    pub subject: Uuid,
    pub state: String,
    pub mechanism: String,
    pub since_ms: u64,
    pub expected_by_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Affected {
    pub project: Option<Uuid>,
    pub state: Option<TaskState>,
    pub ready_at_ms: Option<u64>,
    pub picked_up_at_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Status {
    /// Recovery paths are being run.
    Recovering,
    /// No authorized path is left; the owner was asked for what is missing.
    Escalated,
    /// The cause cleared; waiting for the downstream tasks' pickup.
    Verifying {
        cleared_at_ms: u64,
    },
    /// The transition is now a symptom of an earlier cause.
    Grouped {
        into: Uuid,
    },
    Resolved {
        at_ms: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Missing {
    /// No actor in scope may run the path's command.
    Permission { actor: Actor, command: String },
    /// Every applicable path failed: the owner decides what happens next.
    Decision { failed: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Outcome {
    Pending,
    Done,
    Refused { reason: String },
    Superseded { reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRecord {
    pub id: Uuid,
    pub actor: Actor,
    pub command: String,
    pub mechanism: String,
    pub issued_at_ms: u64,
    pub outcome: Outcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub id: Uuid,
    pub cause: Cause,
    pub owner: Actor,
    pub affected: BTreeMap<Uuid, Affected>,
    /// Remember identities separately so a resolved finding can watch for readiness again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tracked_waiters: BTreeMap<Uuid, Option<Uuid>>,
    pub evidence: Vec<String>,
    pub status: Status,
    pub next_action: String,
    pub next_check_ms: u64,
    pub opened_at_ms: u64,
    /// Completed review of the current hold. Never a pickup or progress receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reviewed_at_ms: Option<u64>,
    pub failed_mechanisms: BTreeSet<String>,
    pub actions: Vec<ActionRecord>,
    pub escalation: Option<Missing>,
    /// Ordinals of notices and escalations, for their stable IDs.
    pub notices: u32,
    pub escalations: u32,
    /// Waiting tasks already reported as ready but not picked up, so a
    /// repeat of the same (cause, waiting task) is not mailed again.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub reported_late: BTreeSet<Uuid>,
    /// The current resolution was already announced. Re-checking the
    /// waiting tasks of a resolved finding does not announce it again; only
    /// a reopened recovery starts a new resolution.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resolution_notified: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Effect {
    /// Run `command` with operation ID `id`, as `actor`.
    Run {
        id: Uuid,
        finding: Uuid,
        actor: Actor,
        project: Uuid,
        task: Uuid,
        subject: Uuid,
        command: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        admission_capacity: bool,
    },
    Notify {
        id: Uuid,
        finding: Uuid,
        to: Actor,
        body: String,
    },
    /// Ask the owner for the missing permission or decision.
    Escalate {
        id: Uuid,
        finding: Uuid,
        missing: Missing,
        body: String,
    },
}
impl Effect {
    pub fn id(&self) -> Uuid {
        match self {
            Self::Run { id, .. } | Self::Notify { id, .. } | Self::Escalate { id, .. } => *id,
        }
    }
}

/// Findings and the effects journaled before they are performed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    pub format: u32,
    pub findings: BTreeMap<Uuid, Finding>,
    /// Effects not yet confirmed performed; replayed with the same IDs.
    pub outbox: Vec<Effect>,
}
impl Default for Ledger {
    fn default() -> Self {
        Self {
            format: FORMAT,
            findings: BTreeMap::new(),
            outbox: Vec::new(),
        }
    }
}

impl Ledger {
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("ledger serializes")
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, &'static str> {
        let mut ledger: Self =
            serde_json::from_slice(bytes).map_err(|_| "followthrough_ledger_invalid")?;
        if ledger.format != FORMAT {
            return Err("followthrough_ledger_format");
        }
        // Older ledgers wrote a past-tense claim when an action was only
        // planned. Repair both the finding and any notice awaiting replay.
        for f in ledger.findings.values_mut() {
            for action in f.actions.iter().rev() {
                let Some(path) = catalog::paths(f.cause.stage)
                    .iter()
                    .find(|p| p.command == action.command && p.mechanism == action.mechanism)
                else {
                    continue;
                };
                let old = format!(
                    "{} ran {}: {}; check again",
                    path_actor(action.actor),
                    action.command,
                    path.does
                );
                let suggestion = suggested_action(path);
                if f.next_action == old {
                    f.next_action = action_text(action, path);
                }
                for effect in &mut ledger.outbox {
                    if let Effect::Notify { finding, body, .. } = effect
                        && *finding == f.id
                    {
                        *body = body.replace(
                            &format!("next action: {old};"),
                            // Old notices have no operation ID to disambiguate retries.
                            &format!("next action: {suggestion};"),
                        );
                    }
                }
            }
        }
        Ok(ledger)
    }

    /// Record what performing effect `id` returned.
    pub fn settle(&mut self, id: Uuid, outcome: Outcome, now_ms: u64) {
        let Some(at) = self.outbox.iter().position(|e| e.id() == id) else {
            return;
        };
        let effect = self.outbox.remove(at);
        let Effect::Run { finding, .. } = effect else {
            return;
        };
        let Some(f) = self.findings.get_mut(&finding) else {
            return;
        };
        let latest = f.actions.last().is_some_and(|action| action.id == id);
        if let Some(record) = f.actions.iter_mut().find(|a| a.id == id) {
            match &outcome {
                Outcome::Refused { .. } => {
                    f.failed_mechanisms.insert(record.mechanism.clone());
                    f.next_check_ms = now_ms;
                }
                Outcome::Superseded { .. } => f.next_check_ms = now_ms,
                _ => {}
            }
            record.outcome = outcome;
            if latest
                && let Some(path) = catalog::paths(f.cause.stage)
                    .iter()
                    .find(|p| p.command == record.command && p.mechanism == record.mechanism)
                && f.next_action == suggested_action(path)
            {
                f.next_action = action_text(record, path);
            }
        }
    }

    /// When the next reconciliation is due: a finding's next check or a
    /// transition's deadline, whichever comes first.
    pub fn next_wake_ms(&self, obs: &Observation) -> Option<u64> {
        let future: BTreeSet<_> = obs
            .transitions
            .iter()
            .filter(|t| t.expected_by_ms > obs.now_ms)
            .map(finding_id)
            .collect();
        let checks = self
            .findings
            .values()
            .filter(|f| match f.status {
                Status::Resolved { .. } | Status::Grouped { .. } => false,
                Status::Recovering | Status::Escalated => !future.contains(&f.id),
                Status::Verifying { .. } => true,
            })
            .map(|f| f.next_check_ms);
        let deadlines = obs
            .transitions
            .iter()
            .map(|t| t.expected_by_ms)
            .filter(|&d| d > obs.now_ms);
        checks.chain(deadlines).min()
    }
}

/// A finding's identity: the transition it is about.
pub fn finding_id(t: &Transition) -> Uuid {
    let name = format!("{:?}:{}:{}", t.stage, t.task, t.subject);
    Uuid::new_v5(&FINDING_NAMESPACE, name.as_bytes())
}

fn owner_for(project: Uuid, supervised: &BTreeSet<Uuid>) -> Actor {
    if supervised.contains(&project) {
        Actor::ProjectSupervisor(project)
    } else {
        Actor::GlobalSupervisor
    }
}

fn granted(grants: &[Grant], actor: Actor, project: Uuid, command: &str) -> bool {
    let in_scope = match actor {
        Actor::ProjectSupervisor(own) => own == project,
        Actor::GlobalSupervisor => true,
        Actor::Owner => return true,
    };
    in_scope
        && grants
            .iter()
            .any(|g| g.actor == actor && g.command == command)
}

/// The finding's owner when it may run `command`, else the global supervisor
/// when it may; a project supervisor never acts beyond its project.
fn actor_for(owner: Actor, project: Uuid, command: &str, grants: &[Grant]) -> Option<Actor> {
    [owner, Actor::GlobalSupervisor]
        .into_iter()
        .find(|&a| a != Actor::Owner && granted(grants, a, project, command))
}

enum Choice {
    Run(&'static catalog::Path, Actor),
    Escalate(Missing),
}

fn choose(f: &Finding, t: &Transition, grants: &[Grant]) -> Choice {
    let mut missing = None;
    let reviewed = t.facts.contains(catalog::INTEGRATED_ELSEWHERE);
    let admission = !reviewed && t.facts.contains(catalog::ADMISSION_CAPACITY);
    let preferred = (!reviewed && (admission || t.facts.contains(catalog::GRANTED_HEAD_IN_MAIN)))
        .then_some(&catalog::ANCESTRY);
    let paths = if reviewed {
        std::slice::from_ref(&catalog::REVIEWED_INTEGRATION)
    } else {
        catalog::paths(t.stage)
    };
    for path in preferred.into_iter().chain(
        paths
            .iter()
            .filter(|path| !admission && preferred != Some(*path)),
    ) {
        if path.mechanism == t.mechanism
            || (t.mechanism == "forge_publication"
                && matches!(path.mechanism, "forge_push" | "forge_observation"))
            || f.failed_mechanisms.contains(path.mechanism)
        {
            continue;
        }
        if path.requires.is_some_and(|fact| !t.facts.contains(fact)) {
            continue;
        }
        match actor_for(f.owner, t.project, path.command, grants) {
            Some(actor) => return Choice::Run(path, actor),
            None => {
                missing.get_or_insert(Missing::Permission {
                    actor: f.owner,
                    command: path.command.to_owned(),
                });
            }
        }
    }
    let failed = std::iter::once(t.mechanism.clone())
        .chain(f.failed_mechanisms.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Choice::Escalate(missing.unwrap_or(Missing::Decision { failed }))
}

fn describe(f: &Finding) -> String {
    let c = &f.cause;
    let affected: Vec<String> = f.affected.keys().map(ToString::to_string).collect();
    format!(
        "finding {}: task {} (project {}) {:?} {} via {} overdue since {}; owner {:?}; waiting tasks [{}]; evidence: {}; next action: {}; next check at {}",
        f.id,
        c.task,
        c.project,
        c.stage,
        c.state,
        c.mechanism,
        c.expected_by_ms,
        f.owner,
        affected.join(", "),
        f.evidence.join("; "),
        f.next_action,
        f.next_check_ms
    )
}

fn notify(f: &mut Finding, to: Actor, what: &str, out: &mut Vec<Effect>) {
    let id = crate::action_id(f.id, "notify", f.notices);
    f.notices += 1;
    out.push(Effect::Notify {
        id,
        finding: f.id,
        to,
        body: format!("{what}: {}", describe(f)),
    });
}

/// Supervisors of the other projects whose tasks wait on the finding, and
/// the global supervisor when the finding crosses a project boundary.
fn bystanders(f: &Finding, supervised: &BTreeSet<Uuid>) -> BTreeSet<Actor> {
    let mut to = BTreeSet::new();
    for project in f.affected.values().filter_map(|a| a.project) {
        if project != f.cause.project {
            to.insert(owner_for(project, supervised));
            to.insert(Actor::GlobalSupervisor);
        }
    }
    to.remove(&f.owner);
    to
}

fn open(t: &Transition, now: u64, owner: Actor) -> Finding {
    Finding {
        id: finding_id(t),
        cause: Cause {
            project: t.project,
            task: t.task,
            stage: t.stage,
            subject: t.subject,
            state: t.state.clone(),
            mechanism: t.mechanism.clone(),
            since_ms: t.since_ms,
            expected_by_ms: t.expected_by_ms,
        },
        owner,
        affected: BTreeMap::new(),
        tracked_waiters: BTreeMap::new(),
        evidence: Vec::new(),
        status: Status::Recovering,
        next_action: "choose a recovery path".into(),
        next_check_ms: now,
        opened_at_ms: now,
        last_reviewed_at_ms: None,
        failed_mechanisms: BTreeSet::new(),
        actions: Vec::new(),
        escalation: None,
        notices: 0,
        escalations: 0,
        reported_late: BTreeSet::new(),
        resolution_notified: false,
    }
}

/// One reconciliation: open, regroup, recover and verify findings. The
/// effects are journaled in the ledger's outbox before they are returned.
pub fn step(ledger: &mut Ledger, obs: &Observation, policy: &Policy) -> Vec<Effect> {
    let now = obs.now_ms;
    let mut out = Vec::new();
    let groups = group::group(obs);
    let present: BTreeMap<Uuid, &Transition> =
        obs.transitions.iter().map(|t| (finding_id(t), t)).collect();
    let mut root_for = BTreeMap::new();
    let mut opened = Vec::new();
    for g in &groups {
        let id = finding_id(g.root);
        root_for.insert(id, id);
        for symptom in &g.symptoms {
            root_for.insert(finding_id(symptom), id);
        }
        if obs.terminal.contains(&g.root.task)
            && ledger
                .findings
                .get(&id)
                .is_some_and(|f| matches!(f.status, Status::Resolved { .. }))
        {
            // The task is completed or canceled: its finding stays resolved.
            continue;
        }
        let fresh = !ledger.findings.contains_key(&id);
        let f = ledger
            .findings
            .entry(id)
            .or_insert_with(|| open(g.root, now, owner_for(g.root.project, &obs.supervised)));
        f.evidence = g.root.evidence.clone();
        for s in &g.symptoms {
            f.evidence.push(format!(
                "also overdue: task {} {:?} {}",
                s.task, s.stage, s.state
            ));
        }
        for (task, project) in &g.affected {
            let entry = f.affected.entry(*task).or_insert(Affected {
                project: *project,
                state: None,
                ready_at_ms: None,
                picked_up_at_ms: None,
            });
            entry.project = entry.project.or(*project);
        }
        if matches!(
            f.status,
            Status::Verifying { .. } | Status::Grouped { .. } | Status::Resolved { .. }
        ) {
            // The cause is overdue again: recovery resumes from what failed.
            f.status = Status::Recovering;
            f.next_check_ms = now;
            f.resolution_notified = false;
        }
        if fresh {
            opened.push(id);
        }
    }
    let mut inherited_waiters = Vec::new();
    for (id, f) in ledger.findings.iter_mut() {
        // Older ledgers only have affected. Preserve those identities before
        // dropping stale entries, including after the cause's edges disappear.
        for (&task, a) in &f.affected {
            f.tracked_waiters
                .entry(task)
                .and_modify(|project| *project = project.or(a.project))
                .or_insert(a.project);
        }
        if root_for.get(id) == Some(id) || matches!(f.status, Status::Resolved { .. }) {
            continue;
        }
        let holder = holding(f, obs);
        match (&f.status, present.get(id)) {
            // A new hold can follow a brief gap. Give its group the old
            // pickup watch, including waiters whose edges already disappeared.
            (_, None)
                if holds::reviewing(f)
                    && let Some(t) = holder
                    && holds::applies(t)
                    && let Some(&into) = root_for.get(&finding_id(t)) =>
            {
                inherited_waiters.push((into, std::mem::take(&mut f.tracked_waiters)));
                f.affected.clear();
                f.status = Status::Grouped { into };
                f.next_action = format!("follow finding {into}");
            }
            // The same result still blocks under another stage.
            (Status::Recovering | Status::Escalated | Status::Grouped { .. }, None)
                if let Some(t) = holder =>
            {
                let into = finding_id(t);
                f.status = Status::Grouped { into };
                f.next_action = format!("follow finding {into}");
            }
            (Status::Recovering | Status::Escalated, None) => {
                f.status = Status::Verifying { cleared_at_ms: now };
                f.next_check_ms = now.saturating_add(policy.pickup_ms);
                f.next_action = "verify the waiting tasks become ready and are picked up".into();
            }
            (Status::Recovering | Status::Escalated, Some(t)) if now >= t.expected_by_ms => {
                let into = root_for.get(id).copied().unwrap_or(*id);
                f.status = Status::Grouped { into };
                f.next_action = format!("follow finding {into}");
            }
            (Status::Grouped { .. }, None) => {
                // The upstream finding owns downstream pickup verification.
                f.affected.clear();
                f.tracked_waiters.clear();
                f.status = Status::Resolved { at_ms: now };
                f.next_action = "none: cleared with the cause it was grouped under".into();
            }
            _ => {}
        }
    }
    for (root, waiters) in inherited_waiters {
        let f = ledger.findings.get_mut(&root).expect("opened group root");
        for (task, project) in waiters {
            if task != f.cause.task {
                let current = f.tracked_waiters.entry(task).or_default();
                *current = current.or(project);
            }
        }
    }
    let states: BTreeMap<Uuid, TaskState> = obs.tasks.iter().map(|v| (v.task, v.state)).collect();
    for f in ledger.findings.values_mut() {
        // An escalated review stays with Global through pickup verification.
        // Older ledgers can still name Project after the handoff.
        if holds::reviewing(f) && f.escalations > 0 {
            f.owner = Actor::GlobalSupervisor;
        } else if matches!(f.status, Status::Recovering | Status::Escalated) {
            f.owner = owner_for(f.cause.project, &obs.supervised);
        }
        let settled = !obs.unsettled.contains(&f.cause.task) && holding(f, obs).is_none();
        let pickup = matches!(f.status, Status::Verifying { .. } | Status::Resolved { .. });
        f.affected.retain(|task, a| {
            a.state = states.get(task).copied();
            match a.state {
                Some(TaskState::Completed | TaskState::Canceled | TaskState::PickedUp) => false,
                Some(TaskState::Ready) => true,
                Some(TaskState::Waiting) if obs.awaiting_start.contains(task) => true,
                _ => !pickup || !settled,
            }
        });
        for (&task, &project) in &f.tracked_waiters {
            let state = states.get(&task).copied();
            let preparing = state == Some(TaskState::Waiting) && obs.awaiting_start.contains(&task);
            if state == Some(TaskState::Ready) || preparing {
                let a = f.affected.entry(task).or_insert(Affected {
                    project,
                    state,
                    ready_at_ms: None,
                    picked_up_at_ms: None,
                });
                if !preparing {
                    a.ready_at_ms.get_or_insert(now);
                }
                a.picked_up_at_ms = None;
            }
        }
        if matches!(f.status, Status::Resolved { .. }) && settled && !f.affected.is_empty() {
            f.status = Status::Verifying { cleared_at_ms: now };
            f.next_check_ms = now.saturating_add(policy.pickup_ms);
        }
        match f.status {
            Status::Recovering | Status::Escalated => {
                let Some(t) = present.get(&f.id) else {
                    continue;
                };
                if now < t.expected_by_ms
                    || f.actions
                        .last()
                        .is_some_and(|a| a.outcome == Outcome::Pending)
                {
                    continue;
                }
                if holds::applies(t) {
                    if now >= f.next_check_ms {
                        holds::advance(f, t, now, &mut out);
                    }
                    continue;
                }
                // A permission or a new fact can make an escalated finding
                // actionable between scheduled checks. Normal retries keep
                // their backoff and an outstanding action keeps its identity.
                if now < f.next_check_ms
                    && !(f.status == Status::Escalated
                        && matches!(choose(f, t, &obs.grants), Choice::Run(_, _)))
                {
                    continue;
                }
                recover(f, t, obs, policy, &mut out);
            }
            Status::Verifying { .. } => verify(f, obs, policy, &mut out),
            Status::Grouped { .. } | Status::Resolved { .. } => {}
        }
    }
    // Told once, after recovery is planned, so the notice names the next action.
    for id in opened {
        let f = ledger.findings.get_mut(&id).expect("opened above");
        notify(f, f.owner, "stalled work detected", &mut out);
        for to in bystanders(f, &obs.supervised) {
            notify(
                f,
                to,
                "your tasks wait on a stalled cause owned elsewhere",
                &mut out,
            );
        }
    }
    prune(ledger);
    ledger.outbox.extend(out.iter().cloned());
    out
}

fn recover(
    f: &mut Finding,
    t: &Transition,
    obs: &Observation,
    policy: &Policy,
    out: &mut Vec<Effect>,
) {
    let now = obs.now_ms;
    // The last action did not clear the cause by its check.
    if let Some(last) = f.actions.last() {
        let tries = f
            .actions
            .iter()
            .rev()
            .take_while(|a| a.command == last.command && a.mechanism == last.mechanism)
            .filter(|a| !matches!(a.outcome, Outcome::Superseded { .. }))
            .count();
        if tries >= policy.attempts_per_path as usize {
            f.failed_mechanisms.insert(last.mechanism.clone());
        }
    }
    match choose(f, t, &obs.grants) {
        Choice::Run(path, actor) => {
            let ordinal = u32::try_from(f.actions.len()).unwrap_or(u32::MAX);
            let id = crate::action_id(f.id, path.command, ordinal);
            f.actions.push(ActionRecord {
                id,
                actor,
                command: path.command.into(),
                mechanism: path.mechanism.into(),
                issued_at_ms: now,
                outcome: Outcome::Pending,
            });
            f.status = Status::Recovering;
            f.escalation = None;
            f.next_check_ms = now.saturating_add(policy.backoff(ordinal));
            f.next_action = suggested_action(path);
            out.push(Effect::Run {
                id,
                finding: f.id,
                actor,
                project: t.project,
                task: t.task,
                subject: t.subject,
                command: path.command.into(),
                admission_capacity: t.facts.contains(catalog::ADMISSION_CAPACITY),
            });
        }
        Choice::Escalate(missing) => {
            f.status = Status::Escalated;
            f.next_check_ms = now.saturating_add(policy.backoff_max_ms);
            f.next_action = match &missing {
                Missing::Permission { actor, command } => {
                    format!(
                        "owner: grant {} {command} or decide another path",
                        path_actor(*actor)
                    )
                }
                Missing::Decision { .. } if t.mechanism == "delivery_admission" => format!(
                    "Review the current result with task.delivery.show and resolve the admission hold before queueing. {}",
                    t.evidence.join(" ")
                ),
                Missing::Decision { .. } if t.stage == Stage::Merge => format!(
                    "inspect the merge queue and required checks: {}; follow delivery's merge outcome before retrying",
                    t.evidence.join("; ")
                ),
                Missing::Decision { failed } => format!(
                    "owner: decide how task {} proceeds; failed mechanisms: {}",
                    t.task,
                    failed.join(", ")
                ),
            };
            if f.escalation.as_ref() == Some(&missing) {
                return;
            }
            let id = crate::action_id(f.id, "escalate", f.escalations);
            f.escalations += 1;
            f.escalation = Some(missing.clone());
            out.push(Effect::Escalate {
                id,
                finding: f.id,
                missing,
                body: describe(f),
            });
        }
    }
}

fn path_actor(actor: Actor) -> String {
    match actor {
        Actor::ProjectSupervisor(p) => format!("project supervisor {p}"),
        Actor::GlobalSupervisor => "global supervisor".into(),
        Actor::Owner => "owner".into(),
    }
}

fn suggested_action(path: &catalog::Path) -> String {
    format!("run {}: {}; check again", path.command, path.does)
}

fn action_text(action: &ActionRecord, path: &catalog::Path) -> String {
    if action.outcome == Outcome::Done {
        format!(
            "{} ran {} (operation {}): {}; check again",
            path_actor(action.actor),
            action.command,
            action.id,
            path.does
        )
    } else {
        suggested_action(path)
    }
}

/// A transition showing the finding's result still blocks its task: the
/// same task and result in any stage. The result stops blocking only when it
/// is delivered or settled, or its attempt is released.
fn holding<'a>(f: &Finding, obs: &'a Observation) -> Option<&'a Transition> {
    obs.transitions
        .iter()
        .filter(|t| {
            t.task == f.cause.task
                && (t.subject == f.cause.subject
                    // A new verified refusal on the same gate replaces the generic
                    // review. Only the current review should monitor pickup.
                    || (holds::reviewing(f) && holds::applies(t)
                        && t.project == f.cause.project && t.expected_by_ms <= obs.now_ms))
        })
        .min_by_key(|t| (t.expected_by_ms, finding_id(t)))
}

fn verify(f: &mut Finding, obs: &Observation, policy: &Policy, out: &mut Vec<Effect>) {
    let now = obs.now_ms;
    // Pickup alone never resolves a finding whose result still blocks; an
    // empty waiter list is not evidence that anything was delivered.
    if holding(f, obs).is_some() {
        let next = format!(
            "wait until result {} of task {} is delivered, settled or released",
            f.cause.subject, f.cause.task
        );
        if f.next_action != next || now >= f.next_check_ms {
            f.next_action = next;
            f.next_check_ms = now.saturating_add(policy.pickup_ms);
        }
        return;
    }
    if holds::reviewing(f) && !holds::pickup_verified(f, obs, policy, out) {
        return;
    }
    if f.affected.is_empty() {
        f.status = Status::Resolved { at_ms: now };
        f.next_action = "none: no waiting task is ready and unplaced".into();
        if !f.resolution_notified {
            f.resolution_notified = true;
            notify(f, f.owner, "resolved", out);
        }
        return;
    }
    if obs.unsettled.contains(&f.cause.task) {
        // A held result or an active or replacement attempt of the cause
        // task: its waiting tasks are still legitimately blocked.
        let next = format!(
            "wait until task {} settles: an attempt still holds it or it is still open",
            f.cause.task
        );
        if f.next_action != next || now >= f.next_check_ms {
            f.next_action = next;
            f.next_check_ms = now.saturating_add(policy.pickup_ms);
        }
        return;
    }
    if now < f.next_check_ms {
        return;
    }
    f.next_check_ms = now.saturating_add(policy.pickup_ms);
    // Unplaced tasks and live offers without a start receipt both need follow-up.
    let late: Vec<(Uuid, Option<Uuid>)> = f
        .affected
        .iter()
        .map(|(task, a)| (*task, a.project))
        .collect();
    let names: Vec<String> = late
        .iter()
        .map(|(task, _)| {
            if obs.awaiting_start.contains(task) {
                format!("{task} (claimed, awaiting start receipt)")
            } else {
                format!("{task} (Ready)")
            }
        })
        .collect();
    f.next_action = format!("check why tasks are not picked up: {}", names.join(", "));
    // Not picked up in time: tell whoever owns each newly late task's
    // project, once per (cause, waiting task).
    let owners: BTreeSet<Actor> = late
        .iter()
        .filter(|(task, _)| !f.reported_late.contains(task))
        .map(|(_, project)| {
            project.map_or(Actor::GlobalSupervisor, |p| owner_for(p, &obs.supervised))
        })
        .collect();
    f.reported_late.extend(late.iter().map(|(task, _)| *task));
    for to in owners {
        notify(
            f,
            to,
            "cause cleared but waiting tasks were not picked up",
            out,
        );
    }
}

fn prune(ledger: &mut Ledger) {
    let mut resolved: Vec<(u64, Uuid)> = ledger
        .findings
        .values()
        .filter_map(|f| match f.status {
            Status::Resolved { at_ms } => Some((at_ms, f.id)),
            _ => None,
        })
        .collect();
    if resolved.len() <= RESOLVED_KEPT {
        return;
    }
    resolved.sort();
    for (_, id) in &resolved[..resolved.len() - RESOLVED_KEPT] {
        ledger.findings.remove(id);
    }
}

/// What a deployment provides to [`drive`]. `perform` must use the effect's
/// ID as its operation ID, so a replay after a restart is deduplicated.
pub trait Port {
    type Error;
    fn load(&mut self) -> Result<Option<Vec<u8>>, Self::Error>;
    fn save(&mut self, ledger: &[u8]) -> Result<(), Self::Error>;
    fn observe(&mut self) -> Result<Observation, Self::Error>;
    fn perform(&mut self, effect: &Effect) -> Result<Outcome, Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum DriveError<E> {
    Port(E),
    /// The stored ledger cannot be read; it is left as it is, never replaced.
    Ledger(&'static str),
}

/// One reconciliation with durable intent: load, step, save before any
/// effect, perform the journaled effects (including any left by a previous
/// run), and save their outcomes.
pub fn drive<P: Port>(port: &mut P, policy: &Policy) -> Result<Vec<Effect>, DriveError<P::Error>> {
    let mut ledger = match port.load().map_err(DriveError::Port)? {
        Some(bytes) => Ledger::from_bytes(&bytes).map_err(DriveError::Ledger)?,
        None => Ledger::default(),
    };
    let obs = port.observe().map_err(DriveError::Port)?;
    step(&mut ledger, &obs, policy);
    port.save(&ledger.to_bytes()).map_err(DriveError::Port)?;
    let effects = ledger.outbox.clone();
    for effect in &effects {
        let outcome = port.perform(effect).map_err(DriveError::Port)?;
        ledger.settle(effect.id(), outcome, obs.now_ms);
        port.save(&ledger.to_bytes()).map_err(DriveError::Port)?;
    }
    Ok(effects)
}
