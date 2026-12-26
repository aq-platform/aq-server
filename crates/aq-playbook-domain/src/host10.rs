//! Host catalog 2.3.0 (Host10), pure parts (Epic 0, spec 0016 section 6):
//! the facts of a task's latest result for `work.read`, and the
//! `aq.work.result_ready` event with its level-triggered emission rule. No
//! I/O.
//!
//! Code provides facts and events; a playbook decides. Nothing here says what
//! a result is worth.
use crate::host9::{self, WorkFacts, truncate};
use serde_json::{Value, json};
use uuid::Uuid;

/// The playbook binding that delivers results (spec 0016 section 8). The
/// event `aq.work.result_ready` is sent only while an artifact is active on it.
pub const DELIVERY_BINDING: &str = "aq.delivery";

const OUTCOME_BYTES: usize = 64;
const BRANCH_BYTES: usize = 256;
const OBJECT_BYTES: usize = 128;
const URL_BYTES: usize = 2048;
const CHECK_NAME_BYTES: usize = 256;
const CHECK_NAMES: usize = 64;
const RETURNS_MAX: u32 = 1000;
/// Catalog 2.6.0's bounds: the graph's on acceptance criteria and the result
/// report's on its conclusion, which 2.7.0 raises to the report's new bound.
const ACCEPTANCE_CRITERIA_BYTES: usize = 8192;
const CONCLUSION_BYTES_2_6: usize = 512;
/// Wire bound for a conclusion in work.read from catalog 2.7.0 onward.
pub const CONCLUSION_BYTES_2_7: usize = 4096;
const PULL_REQUEST_MAX: u64 = 1_000_000_000;

/// The branch of a task's result in the central git (`aq/<task-id>`).
pub fn branch_of(task: Uuid) -> String {
    format!("aq/{task}")
}

/// The pull request of a task as the host last knew it (`work.read`
/// `pull_request`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestFacts {
    pub number: u64,
    pub url: String,
    /// `open`, `closed` or `merged`.
    pub state: String,
    /// `mergeable`, `conflicting` or `unknown`.
    pub mergeable: String,
    /// `none`, `pending`, `passed` or `failed`.
    pub checks_state: String,
    /// The names of the failed checks.
    pub checks_failed: Vec<String>,
    /// The head `checks_state` was evaluated on (catalog 2.8.0), when the
    /// host recorded one. A row written before it, or by a command that
    /// evaluated no checks, has none.
    pub checks_head: Option<String>,
}

impl PullRequestFacts {
    /// The facts as the catalog declares them: the strings cut to their
    /// bounds. `None` when a value is outside what the catalog can express (a
    /// number outside 1..=1e9, or a state it does not list): the host then
    /// knows no pull request rather than say something untrue.
    pub fn normalized(&self) -> Option<Self> {
        let one_of = |value: &str, values: &[&str]| values.contains(&value);
        if !(1..=PULL_REQUEST_MAX).contains(&self.number)
            || !one_of(&self.state, &["open", "closed", "merged"])
            || !one_of(&self.mergeable, &["mergeable", "conflicting", "unknown"])
            || !one_of(&self.checks_state, &["none", "pending", "passed", "failed"])
        {
            return None;
        }
        Some(Self {
            number: self.number,
            url: truncate(&self.url, URL_BYTES).into(),
            state: self.state.clone(),
            mergeable: self.mergeable.clone(),
            checks_state: self.checks_state.clone(),
            checks_failed: (self.checks_failed.iter())
                .take(CHECK_NAMES)
                .map(|n| truncate(n, CHECK_NAME_BYTES).to_owned())
                .collect(),
            checks_head: (self.checks_head.as_deref())
                .map(|h| truncate(h, OBJECT_BYTES).to_owned()),
        })
    }
    /// The facts up to catalog 2.7.0: what [`facts_digest`] is taken over.
    fn output(&self) -> Value {
        json!({
            "number": self.number, "url": self.url, "state": self.state,
            "mergeable": self.mergeable,
            "checks": {"state": self.checks_state, "failed": self.checks_failed},
        })
    }
    /// The facts of catalog 2.8.0: [`Self::output`] and `checks_head`, `null`
    /// when none is recorded.
    fn output_2_8(&self) -> Value {
        let mut output = self.output();
        output["checks_head"] = self.checks_head.as_deref().map_or(Value::Null, Value::from);
        output
    }
    /// The head whose checks were last evaluated and failed (catalog 2.9.0
    /// `failed_checks_head`): `checks_head` while `checks_state` is `failed`,
    /// else `""`.
    fn failed_checks_head(&self) -> &str {
        match (self.checks_state.as_str(), self.checks_head.as_deref()) {
            ("failed", Some(head)) => head,
            _ => "",
        }
    }
}

/// The facts of a task's latest result (`work.read`). Every field is always
/// present in the answer; `Default` is "the task has no result yet".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResultFacts {
    /// The milestone has executive text and satisfies its capture policy.
    pub milestone_handin_complete: bool,
    /// The outcome the agent reported, or `""`.
    pub outcome: String,
    /// The result differs from `base`.
    pub changed: bool,
    /// The result's branch in the central git, or `""`.
    pub branch: String,
    /// The commit the branch points at, or `""`.
    pub head: String,
    /// The commit of main the result was made on, or `""`.
    pub base: String,
    /// The commit main points at now, or `""`.
    pub main_head: String,
    /// How many times delivery sent the task back to its agent; `work.read`
    /// tells 0 for a result whose task got new input since its attempt.
    pub returns: u32,
    pub pull_request: Option<PullRequestFacts>,
    /// Catalog 2.13.0: the agent's last `Outcome:` line ([`stated_outcome`]),
    /// `""` (read as `none`) without a result.
    pub stated_outcome: &'static str,
    /// The turns the agent took, `None` when its worker did not count them.
    pub agent_turns: Option<u32>,
    /// [`crate::delivery_input`]: the task's input now, and when the
    /// result's attempt was offered (`""` when not recorded).
    pub input_revision: String,
    pub attempt_input_revision: String,
    /// An owner question of the task waits for its answer.
    pub pending_question: bool,
    /// Catalog 2.14.0: the check waits runs started by the task's agent made.
    pub check_runs: u32,
    /// Catalog 2.14.0: the failed jobs' log excerpt of the pull request's
    /// failed head (`failed_checks_head`), `""` otherwise.
    pub checks_log: String,
}

impl ResultFacts {
    pub fn output(&self) -> Value {
        let pull_request = self
            .pull_request
            .as_ref()
            .and_then(PullRequestFacts::normalized);
        json!({
            "outcome": truncate(&self.outcome, OUTCOME_BYTES),
            "milestone_handin_complete": self.milestone_handin_complete,
            "changed": self.changed,
            "branch": truncate(&self.branch, BRANCH_BYTES),
            "head": truncate(&self.head, OBJECT_BYTES),
            "base": truncate(&self.base, OBJECT_BYTES),
            "main_head": truncate(&self.main_head, OBJECT_BYTES),
            "returns": self.returns.min(RETURNS_MAX),
            "pull_request": pull_request.as_ref().map_or(Value::Null, PullRequestFacts::output_2_8),
            "failed_checks_head": pull_request.as_ref().map_or("", PullRequestFacts::failed_checks_head),
            "stated_outcome": if self.stated_outcome.is_empty() { "none" } else { self.stated_outcome },
            "agent_turns": self.agent_turns.map_or(-1, |t| i64::from(t.min(TURNS_MAX))),
            "input_revision": truncate(&self.input_revision, OBJECT_BYTES),
            "attempt_input_revision": truncate(&self.attempt_input_revision, OBJECT_BYTES),
            "pending_question": self.pending_question,
            "check_runs": self.check_runs.min(CHECK_RUNS_MAX),
            "checks_log": truncate(&self.checks_log, CHECKS_LOG_BYTES),
        })
    }

