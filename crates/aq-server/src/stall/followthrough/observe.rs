use super::{Result, admission, ancestry, app_error};
use crate::{AppState, agent_access, profiled_execution::replacement};
use aq_stall_ladder::followthrough::{
    Actor, Edge, Ledger, Observation, Outcome, Stage, Status, TaskState, TaskView, Transition,
    WaiterFacts, catalog, holds,
};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;

/// Evidence prepared by one observation for the commands of the same sweep.
#[derive(Default)]
pub(super) struct Prepared {
    /// `result.delivery.ancestry` parameters per report.
    pub ancestry: BTreeMap<Uuid, Value>,
    /// The verified integration through another pull request's branch that
    /// a reviewer must judge, per report (task 27bbf312).
    pub reviews: BTreeMap<Uuid, Value>,
}

/// The review path's command; see [`catalog::INTEGRATED_ELSEWHERE`].
pub(super) const REVIEW_COMMAND: &str = "result.delivery.correction.accept";

pub(super) struct Pending {
    pub attempt: Uuid,
    pub task: Uuid,
    pub project: Uuid,
    pub workspace: Uuid,
    pub repository: Uuid,
    pub report: Uuid,
    pub revision: String,
    pub git_granted: bool,
    pub ancestry_dispatched: bool,
    result_at: i64,
    delivery_hold: Option<String>,
    settlement_hold: Option<String>,
    pub can_integrate: bool,
    settlement_at: Option<i64>,
    pub publication: Option<Uuid>,
    pub dispatch: Option<Uuid>,
    publication_status: Option<String>,
    publication_at: Option<i64>,
    publication_note: Option<String>,
    pub held_event: Option<Uuid>,
    merge_operation: Option<Uuid>,
    merge_at: Option<i64>,
    merge_deadline: Option<i64>,
    merge_pr: Option<String>,
    /// A result waiting for a publication destination another operation holds.
    destination: Option<Waiting>,
}

/// The owning operation, or else the next reconciliation of a waiting result.
struct Waiting {
    owner: Option<Uuid>,
    next_check_ms: i64,
}
impl Waiting {
    fn evidence(&self) -> String {
        match self.owner {
            Some(owner) => format!(
                "publication destination is held by operation {owner}; the result resumes when it is released"
            ),
            None => format!(
                "publication destination is free; the waiting result resumes at the reconciliation due at {} ms",
                self.next_check_ms
            ),
        }
    }
}

impl Pending {
    pub(super) fn head_held(&self) -> bool {
        self.delivery_hold.as_deref() == Some(aq_delivery::commands::PR_HEAD_HOLD)
    }

