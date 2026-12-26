use super::Hold;
use aq_profiled_state::replacement_sql::{OWNER_QUESTION_PENDING, pending_owner_question};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

pub async fn owner_question_wait(
    pool: &PgPool,
    scope: (Uuid, Uuid),
    task: Uuid,
) -> Result<Option<Value>, aq_machine_control::Error> {
    let mut conn = pool.acquire().await?;
    let question = pending_owner_question(&mut conn, task, Some(scope)).await?;
    Ok(question.map(|decision_id| {
        json!({"code":OWNER_QUESTION_PENDING,"decision_id":decision_id,
            "blocker_owner":"project_owner","wake_condition":"owner_question_answered",
            "message":format!("AQ is waiting for an answer to owner question {decision_id} before starting a replacement attempt.")})
    }))
}

/// Graph's aggregate of every live `blocks` edge that targets a task
/// (`GET .../nodes/{id}/readiness`), independent of any Context bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockerSummary {
    /// Graph's own runnable verdict: active, not retired, a leaf, no draft or
    /// retired ancestor and every blocker satisfied.
    pub ready: bool,
    pub total: u64,
    pub satisfied: u64,
    /// Unsatisfied blockers in UUID order, bounded by the request's limit.
    pub unsatisfied: Vec<Uuid>,
    pub unsatisfied_truncated: bool,
}
impl BlockerSummary {
    /// The aggregate from a Graph response; None when it contradicts itself.
    pub fn parse(value: &Value) -> Option<Self> {
        let count = |k: &str| value[k].as_u64().filter(|n| *n <= i64::MAX as u64);
        let (total, satisfied) = (count("total_blockers")?, count("satisfied_blockers")?);
        let unsatisfied: Vec<Uuid> = value["unsatisfied_blocker_ids"]
            .as_array()?
            .iter()
            .map(|id| id.as_str()?.parse().ok())
            .collect::<Option<_>>()?;
        let distinct: std::collections::BTreeSet<_> = unsatisfied.iter().collect();
        let open = total.checked_sub(satisfied)?;
        let truncated = value["unsatisfied_blockers_truncated"].as_bool()?;
        let ready = value["ready"].as_bool()?;
        (distinct.len() == unsatisfied.len()
            && unsatisfied.len() as u64 <= open
            && (truncated || unsatisfied.len() as u64 == open)
            && !(ready && open > 0))
            .then_some(Self {
                ready,
                total,
                satisfied,
                unsatisfied,
                unsatisfied_truncated: truncated,
            })
    }
    /// Folds in the task's cross-project blockers that Graph's aggregate left
    /// out. Any unsatisfied one makes the task not ready. One the aggregate did
    /// not name is added to its counts; when the aggregate's list is truncated
    /// or the blocker is unnamed, the list becomes truncated instead.
    pub fn with_cross_project(mut self, edges: &[crate::cross_project::Incoming]) -> Self {
        for edge in edges.iter().filter(|e| !e.satisfied) {
            self.ready = false;
            match edge.blocker_id {
                Some(id) if self.unsatisfied.contains(&id) => {}
                Some(id) if !self.unsatisfied_truncated => {
                    self.total += 1;
                    self.unsatisfied.push(id);
                }
                Some(_) => {}
                None => {
                    self.total += 1;
                    self.unsatisfied_truncated = true;
                }
            }
        }
        self.unsatisfied.sort();
        self
    }
    /// Blockers that are not satisfied, named or not.
    pub fn unsatisfied_count(&self) -> u64 {
        self.total - self.satisfied
    }
    /// The counts as decimal strings, the wire form.
    pub fn counts(&self) -> Value {
        json!({"total":self.total.to_string(),"satisfied":self.satisfied.to_string(),
            "unsatisfied":self.unsatisfied_count().to_string()})
    }
    /// The blockers of `blockers` (from a bounded Context) settled by this
    /// aggregate, plus every unsatisfied blocker the Context left out, named by
    /// id with an unknown edge. The complete list of open blockers
    /// supersedes the earlier Context observation. A partial list only
    /// establishes the state of the blockers it names.
    pub fn settle(&self, blockers: Vec<Value>, limit: usize) -> Vec<Value> {
        let open: std::collections::BTreeSet<String> =
            self.unsatisfied.iter().map(Uuid::to_string).collect();
        let mut out: Vec<Value> = blockers
            .into_iter()
            .map(|mut b| {
                let named = b["id"].as_str().is_some_and(|id| open.contains(id));
                if named {
                    b["satisfied"] = json!(false);
                } else if !self.unsatisfied_truncated {
                    b["satisfied"] = json!(true);
                }
                b
            })
            .collect();
        let known: std::collections::BTreeSet<String> = out
            .iter()
            .filter_map(|b| b["id"].as_str().map(str::to_owned))
            .collect();
        for id in self
            .unsatisfied
            .iter()
            .filter(|id| !known.contains(&id.to_string()))
        {
            if out.len() >= limit {
                break;
            }
            out.push(
                json!({"edge_id":null,"id":id,"title":null,"task_state":null,"satisfied":false,
                    "why":null}),
            );
        }
        out
    }
}