    /// What a held result is held under (catalog 2.13.0): its pull request
    /// and checks, the task's input and whether a question waits. A held
    /// result whose digest differs from the one stored with its hold is
    /// announced again. `main_head` is left out: main moving is not news to a
    /// held result. A `returns_exhausted` hold is also held under its count:
    /// `returns_left` once that is under the limit.
    pub fn hold_digest(&self, returns_left: bool) -> String {
        let pull_request = self
            .pull_request
            .as_ref()
            .and_then(PullRequestFacts::normalized);
        let mut value = json!({
            "pull_request": pull_request.as_ref().map_or(Value::Null, PullRequestFacts::output_2_8),
            "input_revision": self.input_revision,
            "pending_question": self.pending_question,
        });
        if returns_left {
            value["returns_left"] = json!(true);
        }
        aq_playbook_host::model::digest(&value).unwrap_or_default()
    }
}

/// The facts catalog 2.13.0 adds to `work.read`.
const FACTS_2_13: [&str; 5] = [
    "stated_outcome",
    "agent_turns",
    "input_revision",
    "attempt_input_revision",
    "pending_question",
];
const TURNS_MAX: u32 = 1_000_000;
/// The facts catalog 2.14.0 adds to `work.read`.
const FACTS_2_14: [&str; 2] = ["check_runs", "checks_log"];
const CHECK_RUNS_MAX: u32 = 1_000_000;
// Within the contract's 32768, so that a whole `work.read` answer stays
// under its 65536-byte payload with the other facts at their bounds.
const CHECKS_LOG_BYTES: usize = 16_384;

/// What the agent said in the last `Outcome:` line of its conclusion:
/// `blocked` when its first word is `blocked`, `done` for any other value,
/// `none` without such a line (aq-worker's `aq_handoff_note::claim` rules).
pub fn stated_outcome(conclusion: &str) -> &'static str {
    use aq_profiled_state::claim::{field, said_blocked};
    match conclusion.lines().rev().find_map(|l| field(l, "outcome")) {
        None => "none",
        Some(value) if said_blocked(value) => "blocked",
        Some(_) => "done",
    }
}

/// `output` as catalog `version` declares it: the pull request's
/// `checks_head` is 2.8.0's and `failed_checks_head` 2.9.0's, so an older
/// catalog's answer leaves them out.
pub fn for_catalog(mut output: Value, version: &str) -> Value {
    if version != "2.14.0"
        && let Some(facts) = output["facts"].as_object_mut()
    {
        for name in FACTS_2_14 {
            facts.remove(name);
        }
    }
    if !matches!(version, "2.13.0" | "2.14.0")
        && let Some(facts) = output["facts"].as_object_mut()
    {
        for name in FACTS_2_13 {
            facts.remove(name);
        }
    }
    if !matches!(version, "2.12.0" | "2.13.0" | "2.14.0")
        && let Some(facts) = output["facts"].as_object_mut()
    {
        facts.remove("milestone_handin_complete");
    }
    if !matches!(version, "2.9.0" | "2.12.0" | "2.13.0" | "2.14.0")
        && let Some(facts) = output["facts"].as_object_mut()
    {
        facts.remove("failed_checks_head");
    }
    if !matches!(version, "2.8.0" | "2.9.0" | "2.12.0" | "2.13.0" | "2.14.0")
        && let Some(pull_request) = output["facts"]["pull_request"].as_object_mut()
    {
        pull_request.remove("checks_head");
    }
    output
}

/// The `observed` output of `work.read` under catalog 2.3.0: the task's facts
/// of 2.2.0 and those of its latest result. Its pull request carries 2.8.0's
/// `checks_head`, and its facts 2.9.0's `failed_checks_head`; [`for_catalog`]
/// leaves them out for an older catalog.
pub fn read_output(task: Uuid, version: i64, facts: &WorkFacts, result: &ResultFacts) -> Value {
    let mut output = host9::read_output(task, version, facts);
    if let (Some(all), Some(more)) = (output["facts"].as_object_mut(), result.output().as_object())
    {
        all.extend(more.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    output
}

/// The `observed` output of `work.read` `version` (catalog 2.6.0 to 2.9.0):
/// the 2.3.0 `output` with the acceptance criteria of the graph node `node`
/// and the `conclusion` of the latest result (`""` when there is none), cut to
/// that catalog's bound (2.8.0's and 2.9.0's are 2.7.0's).
pub fn with_judgment_facts(
    mut output: Value,
    node: &Value,
    conclusion: &str,
    version: &str,
) -> Value {
    let criteria = node["acceptance_criteria"].as_str().unwrap_or("");
    let bound = if version == "2.6.0" {
        CONCLUSION_BYTES_2_6
    } else {
        CONCLUSION_BYTES_2_7
    };
    output["facts"]["acceptance_criteria"] = truncate(criteria, ACCEPTANCE_CRITERIA_BYTES).into();
    output["facts"]["conclusion"] = truncate(conclusion, bound).into();
    output
}

/// The agent's whole final message when `body` is the comment the worker
/// posts for `attempt` (aq-worker `aq_handoff_note::final_message`): the
/// text after its header, out of its ```` ```text ```` fence.
pub fn final_message(body: &str, attempt: Uuid) -> Option<&str> {
    let text = body
        .strip_prefix(&format!("Final message of attempt {attempt}:"))?
        .trim_start();
    let text = text.strip_prefix("```text\n").unwrap_or(text).trim_end();
    Some(text.strip_suffix("```").unwrap_or(text).trim_end()).filter(|t| !t.is_empty())
}

/// What a playbook can read that moves without the result changing: the
/// commit main points at and the pull request's state. A different value
/// than the one the last `aq.work.result_ready` was sent under is a reason to
/// send it again.
pub fn facts_digest(main_head: &str, pull_request: Option<&PullRequestFacts>) -> String {
    let pull_request = pull_request.and_then(PullRequestFacts::normalized);
    let value = json!({
        "main_head": main_head,
        "pull_request": pull_request.map_or(Value::Null, |p| p.output()),
    });
    aq_playbook_host::model::digest(&value).unwrap_or_default()
}

// ------------------------------------------------------ aq.work.result_ready

/// One task's emission row, as the emitter reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResultEmission {
    /// The result the event was last sent for.
    pub emitted_result: Option<Uuid>,
    pub emitted_at_ms: i64,
    /// [`facts_digest`] when it was last sent.
    pub emitted_facts: Option<String>,
    /// The previous event is queued or its delivery run has not finished.
    pub run_unfinished: bool,
}

/// Whether to send `aq.work.result_ready` for `result` now. A result never
/// sent for is sent at once. Otherwise never while a run started for it is
/// unfinished; then at once when `facts` (see [`facts_digest`]) are not those
/// of the last send, else again after `repeat_ms` (Settings, `Delivery limits`
/// `decision_repeat_ms`).
pub fn result_ready_due(
    e: &ResultEmission,
    result: Uuid,
    facts: &str,
    now_ms: i64,
    repeat_ms: i64,
) -> bool {
    result_ready_wake(e, result, facts, now_ms, repeat_ms).is_none()
}

/// Why a pending result is not announced now, and what makes it due again.
/// Every result the dispatcher looks at and does not announce has one, so a
/// pass with results waiting and none due always says what it waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    /// The run of the last announcement is queued, fanning out or running:
    /// due when it finishes (or, for an operator-queued publication, at the
    /// run bound, see [`announcement_held`]).
    RunFinishes,
    /// Announced under the same facts: due again at `at_ms` (decision repeat).
    Repeat { at_ms: i64 },
    /// The latest publication of the same head and lease was rejected: due
    /// again at `at_ms` (hold follow-up interval).
    RejectionBackoff { at_ms: i64 },
}

impl Wake {
    /// The reason, as diagnostics name it.
    pub fn reason(self) -> &'static str {
        match self {
            Wake::RunFinishes => "run_unfinished",
            Wake::Repeat { .. } => "repeat_interval",
            Wake::RejectionBackoff { .. } => "publication_rejected",
        }
    }
    /// When it is due again by the clock; `None` waits for the run's end.
    pub fn at_ms(self) -> Option<i64> {
        match self {
            Wake::RunFinishes => None,
            Wake::Repeat { at_ms } | Wake::RejectionBackoff { at_ms } => Some(at_ms),
        }
    }
}

