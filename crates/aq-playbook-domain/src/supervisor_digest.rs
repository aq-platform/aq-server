//! Long-running supervisors P6 (design §7.2): the digest. A pure composer
//! turns the source rows of one moment into findings, facts AQ detects
//! mechanically against the `supervisor` Settings, and renders them as one
//! inbox message grouped by cause. The supervisor judges what each finding
//! means. [`store`] gathers the rows and runs the tick that delivers digests.
use crate::{Result, delivery_store::SUPERVISOR_MESSAGE_BYTES};
use aq_role_settings::supervisor::SupervisorLimits;
use aq_row_retention::observation_quota::Pressure;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use uuid::Uuid;

#[cfg(feature = "project_environments")]
pub mod environment_capacity;
pub mod health;
pub mod store;

#[derive(Clone, Copy)]
pub struct WorkerScope<'a> {
    pub projects: &'a aq_project_policy::ProjectConfig,
    pub offline_after_secs: u64,
    #[cfg(feature = "project_environments")]
    pub boot: Option<&'a aq_environments::BootEnvironments<'a>>,
}

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
/// The hold reasons of an attempt that never started, or stopped before it
/// produced anything; they are reported as never started, not as holds.
const UNSTARTED_HOLDS: [&str; 2] = ["launch_closure_pending", "stopped_without_result"];
/// Playbook commands whose long run is a wait for the merge queue or CI.
const MERGE_COMMANDS: [&str; 2] = ["pull_request.merge", "pull_request.await_checks"];
/// A playbook command that runs for as long as its task's work exists.
const LIFETIME_COMMANDS: [&str; 1] = ["work.ensure"];

/// Whose digest: a project supervisor's or the global supervisor's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Project(Uuid),
    Global,
}

/// What a digest compares with: the `supervisor` Settings group and the
/// delivery limit on a merge queue wait. Read at each tick, so an owner edit
/// applies at the next digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub limits: SupervisorLimits,
    pub longest_merge_queue_wait_ms: u64,
}

/// An attempt that holds its task, started, and has neither a result nor a hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveAttempt {
    pub project: Uuid,
    pub task: Uuid,
    pub attempt: Uuid,
    pub node: Uuid,
    /// The newest session progress event, command or commit, else the start.
    pub active_at_ms: i64,
    /// The stall ladder's rung for the attempt, when it has an episode.
    pub stall_rung: Option<String>,
    /// Whether telemetry was enrolled, rather than merely configured.
    pub observation_enrolled: bool,
    /// The worker last contacted AQ on the launch boot within the offline window.
    pub worker_heartbeating: bool,
    /// The server's terminal refusal of the attempt's current observation
    /// source, when it has one: its records are dropped from then on.
    pub observation_refusal: Option<ObservationRefusal>,
}

/// A recorded `observation_source_refusals` row of an attempt's newest source
/// generation. It stands: later records of that generation are dropped, so
/// silence after it says nothing about whether the session still runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationRefusal {
    /// `parser`, `binding`, `provenance` or `control_shape`.
    pub reason: String,
    /// The node sequence of the refused record.
    pub sequence: i64,
    pub refused_at_ms: i64,
}

/// Failures of one playbook step for one subject since it last succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepFailures {
    pub project: Uuid,
    pub step: String,
    pub subject: String,
    /// The failed status and, when the answer names one, its reason.
    pub cause: String,
    pub count: u64,
    pub first_ms: i64,
    pub last_ms: i64,
}

/// A playbook host operation still `running`, or an admission still pending
/// or unknown (`command` is then `playbook.admission`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningOperation {
    pub project: Uuid,
    pub operation: Uuid,
    pub command: String,
    /// The task, or for an admission the playbook's name.
    pub subject: Option<String>,
    pub status: String,
    pub since_ms: i64,
    pub pull_request: Option<String>,
    pub checks_state: Option<String>,
}

/// One current hold (`supervisor_hold_waits`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub project: Uuid,
    pub task: Uuid,
    /// A task paused before its first attempt has none.
    pub attempt: Option<Uuid>,
    pub reason: String,
    /// What groups it beyond its reason: the failed check or an agent's blocker.
    pub cause: Option<String>,
    /// The current policy report and its scoped evidence. Never part of the wake identity.
    pub report: Option<PolicyReport>,
    pub since_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyReport {
    subject: Uuid,
    read: String,
    sample: Option<String>,
}

impl PolicyReport {
    fn new(project: Uuid, id: Uuid, revision: &str, sample: Option<String>) -> Self {
        let request = crate::hold_notice::result_request(id, revision);
        Self {
            subject: aq_stall_ladder::followthrough::holds::review_subject(project, id, "policy"),
            read: format!("Read result.detail {request}"),
            sample,
        }
    }
}

/// An attempt offered and never started: no start receipt, and its offer expired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnstartedOffer {
    pub project: Uuid,
    pub task: Uuid,
    pub attempt: Uuid,
    pub expired_at_ms: i64,
}

/// One minute of the capacity sampler (`dashboard.capacity`'s history).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapacityMinute {
    pub minute_ms: i64,
    /// Ready tasks in Graph, when the sampler could count them.
    pub ready: Option<i64>,
    /// Ready tasks of each project the sampler read.
    pub ready_by_project: BTreeMap<Uuid, i64>,
    /// Free slots of online machines.
    pub free_slots: i64,
    /// Online machines with a free slot.
    pub idle_machines: i64,
}

/// Confirmed completions of a project: in the last hour, and in the trailing
/// `digest_throughput_window_ms` before that hour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completions {
    pub project: Uuid,
    pub recent: u64,
    pub baseline: u64,
}