/// Graph relationships and completeness observed for the task.
pub struct TaskDependencies {
    pub blockers: Vec<Value>,
    pub hierarchy: Vec<Value>,
    pub complete: bool,
}
impl TaskDependencies {
    pub fn new(blockers: Vec<Value>, complete: bool) -> Self {
        Self {
            blockers,
            complete,
            hierarchy: Vec::new(),
        }
    }
}
/// Work-view readiness. The state is the first match of: the task's own
/// `draft`, `completed` or `canceled` state; `running` while the holding
/// attempt executes; `held` when it has stopped but keeps the task claim, or
/// an active task has a server-side hold such as a harness-silence stop
/// ([`crate::task_hold`]); `waiting` for an
/// unsatisfied blocker or a hierarchy relationship ([`crate::hierarchy`]) that keeps
/// the task out of the runnable queue; `unknown` for a truncated Context;
/// otherwise `ready`. `reasons` explains a stopped attempt's hold in any
/// state, then the task's hold.
pub fn readiness(
    task_state: Option<&str>,
    hold: Option<&Hold>,
    held: impl IntoIterator<Item = Value>,
    dependencies: TaskDependencies,
) -> Value {
    let mut dependencies = dependencies;
    // Recorded truncation observations are informational; the current Context
    // determines completeness, rather than turning an unknown task into held.
    let mut held: Vec<_> = held
        .into_iter()
        .filter(|r| r["code"] != "context_truncated")
        .collect();
    if task_state != Some("active") {
        held.clear();
        dependencies.hierarchy.clear();
    }
    // The original attempt's own retry hold replaces the generic budget hold.
    if hold.is_some_and(|h| {
        held.iter().any(|reason| {
            reason["code"] == "owner_retry_pending" && reason["attempt_id"] == json!(h.attempt_id)
        })
    }) {
        held.retain(|reason| reason["wake_condition"] != "owner_retry_authorized");
    }
    if held.iter().any(|reason| {
        reason["wake_condition"] == "owner_retry_authorized"
            || reason["code"] == OWNER_QUESTION_PENDING
    }) {
        held.retain(|reason| reason["code"] != "replacement_facts_ready");
    }
    let execution_held = held.iter().any(|reason| {
        matches!(
            reason["code"].as_str(),
            Some(
                "closure_does_not_prove_nonstart"
                    | "closed_launch_settlement_pending"
                    | "launch_overdue"
                    | "harness_silence"
            )
        )
    });
    let running = !execution_held && hold.is_some_and(Hold::running);
    let state = dependencies.state(task_state, running, hold.is_some() || !held.is_empty());
    let TaskDependencies {
        blockers,
        hierarchy,
        complete,
    } = dependencies;
    let mut reasons: Vec<Value> = hold
        .and_then(Hold::reason)
        .into_iter()
        .chain(held)
        .collect();
    if !complete {
        reasons.push(json!({"code":"context_truncated", "message":"Graph Context is incomplete; readiness cannot be fully determined."}));
    }
    let mut out = json!({"state":state,"blockers":blockers,"complete":complete,"reasons":reasons});
    if !hierarchy.is_empty() {
        out["hierarchy"] = Value::Array(hierarchy);
    }
    out
}

impl TaskDependencies {
    fn state<'a>(&self, task_state: Option<&'a str>, running: bool, held: bool) -> &'a str {
        let waiting =
            !self.hierarchy.is_empty() || self.blockers.iter().any(|b| b["satisfied"] != true);
        match task_state {
            Some(s @ ("completed" | "canceled" | "draft")) => s,
            _ if running => "running",
            _ if held => "held",
            _ if waiting => "waiting",
            _ if !self.complete => "unknown",
            _ => "ready",
        }
    }
}