/// [`result_ready_due`]'s reason: `None` when `result` is due now, else what
/// it waits for.
pub fn result_ready_wake(
    e: &ResultEmission,
    result: Uuid,
    facts: &str,
    now_ms: i64,
    repeat_ms: i64,
) -> Option<Wake> {
    if e.emitted_result != Some(result) {
        return None;
    }
    if e.run_unfinished {
        return Some(Wake::RunFinishes);
    }
    if e.emitted_facts.as_deref() != Some(facts) {
        return None;
    }
    let at_ms = e.emitted_at_ms.saturating_add(repeat_ms);
    (now_ms < at_ms).then_some(Wake::Repeat { at_ms })
}

/// Whether the last `aq.work.result_ready` for a result, still outstanding on
/// record (queued, fanning out, or a run of it not in the engine's run
/// history), holds the result back. It does for as long as it is outstanding,
/// except when `bounded`: fanout completed or an operator queued first
/// publication, and no run has requested publication yet. Such a run
/// holds the result only within `run_bound_ms` (Settings' longest check wait
/// and decision repeat) of the send, because its end may never reach the run
/// history (an engine restart, a rolling history) and the queued publication
/// would then never be dispatched. The dispatch fence still allows one push.
pub fn announcement_held(
    outstanding: bool,
    emitted_at_ms: i64,
    now_ms: i64,
    run_bound_ms: i64,
    bounded: bool,
) -> bool {
    outstanding && (!bounded || now_ms.saturating_sub(emitted_at_ms) < run_bound_ms)
}

/// The ids an `aq.work.result_ready` event carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct ResultReady {
    pub task_id: Uuid,
    pub project_id: Uuid,
    pub attempt_id: Uuid,
    pub result_id: Uuid,
    /// The task's version.
    pub version: i64,
}

/// A project's environments as a routing document chooses among them (spec
/// 0017 §5.4): the binding's default (`""` for none) and each allowed
/// environment with what it provides.
#[cfg(feature = "project_environments")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Environments {
    pub default: String,
    pub allowed: Vec<(String, Vec<String>)>,
}
#[cfg(feature = "project_environments")]
impl Environments {
    /// Why a route may not choose `environment` (it is refused
    /// `not_offered`), if it may not: `{environment, allowed: false}` when the
    /// project does not allow it, else `{environment, allowed: true, missing}`
    /// with the needs it lacks. [`host9::routing_failure`] words it.
    pub fn refusal(&self, environment: &str, needs: &[String]) -> Option<Value> {
        let Some((_, provides)) = self.allowed.iter().find(|(id, _)| id == environment) else {
            return Some(json!({"environment": environment, "allowed": false}));
        };
        let missing: Vec<&String> = needs.iter().filter(|n| !provides.contains(n)).collect();
        (!missing.is_empty())
            .then(|| json!({"environment": environment, "allowed": true, "missing": missing}))
    }
    /// If the router did not choose a particular environment, one allowed
    /// definition must still cover the whole set. Keep the choice open so
    /// placement can honor the profile pin, retained source and live inventory.
    pub fn route_refusal(&self, pinned: Option<&str>, needs: &[String]) -> Option<Value> {
        if let Some(name) = pinned {
            return self.refusal(name, needs);
        }
        if needs.is_empty()
            || self
                .allowed
                .iter()
                .any(|(_, provided)| needs.iter().all(|n| provided.contains(n)))
        {
            return None;
        }
        Some(json!({"unplaceable": true, "needs": needs}))
    }

    /// What a `not_offered` task is asked about again on: the Settings
    /// offers and these environments.
    pub fn offers_digest(&self, options: &aq_routing::classify::Options) -> String {
        let offers = (host9::options_digest(options), &self.default, &self.allowed);
        aq_playbook_host::model::digest(&offers).unwrap_or_default()
    }
    /// Catalog 2.5.0 `work.read`: the 2.3.0 `output` with the task's needs
    /// and these environments.
    pub fn read_output(&self, mut output: Value, metadata: &Value) -> Value {
        let environments: Vec<Value> = (self.allowed.iter())
            .map(|(id, provides)| json!({"id": id, "provides": provides}))
            .collect();
        // The contract's bounds: at most 64 labels of at most 128 bytes.
        let needs = needs(metadata).into_iter().filter(|n| n.len() <= 128);
        output["facts"]["needs"] = json!(needs.take(64).collect::<Vec<_>>());
        output["facts"]["default_environment"] = json!(self.default);
        output["facts"]["environments"] = json!(environments);
        output
    }
}

/// What a task needs: its `aq:needs` labels, sorted and distinct (as
/// `aq_project_policy::environments::needs` reads them for placement).
#[cfg(feature = "project_environments")]
pub fn needs(metadata: &Value) -> Vec<String> {
    let needs = metadata["aq:needs"].as_array().into_iter().flatten();
    let needs: std::collections::BTreeSet<&str> = needs.filter_map(Value::as_str).collect();
    needs.into_iter().map(str::to_owned).collect()
}

/// Match the browser service added by the offer compiler. Other qualification
/// labels such as shared_code describe a candidate, not environment services.
#[cfg(feature = "project_environments")]
pub fn route_needs(metadata: &Value, capabilities: &[String]) -> Vec<String> {
    let mut required = needs(metadata);
    if capabilities.iter().any(|c| c == "browser") && !required.iter().any(|n| n == "browser") {
        required.push("browser".into());
    }
    required
}

/// Catalog 2.5.0 (spec 0017 §6.4): `aq.environment.base_changed {project}`.
#[cfg(feature = "project_environments")]
pub fn base_changed_event(
    event_id: Uuid,
    project: Uuid,
    now_ms: i64,
    contract: &aq_playbook_host::model::EventContract,
) -> Result<aq_playbook_host::model::EventEnvelope, aq_playbook_host::model::ModelError> {
    Ok(aq_playbook_host::model::EventEnvelope {
        producer: "aq.host.bridge@1".into(),
        event_id: event_id.to_string(),
        contract: aq_playbook_host::model::ContractRef {
            name: contract.name.clone(),
            fingerprint: contract.fingerprint()?,
        },
        scope: "project".into(),
        correlation: Default::default(),
        subject: None,
        revision: None,
        causation: None,
        occurred_at_ms: Some(now_ms),
        observed_at_ms: Some(now_ms),
        payload: json!({"project": project.to_string()}),
    })
}