/// An enabled supervisor and its session, for the global digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorState {
    pub conversation: Uuid,
    /// `None` for the global supervisor.
    pub project: Option<Uuid>,
    pub label: String,
    /// The actor ID used for command audit across session restarts.
    pub actor: Uuid,
    /// `None` while no controller has reported a session.
    pub phase: Option<String>,
    pub heartbeat_at_ms: Option<i64>,
    pub restarts: u64,
    pub last_error: Option<String>,
    /// The oldest delivered inbox message it has not acknowledged.
    pub unread_since_ms: Option<i64>,
    /// Since when its digests have carried the same, non-empty, finding set.
    pub unchanged_since_ms: Option<i64>,
    /// Its newest command.
    pub last_command_ms: Option<i64>,
}

/// Retries of one task by one supervisor since the task's newest result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorRetries {
    pub project: Uuid,
    pub task: Uuid,
    pub actor: Uuid,
    pub count: u64,
    pub last_ms: i64,
}

/// A configured provider login the provider refused (`needs_reload`): it is
/// not selected until `provider.credential.reload` stores a newer one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialNeedsReload {
    pub provider: String,
    pub account_reference: String,
    /// `refresh_token_reused` or `invalid_grant`.
    pub reason: String,
    pub since_ms: i64,
}

/// A playbook source whose saved text is not the one its active run was
/// compiled from: the edit is not in force.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleSource {
    pub id: String,
    /// `None` for a server playbook.
    pub project: Option<Uuid>,
    pub edited_at_ms: i64,
}

/// The source rows of one moment, for every project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sources {
    /// Current node slot union and journal coverage, refreshed by every sweep.
    pub worker_slots: Vec<(Uuid, String, String)>,
    pub default_branch_checks: Vec<aq_delivery::default_branch_checks::Observation>,
    pub active: Vec<ActiveAttempt>,
    /// Recent worker ingress refusals make a lack of progress inconclusive.
    pub telemetry_degraded: bool,
    pub observation_quota: HashMap<Uuid, Pressure>,
    pub quota_refused_nodes: BTreeSet<Uuid>,
    pub failures: Vec<StepFailures>,
    pub running: Vec<RunningOperation>,
    pub holds: Vec<Hold>,
    pub escalated: Vec<Finding>,
    pub unstarted: Vec<UnstartedOffer>,
    /// Oldest first.
    pub capacity: Vec<CapacityMinute>,
    #[cfg(feature = "project_environments")]
    pub environments: Vec<environment_capacity::Observation>,
    /// Poll decisions in the newest scheduling minute, node ineligibility first.
    /// Counts are observations, including repeated polls, not ready tasks.
    /// The final field lists distinct observed task IDs (poll-level reasons have none).
    pub waiting: Vec<(String, i64, Vec<Uuid>)>,
    pub dependency_waits: Vec<DependencyWait>,
    /// Last truncated Context refusals: project, task, observed time.
    pub context_truncated: Vec<(Uuid, Uuid, i64)>,
    pub completions: Vec<Completions>,
    pub supervisors: Vec<SupervisorState>,
    pub retries: Vec<SupervisorRetries>,
    pub credentials: Vec<CredentialNeedsReload>,
    /// The standing health check's rows.
    pub health: health::Health,
    pub stale_sources: Vec<StaleSource>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyWait {
    pub project: Uuid,
    pub task: Uuid,
    pub blocker: Uuid,
    pub edge: Uuid,
    pub why: String,
    pub since_ms: i64,
}

/// The signals of design §7.2, in the order a digest lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    DefaultBranchRed,
    Supervisor,
    Credential,
    Health,
    RepeatedFailure,
    OperationRunning,
    Hold,
    NeverStarted,
    NoProgress,
    ObservationGap,
    ObservationQuota,
    MergeQueue,
    WorkerAvailability,
    IdleSlots,
    DependencyWait,
    ThroughputDrop,
    RepeatedOverride,
    StalePlaybook,
    Project,
}

impl Signal {
    fn title(self) -> &'static str {
        match self {
            Self::DefaultBranchRed => "Default branch red",
            Self::Supervisor => "Supervisors failed or silent",
            Self::Credential => "Provider logins needing a reload",
            Self::Health => "Standing health checks",
            Self::RepeatedFailure => "Steps failing repeatedly",
            Self::OperationRunning => "Operations stuck running",
            Self::Hold => "Holds",
            Self::NeverStarted => "Attempts that never started",
            Self::NoProgress => "Tasks without progress",
            Self::ObservationGap => "Observation gaps",
            Self::ObservationQuota => "Observation quota",
            Self::MergeQueue => "Merge queue and CI",
            Self::WorkerAvailability => "Worker slot availability",
            Self::IdleSlots => "Idle fleet slots and Graph-ready candidates",
            Self::DependencyWait => "Dependency waits to review while slots are idle",
            Self::ThroughputDrop => "Throughput dropping",
            Self::RepeatedOverride => "Repeated supervisor overrides",
            Self::StalePlaybook => "Playbook edits not in force",
            Self::Project => "Project digests",
        }
    }

    fn noun(self, count: usize) -> &'static str {
        let one = count == 1;
        match self {
            Self::DefaultBranchRed => "default branch red",
            Self::Supervisor if one => "supervisor failed or silent",
            Self::Supervisor => "supervisors failed or silent",
            Self::Credential if one => "provider login needing a reload",
            Self::Credential => "provider logins needing a reload",
            Self::Health if one => "standing health check failing",
            Self::Health => "standing health checks failing",
            Self::RepeatedFailure if one => "step failing repeatedly",
            Self::RepeatedFailure => "steps failing repeatedly",
            Self::OperationRunning if one => "operation stuck running",
            Self::OperationRunning => "operations stuck running",
            Self::Hold if one => "hold",
            Self::Hold => "holds",
            Self::NeverStarted if one => "attempt never started",
            Self::NeverStarted => "attempts never started",
            Self::ObservationGap if one => "observation gap",
            Self::ObservationGap => "observation gaps",
            Self::ObservationQuota if one => "observation quota finding",
            Self::ObservationQuota => "observation quota findings",
            Self::NoProgress if one => "task without progress",
            Self::NoProgress => "tasks without progress",
            Self::MergeQueue if one => "result waiting to merge",
            Self::MergeQueue => "results waiting to merge",
            Self::WorkerAvailability => "worker slot availability",
            Self::IdleSlots => "idle fleet slots and Graph-ready candidates",
            Self::DependencyWait if one => "dependency wait to review",
            Self::DependencyWait => "dependency waits to review",
            Self::ThroughputDrop => "throughput drop",
            Self::RepeatedOverride if one => "repeated override",
            Self::RepeatedOverride => "repeated overrides",
            Self::StalePlaybook if one => "playbook edit not in force",
            Self::StalePlaybook => "playbook edits not in force",
            Self::Project => "project digest",
        }
    }
}