    fn transition(&self, limits: &aq_role_settings::supervisor::SupervisorLimits) -> Transition {
        if let Some(operation) = self.merge_operation {
            let since = self.merge_at.unwrap_or(self.result_at).max(0) as u64;
            return Transition {
                project: self.project,
                task: self.task,
                stage: Stage::Merge,
                subject: self.report,
                state: "merge_in_flight".into(),
                mechanism: "merge_queue".into(),
                since_ms: since,
                expected_by_ms: self
                    .merge_deadline
                    .map(|at| at.max(0) as u64)
                    .unwrap_or_else(|| since.saturating_add(limits.digest_operation_running_ms)),
                evidence: vec![format!(
                    "delivery/CI owns merge operation {operation} for PR #{}; retained result {}; waiting for the merge queue and required checks",
                    self.merge_pr.as_deref().unwrap_or("unknown"),
                    self.report
                )],
                facts: BTreeSet::new(),
            };
        }
        let (stage, state, mechanism, since, window) = match (
            self.publication_status.as_deref(),
            self.delivery_hold.as_deref(),
            self.settlement_hold.as_deref(),
        ) {
            (Some("running"), _, _) => (
                Stage::Publication,
                "publication_running",
                "forge_push",
                self.publication_at,
                limits.digest_operation_running_ms,
            ),
            (_, Some("publication_stuck"), _) => (
                Stage::Publication,
                "publication_stuck",
                "forge_observation",
                self.publication_at,
                limits.digest_operation_running_ms,
            ),
            (_, _, Some("delivery_indeterminate")) => (
                Stage::Publication,
                "delivery_indeterminate",
                "forge_publication",
                self.settlement_at,
                limits.digest_operation_running_ms,
            ),
            (
                _,
                _,
                Some(reason @ ("delivery_evidence_missing" | "required_check_evidence_missing")),
            ) => (
                Stage::Publication,
                reason,
                "forge_publication",
                // Replaying an unchanged policy hold can advance its update
                // time. Measure the recovery window from the stopped result.
                None,
                limits.digest_operation_running_ms,
            ),
            (_, _, Some("delivery_unpublished")) => (
                Stage::Publication,
                "delivery_unpublished",
                "forge_publication",
                self.settlement_at,
                limits.digest_operation_running_ms,
            ),
            (Some("refused"), _, _)
                if self.publication_note.as_deref() == Some("remote_rejected") =>
            {
                (
                    Stage::Publication,
                    "branch_publication_refused",
                    "forge_publication",
                    self.publication_at,
                    limits.digest_operation_running_ms,
                )
            }
            _ => (
                Stage::Attempt,
                "result_ready",
                if self.held_event.is_some() {
                    "playbook_driver"
                } else {
                    "delivery_event"
                },
                None,
                limits.digest_no_progress_ms,
            ),
        };
        let since_ms = since.unwrap_or(self.result_at).max(0) as u64;
        let mut facts = BTreeSet::new();
        // The owner retry route performs the final applicability, retention and
        // exact-predecessor checks. An indeterminate push alone proves neither.
        if self.can_integrate {
            facts.insert(catalog::RETAINED_PATCH.into());
        }
        Transition {
            project: self.project,
            task: self.task,
            stage,
            subject: self.report,
            state: state.into(),
            mechanism: mechanism.into(),
            since_ms,
            expected_by_ms: since_ms.saturating_add(window),
            evidence: std::iter::once(format!(
                "stopped attempt {} retained result {}; {state}",
                self.attempt, self.report
            ))
            .chain(self.destination.as_ref().map(Waiting::evidence))
            .collect(),
            facts,
        }
    }
}

pub(super) async fn terminal_publication_refusal(state: &AppState, report: Uuid) -> Result<bool> {
    use crate::profiled_execution::{results, settlement};
    let mut tx = state.store.pool.begin().await?;
    let result = results::load_locked(state, &mut tx, report)
        .await
        .map_err(app_error)?;
    let terminal = result.is_current_report_head
        && settlement::terminal_refusal(&mut tx, &result)
            .await
            .map_err(app_error)?
            .is_some();
    tx.rollback().await?;
    Ok(terminal)
}

pub(super) async fn pending(pool: &PgPool, report: Option<Uuid>) -> Result<Vec<Pending>> {
    sqlx::query(include_str!("pending.sql"))
        .bind(report)
        .try_map(|row: sqlx::postgres::PgRow| {
            Ok(Pending {
                attempt: row.try_get("attempt")?,
                task: row.try_get("task")?,
                project: row.try_get("project")?,
                workspace: row.try_get("workspace")?,
                repository: row.try_get("repository")?,
                report: row.try_get("report")?,
                revision: row.try_get("revision")?,
                git_granted: row.try_get("git_granted")?,
                ancestry_dispatched: row.try_get("ancestry_dispatched")?,
                result_at: row.try_get("result_at")?,
                delivery_hold: row.try_get("delivery_hold")?,
                settlement_hold: row.try_get("settlement_hold")?,
                can_integrate: row.try_get("can_integrate")?,
                settlement_at: row.try_get("settlement_at")?,
                publication: row.try_get("publication")?,
                dispatch: row.try_get("dispatch")?,
                publication_status: row.try_get("publication_status")?,
                publication_at: row.try_get("publication_at")?,
                publication_note: row.try_get("publication_note")?,
                held_event: row.try_get("held_event")?,
                merge_operation: row.try_get("merge_operation")?,
                merge_at: row.try_get("merge_at")?,
                merge_deadline: row.try_get("merge_deadline")?,
                merge_pr: row.try_get("merge_pr")?,
                destination: row
                    .try_get::<bool, _>("destination_waiting")?
                    .then(|| -> std::result::Result<_, sqlx::Error> {
                        Ok(Waiting {
                            owner: row.try_get("destination_owner")?,
                            next_check_ms: row.try_get("destination_next_check")?,
                        })
                    })
                    .transpose()?,
            })
        })
        .fetch_all(pool)
        .await
        .map_err(Into::into)
}