/// The trusted `aq.work.result_ready` event.
pub fn result_ready_event(
    event_id: Uuid,
    ready: &ResultReady,
    now_ms: i64,
    contract: &aq_playbook_host::model::EventContract,
) -> Result<aq_playbook_host::model::EventEnvelope, aq_playbook_host::model::ModelError> {
    let version = ready.version.max(0) as u64;
    Ok(aq_playbook_host::model::EventEnvelope {
        producer: "aq.host.bridge@1".into(),
        event_id: event_id.to_string(),
        contract: aq_playbook_host::model::ContractRef {
            name: contract.name.clone(),
            fingerprint: contract.fingerprint()?,
        },
        scope: "project".into(),
        correlation: Default::default(),
        subject: Some(ready.task_id.to_string()),
        revision: Some(version),
        causation: None,
        occurred_at_ms: Some(now_ms),
        observed_at_ms: Some(now_ms),
        payload: json!({
            "task_id": ready.task_id.to_string(),
            "project_id": ready.project_id.to_string(),
            "attempt_id": ready.attempt_id.to_string(),
            "result_id": ready.result_id.to_string(),
            "version": version,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review_domain::CatalogProfile;

    fn ids() -> (Uuid, Uuid) {
        (Uuid::from_u128(1), Uuid::from_u128(2))
    }
    fn pull_request() -> PullRequestFacts {
        PullRequestFacts {
            number: 7,
            url: "https://example.test/pr/7".into(),
            state: "open".into(),
            mergeable: "unknown".into(),
            checks_state: "failed".into(),
            checks_failed: vec!["unit".into()],
            checks_head: Some("a".repeat(40)),
        }
    }

    #[test]
    fn an_unsent_result_is_sent_and_a_sent_one_is_repeated_only_after_the_setting() {
        let (result, other) = ids();
        let sent = ResultEmission {
            emitted_result: Some(result),
            emitted_at_ms: 1_000,
            emitted_facts: Some("a".into()),
            run_unfinished: false,
        };
        assert!(result_ready_due(
            &ResultEmission::default(),
            result,
            "a",
            0,
            120_000
        ));
        // Not repeated before the interval, repeated at it.
        assert!(!result_ready_due(&sent, result, "a", 120_999, 120_000));
        assert!(result_ready_due(&sent, result, "a", 121_000, 120_000));
        // A new result is sent at once, even while a run for the old one is unfinished.
        let busy = ResultEmission {
            run_unfinished: true,
            ..sent.clone()
        };
        assert!(result_ready_due(&busy, other, "a", 1_001, 120_000));
    }

    #[test]
    fn a_result_not_due_always_has_a_wake_condition_in_the_future() {
        let (result, other) = ids();
        let repeat = 120_000;
        for run_unfinished in [false, true] {
            for emitted_result in [None, Some(result), Some(other)] {
                for emitted_facts in [None, Some("a"), Some("b")] {
                    for now in [0, 1_000, 120_999, 121_000, 10_000_000] {
                        let e = ResultEmission {
                            emitted_result,
                            emitted_at_ms: 1_000,
                            emitted_facts: emitted_facts.map(Into::into),
                            run_unfinished,
                        };
                        let wake = result_ready_wake(&e, result, "a", now, repeat);
                        assert_eq!(
                            wake.is_none(),
                            result_ready_due(&e, result, "a", now, repeat)
                        );
                        if let Some(at) = wake.and_then(Wake::at_ms) {
                            assert!(at > now, "{e:?} at {now}: wakes at {at}");
                        }
                    }
                }
            }
        }
        let sent = ResultEmission {
            emitted_result: Some(result),
            emitted_at_ms: 1_000,
            emitted_facts: Some("a".into()),
            run_unfinished: false,
        };
        assert_eq!(
            result_ready_wake(&sent, result, "a", 2_000, repeat),
            Some(Wake::Repeat { at_ms: 121_000 })
        );
        let busy = ResultEmission {
            run_unfinished: true,
            ..sent
        };
        let wake = result_ready_wake(&busy, result, "a", 2_000, repeat).unwrap();
        assert_eq!((wake.reason(), wake.at_ms()), ("run_unfinished", None));
    }

    #[test]
    fn nothing_is_sent_while_a_run_for_the_result_is_unfinished() {
        let (result, _) = ids();
        let busy = ResultEmission {
            emitted_result: Some(result),
            emitted_at_ms: 1_000,
            emitted_facts: Some("a".into()),
            run_unfinished: true,
        };
        // Neither the interval nor a change of the facts overrides it...
        assert!(!result_ready_due(&busy, result, "a", 10_000_000, 120_000));
        assert!(!result_ready_due(&busy, result, "b", 1_001, 120_000));
        // ...and the run's end releases a change at once.
        let ended = ResultEmission {
            run_unfinished: false,
            ..busy
        };
        assert!(result_ready_due(&ended, result, "b", 1_001, 120_000));
    }

    #[test]
    fn only_an_operator_queued_announcement_is_held_within_the_run_bound() {
        let bound = 3_720_000;
        // Nothing outstanding holds nothing.
        assert!(!announcement_held(false, 1_000, 1_001, bound, true));
        assert!(!announcement_held(false, 1_000, 1_001, bound, false));
        // Without an operator's queued publication an outstanding run holds
        // the result as before, however long ago it was sent.
        assert!(announcement_held(true, 1_000, i64::MAX, bound, false));
        // A queued first publication no run requested is held only within the bound.
        assert!(announcement_held(
            true,
            1_000,
            1_000 + bound - 1,
            bound,
            true
        ));
        assert!(!announcement_held(true, 1_000, 1_000 + bound, bound, true));
        assert!(!announcement_held(true, 1_000, i64::MAX, bound, true));
    }

    #[test]
    fn the_facts_digest_moves_with_main_and_with_the_pull_request_only() {
        let open = pull_request();
        let base = facts_digest("aaa", Some(&open));
        assert_eq!(base, facts_digest("aaa", Some(&open.clone())));
        assert_ne!(base, facts_digest("bbb", Some(&open)));
        assert_ne!(base, facts_digest("aaa", None));
        let passed = PullRequestFacts {
            checks_state: "passed".into(),
            checks_failed: vec![],
            ..open.clone()
        };
        assert_ne!(base, facts_digest("aaa", Some(&passed)));
        // A pull request the catalog cannot express is no pull request.
        let odd = PullRequestFacts { number: 0, ..open };
        assert_eq!(facts_digest("aaa", Some(&odd)), facts_digest("aaa", None));
    }

    #[test]
    fn the_event_is_the_catalogs_and_carries_the_ids() {
        let registry = CatalogProfile::Host10.registry();
        let contract = &registry.events["aq.work.result_ready"];
        let ready = ResultReady {
            task_id: Uuid::from_u128(1),
            project_id: Uuid::from_u128(2),
            attempt_id: Uuid::from_u128(3),
            result_id: Uuid::from_u128(4),
            version: 5,
        };
        let event = result_ready_event(Uuid::from_u128(9), &ready, 10, contract).unwrap();
        aq_playbook_host::model::validate_event(&event, &registry).unwrap();
        assert_eq!(
            event.subject.as_deref(),
            Some(ready.task_id.to_string().as_str())
        );
        assert_eq!(event.revision, Some(5));
        assert!(event.correlation.is_empty());
        assert_eq!(event.payload["result_id"], ready.result_id.to_string());
        assert_eq!(event.payload["version"], 5);
    }

    #[test]
    fn work_read_answers_the_catalogs_observed_output_with_and_without_a_result() {
        let registry = CatalogProfile::Host10.registry();
        let observed = &registry.commands["work.read"].outcomes["observed"];
        let task = Uuid::from_u128(1);
        let node = json!({"title": "t", "body": "b", "metadata": {}});
        let work = WorkFacts::of(&node, false, 0, 0);
        // No result yet: every fact present and empty.
        let none = for_catalog(
            read_output(task, 3, &work, &ResultFacts::default()),
            "2.3.0",
        );
        observed.validate(&none).unwrap();
        assert_eq!(none["facts"]["branch"], "");
        assert_eq!(none["facts"]["changed"], false);
        assert_eq!(none["facts"]["returns"], 0);
        assert!(none["facts"]["pull_request"].is_null());
        // A result with a pull request.
        let result = ResultFacts {
            outcome: "success".into(),
            changed: true,
            branch: branch_of(task),
            head: "h".repeat(40),
            base: "b".repeat(40),
            main_head: "m".repeat(40),
            returns: 2,
            pull_request: Some(pull_request()),
            milestone_handin_complete: true,
            ..Default::default()
        };
        let some = for_catalog(read_output(task, 3, &work, &result), "2.3.0");
        observed.validate(&some).unwrap();
        assert_eq!(some["facts"]["returns"], 2);
        assert_eq!(some["facts"]["pull_request"]["number"], 7);
        assert_eq!(some["facts"]["pull_request"]["checks"]["failed"][0], "unit");
        assert_eq!(some["facts"]["branch"], format!("aq/{task}"));
        // The 2.2.0 facts are unchanged.
        assert_eq!(some["facts"]["title"], "t");
    }

    #[test]
    fn work_read_2_6_0_and_2_7_0_add_the_acceptance_criteria_and_the_conclusion_within_bounds() {
        let registry: aq_playbook_host::model::Registry = serde_json::from_str(include_str!(
            "../../../vendor/aq-host-catalog-2.6.0/registry.json"
        ))
        .unwrap();
        let observed = &registry.commands["work.read"].outcomes["observed"];
        let task = Uuid::from_u128(1);
        let node =
            json!({"title": "t", "body": "b", "acceptance_criteria": "It runs.", "metadata": {}});
        let work = WorkFacts::of(&node, false, 0, 0);
        let base = for_catalog(
            read_output(task, 3, &work, &ResultFacts::default()),
            "2.6.0",
        );
        // Without the two facts the 2.3.0 answer does not fit 2.6.0.
        assert!(observed.validate(&base).is_err());
        let read =
            with_judgment_facts(base.clone(), &node, "Outcome: done; Changes: none", "2.6.0");
        observed.validate(&read).unwrap();
        assert_eq!(read["facts"]["acceptance_criteria"], "It runs.");
        assert_eq!(read["facts"]["conclusion"], "Outcome: done; Changes: none");
        // A node without criteria and no result: both empty.
        let empty = with_judgment_facts(base.clone(), &json!({}), "", "2.6.0");
        observed.validate(&empty).unwrap();
        assert_eq!(empty["facts"]["acceptance_criteria"], "");
        // Longer values are cut to the catalog's byte bounds at a character boundary.
        let long = json!({"acceptance_criteria": "é".repeat(5000)});
        let cut = with_judgment_facts(base.clone(), &long, &"é".repeat(300), "2.6.0");
        observed.validate(&cut).unwrap();
        assert_eq!(
            cut["facts"]["acceptance_criteria"].as_str().unwrap().len(),
            8192
        );
        assert_eq!(cut["facts"]["conclusion"].as_str().unwrap().len(), 512);
        // 2.7.0 keeps up to 4096 bytes of the conclusion, and cuts the rest.
        let v2_7: aq_playbook_host::model::Registry = serde_json::from_str(include_str!(
            "../../../vendor/aq-host-catalog-2.7.0/registry.json"
        ))
        .unwrap();
        let observed = &v2_7.commands["work.read"].outcomes["observed"];
        let kept = with_judgment_facts(base.clone(), &node, &"é".repeat(2048), "2.7.0");
        observed.validate(&kept).unwrap();
        assert_eq!(kept["facts"]["conclusion"].as_str().unwrap().len(), 4096);
        let cut = with_judgment_facts(base, &node, &"é".repeat(2100), "2.7.0");
        observed.validate(&cut).unwrap();
        assert_eq!(cut["facts"]["conclusion"].as_str().unwrap().len(), 4096);
    }

    /// Catalog 2.8.0 `work.read` reports the head the pull request's checks
    /// were evaluated on; every older catalog's answer leaves it out.
    #[test]
    fn work_read_2_8_0_reports_the_head_the_checks_were_evaluated_on() {
        let v2_8: aq_playbook_host::model::Registry = serde_json::from_str(include_str!(
            "../../../vendor/aq-host-catalog-2.8.0/registry.json"
        ))
        .unwrap();
        let v2_7: aq_playbook_host::model::Registry = serde_json::from_str(include_str!(
            "../../../vendor/aq-host-catalog-2.7.0/registry.json"
        ))
        .unwrap();
        let (new, old) = (
            &v2_8.commands["work.read"].outcomes["observed"],
            &v2_7.commands["work.read"].outcomes["observed"],
        );
        let task = Uuid::from_u128(1);
        let node = json!({"title": "t", "body": "b", "acceptance_criteria": "c", "metadata": {}});
        let work = WorkFacts::of(&node, false, 0, 0);
        let head = "4".repeat(40);
        let mut result = ResultFacts {
            outcome: "success".into(),
            head: head.clone(),
            pull_request: Some(pull_request()),
            ..Default::default()
        };
        result.pull_request.as_mut().unwrap().checks_head = Some(head.clone());
        let read = |result: &ResultFacts, version: &str| {
            let output = read_output(task, 3, &work, result);
            let output = with_judgment_facts(output, &node, "Outcome: done", version);
            for_catalog(output, version)
        };
        let answer = read(&result, "2.8.0");
        new.validate(&answer).unwrap();
        assert_eq!(answer["facts"]["pull_request"]["checks_head"], head);
        assert_eq!(answer["facts"]["pull_request"]["checks"]["state"], "failed");
        // A pull request whose checks were never evaluated has no head.
        result.pull_request.as_mut().unwrap().checks_head = None;
        let unknown = read(&result, "2.8.0");
        new.validate(&unknown).unwrap();
        assert!(unknown["facts"]["pull_request"]["checks_head"].is_null());
        // No pull request: still null, as before.
        let none = read(&ResultFacts::default(), "2.8.0");
        new.validate(&none).unwrap();
        // An older catalog's answer has no checks_head, and fits its contract.
        let older = read(&result, "2.7.0");
        assert!(older["facts"]["pull_request"]["checks_head"].is_null());
        assert!(older["facts"]["pull_request"].get("checks_head").is_none());
        old.validate(&older).unwrap();
        // The facts digest does not move with checks_head.
        let moved = PullRequestFacts {
            checks_head: Some("5".repeat(40)),
            ..pull_request()
        };
        assert_eq!(
            facts_digest("m", Some(&moved)),
            facts_digest("m", Some(&pull_request()))
        );
    }

    /// Catalog 2.13.0 `work.read` reports what the agent said, its turns and
    /// the task's input; an older catalog's answer leaves them out. Its
    /// fixtures agree with its registry.
    #[test]
    fn work_read_2_13_0_reports_the_stated_outcome_turns_and_input() {
        let (v2_13, v2_9) = (vendored("2.13.0"), vendored("2.9.0"));
        let task = Uuid::from_u128(1);
        let node = json!({"title": "t", "body": "b", "acceptance_criteria": "c", "metadata": {}});
        let work = WorkFacts::of(&node, false, 0, 0);
        let read = |result: &ResultFacts, version: &str| {
            let output = read_output(task, 3, &work, result);
            let output = with_judgment_facts(output, &node, "Outcome: blocked", version);
            for_catalog(output, version)
        };
        let result = ResultFacts {
            outcome: "failed".into(),
            stated_outcome: stated_outcome("Result: no access\nOutcome: blocked on the owner"),
            agent_turns: Some(12),
            input_revision: "sha256:b".into(),
            attempt_input_revision: "sha256:a".into(),
            pending_question: true,
            ..Default::default()
        };
        let answer = read(&result, "2.13.0");
        v2_13.commands["work.read"].outcomes["observed"]
            .validate(&answer)
            .unwrap();
        let facts = &answer["facts"];
        assert_eq!(facts["stated_outcome"], "blocked");
        assert_eq!(facts["agent_turns"], 12);
        assert_eq!(facts["input_revision"], "sha256:b");
        assert_eq!(facts["attempt_input_revision"], "sha256:a");
        assert_eq!(facts["pending_question"], true);
        // Without a result: none, unknown turns; readable without a head.
        let none = read(&ResultFacts::default(), "2.13.0");
        v2_13.commands["work.read"].outcomes["observed"]
            .validate(&none)
            .unwrap();
        assert_eq!(none["facts"]["stated_outcome"], "none");
        assert_eq!(none["facts"]["agent_turns"], -1);
        let older = read(&result, "2.9.0");
        assert!(older["facts"].get("stated_outcome").is_none());
        v2_9.commands["work.read"].outcomes["observed"]
            .validate(&older)
            .unwrap();
        let path = format!(
            "{}/../../vendor/aq-host-catalog-2.13.0/fixtures.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let fixtures: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        for (i, case) in fixtures["cases"].as_array().unwrap().iter().enumerate() {
            let contract = &v2_13.commands[case["contract"].as_str().unwrap()];
            let schema = match case["kind"].as_str() {
                Some("input") => &contract.input,
                _ => &contract.outcomes[case["outcome"].as_str().unwrap()],
            };
            let valid = schema.validate(&case["value"]).is_ok();
            assert_eq!(valid, case["valid"].as_bool().unwrap(), "case {i}");
        }
    }

    #[test]
    fn the_stated_outcome_is_the_last_outcome_line() {
        assert_eq!(stated_outcome("Done it.\n**Outcome:** blocked."), "blocked");
        assert_eq!(stated_outcome("Outcome: blocked\nOutcome: done"), "done");
        assert_eq!(stated_outcome("Outcome: partially blocked"), "done");
        assert_eq!(stated_outcome("All good."), "none");
        assert_eq!(stated_outcome(""), "none");
    }

    /// A held result's digest moves with its pull request, input and pending
    /// question, not with main or the result's own facts.
    #[test]
    fn the_hold_digest_leaves_main_out() {
        let base = ResultFacts {
            main_head: "1".repeat(40),
            input_revision: "a".into(),
            ..Default::default()
        };
        let main = ResultFacts {
            main_head: "2".repeat(40),
            ..base.clone()
        };
        assert_eq!(base.hold_digest(false), main.hold_digest(false));
        let input = ResultFacts {
            input_revision: "b".into(),
            ..base.clone()
        };
        assert_ne!(base.hold_digest(false), input.hold_digest(false));
        let question = ResultFacts {
            pending_question: true,
            ..base.clone()
        };
        assert_ne!(base.hold_digest(false), question.hold_digest(false));
        let pr = ResultFacts {
            pull_request: Some(pull_request()),
            ..base.clone()
        };
        assert_ne!(base.hold_digest(false), pr.hold_digest(false));
        assert_ne!(base.hold_digest(false), base.hold_digest(true));
    }

    fn vendored(version: &str) -> aq_playbook_host::model::Registry {
        let path = format!(
            "{}/../../vendor/aq-host-catalog-{version}/registry.json",
            env!("CARGO_MANIFEST_DIR")
        );
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// Catalog 2.9.0 `work.read` reports the head whose checks were last
    /// evaluated and failed as the plain fact `failed_checks_head`, `""` when
    /// there is none; every older catalog's answer leaves it out.
    #[test]
    fn work_read_2_9_0_reports_the_failed_checks_head_or_an_empty_string() {
        let (v2_9, v2_8) = (vendored("2.9.0"), vendored("2.8.0"));
        let new = &v2_9.commands["work.read"].outcomes["observed"];
        let task = Uuid::from_u128(1);
        let node = json!({"title": "t", "body": "b", "acceptance_criteria": "c", "metadata": {}});
        let work = WorkFacts::of(&node, false, 0, 0);
        let read = |result: &ResultFacts, version: &str| {
            let output = read_output(task, 3, &work, result);
            let output = with_judgment_facts(output, &node, "Outcome: done", version);
            for_catalog(output, version)
        };
        let head = "4".repeat(40);
        let with = |checks_state: &str, checks_head: Option<&str>| ResultFacts {
            outcome: "success".into(),
            head: head.clone(),
            pull_request: Some(PullRequestFacts {
                checks_state: checks_state.into(),
                checks_head: checks_head.map(str::to_owned),
                ..pull_request()
            }),
            ..Default::default()
        };
        // The checks of the head failed: that head.
        let failed = read(&with("failed", Some(&head)), "2.9.0");
        new.validate(&failed).unwrap();
        assert_eq!(failed["facts"]["failed_checks_head"], head);
        assert_eq!(failed["facts"]["pull_request"]["checks_head"], head);
        // Anything else: "".
        for (case, result) in [
            ("passed", with("passed", Some(&head))),
            ("pending", with("pending", Some(&head))),
            ("never evaluated", with("failed", None)),
            ("no pull request", ResultFacts::default()),
            (
                "not expressible",
                ResultFacts {
                    pull_request: Some(PullRequestFacts {
                        number: 0,
                        ..pull_request()
                    }),
                    ..with("failed", Some(&head))
                },
            ),
        ] {
            let answer = read(&result, "2.9.0");
            new.validate(&answer).unwrap();
            assert_eq!(answer["facts"]["failed_checks_head"], "", "{case}");
        }
        // A head longer than the catalog's bound is cut to it.
        let long = read(&with("failed", Some(&"f".repeat(200))), "2.9.0");
        new.validate(&long).unwrap();
        assert_eq!(
            long["facts"]["failed_checks_head"].as_str().unwrap().len(),
            128
        );
        // Older catalogs' answers are unchanged: no failed_checks_head.
        let older = read(&with("failed", Some(&head)), "2.8.0");
        assert!(older["facts"].get("failed_checks_head").is_none());
        assert_eq!(older["facts"]["pull_request"]["checks_head"], head);
        v2_8.commands["work.read"].outcomes["observed"]
            .validate(&older)
            .unwrap();
        for version in ["2.3.0", "2.6.0", "2.7.0"] {
            let answer = read(&with("failed", Some(&head)), version);
            assert!(
                answer["facts"].get("failed_checks_head").is_none(),
                "{version}"
            );
        }
        // A 2.8.0 answer does not fit 2.9.0, nor a 2.9.0 answer 2.8.0.
        assert!(new.validate(&older).is_err());
        assert!(
            v2_8.commands["work.read"].outcomes["observed"]
                .validate(&failed)
                .is_err()
        );
    }

    /// The 2.9.0 bundle's fixtures agree with its registry, and its
    /// compatibility section with the contracts' fingerprints.
    #[test]
    fn catalog_2_9_0_fixtures_agree_with_its_registry() {
        let registry = vendored("2.9.0");
        let path = format!(
            "{}/../../vendor/aq-host-catalog-2.9.0/fixtures.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let fixtures: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let cases = fixtures["cases"].as_array().unwrap();
        assert!(cases.len() >= 12);
        for (i, case) in cases.iter().enumerate() {
            let contract = &registry.commands[case["contract"].as_str().unwrap()];
            let schema = &contract.outcomes[case["outcome"].as_str().unwrap()];
            let valid = schema.validate(&case["value"]).is_ok();
            assert_eq!(valid, case["valid"].as_bool().unwrap(), "case {i}");
        }
        let compatibility = &fixtures["compatibility"];
        let read = &compatibility["changed_commands"]["work.read"];
        let fingerprint = registry.commands["work.read"].fingerprint().unwrap();
        assert_eq!(read["fingerprint"], fingerprint);
        assert_eq!(
            (&read["from"], &read["to"]),
            (&json!("2.8.0"), &json!("2.9.0"))
        );
        for (name, fingerprint) in compatibility["unchanged_commands"].as_object().unwrap() {
            assert_eq!(
                registry.commands[name].fingerprint().unwrap(),
                *fingerprint,
                "{name}"
            );
        }
        for (name, fingerprint) in compatibility["unchanged_events"].as_object().unwrap() {
            assert_eq!(
                registry.events[name].fingerprint().unwrap(),
                *fingerprint,
                "{name}"
            );
        }
    }

    /// Catalog 2.10.0 is 2.9.0 with `branch.renumber_migrations` added: its
    /// fixtures agree with its registry, its compatibility section with the
    /// fingerprints, and every other contract is 2.9.0's. A delivery
    /// namespace takes the added command; another one does not.
    #[test]
    fn catalog_2_10_0_fixtures_agree_with_its_registry() {
        const NAME: &str = "branch.renumber_migrations";
        let (registry, v2_9) = (vendored("2.10.0"), vendored("2.9.0"));
        let path = format!(
            "{}/../../vendor/aq-host-catalog-2.10.0/fixtures.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let fixtures: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let cases = fixtures["cases"].as_array().unwrap();
        assert!(cases.len() >= 10);
        for (i, case) in cases.iter().enumerate() {
            let contract = &registry.commands[case["contract"].as_str().unwrap()];
            let schema = &contract.outcomes[case["outcome"].as_str().unwrap()];
            let valid = schema.validate(&case["value"]).is_ok();
            assert_eq!(valid, case["valid"].as_bool().unwrap(), "case {i}");
        }
        let compatibility = &fixtures["compatibility"];
        let added = &compatibility["added_commands"][NAME];
        assert_eq!(
            added["fingerprint"],
            registry.commands[NAME].fingerprint().unwrap()
        );
        assert_eq!(compatibility["base"]["version"], "2.9.0");
        let unchanged = compatibility["unchanged_commands"].as_object().unwrap();
        assert_eq!(unchanged.len() + 1, registry.commands.len());
        for (name, contract) in &v2_9.commands {
            assert_eq!(&registry.commands[name], contract, "{name}");
            assert_eq!(unchanged[name], contract.fingerprint().unwrap(), "{name}");
        }
        assert_eq!(registry.events, v2_9.events);
        // Its completions are ones the shared completion event carries.
        let event = &registry.events["aq.delivery.completed"].payload;
        let completion = &registry.commands[NAME]
            .asynchronous
            .as_ref()
            .unwrap()
            .completion;
        for (outcome, output) in [
            ("published", json!({"head": "5".repeat(40)})),
            ("passed", json!({})),
            ("conflict", json!({})),
            ("not_mergeable", json!({})),
            ("refused", json!({"reason": "head_changed"})),
            ("refused", json!({"reason": "not_published"})),
            ("refused", json!({"reason": "no_branch"})),
        ] {
            let value = json!({"outcome": outcome, "output": output});
            completion.validate(&value).unwrap();
            event.validate(&value).unwrap();
        }
        let contract = &registry.commands[NAME];
        let host10 = CatalogProfile::Host10.registry();
        assert!(aq_playbook_host::accepts_command(&host10, contract));
        assert!(!aq_playbook_host::accepts_command(
            &CatalogProfile::Host9.registry(),
            contract
        ));
        let mut changed = contract.clone();
        changed.version = "1.0.1".into();
        assert!(!aq_playbook_host::accepts_command(&host10, &changed));
    }

    /// Catalog 2.11.0 is 2.10.0 with the research loop commands and events
    /// added: its fixtures agree with its registry, its compatibility section
    /// with the fingerprints, and every other contract and event is 2.10.0's.
    /// With the feature `research_loops` a namespace of an older 2.x catalog
    /// takes exactly the added contracts; without it, none of them.
    #[test]
    fn catalog_2_11_0_fixtures_agree_with_its_registry() {
        const BATCH: &str = "research.batch.start";
        const COMMANDS: [&str; 4] = [
            BATCH,
            "research.loop.stop",
            "research.policy.revise",
            "research.round.start",
        ];
        const EVENTS: [&str; 2] = ["aq.research.batch_completed", "aq.research.round_started"];
        let (registry, v2_10) = (vendored("2.11.0"), vendored("2.10.0"));
        let root = format!(
            "{}/../../vendor/aq-host-catalog-2.11.0",
            env!("CARGO_MANIFEST_DIR")
        );
        let read = |name: &str| -> Value {
            serde_json::from_str(&std::fs::read_to_string(format!("{root}/{name}")).unwrap())
                .unwrap()
        };
        let (fixtures, manifest) = (read("fixtures.json"), read("manifest.json"));
        let cases = fixtures["cases"].as_array().unwrap();
        assert!(cases.len() >= 16);
        for (i, case) in cases.iter().enumerate() {
            let contract = &registry.commands[case["contract"].as_str().unwrap()];
            let schema = &contract.outcomes[case["outcome"].as_str().unwrap()];
            let valid = schema.validate(&case["value"]).is_ok();
            assert_eq!(valid, case["valid"].as_bool().unwrap(), "case {i}");
        }
        // The manifest's fingerprint is the catalog's, and it supersedes 2.10.0.
        let fingerprint = aq_playbook_host::model::digest(&("2.11.0", &registry)).unwrap();
        assert_eq!(manifest["fingerprint"], fingerprint);
        assert_eq!(manifest["version"], "2.11.0");
        let v2_10_fingerprint = aq_playbook_host::model::digest(&("2.10.0", &v2_10)).unwrap();
        assert_eq!(manifest["supersedes"]["fingerprint"], v2_10_fingerprint);
        assert_eq!(manifest["commands_added"], json!(COMMANDS));
        assert_eq!(manifest["events_added"], json!(EVENTS));
        // The compatibility section: the added contracts, and every other one
        // byte-identical to 2.10.0's.
        let compatibility = &fixtures["compatibility"];
        assert_eq!(compatibility["base"]["version"], "2.10.0");
        assert_eq!(compatibility["base"]["fingerprint"], v2_10_fingerprint);
        for name in COMMANDS {
            let added = &compatibility["added_commands"][name];
            let contract = &registry.commands[name];
            assert_eq!(
                added["fingerprint"],
                contract.fingerprint().unwrap(),
                "{name}"
            );
            assert_eq!(added["capabilities"], json!([name]), "{name}");
            assert_eq!(contract.version, "1.0.0", "{name}");
            assert!(!v2_10.commands.contains_key(name), "{name}");
        }
        for name in EVENTS {
            let added = &compatibility["added_events"][name];
            let contract = &registry.events[name];
            assert_eq!(
                added["fingerprint"],
                contract.fingerprint().unwrap(),
                "{name}"
            );
            assert!(!v2_10.events.contains_key(name), "{name}");
        }
        let unchanged = compatibility["unchanged_commands"].as_object().unwrap();
        assert_eq!(unchanged.len() + COMMANDS.len(), registry.commands.len());
        for (name, contract) in &v2_10.commands {
            assert_eq!(&registry.commands[name], contract, "{name}");
            assert_eq!(unchanged[name], contract.fingerprint().unwrap(), "{name}");
        }
        let unchanged = compatibility["unchanged_events"].as_object().unwrap();
        assert_eq!(unchanged.len() + EVENTS.len(), registry.events.len());
        for (name, contract) in &v2_10.events {
            assert_eq!(&registry.events[name], contract, "{name}");
            assert_eq!(unchanged[name], contract.fingerprint().unwrap(), "{name}");
        }
        // research.batch.start is long-running exactly like
        // pull_request.await_checks: `accepted {handle}`, then one completion
        // that its own event carries, `finished` or `timed_out` with one output.
        let batch = &registry.commands[BATCH];
        let checks = &registry.commands["pull_request.await_checks"];
        let asynchronous = batch.asynchronous.as_ref().unwrap();
        let like = checks.asynchronous.as_ref().unwrap();
        assert_eq!(batch.outcomes["accepted"], checks.outcomes["accepted"]);
        assert_eq!(
            (
                &asynchronous.correlation_field,
                &asynchronous.reconciliation_command
            ),
            (&like.correlation_field, &like.reconciliation_command)
        );
        assert_eq!(asynchronous.completion_event, EVENTS[0]);
        assert_eq!(batch.outcomes["finished"], batch.outcomes["timed_out"]);
        let event = &registry.events[EVENTS[0]].payload;
        let output = cases[2]["value"].clone();
        for outcome in ["finished", "timed_out"] {
            let value = json!({"outcome": outcome, "output": output});
            asynchronous.completion.validate(&value).unwrap();
            event.validate(&value).unwrap();
        }
        assert!(
            asynchronous
                .completion
                .validate(&json!({"outcome": "refused", "output": {"reason": "loop_stopped"}}))
                .is_err()
        );
        // Scores are integers in millionths: no float fits, an i64 does.
        let mut scored = output.clone();
        scored["best_score"] = json!(i64::MIN);
        scored["top"] = json!([{"task": "t", "score": i64::MAX}]);
        batch.outcomes["finished"].validate(&scored).unwrap();
        scored["top"] = json!([{"task": "t", "score": 1.5}]);
        assert!(batch.outcomes["finished"].validate(&scored).is_err());
        // max_items, items_from and score are optional in the schema.
        let input = json!({"loop": "l", "batch": "b", "stage": "plan", "deadline_ms": 60000,
            "run": {"title": "t", "body": "b", "acceptance_criteria": "c"}});
        batch.input.validate(&input).unwrap();
        // The round event is a trigger: nothing correlates it.
        let round = &registry.events[EVENTS[1]];
        assert!(round.correlation_fields.is_empty());
        round
            .payload
            .validate(
                &json!({"project": "p", "loop": "l", "round": 0, "best_score": null,
                "best_task": null, "rounds_since_improvement": 0}),
            )
            .unwrap();
        // Acceptance by a namespace pinned to an older catalog.
        // A mail namespace has no operation.get to reconcile a batch with.
        let (host10, mail) = (
            CatalogProfile::Host10.registry(),
            CatalogProfile::Mail1.registry(),
        );
        assert!(!mail.commands.contains_key("operation.get"));
        for name in COMMANDS {
            let contract = &registry.commands[name];
            assert_eq!(
                aq_playbook_host::accepts_command(&host10, contract),
                cfg!(feature = "research_loops"),
                "{name}"
            );
            assert!(
                !aq_playbook_host::accepts_command(&mail, contract),
                "{name}"
            );
            let mut changed = contract.clone();
            changed.version = "1.0.1".into();
            assert!(
                !aq_playbook_host::accepts_command(&host10, &changed),
                "{name}"
            );
        }
        for name in EVENTS {
            let contract = &registry.events[name];
            assert_eq!(
                aq_playbook_host::accepts_event(&host10, contract),
                cfg!(feature = "research_loops"),
                "{name}"
            );
            assert!(!aq_playbook_host::accepts_event(&mail, contract), "{name}");
            let mut changed = contract.clone();
            changed.version = "1.0.1".into();
            assert!(
                !aq_playbook_host::accepts_event(&host10, &changed),
                "{name}"
            );
        }
        // A namespace's own events are accepted as before.
        for contract in host10.events.values() {
            assert!(aq_playbook_host::accepts_event(&host10, contract));
        }
    }

    /// Catalog 2.15.0 is 2.14.0 with the self-healing commands and recovery
    /// events added: its fixtures agree with its registry, its compatibility
    /// section with the fingerprints, and every other contract and event is
    /// 2.14.0's. The Host10 delivery namespace takes exactly the additions,
    /// and a Host10 grant may name their capabilities.
    #[test]
    fn catalog_2_15_0_fixtures_agree_with_its_registry() {
        use crate::review_domain::{CatalogProfile, SELF_HEALING_CAPABILITIES};
        let commands = aq_playbook_host::SELF_HEALING_COMMANDS;
        let events = aq_playbook_host::SELF_HEALING_EVENTS;
        let (registry, v2_14) = (vendored("2.15.0"), vendored("2.14.0"));
        let root = format!(
            "{}/../../vendor/aq-host-catalog-2.15.0",
            env!("CARGO_MANIFEST_DIR")
        );
        let read = |name: &str| -> Value {
            serde_json::from_str(&std::fs::read_to_string(format!("{root}/{name}")).unwrap())
                .unwrap()
        };
        let (fixtures, manifest) = (read("fixtures.json"), read("manifest.json"));
        let cases = fixtures["cases"].as_array().unwrap();
        assert!(cases.len() >= 16);
        for (i, case) in cases.iter().enumerate() {
            let contract = &registry.commands[case["contract"].as_str().unwrap()];
            let schema = match case["kind"].as_str().unwrap() {
                "input" => &contract.input,
                _ => &contract.outcomes[case["outcome"].as_str().unwrap()],
            };
            let valid = schema.validate(&case["value"]).is_ok();
            assert_eq!(valid, case["valid"].as_bool().unwrap(), "case {i}");
        }
        let fingerprint = aq_playbook_host::model::digest(&("2.15.0", &registry)).unwrap();
        assert_eq!(manifest["fingerprint"], fingerprint);
        assert_eq!(manifest["version"], "2.15.0");
        let v2_14_fingerprint = aq_playbook_host::model::digest(&("2.14.0", &v2_14)).unwrap();
        assert_eq!(manifest["supersedes"]["fingerprint"], v2_14_fingerprint);
        let mut sorted = commands.to_vec();
        sorted.sort();
        assert_eq!(manifest["commands_added"], json!(sorted));
        let mut sorted = events.to_vec();
        sorted.sort();
        assert_eq!(manifest["events_added"], json!(sorted));
        let compatibility = &fixtures["compatibility"];
        assert_eq!(compatibility["base"]["version"], "2.14.0");
        assert_eq!(compatibility["base"]["fingerprint"], v2_14_fingerprint);
        for name in commands {
            let added = &compatibility["added_commands"][name];
            let contract = &registry.commands[name];
            assert_eq!(
                added["fingerprint"],
                contract.fingerprint().unwrap(),
                "{name}"
            );
            assert_eq!(added["capabilities"], json!([name]), "{name}");
            assert_eq!(contract.version, "1.0.0", "{name}");
            assert!(contract.asynchronous.is_none(), "{name}");
            assert!(!v2_14.commands.contains_key(name), "{name}");
        }
        for name in events {
            let added = &compatibility["added_events"][name];
            let contract = &registry.events[name];
            assert_eq!(
                added["fingerprint"],
                contract.fingerprint().unwrap(),
                "{name}"
            );
            assert_eq!(
                contract.trusted_producers,
                ["aq.host.bridge@1".to_string()].into(),
                "{name}"
            );
            assert!(!v2_14.events.contains_key(name), "{name}");
        }
        let unchanged = compatibility["unchanged_commands"].as_object().unwrap();
        assert_eq!(unchanged.len() + commands.len(), registry.commands.len());
        for (name, contract) in &v2_14.commands {
            assert_eq!(&registry.commands[name], contract, "{name}");
            assert_eq!(unchanged[name], contract.fingerprint().unwrap(), "{name}");
        }
        let unchanged = compatibility["unchanged_events"].as_object().unwrap();
        assert_eq!(unchanged.len() + events.len(), registry.events.len());
        for (name, contract) in &v2_14.events {
            assert_eq!(&registry.events[name], contract, "{name}");
            assert_eq!(unchanged[name], contract.fingerprint().unwrap(), "{name}");
        }
        // The delivery namespace (catalog 2.3.0) takes the additions as they
        // are, and nothing changed under the same name.
        let host10 = CatalogProfile::Host10.registry();
        for name in commands {
            let contract = &registry.commands[name];
            assert!(
                aq_playbook_host::accepts_command(&host10, contract),
                "{name}"
            );
            let mut changed = contract.clone();
            changed.version = "1.0.1".into();
            assert!(
                !aq_playbook_host::accepts_command(&host10, &changed),
                "{name}"
            );
        }
        for name in events {
            let contract = &registry.events[name];
            assert!(aq_playbook_host::accepts_event(&host10, contract), "{name}");
        }
        // A catalog 2.x grant may name the capabilities; a review profile's may not.
        let scope = crate::GrantScope {
            workspace_id: Uuid::new_v4(),
            project_id: Uuid::new_v4(),
            recipients: vec![],
            capabilities: SELF_HEALING_CAPABILITIES
                .iter()
                .map(|c| c.to_string())
                .collect(),
        };
        for profile in [
            CatalogProfile::Host9,
            CatalogProfile::Host10,
            CatalogProfile::Host11,
        ] {
            assert!(profile.validate_scope(&scope).is_ok(), "{profile:?}");
        }
        assert!(CatalogProfile::HumanReview2.validate_scope(&scope).is_err());
    }

    #[test]
    fn final_message_is_the_text_of_the_attempts_final_message_comment() {
        let attempt = Uuid::new_v4();
        let body = format!(
            "Final message of attempt {attempt}:\n\n```text\nDone.\nAll checks ran.\n```\n"
        );
        assert_eq!(
            final_message(&body, attempt),
            Some("Done.\nAll checks ran.")
        );
        // Without the fence the text after the header.
        let bare = format!("Final message of attempt {attempt}: Done.");
        assert_eq!(final_message(&bare, attempt), Some("Done."));
        // Another attempt's, or any other comment, is not.
        assert_eq!(final_message(&body, Uuid::new_v4()), None);
        assert_eq!(final_message("Looks good to me.", attempt), None);
        // An empty one leaves the report's conclusion in place.
        let empty = format!("Final message of attempt {attempt}:\n\n```text\n\n```\n");
        assert_eq!(final_message(&empty, attempt), None);
    }
}

#[test]
#[cfg(feature = "project_environments")]
fn implicit_browser_qualification_must_fit_alongside_declared_needs() {
    let needs = route_needs(
        &json!({"aq:needs":["node"]}),
        &["browser".into(), "shared_code".into()],
    );
    assert_eq!(needs, ["node", "browser"]);
    let mut envs = Environments {
        default: "base".into(),
        allowed: vec![("base".into(), vec!["node".into()])],
    };
    assert!(envs.route_refusal(None, &needs).is_some());
    envs.allowed.push(("web".into(), needs.clone()));
    assert!(envs.route_refusal(None, &needs).is_none());
    assert!(envs.route_refusal(Some("base"), &needs).is_some());
}