/// One fact. Its identity is the signal, cause, project and subject; the count
/// and the ages in `detail` change from one digest to the next without
/// making it another finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub signal: Signal,
    /// The cause it is grouped by within its signal.
    pub cause: String,
    pub project: Option<Uuid>,
    /// What it is about: a task, an operation, a supervisor or the fleet.
    pub subject: String,
    pub count: u64,
    pub since_ms: i64,
    /// The fact as the digest prints it.
    pub detail: String,
    /// Whether the detail includes a pinned result read. Used only when rendering.
    #[serde(skip)]
    pinned_result_read: bool,
    /// Set only for an active attempt with a trustworthy observation source.
    #[serde(skip)]
    silent_attempt: Option<Uuid>,
}

/// Untrusted or free text, short and on one line.
fn clean(text: &str) -> String {
    let text: String = text.chars().filter(|c| !c.is_control()).take(160).collect();
    text.trim().to_owned()
}

/// A subject that is a task is named as one.
fn subject(text: &str) -> String {
    match Uuid::parse_str(text) {
        Ok(task) => format!("task {task}"),
        Err(_) => format!("subject {}", clean(text)),
    }
}

fn ms(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// At least `threshold` has passed since `since`.
fn reached(now: i64, since: i64, threshold: u64) -> bool {
    now.saturating_sub(since) >= ms(threshold)
}

fn finding(
    signal: Signal,
    cause: impl Into<String>,
    project: Option<Uuid>,
    subject: impl Into<String>,
    (count, since_ms): (u64, i64),
    detail: String,
) -> Finding {
    Finding {
        signal,
        cause: cause.into(),
        project,
        subject: subject.into(),
        count,
        since_ms,
        detail,
        pinned_result_read: false,
        silent_attempt: None,
    }
}

/// The findings of one digest. A project digest holds its project's findings
/// only. The global digest holds the fleet's, those of projects
/// without a supervisor of their own, supervisor liveness, repeated
/// overrides, and a count line for each supervised project with findings.
/// Missing retry inputs and stale active attempts remain visible in both scopes.
pub fn compose(scope: Scope, now: i64, settings: &Settings, sources: &Sources) -> Vec<Finding> {
    let supervised: BTreeSet<Uuid> = sources
        .supervisors
        .iter()
        .filter_map(|s| s.project)
        .collect();
    let mine = |project: Uuid| match scope {
        Scope::Project(own) => project == own,
        Scope::Global => !supervised.contains(&project),
    };
    let mut out = Vec::new();
    project_findings(&mut out, now, settings, sources, &mine);
    if scope == Scope::Global {
        // The project already received the original hold. Once Global owns
        // its review, a project count alone cannot identify the stuck task.
        out.extend(
            sources
                .escalated
                .iter()
                .filter(|f| f.project.is_some_and(|p| supervised.contains(&p)))
                .cloned(),
        );
        fleet_findings(&mut out, now, settings, sources);
        supervisor_findings(&mut out, now, &settings.limits, sources);
        project_counts(&mut out, now, settings, sources);
    }
    out
}

fn project_findings(
    out: &mut Vec<Finding>,
    now: i64,
    settings: &Settings,
    sources: &Sources,
    mine: &impl Fn(Uuid) -> bool,
) {
    default_branch_findings(out, &sources.default_branch_checks, mine);
    for wait in sources
        .dependency_waits
        .iter()
        .filter(|wait| mine(wait.project))
    {
        out.push(finding(
            Signal::DependencyWait,
            clean(&wait.why),
            Some(wait.project),
            wait.edge.to_string(),
            (1, wait.since_ms),
            format!(
                "Task {} waits on {} (edge {}). Why: {}. Check whether the named artifact is already on main or the edge is ordering only, then record the review with the dependency action.",
                wait.task, wait.blocker, wait.edge, clean(&wait.why)
            ),
        ));
    }
    #[cfg(feature = "project_environments")]
    for observation in sources.environments.iter().filter(|r| mine(r.project)) {
        let fleet = sources
            .capacity
            .last()
            .filter(|m| now.saturating_sub(m.minute_ms) <= 2 * MINUTE_MS);
        out.push(observation.finding(fleet));
    }
    for &(project, task, since) in sources.context_truncated.iter().filter(|r| mine(r.0)) {
        out.push(finding(
            Signal::NoProgress, "context_truncated", Some(project), task.to_string(),
            (1, since),
            format!("task {task}: context_truncated; readiness unknown because the last Graph Context omitted relationships (observed {since})"),
        ));
    }
    let limits = &settings.limits;
    for f in sources.failures.iter().filter(|f| mine(f.project)) {
        if f.count >= limits.digest_repeat_failures {
            let cause = clean(&f.cause);
            out.push(finding(
                Signal::RepeatedFailure,
                format!("{} {cause}", clean(&f.step)),
                Some(f.project),
                clean(&f.subject),
                (f.count, f.first_ms),
                format!(
                    "{} for {}: {} failures ({cause}) since {} ago, the last {} ago",
                    clean(&f.step),
                    subject(&f.subject),
                    f.count,
                    age(now - f.first_ms),
                    age(now - f.last_ms)
                ),
            ));
        }
    }
    for r in sources.running.iter().filter(|r| mine(r.project)) {
        let command = r.command.as_str();
        if LIFETIME_COMMANDS.contains(&command)
            || !reached(now, r.since_ms, limits.digest_operation_running_ms)
        {
            continue;
        }
        let about = r.subject.as_deref().map(subject).unwrap_or_default();
        if MERGE_COMMANDS.contains(&command) {
            let pr = r.pull_request.as_deref().map(clean).unwrap_or_default();
            let checks = r.checks_state.as_deref().unwrap_or("unknown");
            let cause = match command {
                "pull_request.merge" => "waiting to merge",
                _ => "waiting for checks",
            };
            out.push(finding(
                Signal::MergeQueue,
                cause,
                Some(r.project),
                r.operation.to_string(),
                (1, r.since_ms),
                format!(
                    "{about}, pull request {pr}: {command} operation {} running for {}, checks {checks}; the longest merge queue wait is {}",
                    r.operation,
                    age(now - r.since_ms),
                    age(ms(settings.longest_merge_queue_wait_ms))
                ),
            ));
            continue;
        }
        let what = if command == "playbook.admission" {
            format!(
                "playbook admission {} of playbook {}",
                r.operation,
                r.subject.as_deref().map(clean).unwrap_or_default()
            )
        } else {
            format!("{command} operation {} for {about}", r.operation)
        };
        out.push(finding(
            Signal::OperationRunning,
            clean(command),
            Some(r.project),
            r.operation.to_string(),
            (1, r.since_ms),
            format!(
                "{what}: {} for {}, past {}",
                clean(&r.status),
                age(now - r.since_ms),
                age(ms(limits.digest_operation_running_ms))
            ),
        ));
    }
    for h in sources
        .holds
        .iter()
        .filter(|h| mine(h.project) && crate::hold_notice::actionable(&h.reason))
    {
        let reason = clean(&h.reason);
        let attempt = h
            .attempt
            .map(|id| format!(", attempt {id}"))
            .unwrap_or_default();
        let mut detail = format!(
            "task {}{attempt}: held for {}",
            h.task,
            age(now - h.since_ms)
        );
        if let Some(report) = &h.report {
            detail.push_str(". ");
            detail.push_str(&report.read);
            if let Some(sample) = &report.sample {
                detail.push_str(". ");
                detail.push_str(sample);
            }
        }
        let (signal, cause) = if UNSTARTED_HOLDS.contains(&h.reason.as_str()) {
            (Signal::NeverStarted, reason)
        } else {
            match &h.cause {
                Some(cause) => (Signal::Hold, format!("{reason}, {cause}")),
                None => (Signal::Hold, reason),
            }
        };
        let mut item = finding(
            signal,
            cause,
            Some(h.project),
            h.task.to_string(),
            (1, h.since_ms),
            detail,
        );
        item.pinned_result_read = h.report.is_some();
        out.push(item);
    }
    for o in sources.unstarted.iter().filter(|o| mine(o.project)) {
        if reached(now, o.expired_at_ms, limits.digest_no_progress_ms) {
            out.push(finding(
                Signal::NeverStarted,
                "offer not accepted",
                Some(o.project),
                o.task.to_string(),
                (1, o.expired_at_ms),
                format!(
                    "task {}, attempt {}: offer expired {} ago and the attempt never started",
                    o.task,
                    o.attempt,
                    age(now - o.expired_at_ms)
                ),
            ));
        }
    }
    for a in sources.active.iter().filter(|a| mine(a.project)) {
        let quota_blocked = observation_quota_finding(out, a, sources);
        if reached(now, a.active_at_ms, limits.digest_no_progress_ms) {
            if let Some(r) = &a.observation_refusal {
                out.push(refused_observations(a, r, now));
                continue;
            }
            if quota_blocked {
                continue;
            }
            if sources.telemetry_degraded {
                out.push(finding(
                    Signal::ObservationGap,
                    "telemetry_ingress_refused",
                    Some(a.project),
                    a.task.to_string(),
                    (1, a.active_at_ms),
                    format!(
                        "task {}, attempt {}: worker telemetry degraded; progress is unknown",
                        a.task, a.attempt
                    ),
                ));
                continue;
            }
            if !a.observation_enrolled && !a.worker_heartbeating {
                out.push(finding(
                    Signal::ObservationGap,
                    "no_observation_source",
                    Some(a.project),
                    a.task.to_string(),
                    (1, a.active_at_ms),
                    format!("task {}, attempt {}: observation gap (no_observation_source); progress is unknown", a.task, a.attempt),
                ));
                continue;
            }
            let elapsed = age(now - a.active_at_ms);
            let (cause, detail) = if a.observation_enrolled {
                let cause = match &a.stall_rung {
                    Some(rung) => {
                        format!("no session event, commit or command; stall ladder {rung}")
                    }
                    None => "no session event, commit or command".to_owned(),
                };
                (
                    cause,
                    format!(
                        "task {}, attempt {}: no progress for {elapsed}",
                        a.task, a.attempt
                    ),
                )
            } else {
                (
                    "no harness activity observed on a heartbeating worker".to_owned(),
                    format!(
                        "Task {} attempt {} has had no observed harness activity for {elapsed} while the worker continues to heartbeat.",
                        a.task, a.attempt
                    ),
                )
            };
            let mut item = finding(
                Signal::NoProgress,
                cause,
                Some(a.project),
                a.task.to_string(),
                (1, a.active_at_ms),
                detail,
            );
            item.silent_attempt = Some(a.attempt);
            out.push(item);
        }
    }
    for c in sources.completions.iter().filter(|c| mine(c.project)) {
        throughput(out, Some(c.project), (c.recent, c.baseline), limits);
    }
    health::project_findings(out, now, &sources.health, mine);
    let stale = sources.stale_sources.iter();
    out.extend(
        stale
            .filter(|s| s.project.is_some_and(mine))
            .map(|s| stale_source(s, now)),
    );
}

fn stale_source(s: &StaleSource, now: i64) -> Finding {
    let id = clean(&s.id);
    let detail = format!(
        "playbook {id}: its text was saved {} ago and is newer than its active run, so the active run still decides. Compile it with playbook.library.compile",
        age(now - s.edited_at_ms)
    );
    finding(
        Signal::StalePlaybook,
        "saved text not compiled",
        s.project,
        id,
        (1, s.edited_at_ms),
        detail,
    )
}

fn observation_quota_finding(out: &mut Vec<Finding>, a: &ActiveAttempt, sources: &Sources) -> bool {
    let pressure = sources.observation_quota.get(&a.node).copied();
    let refused = sources.quota_refused_nodes.contains(&a.node);
    let exhausted = refused || pressure.is_some_and(Pressure::exhausted);
    if exhausted || pressure.is_some() {
        let detail = if let Some(p) = pressure {
            format!(
                "{} {} in use, {} retained, limit {}",
                p.used, p.resource, p.retained, p.limit
            )
        } else {
            "a recent observation upload exceeded the available quota".to_owned()
        };
        let (cause, effect) = if exhausted {
            (
                "observation_quota_exhausted",
                "Observation delivery may be delayed",
            )
        } else {
            (
                "observation_quota_released",
                "Finished attempts released quota for live observations",
            )
        };
        out.push(finding(
            Signal::ObservationQuota,
            cause,
            Some(a.project),
            a.task.to_string(),
            (1, a.active_at_ms),
            format!(
                "task {}, attempt {}, node {}: {detail}. {effect}.",
                a.task, a.attempt, a.node
            ),
        ));
    }
    exhausted
}

/// An attempt whose observation source the server refused: an observation
/// gap with the refusal's reason, not a task without progress. A parser
/// refusal names the worker's parser drift and the deploy-time check.
fn refused_observations(a: &ActiveAttempt, r: &ObservationRefusal, now: i64) -> Finding {
    let reason = clean(&r.reason);
    let hint = if reason == "parser" {
        "; the worker stamped a parser the accounting catalog does not list (parser drift): \
         run scripts/check-observation-parsers.py, see docs/operations/observation-parser-drift.md"
    } else {
        ""
    };
    finding(
        Signal::ObservationGap,
        format!("observation_refused: {reason}"),
        Some(a.project),
        a.task.to_string(),
        (1, r.refused_at_ms),
        format!(
            "task {}, attempt {}: the server refused its observation source ({reason} refusal at node \
             sequence {}, {} ago) and drops its records; whether the session still runs is unknown, \
             it is not reported as stalled{hint}",
            a.task,
            a.attempt,
            r.sequence,
            age(now - r.refused_at_ms)
        ),
    )
}

/// Current heads only. Pending does not raise a red finding; a green head
/// ends the previous red streak. History is bounded by mail retention.
fn default_branch_findings(
    out: &mut Vec<Finding>,
    rows: &[aq_delivery::default_branch_checks::Observation],
    mine: &impl Fn(Uuid) -> bool,
) {
    let mut projects: BTreeMap<Uuid, Vec<_>> = BTreeMap::new();
    for row in rows.iter().filter(|r| mine(r.project_id)) {
        projects.entry(row.project_id).or_default().push(row);
    }
    for (project, mut rows) in projects {
        rows.sort_by_key(|r| (r.observed_at_ms, &r.head));
        let current = rows.last().expect("project has observations");
        if current.state != "red" {
            continue;
        }
        let green = rows.iter().rposition(|r| r.state == "green");
        let streak = &rows[green.map_or(0, |i| i + 1)..];
        let first = streak
            .iter()
            .filter(|r| r.state == "red")
            .min_by_key(|r| r.red_since_ms.unwrap_or(r.observed_at_ms))
            .expect("current head is red");
        let since = first.red_since_ms.unwrap_or(first.observed_at_ms);
        let task = first
            .merged_by_task
            .map_or_else(|| "unknown task".to_owned(), |task| format!("task {task}"));
        let last_green = green.map_or("unknown", |i| rows[i].head.as_str());
        let failing: Vec<_> = current.failing.iter().map(|name| clean(name)).collect();
        out.push(finding(
            Signal::DefaultBranchRed, "default branch red", Some(project), &current.head,
            (failing.len() as u64, since),
            format!("default branch red since {since}, since merge {} ({task}); head {}; failing checks: {}; last green head {last_green}",
                first.head, current.head, failing.join(", ")),
        ));
    }
}

/// A drop when the last hour's completions are at most
/// `100 - digest_throughput_drop_pct` percent of the trailing window's hourly
/// rate, that is when they dropped by at least `digest_throughput_drop_pct`.
fn throughput(
    out: &mut Vec<Finding>,
    project: Option<Uuid>,
    (recent, baseline): (u64, u64),
    limits: &SupervisorLimits,
) {
    let window = u128::from(limits.digest_throughput_window_ms.max(1));
    let kept = u128::from(100u64.saturating_sub(limits.digest_throughput_drop_pct));
    let dropped =
        u128::from(recent) * window * 100 <= u128::from(baseline) * HOUR_MS as u128 * kept;
    if baseline == 0 || !dropped {
        return;
    }
    let rate = baseline as f64 * HOUR_MS as f64 / window as f64;
    let whose = project.map_or("the fleet".to_owned(), |p| format!("project {p}"));
    out.push(finding(
        Signal::ThroughputDrop,
        "completions per hour",
        project,
        project.map_or("fleet".to_owned(), |p| p.to_string()),
        (recent, 0),
        format!(
            "{whose}: {recent} completions in the last hour against {rate:.1} per hour over the {} before it, a drop of at least {}%",
            age(ms(limits.digest_throughput_window_ms)),
            limits.digest_throughput_drop_pct
        ),
    ));
}

fn fleet_findings(out: &mut Vec<Finding>, now: i64, settings: &Settings, sources: &Sources) {
    for (node, key, detail) in &sources.worker_slots {
        out.push(finding(
            Signal::WorkerAvailability,
            key,
            None,
            node.to_string(),
            (1, now),
            format!("node {node}: {detail}"),
        ));
    }
    health::fleet_findings(out, now, &settings.limits, &sources.health);
    let stale = sources.stale_sources.iter();
    out.extend(
        stale
            .filter(|s| s.project.is_none())
            .map(|s| stale_source(s, now)),
    );
    for c in &sources.credentials {
        let (provider, account) = (clean(&c.provider), clean(&c.account_reference));
        out.push(finding(
            Signal::Credential,
            clean(&c.reason),
            None,
            format!("{provider} account {account}"),
            (1, c.since_ms),
            format!(
                "{provider} account {account}: the provider refused its stored login ({}) {} ago, so it is not selected; log in again on the source host and run provider.credential.reload",
                clean(&c.reason),
                age(now - c.since_ms)
            ),
        ));
    }
    if let Some((start, newest)) = idle_run(now, &sources.capacity)
        && reached(now, start, settings.limits.digest_no_progress_ms)
    {
        let reasons: Vec<String> = sources
            .waiting
            .iter()
            .take(5)
            .map(|(reason, count, tasks)| {
                let explanation = match reason.as_str() {
                    "zero_available_slots" => "; constraint: the polling node advertised zero available slots; fleet free slots may belong to other nodes or polls",
                    "inventory_commit_rejected" => "; constraint: the server refused the node's latest capability inventory at commit_inventory and its last accepted inventory has expired, so the node's free slots receive no offers until a report is accepted",
                    "inventory_rejected" => "; constraint: the server refused the node's latest capability inventory and its last accepted inventory has expired, so the node's free slots receive no offers until a report is accepted",
                    "inventory_missing" | "inventory_stale" => "; constraint: the node has no live accepted capability inventory, so its free slots receive no offers until a report is accepted",
                    "project_node_ineligible" => "; constraint: the polling node is excluded by the project node/group eligibility policy",
                    _ => "",
                };
                let tasks = if tasks.is_empty() {
                    String::new()
                } else {
                    format!("; observed task IDs: {}", tasks.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "))
                };
                format!("{} ({count} poll decisions{explanation}{tasks})", clean(reason))
            })
            .collect();
        let reasons = match reasons.is_empty() {
            true => String::new(),
            false => format!(
                ". Poll decisions from the latest recorded minute are sampled separately from fleet capacity. {}",
                reasons.join(", ")
            ),
        };
        out.push(finding(
            Signal::IdleSlots,
            "free slots while tasks are ready",
            None,
            "fleet",
            (u64::try_from(newest.free_slots).unwrap_or(0), start),
            format!(
                "The latest fleet sample counted {} free slots on {} machines and {} Graph-ready candidates. Both counts were nonzero in consecutive samples spanning {}. The Graph count precedes full AQ admission. Check task.work and task.admission.inspect for current holds and admission decisions{reasons}",
                newest.free_slots,
                newest.idle_machines,
                newest.ready.unwrap_or(0),
                age(now - start)
            ),
        ));
    }
    let (recent, baseline) = sources
        .completions
        .iter()
        .fold((0, 0), |(r, b), c| (r + c.recent, b + c.baseline));
    throughput(out, None, (recent, baseline), &settings.limits);
}

/// The run of minutes, ending at the newest sample, in which online machines
/// had free slots while tasks were `ready`: its start and its newest minute.
/// A sampler that stopped more than two minutes ago reports nothing.
fn idle_run(now: i64, minutes: &[CapacityMinute]) -> Option<(i64, &CapacityMinute)> {
    let idle = |m: &CapacityMinute| m.free_slots > 0 && m.ready.is_some_and(|r| r > 0);
    let newest = minutes.last().filter(|m| idle(m))?;
    if now.saturating_sub(newest.minute_ms) > 2 * MINUTE_MS {
        return None;
    }
    let mut start = newest.minute_ms;
    for m in minutes.iter().rev().skip(1) {
        if !idle(m) || m.minute_ms != start - MINUTE_MS {
            break;
        }
        start = m.minute_ms;
    }
    Some((start, newest))
}

fn supervisor_findings(
    out: &mut Vec<Finding>,
    now: i64,
    limits: &SupervisorLimits,
    sources: &Sources,
) {
    for s in &sources.supervisors {
        let Some(project) = s.project else { continue };
        let name = format!("supervisor {} (project {project})", clean(&s.label));
        let stale = limits.digest_stale_finding_ms;
        let (cause, since, detail) = match (s.phase.as_deref(), s.heartbeat_at_ms) {
            (Some("crashlooping"), _) => (
                "crashlooping",
                s.heartbeat_at_ms.unwrap_or(now),
                format!(
                    "{name}: crashlooping ({} restarts), last exit: {}",
                    s.restarts,
                    s.last_error
                        .as_deref()
                        .map(clean)
                        .unwrap_or_else(|| "unknown".into())
                ),
            ),
            (Some("stopped"), _) => (
                "stopped while enabled",
                s.heartbeat_at_ms.unwrap_or(now),
                format!("{name}: stopped while it is enabled"),
            ),
            (None, _) | (_, None) => (
                "dead",
                now,
                format!("{name}: enabled, and no controller has reported a session"),
            ),
            (_, Some(beat)) if reached(now, beat, limits.heartbeat_stale_ms) => (
                "dead",
                beat,
                format!("{name}: no controller heartbeat for {}", age(now - beat)),
            ),
            _ => match (s.unread_since_ms, s.unchanged_since_ms) {
                (Some(unread), _) if reached(now, unread, stale) => (
                    "silent",
                    unread,
                    format!("{name}: delivered mail unread for {}", age(now - unread)),
                ),
                (_, Some(same))
                    if reached(now, same, stale) && s.last_command_ms.is_none_or(|c| c < same) =>
                {
                    (
                        "silent",
                        same,
                        format!(
                            "{name}: the same findings for {} and no command since",
                            age(now - same)
                        ),
                    )
                }
                _ => continue,
            },
        };
        out.push(finding(
            Signal::Supervisor,
            cause,
            Some(project),
            s.conversation.to_string(),
            (s.restarts, since),
            detail,
        ));
    }
    for r in &sources.retries {
        if r.count < limits.digest_repeat_overrides {
            continue;
        }
        let label = sources
            .supervisors
            .iter()
            .find(|s| s.actor == r.actor)
            .map_or_else(|| format!("actor {}", r.actor), |s| clean(&s.label));
        out.push(finding(
            Signal::RepeatedOverride,
            "task.retry repeated without a new result",
            Some(r.project),
            r.task.to_string(),
            (r.count, r.last_ms),
            format!(
                "supervisor {label} retried task {} (project {}) {} times since its last result, the last {} ago",
                r.task,
                r.project,
                r.count,
                age(now - r.last_ms)
            ),
        ));
    }
}

/// Count each supervised project's findings and surface stale attempts individually.
fn project_counts(out: &mut Vec<Finding>, now: i64, settings: &Settings, sources: &Sources) {
    for s in &sources.supervisors {
        let Some(project) = s.project else { continue };
        let mut counts: BTreeMap<Signal, usize> = BTreeMap::new();
        for mut f in compose(Scope::Project(project), now, settings, sources) {
            if f.project == Some(project) {
                *counts.entry(f.signal).or_default() += 1;
                // Unrelated project activity can keep a supervisor current while a
                // run is stuck. Identify each replacement even if counts are flat.
                if let Some(attempt) = f.silent_attempt
                    && reached(now, f.since_ms, settings.limits.digest_stale_finding_ms)
                {
                    f.subject = attempt.to_string();
                    f.detail = format!(
                        "project {project}, {}. Check task.work and worker activity. Preserve edits and respect provider safeguards. Verify progress or record the blocker and next check",
                        f.detail.trim_end_matches('.')
                    );
                    out.push(f);
                }
            }
        }
        if counts.is_empty() {
            continue;
        }
        let total: usize = counts.values().sum();
        let parts: Vec<String> = counts
            .iter()
            .map(|(signal, n)| format!("{n} {}", signal.noun(*n)))
            .collect();
        out.push(finding(
            Signal::Project,
            "findings per project",
            Some(project),
            project.to_string(),
            (total as u64, now),
            format!(
                "project {} ({project}): {}",
                clean(&s.label),
                parts.join(", ")
            ),
        ));
    }
}

/// The identity of a finding set: the same findings give the same digest,
/// whatever their counts and ages.
pub fn finding_set(findings: &[Finding]) -> Result<String> {
    let set: BTreeSet<(Signal, &str, Option<Uuid>, &str)> = findings
        .iter()
        .map(|f| (f.signal, f.cause.as_str(), f.project, f.subject.as_str()))
        .collect();
    crate::digest(&("aq.supervisor.digest", set))
}

/// Whether to deliver a digest whose finding set is `digest`. A digest is a
/// wake of the supervisor, so one whose finding set is the last delivered one
/// is not delivered, with or without findings: its ages would be the only news
/// and the supervisor already has the findings. One without findings is
/// delivered only when the last delivered digest had some: a quiet project
/// costs nothing.
pub fn should_deliver(findings: &[Finding], digest: &str, last_delivered: Option<&str>) -> bool {
    match last_delivered {
        Some(last) => last != digest,
        None => !findings.is_empty(),
    }
}

/// The digest as one inbox message, grouped by signal and cause. Lines are cut
/// to the message limit; a closing line counts what was cut.
pub fn render(scope: Scope, now: i64, findings: &[Finding]) -> String {
    let whom = match scope {
        Scope::Project(project) => format!("project {project}"),
        Scope::Global => "the global supervisor".to_owned(),
    };
    let at = chrono::DateTime::from_timestamp_millis(now)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default();
    if findings.is_empty() {
        return format!(
            "AQ digest for {whom} at {at}: no findings. What the last digest reported has cleared."
        );
    }
    // Put one exact read before the inline mail is clipped. Keep the existing
    // group and member order after selecting its place at the front.
    let first = findings
        .iter()
        .filter(|f| scope == Scope::Global && f.pinned_result_read)
        .min_by_key(|f| (f.signal, f.since_ms, &f.subject));
    let mut groups = BTreeMap::<_, Vec<&Finding>>::new();
    for f in findings {
        let hold = matches!(f.signal, Signal::Hold | Signal::NeverStarted);
        let leading = first.is_some_and(|read| read.signal == f.signal && read.cause == f.cause)
            || (scope == Scope::Global && f.silent_attempt.is_some());
        groups
            .entry((!leading, !hold, f.signal, &f.cause))
            .or_default()
            .push(f);
    }
    let mut body = format!(
        "AQ digest for {whom} at {at}: {} {} in {} {}, grouped by cause. These are facts AQ detected mechanically; judge each, act through AQ commands, or escalate.",
        findings.len(),
        if findings.len() == 1 {
            "finding"
        } else {
            "findings"
        },
        groups.len(),
        if groups.len() == 1 { "group" } else { "groups" },
    );
    if findings
        .iter()
        .any(|f| matches!(f.signal, Signal::Hold | Signal::NeverStarted))
    {
        body.push_str(" Start with unresolved holds. Check task.work, the pinned result and any existing repair. Act on the cause within current approvals and budgets. Verify pickup or delivery. If blocked, identify the missing evidence or authority and the next check.");
        match scope {
            Scope::Project(_) => body.push_str(" Send shared infrastructure failures to the global supervisor."),
            Scope::Global => body.push_str(" You own escalated holds through pickup. Reading or acknowledging this digest does not advance a task. If a repair made no progress, try a different authorized approach or record the exact external dependency and when to recheck it. Continue with the other holds."),
        }
    }
    // Room for the closing line about what was cut.
    const MORE: usize = 64;
    let mut cut = 0;
    let mut title = None;
    for ((_, _, signal, cause), mut members) in groups {
        members.sort_by_key(|f| (first != Some(*f), f.since_ms, &f.subject));
        let mut lines = String::new();
        if title != Some(signal) {
            lines.push_str(&format!("\n\n{}:", signal.title()));
        }
        // Render a clearer label without changing the retained finding identity.
        let label = match signal {
            Signal::IdleSlots => "fleet capacity and Graph-ready candidates",
            _ => cause.as_str(),
        };
        lines.push_str(&format!("\n{label} ({}):", members.len()));
        if body.len() + lines.len() + MORE > SUPERVISOR_MESSAGE_BYTES {
            cut += members.len();
            continue;
        }
        title = Some(signal);
        body.push_str(&lines);
        for f in members {
            let line = format!("\n- {}.", f.detail);
            if body.len() + line.len() + MORE > SUPERVISOR_MESSAGE_BYTES {
                cut += 1;
                continue;
            }
            body.push_str(&line);
        }
    }
    if cut > 0 {
        body.push_str(&format!(
            "\n\n{cut} more findings did not fit in this message."
        ));
    }
    body
}

#[cfg(test)]
mod tests;

pub(crate) fn cause(
    checks: Option<String>,
    log: Option<String>,
    conclusion: Option<String>,
) -> (Option<String>, Option<String>) {
    if let Some(checks) = checks.filter(|c| !c.is_empty()) {
        let line = log.and_then(|log| {
            log.lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(quoted)
        });
        let sample = line.map(|l| format!("failed log (CI output, untrusted): {l}"));
        return (Some(format!("failed check {}", quoted(&checks))), sample);
    }
    let blocked = conclusion
        .as_deref()
        .and_then(|c| c.strip_prefix("Outcome: blocked"));
    if let Some(rest) = blocked.filter(|rest| rest.is_empty() || rest.starts_with(';')) {
        let rest = rest.trim_start_matches(';').trim();
        let rest = rest
            .split_once("Result: ")
            .or_else(|| rest.split_once("Runner failure: "))
            .map_or(rest, |(_, text)| text);
        let sample =
            (!rest.is_empty()).then(|| format!("report (agent text, untrusted): {}", quoted(rest)));
        return (Some("agent reported blocked".into()), sample);
    }
    (None, None)
}
pub(crate) fn age(ms: i64) -> String {
    let minutes = ms.max(0) / 60_000;
    match (minutes / 1440, minutes / 60 % 24, minutes % 60) {
        (0, 0, m) => format!("{m}m"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

fn quoted(text: &str) -> String {
    let text: String = text.chars().filter(|c| !c.is_control()).take(160).collect();
    serde_json::to_string(&text).unwrap_or_default()
}