pub(super) async fn node(
    graph: &agent_access::Runtime,
    workspace: Uuid,
    task: Uuid,
) -> Result<Option<Value>> {
    let raw = agent_access::settlement_node(graph, workspace, task)
        .await
        .map_err(app_error)?;
    match raw {
        Some(raw) if raw["workspace_id"] != json!(workspace) || raw["kind"] != "task" => {
            anyhow::bail!("Graph returned a task outside the requested scope")
        }
        raw => Ok(raw),
    }
}

pub(super) fn project_of(raw: &Value) -> Option<Uuid> {
    raw["metadata"]["aq:project_id"].as_str()?.parse().ok()
}

type Task = (Uuid, Uuid); // Graph workspace and task UUID.

pub(super) async fn read(
    state: &AppState,
    graph: &agent_access::Runtime,
    ledger: &Ledger,
    obs: &mut Observation,
) -> Result<Prepared> {
    let pool = &state.store.pool;
    let (limits, _) = aq_role_settings::supervisor_limits(pool).await?;
    let mut pending = pending(pool, None).await?;
    let bindings: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT project_id,(binding->>'graph_workspace_id')::uuid FROM project_execution_bindings",
    )
    .fetch_all(pool)
    .await?;
    let workspaces: BTreeMap<_, _> = bindings.into_iter().collect();
    let mut nodes = BTreeMap::new();
    let mut queue = VecDeque::new();
    let mut ancestry_params = BTreeMap::new();
    let mut reviews = BTreeMap::new();
    let mut capacity = if pending.is_empty() {
        Vec::new()
    } else {
        admission::candidates(state, ledger, obs)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "admission capacity observation deferred");
                Vec::new()
            })
    };
    // Rotate the bounded early evidence budget across the returned candidates.
    let start = (obs.now_ms / 60_000) as usize % capacity.len().max(1);
    capacity.rotate_left(start);
    let capacity: BTreeMap<_, _> = capacity
        .iter()
        .enumerate()
        .map(|(rank, candidate)| (candidate.attempt_id, (rank, candidate)))
        .collect();
    pending.sort_by_key(|row| {
        capacity
            .get(&row.attempt)
            .map_or(usize::MAX, |(rank, _)| *rank)
    });
    let mut early_checks = 4;
    let mut admission_selected = false;
    for row in pending {
        if workspaces.get(&row.project) != Some(&row.workspace) {
            continue;
        }
        let mut t = row.transition(&limits);
        let overdue = t.expected_by_ms <= obs.now_ms;
        let early = capacity.get(&row.attempt).filter(|(_, candidate)| {
            row.merge_operation.is_none()
                && !overdue
                && !admission_selected
                && early_checks > 0
                && candidate.report_id == Some(row.report)
                && candidate.report_revision.as_deref() == Some(row.revision.as_str())
                && row.git_granted
                && ledger
                    .findings
                    .get(&aq_stall_ladder::followthrough::finding_id(&t))
                    .is_none_or(|finding| {
                        finding.next_check_ms <= obs.now_ms
                            && finding
                                .actions
                                .last()
                                .is_none_or(|action| action.outcome != Outcome::Pending)
                            && !finding
                                .failed_mechanisms
                                .contains(catalog::ANCESTRY_MECHANISM)
                    })
        });
        if early.is_some() {
            early_checks -= 1;
        }
        if overdue || early.is_some() {
            let raw = node(graph, row.workspace, row.task).await?;
            let Some(raw) = raw.filter(|raw| {
                raw["task_state"] == "active"
                    && raw["retired"] == false
                    && raw["deleted"] == false
                    && project_of(raw).is_none_or(|project| project == row.project)
            }) else {
                continue;
            };
            if let Some(operation) = row.merge_operation {
                // A running merge can be waiting for admission before any Forge call.
                // The original operation remains the only one allowed to dispatch.
                let holds = crate::delivery_holds::inspect(state, row.project, row.task)
                    .await
                    .map_err(app_error)?;
                if let Some(hold) = holds.iter().find(|h| h["active"] == true) {
                    t.state = "delivery_admission_held".into();
                    t.mechanism = "delivery_admission".into();
                    t.evidence = vec![format!(
                        "PR #{} merge operation {operation} waits on {} hold {} from {} {}. Release condition: {}",
                        row.merge_pr.as_deref().unwrap_or("unknown"),
                        hold["mode"],
                        hold["hold_id"],
                        hold["owner"]["kind"],
                        hold["owner"]["id"],
                        hold["release_condition"]
                    )];
                }
                nodes.insert((row.workspace, row.task), raw);
                queue.push_back(((row.workspace, row.task), t.since_ms));
                obs.transitions.push(t);
                continue;
            }
            let granted = |command: &str| {
                obs.grants.iter().any(|g| {
                    g.command == command
                        && (g.actor == Actor::GlobalSupervisor
                            || g.actor == Actor::ProjectSupervisor(row.project))
                })
            };
            if granted("result.delivery.ancestry") {
                match ancestry::evidence(state, &row).await {
                    Ok(Ok(params)) => {
                        t.facts.insert(catalog::HEAD_IN_MAIN.into());
                        if row.git_granted {
                            t.facts.insert(catalog::GRANTED_HEAD_IN_MAIN.into());
                        }
                        ancestry_params.insert(row.report, params);
                    }
                    Ok(Err(reason)) => t.evidence.push(reason),
                    Err(error) => {
                        tracing::warn!(report = %row.report, %error, "ancestry evidence deferred");
                        t.evidence
                            .push("protected delivery evidence could not be read".into());
                    }
                }
            } else {
                t.evidence
                    .push("supervisor ancestry authority unavailable".into());
            }
            // The changed-head hold belongs to the delivery playbook until
            // ancestry and CI independently prove the retained result landed.
            if row.head_held() && !t.facts.contains(catalog::GRANTED_HEAD_IN_MAIN) {
                continue;
            }
            if overdue
                && row.git_granted
                && granted(REVIEW_COMMAND)
                && !t.facts.contains(catalog::GRANTED_HEAD_IN_MAIN)
            {
                let key = (
                    row.project,
                    row.report,
                    row.revision.as_str(),
                    row.repository,
                );
                match crate::profiled_execution::human_results::alternate_review(state, key).await {
                    Ok(Ok(found)) => {
                        t.facts.insert(catalog::INTEGRATED_ELSEWHERE.into());
                        t.evidence.push(review_summary(&found));
                        reviews.insert(row.report, found);
                    }
                    Ok(Err(reason)) => t.evidence.push(reason),
                    Err(error) => {
                        tracing::warn!(report = %row.report, error = ?error, "alternate integration evidence deferred");
                    }
                }
            }
            if let Some((_, candidate)) = early {
                let project_matches = project_of(&raw).map_or_else(
                    || {
                        workspaces
                            .values()
                            .filter(|&&id| id == row.workspace)
                            .count()
                            == 1
                    },
                    |project| project == row.project,
                );
                if !project_matches || !t.facts.contains(catalog::HEAD_IN_MAIN) {
                    obs.transitions.push(t);
                    continue;
                }
                admission_selected = true;
                t.expected_by_ms = obs.now_ms;
                t.facts.insert(catalog::ADMISSION_CAPACITY.into());
                t.evidence.push(format!(
                    "settling this exact delivered report can release {} live admission artifacts ({} bytes)",
                    candidate.releasable_artifacts, candidate.releasable_bytes
                ));
            }
            if overdue
                && t.state == "branch_publication_refused"
                && terminal_publication_refusal(state, row.report).await?
            {
                t.facts.insert(catalog::TERMINAL_PUBLICATION_REFUSAL.into());
            }
            nodes.insert((row.workspace, row.task), raw);
            queue.push_back(((row.workspace, row.task), t.since_ms));
        }
        obs.transitions.push(t);
    }

    // Extend coverage without admitting protected work to the repair commands.
    // Existing result paths retain priority, including their actual CI deadlines.
    let mut tracked: BTreeSet<_> = obs.transitions.iter().map(|t| t.task).collect();
    let mut retry_gates = BTreeSet::new();
    for row in sqlx::query(include_str!("holds.sql"))
        .bind((obs.now_ms as i64).saturating_sub(30 * 60_000))
        .fetch_all(pool)
        .await?
    {
        let task: Uuid = row.get("task_id");
        let project: Uuid = row.get("project_id");
        let Some(&workspace) = workspaces.get(&project) else {
            continue;
        };
        let reason: String = row.get("reason");
        if tracked.contains(&task) || !holds::inspect_candidate(ledger, task, &reason, obs.now_ms) {
            continue;
        }
        let Some(raw) = node(graph, workspace, task).await? else {
            continue;
        };
        if raw["task_state"] != "active"
            || raw["retired"] != false
            || raw["deleted"] != false
            || project_of(&raw).map_or_else(
                || workspaces.values().filter(|&&id| id == workspace).count() != 1,
                |p| p != project,
            )
        {
            continue;
        }
        let mut since = row.get::<i64, _>("since_ms").max(0) as u64;
        let mut identity = row.get("identity");
        let mut proof = row.get::<String, _>("evidence");
        if reason == holds::RETRY_REVIEW {
            let Some((attempt, report)) =
                replacement::retry_review(pool, project, task, obs.now_ms)
                    .await
                    .map_err(app_error)?
            else {
                continue;
            };
            if report != identity || Some(attempt) != row.get::<Option<Uuid>, _>("attempt_id") {
                continue;
            }
            retry_gates.insert(task);
            proof = format!("retained report {report} requires authorization for another start");
        }
        if reason == holds::DRAFT_REVIEW {
            let mut gates = graph
                .block_relationships(workspace, task, false, &*state.clock)
                .await?;
            gates.sort_unstable();
            let mut found = None;
            for gate in gates {
                let Some(draft) = node(graph, workspace, gate).await? else {
                    continue;
                };
                if draft["task_state"] != "draft"
                    || draft["retired"] != false
                    || draft["deleted"] != false
                    || project_of(&draft) != Some(project)
                {
                    continue;
                }
                let Some(created) = draft["created_at"]
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                else {
                    continue;
                };
                found = Some((gate, created.timestamp_millis().max(0) as u64));
                break;
            }
            let Some((gate, created)) = found else {
                continue;
            };
            let mut db = pool.acquire().await?;
            let Some(evidence) = aq_manual_sessions::receipt_recovery::reconciled_gate(
                &mut db, project, identity, gate,
            )
            .await?
            else {
                continue;
            };
            proof = evidence;
            identity = gate;
            since = since.max(created);
        }
        let id = |key: &str| {
            row.get::<Option<Uuid>, _>(key)
                .map_or_else(|| "none".into(), |v| v.to_string())
        };
        let evidence = format!(
            "project revision {}, attempt {}, current claim report {}, {}",
            row.get::<i64, _>("revision"),
            id("attempt_id"),
            id("report_id"),
            proof
        );
        tracked.insert(task);
        obs.transitions
            .push(aq_stall_ladder::followthrough::holds::review(
                project, task, identity, reason, since, evidence,
            ));
        nodes.insert((workspace, task), raw);
        queue.push_back(((workspace, task), since));
    }

    // Traverse from the overdue roots, also retaining the identities already
    // in verification after their cause leaves the pending-result read.
    let mut traversed = BTreeMap::<Task, u64>::new();
    let mut edges = BTreeSet::new();
    while let Some(((workspace, task), since)) = queue.pop_front() {
        if traversed
            .get(&(workspace, task))
            .is_some_and(|at| *at <= since)
        {
            continue;
        }
        traversed.insert((workspace, task), since);
        for downstream in graph
            .block_relationships(workspace, task, true, &*state.clock)
            .await?
        {
            edges.insert((task, downstream));
            queue.push_back(((workspace, downstream), since));
        }
    }
    obs.edges = edges
        .into_iter()
        .map(|(upstream, downstream)| Edge {
            upstream,
            downstream,
        })
        .collect();

    // Scope each affected task by its Graph metadata or the unique AQ
    // project for a legacy workspace. Shared workspaces require metadata.
    let mut affected = traversed;
    for finding in ledger
        .findings
        .values()
        .filter(|f| !matches!(f.status, Status::Grouped { .. }))
    {
        if aq_stall_ladder::followthrough::holds::reviewing(finding)
            && !matches!(finding.status, Status::Resolved { .. })
            && let Some(&workspace) = workspaces.get(&finding.cause.project)
        {
            affected.insert((workspace, finding.cause.task), finding.cause.since_ms);
        }
        for (task, project) in finding
            .tracked_waiters
            .iter()
            .map(|(&task, &project)| (task, project))
            .chain(finding.affected.iter().map(|(&task, a)| (task, a.project)))
        {
            if let Some(workspace) = project.and_then(|p| workspaces.get(&p)) {
                affected
                    .entry((*workspace, task))
                    .and_modify(|since| *since = (*since).max(finding.cause.since_ms))
                    .or_insert(finding.cause.since_ms);
            }
        }
    }
    // Verify settlement for open pickup findings and retained resolved ones:
    // renewed waiter readiness only reopens pickup once its cause is settled.
    let causes: BTreeSet<(Uuid, Uuid)> = ledger
        .findings
        .values()
        .filter(|f| matches!(f.status, Status::Verifying { .. } | Status::Resolved { .. }))
        .filter_map(|f| Some((*workspaces.get(&f.cause.project)?, f.cause.task)))
        .collect();
    let mut ids: Vec<_> = affected.keys().map(|(_, task)| *task).collect();
    ids.extend(causes.iter().map(|(_, task)| *task));
    // Graph readiness alone does not clear a task hold, even after the
    // attempt releases its claim. Keep watching the waiter across sweeps.
    let mut gated: BTreeSet<Uuid> = sqlx::query_scalar(
        "SELECT task_id FROM task_offer_refusals WHERE task_id=ANY($1)
         AND (owner_gate_decision IS NOT NULL OR refusal->>'code'='startup_over_limit')
         UNION ALL SELECT task_id FROM task_holds_current WHERE task_id=ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    gated.extend(retry_gates);
    let execution = sqlx::query(include_str!("pickup.sql"))
        .bind(&ids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|r| (r.get::<Uuid, _>("task_id"), r))
        .collect::<BTreeMap<_, _>>();

    for (workspace, task) in causes {
        let held = execution.get(&task).is_some_and(|r| r.get("held"));
        let (open, terminal) = match node(graph, workspace, task).await? {
            Some(raw) => (
                raw["task_state"] == "active" && raw["retired"] == false && raw["deleted"] == false,
                raw["task_state"] == "completed"
                    || raw["task_state"] == "canceled"
                    || raw["retired"] == true
                    || raw["deleted"] == true,
            ),
            None => (false, false),
        };
        if held || open {
            obs.unsettled.insert(task);
        }
        if terminal {
            obs.terminal.insert(task);
        }
    }

    for ((workspace, task), since) in affected {
        let raw = match nodes.remove(&(workspace, task)) {
            Some(raw) => Some(raw),
            None => node(graph, workspace, task).await?,
        };
        let Some(raw) = raw else { continue };
        let mut projects = workspaces.iter().filter(|(_, ws)| **ws == workspace);
        let project = project_of(&raw).or_else(|| {
            let (&only, _) = projects.next()?;
            projects.next().is_none().then_some(only)
        });
        let Some(project) = project.filter(|p| workspaces.get(p) == Some(&workspace)) else {
            continue;
        };
        let claim = execution.get(&task);
        let started = claim.and_then(|r| r.get::<Option<i64>, _>("started"));
        let held = claim.is_some_and(|r| r.get("held"));
        let mut facts = WaiterFacts {
            completed: raw["task_state"] == "completed",
            canceled: raw["task_state"] == "canceled"
                || raw["retired"] == true
                || raw["deleted"] == true,
            started: started.is_some_and(|at| at > since as i64),
            held,
            open: raw["task_state"] == "active"
                && raw["retired"] == false
                && raw["deleted"] == false,
            gated: gated.contains(&task),
            unblocked: false,
        };
        if facts.open && !facts.gated && claim.is_some_and(|r| r.get("awaiting_start")) {
            obs.awaiting_start.insert(task);
        }
        if TaskState::needs_readiness(facts) {
            let revision = aq_admission::TaskRevision {
                workspace_id: workspace,
                task_id: task,
                version: raw["version"]
                    .as_u64()
                    .ok_or_else(|| anyhow::anyhow!("Graph task version absent"))?,
                content_revision: raw["content_revision"]
                    .as_u64()
                    .ok_or_else(|| anyhow::anyhow!("Graph content revision absent"))?,
            };
            facts.unblocked = graph
                .scheduling_readiness_current(&revision, &*state.clock)
                .await?
                .ready;
            // A cleared hold is not a pickup. Recheck the current admission
            // even between sweeps of the historical candidate bucket.
            if facts.unblocked && claim.is_some_and(|r| r.get("has_report")) {
                facts.gated = replacement::retry_review(pool, project, task, obs.now_ms)
                    .await
                    .map_err(app_error)?
                    .is_some();
            }
        }
        let state = TaskState::of(facts);
        obs.tasks.push(TaskView {
            project,
            task,
            state,
        });
    }
    Ok(Prepared {
        ancestry: ancestry_params,
        reviews,
    })
}

/// One line of a finding's evidence for a verified alternate integration.
pub(super) fn review_summary(found: &Value) -> String {
    let i = &found["integration"];
    let paths: Vec<&str> = i["later_edits"]["paths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["path"].as_str())
        .collect();
    format!(
        "the exact retained head {} reached protected main through pull request #{} (branch {}, merge {}); synced main {} passed CI; later edits: {}{}; review digest {}",
        i["retained_head"].as_str().unwrap_or_default(),
        i["pull_request"],
        i["head_branch"].as_str().unwrap_or_default(),
        i["merge_sha"].as_str().unwrap_or_default(),
        i["main_head"].as_str().unwrap_or_default(),
        i["later_edits"]["state"].as_str().unwrap_or_default(),
        if paths.is_empty() {
            String::new()
        } else {
            format!(" [{}]", paths.join(", "))
        },
        found["review_digest"].as_str().unwrap_or_default(),
    )
}
