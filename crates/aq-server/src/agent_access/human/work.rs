//! Work-view task projections: readiness, blockers, parent, attached execution,
//! history timeline and per-scope completion counts (G11 X8-X13).
//! Readiness combines Graph dependencies, execution holds and current scheduler observations.
use super::*;

mod hold_observation;

type OwnerRoute = (State<AppState>, Extension<Arc<ReadRuntime>>, RequireOwner);
const HISTORY_LIMIT: u16 = 25;
/// The public schema's longest blocker list.
const MAX_BLOCKERS: usize = 800;

pub(super) async fn executions(pool: &PgPool, project: Uuid, tasks: &[Uuid]) -> Result<Vec<Value>> {
    aq_human_work::holding_executions(pool, project, tasks)
        .await
        .map_err(|_| unavailable())
}

/// A fixed label for an error's kind, for logs: never the variant's payload.
fn error_class(error: &AppError) -> &'static str {
    match error {
        AppError::Conflict(_) => "conflict",
        AppError::BadRequest(_) => "bad_request",
        AppError::NotFound(_) => "not_found",
        AppError::Busy => "busy",
        AppError::Internal => "internal",
        _ => "other",
    }
}

/// The hierarchy relationships that keep the active task `id` out of the
/// runnable queue (Graph's ready query leaves out a task under a draft or
/// retired ancestor and a container with live children), and whether the read
/// is complete. The ancestry above the depth-1 Context `raw` is one more
/// bounded incoming read; when it fails the answer is `unknown`, not an error.
async fn hierarchy_of(s: &AppState, w: Uuid, id: Uuid, raw: &Value) -> Result<(Vec<Value>, bool)> {
    let depth = aq_agent_grants::draft_scope::MAX_ANCESTRY;
    let read = || async {
        let read = context_at(s, w, id, depth, "incoming").await;
        read.inspect_err(
            |e| tracing::warn!(task = %id, class = error_class(e), "task ancestry unavailable"),
        )
        .ok()
    };
    let found = aq_human_work::hierarchy_via(raw, id, depth, read).await;
    let found = found.ok_or_else(unavailable)?;
    Ok((found.blocking, found.complete))
}

/// Graph's aggregate includes cross-project blockers absent from local Context.
/// None when the read fails or answers inconsistently, so the caller falls back
/// to the Context's coverage.
async fn blocker_summary(s: &AppState, w: Uuid, id: Uuid) -> Option<aq_human_work::BlockerSummary> {
    let query = [("limit".to_owned(), "200".to_owned())];
    let path = format!("/v1/workspaces/{w}/nodes/{id}/readiness");
    let raw = runtime(s).ok()?.human_get(&path, &query, 65536).await;
    let raw = raw.inspect_err(
        |e| tracing::warn!(task = %id, class = error_class(e), "blocker aggregate unavailable"),
    );
    let raw = raw
        .ok()
        .filter(|v| contract::upstream_valid("ReadinessSummary", v))?;
    aq_human_work::BlockerSummary::parse(&raw)
}

/// Adds the task's cross-project blockers to `blockers`, or settles the row
/// already there for the same prerequisite. False when the read fails or a
/// blocker is unnamed, so the readiness is not complete.
async fn cross_project_blockers(
    s: &AppState,
    (w, p, id): (Uuid, Uuid, Uuid),
    blockers: &mut Vec<Value>,
) -> bool {
    let Ok(graph) = runtime(s) else {
        return false;
    };
    let edges = graph
        .cross_project_blockers((w, p, id), s.clock.as_ref())
        .await;
    let edges = match edges {
        Ok(edges) => edges,
        Err(e) => {
            tracing::warn!(task = %id, error = %e, "cross-project blockers unavailable");
            return false;
        }
    };
    let mut complete = true;
    for edge in edges {
        let Some(blocker) = edge.blocker_id else {
            complete = false;
            continue;
        };
        let row = edge.blocker();
        match blockers.iter().position(|b| b["id"] == json!(blocker)) {
            Some(known) => blockers[known] = row,
            None if blockers.len() < MAX_BLOCKERS => blockers.push(row),
            None => complete = false,
        }
    }
    complete
}

struct TaskWork<'a> {
    state: &'a AppState,
    pool: &'a PgPool,
    record: &'a ProjectRecord,
    project: Uuid,
    id: Uuid,
}
impl TaskWork<'_> {
    async fn recorded_hold(&self, open: bool, execution: &Value) -> Result<Option<Value>> {
        // R6: the task's recorded hold; observing the task closed or retired clears it.
        if !open {
            aq_machine_control::holds::clear_closed(self.pool, self.id, (self.state.clock)()).await;
        }
        let held = aq_machine_control::holds::current(self.pool, self.project, self.id).await;
        let mut held = held.map_err(|_| unavailable())?;
        if let Some(hold) = held
            .as_mut()
            .filter(|h| aq_machine_control::holds::is_budget_hold(&h.reason))
        {
            self.refresh_budget_reason(hold).await?;
        }
        Ok(
            aq_human_work::recorded_hold(
                self.pool,
                self.project,
                self.id,
                held.as_ref(),
                execution,
            )
            .await,
        )
    }
    async fn refresh_budget_reason(
        &self,
        h: &mut aq_machine_control::holds::Current,
    ) -> Result<()> {
        let current = self.record.revision;
        let Some(attempt) = h.attempt_id else {
            return Ok(());
        };
        let pinned =
            aq_profiled_state::replacement_sql::predecessor_project_revision(self.pool, attempt)
                .await
                .map_err(|_| unavailable())?;
        if pinned == Some(current) {
            return Ok(());
        }
        let now =
            u64::try_from((self.state.clock)().timestamp_millis()).map_err(|_| unavailable())?;
        if let Some(code) =
            crate::profiled_execution::replacement::retry_hold(self.state, self.id, now, current)
                .await?
        {
            h.reason = code.into();
        }
        Ok(())
    }
    async fn add_routing(&self, data: &mut Value, node: &Value) {
        let ready = data["readiness"]["state"].as_str().unwrap_or_default();
        // Optional field: when it cannot be computed the read still succeeds without it.
        match crate::routing::view(self.state, self.id, node, ready).await {
            Ok(Some(routing)) => data["routing"] = routing,
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(task = %self.id, class = error_class(&error), "task routing view omitted")
            }
        }
    }
    async fn offer_hold(&self, open: bool, execution: &Value, raw: &Value) -> Option<Value> {
        if !open || !execution.is_null() || !crate::role_settings::tables(self.state) {
            return None;
        }
        if let Err(error) =
            super::offer_waits::refresh(self.state, &self.record.binding, self.id, raw).await
        {
            tracing::debug!(task = %self.id, ?error, "offer prerequisite wait refresh deferred");
        }
        aq_role_settings::refusals::shown(self.pool, self.id).await
    }
    #[cfg(feature = "project_environments")]
    async fn current_placement(&self, metadata: &Value, previous: Option<Value>) -> Option<Value> {
        let inspected = super::placement::inspect(self.state, self.record, self.id, metadata).await;
        let fresh = matches!(inspected, Ok(Some(_)));
        let mut reason = match inspected {
            Ok(Some(observation)) if !observation.missing_harnesses.is_empty() => {
                let route = aq_routing::CompactRoute::from_metadata(metadata).ok()??;
                return Some(json!({
                    "code":aq_swarm_settings::admission::HARNESS_UNAVAILABLE,
                    "harnesses": observation.missing_harnesses,
                    "intelligence_class":route.c.to_string(),
                    "message":"No eligible worker offers this environment on a harness allowed by the route. AQ will recheck when worker availability changes."
                }));
            }
            Ok(Some(observation)) => observation.shown((self.state.clock)().timestamp_millis())?,
            _ => previous?,
        };
        if reason["code"] != "no_node_has_environment" {
            return Some(reason);
        }
        let detailed = self.environment_hold(reason.clone()).await;
        if detailed.is_some() || !fresh {
            return detailed;
        }
        // The capacity summary also counts harnesses outside this profile.
        reason.as_object_mut()?.remove("additional_needs");
        reason["message"] = json!(
            "No eligible worker reports this environment on a permitted harness. Check the worker inventory, project access, route and execution profile."
        );
        Some(reason)
    }
    #[cfg(feature = "project_environments")]
    async fn environment_hold(&self, mut previous: Value) -> Option<Value> {
        use aq_playbook_domain::supervisor_digest::{WorkerScope, environment_capacity};

        // Keep diagnostic inputs out of the public human-graph-1 schema.
        let labels = previous.as_object_mut()?.remove("additional_needs");
        let environment = previous["environment"].as_str()?;
        let binding = &self.record.binding;
        if !binding.enabled
            || !binding
                .allowed_environments
                .iter()
                .any(|e| e == environment)
        {
            return None;
        }
        let now = (self.state.clock)().timestamp_millis();
        let boot = crate::profiled_execution::definitions::boot_environments(self.state);
        let scope = WorkerScope {
            boot: Some(&boot),
            projects: &self.state.config.projects,
            offline_after_secs: self.state.config.workers.offline_after_secs,
        };
        let mut tx = self.pool.begin().await.ok()?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await
            .ok()?;
        let workspace = crate::task_workspace_resume::scope(&mut tx, binding.project_id, self.id)
            .await
            .ok()?;
        let mut needs = workspace.service_needs().to_vec();
        if let Some(labels) = labels {
            needs.extend(serde_json::from_value::<Vec<String>>(labels).ok()?);
        }
        needs.sort();
        needs.dedup();
        let capacity = environment_capacity::read(
            &mut tx,
            binding,
            scope,
            environment,
            &needs,
            now,
        )
        .await
        .inspect_err(
            |error| tracing::warn!(task = %self.id, ?error, "environment eligibility unavailable"),
        )
        .ok()?;
        tx.commit().await.ok()?;
        capacity.hold(previous, &needs, now)
    }
    async fn role_hold(&self, node: &Value) -> Result<Option<Value>> {
        // Spec 0014 §5.5: a task whose effective role is disabled or gone is held.
        let role = aq_role_settings::tasks::effective_role(
            &node["metadata"],
            &self.record.binding.default_role,
        );
        let role_hold = crate::role_settings::hold(self.state, self.pool, &role).await?;
        // Spec 0014 §5.2: so is a task whose level has no document.
        if role_hold.is_some() {
            return Ok(role_hold);
        }
        crate::role_settings::level_hold(self.state, self.pool, &self.record.binding, node).await
    }
    async fn delivery_hold(
        &self,
        hold: Option<&aq_human_work::Hold>,
        open: bool,
        at_ms: i64,
    ) -> Option<Value> {
        match (hold, open) {
            (Some(h), true) if h.stopped => {
                let namespace = self
                    .state
                    .config
                    .playbooks
                    .as_deref()
                    .filter(|pb| {
                        pb.profile.is_delivery()
                            && (pb.installation_routing
                                || cfg!(feature = "scoped_playbooks")
                                || pb.namespace.project_id == self.project)
                    })
                    .map(|pb| (pb.namespace.namespace_id, pb.namespace.generation));
                aq_human_work::delivery::waiting(self.pool, namespace, h, at_ms).await
            }
            _ => None,
        }
    }
}
/// One task's readiness exactly as the work read computes it, with the reads
/// the work view goes on to use. The task lists call this for each open task,
/// so a list row and the work read cannot disagree on the state.
pub(super) struct Assessed {
    pub raw: Value,
    pub root: Value,
    pub execution: Value,
    pub readiness: Value,
    pub open: bool,
    delivery_holds: Vec<Value>,
    owner_retry_operation: Option<Uuid>,
}

/// The work read's readiness for task `id` of `record`'s project, read at
/// `requested` (the read's start, in ms).
pub(super) async fn assess(
    s: &AppState,
    pool: &PgPool,
    record: &ProjectRecord,
    requested: i64,
    id: Uuid,
) -> Result<Assessed> {
    let task = TaskWork {
        state: s,
        pool,
        project: record.binding.project_id,
        id,
        record,
    };
    task.assess(requested).await
}

impl TaskWork<'_> {
    async fn assess(&self, requested: i64) -> Result<Assessed> {
        let (s, p, id) = (self.state, self.project, self.id);
        let task = self;
        let pool = self.pool;
        let w = self.record.binding.graph_workspace_id;
        let raw = context(s, w, id).await?;
        let root = node(&raw["node"], w, "task")?;
        let mut complete = !raw["truncated"].as_bool().ok_or_else(unavailable)?;
        let mut blockers = aq_human_work::blockers(&raw, id).ok_or_else(unavailable)?;
        // Local Context can be complete while cross-project blockers are absent.
        let summary = blocker_summary(s, w, id).await;
        if let Some(summary) = &summary {
            blockers = summary.settle(blockers, MAX_BLOCKERS);
            complete = true;
        }
        // Graph's aggregate can leave out cross-project blockers too.
        complete &= cross_project_blockers(s, (w, p, id), &mut blockers).await;
        let execution = executions(pool, p, &[id])
            .await?
            .pop()
            .unwrap_or(Value::Null);
        let hold = aq_human_work::attempt_hold(pool, &execution["attempt_id"]).await;
        let hold = hold.map_err(|_| unavailable())?;
        let open = root["task_state"] == "active" && root["retired"] != true;
        let held = task.recorded_hold(open, &execution).await?;
        let owner_question = if open {
            aq_human_work::owner_question_wait(pool, (p, w), id)
                .await
                .map_err(|_| unavailable())?
        } else {
            None
        };
        let role_hold = task.role_hold(&raw["node"]).await?;
        let (offer_hold, node_refusal) = match task.offer_hold(open, &execution, &raw).await {
            Some(reason) if reason["code"] == "node_opencode_route_unavailable" => {
                (None, Some(reason))
            }
            other => (other, None),
        };
        #[cfg(feature = "project_environments")]
        let (offer_hold, previous) = match offer_hold {
            Some(reason)
                if matches!(
                    reason["code"].as_str(),
                    Some(
                        "no_node_has_environment"
                            | "environment_missing_capability"
                            | "hosted_workspace_capacity_unavailable"
                            | "hosted_environment_identity_conflict"
                    )
                ) =>
            {
                (None, Some(reason))
            }
            other => (other, None),
        };
        let graph_wait = match (&hold, open) {
            (Some(h), true) if h.stopped => aq_human_work::graph_completion_wait(pool, h).await,
            _ => None,
        };
        let graph_wait = aq_human_work::delivery::completion_wait(
            graph_wait,
            task.delivery_hold(hold.as_ref(), open, requested).await,
        );
        let recovery = match (&hold, open) {
            (Some(h), true) => aq_human_work::attempt_recovery_wait(pool, h).await,
            _ => None,
        };
        let now_ms = (s.clock)().timestamp_millis();
        let supervised_recovery_available = super::task_execution::recovery_notice::available(s);
        let launch_overdue = match (&hold, open) {
            (Some(h), true) => aq_human_work::launch_overdue_wait(pool, h, now_ms).await,
            _ => None,
        };
        let workspace_wait = if open {
            let running = hold.as_ref().filter(|h| h.running()).map(|h| h.attempt_id);
            crate::task_workspace_resume::work_reason(pool, p, id, running).await?
        } else {
            None
        };
        let merge_wait = match (&hold, open) {
            (Some(h), true) if h.stopped => {
                crate::task_workspace_delivery::merge_wait(s, p, id, h.attempt_id).await
            }
            _ => None,
        };
        // Supervised recovery replaces the expired retry's owner escalation in
        // readiness, but the owner observation still reads the retry it ended.
        let owner_retry = aq_human_work::owner_retry_wait(pool, p, id).await;
        let owner_retry_operation = owner_retry
            .as_ref()
            .and_then(|reason| reason["operation_id"].as_str()?.parse::<Uuid>().ok());
        let delivery_holds = crate::delivery_holds::inspect(s, p, id).await?;
        let admission = delivery_holds
            .iter()
            .filter(|hold| {
                hold["active"] == true && hold["current_revision"]["result_id"].is_string()
            })
            .map(|hold| {
                json!({
                    "code": "delivery_admission_held",
                    "hold_id": hold["hold_id"],
                    "mode": hold["mode"],
                    "result_id": hold["current_revision"]["result_id"],
                    "message": hold["reason"],
                    "blocker_owner": hold["owner"],
                    "wake_condition": hold["release_condition"],
                })
            });
        // Task daa6cfd5: a merge-gate withdrawal from the merge queue that
        // AQ made, which GitHub reports as manual like a supervisor dequeue.
        let withdrawals = if open {
            let mut conn = pool.acquire().await.map_err(crate::error::db)?;
            aq_delivery::queue_withdrawals::open(&mut conn, id)
                .await
                .map_err(crate::error::db)?
        } else {
            Vec::new()
        };
        let held = held
            .into_iter()
            .chain(withdrawals)
            .chain(admission)
            .chain(owner_question)
            .chain(workspace_wait)
            .chain(merge_wait)
            .chain(recovery)
            .chain(launch_overdue)
            .chain(role_hold)
            .chain(offer_hold)
            .chain(graph_wait)
            .chain(owner_retry.filter(|reason| {
                !supervised_recovery_available
                    || reason["code"] != "owner_retry_evidence_wait_expired"
            }));
        let (hierarchy, complete) = match (open, &summary) {
            // Graph's verdict covers the hierarchy rules too.
            (true, Some(summary)) if summary.ready => (Vec::new(), true),
            (true, summary) => {
                let (found, whole) = hierarchy_of(s, w, id, &raw).await?;
                let settled = summary.as_ref().is_some_and(|s| s.unsatisfied_count() > 0);
                (found, (whole && complete) || settled)
            }
            (false, _) => (Vec::new(), complete),
        };
        let mut readiness = aq_human_work::readiness(
            root["task_state"].as_str(),
            hold.as_ref(),
            held,
            aq_human_work::TaskDependencies {
                blockers,
                hierarchy,
                complete,
            },
        );
        if let Some(summary) = &summary {
            // A caller with access to only one workspace receives the
            // blocker counts but no task IDs from other workspaces.
            if summary.unsatisfied_count() > 0 && readiness["state"] == "ready" {
                readiness["state"] = json!("waiting");
            }
            readiness["blocker_counts"] = summary.counts();
        }
        let route_policy = aq_routing::CompactRoute::from_metadata(&raw["node"]["metadata"])
            .ok()
            .flatten()
            .and_then(|route| route.limits().balancing)
            .filter(aq_routing::BalancingPolicy::valid);
        aq_swarm_settings::admission::show_task_wait(
            &mut readiness,
            pool,
            id,
            (s.clock)().timestamp_millis(),
            route_policy
                .as_ref()
                .map_or(&[], |p| p.required_harnesses.as_slice()),
        )
        .await
        .map_err(|_| unavailable())?;
        // A prior poll on one node cannot override live admission for the task.
        if readiness["state"] == "ready"
            && let Some(reason) = node_refusal
        {
            readiness["state"] = json!("held");
            readiness["reasons"] = json!([reason]);
        }
        #[cfg(feature = "project_environments")]
        if readiness["state"] == "ready"
            && crate::role_settings::tables(s)
            && let Some(reason) = self
                .current_placement(&raw["node"]["metadata"], previous)
                .await
        {
            readiness["state"] =
                if reason["code"] == aq_swarm_settings::admission::HARNESS_UNAVAILABLE {
                    json!("waiting")
                } else {
                    json!("held")
                };
            readiness["reasons"] = json!([reason]);
        }
        if open && let Some(decision) = super::admission::latest_decision(s, pool, id).await? {
            readiness["poll_decision"] = json!(decision);
        }
        if open
            && supervised_recovery_available
            && let Some(recovery) = aq_human_work::recovery::read(pool, p, id, now_ms, &readiness)
                .await
                .map_err(crate::error::db)?
        {
            readiness["recovery"] = recovery;
        }
        if readiness["state"] == "held"
            && let Some(reasons) = readiness["reasons"].as_array_mut()
        {
            for reason in reasons {
                aq_human_work::hold_labels::describe(reason);
            }
        }
        Ok(Assessed {
            raw,
            root,
            execution,
            readiness,
            open,
            delivery_holds,
            owner_retry_operation,
        })
    }
}

/// `GET .../tasks/{node}/work`: readiness with blocker explanation, parent and
/// the attached execution for one task.
pub(super) async fn work(
    (State(s), Extension(r), RequireOwner(u)): OwnerRoute,
    Path((p, id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Envelope>> {
    if id.is_nil() {
        return Err(invalid());
    }
    let a = access(&s, &r, u, p).await?;
    let w = a.record.binding.graph_workspace_id;
    let task = TaskWork {
        state: &s,
        pool: &r.pool,
        project: p,
        id,
        record: &a.record,
    };
    let Assessed {
        raw,
        root,
        execution,
        readiness,
        open,
        delivery_holds,
        owner_retry_operation,
    } = task.assess(a.requested).await?;
    let parent = parent(&raw, w, id)?;
    let mut data = json!({"task_id":id,"task_state":root["task_state"],"version":root["version"],
        "readiness":readiness,"parent":parent,"execution":execution});
    if let Ok(evidence) = crate::recovery_repairs::evidence(&r.pool, p, id).await
        && !evidence.is_empty()
    {
        data["recovery_evidence"] = json!(evidence);
    }
    let capture_policy = crate::milestones::policy(&r.pool, p, id).await?;
    data["milestone"] = json!(capture_policy.is_some());
    data["capture_policy"] = json!(capture_policy);
    if !delivery_holds.is_empty() {
        data["delivery_holds"] = json!(delivery_holds);
    }
    let mut conn = r.pool.acquire().await.map_err(crate::error::db)?;
    let closure = aq_profiled_state::replacement_sql::early_closure(&mut conn, (None, Some(id)));
    if let Some(closure) = closure.await.map_err(|_| AppError::Internal)? {
        data["last_closure"] = closure;
    }
    drop(conn);
    data["workspace_services"] = crate::task_workspace_resume::service_status(&s, p, id).await?;
    crate::role_settings::show(&mut data, &raw["node"], &a.record.binding.default_role);
    aq_human_work::show_no_change_settlement(&mut data, &r.pool, id).await;
    // Delivery history: owner and global supervisor closes and dequeues of
    // the pull requests that backed this task's delivery.
    if let Ok(items) = aq_delivery::pull_request_interventions::task_history(&r.pool, id, 10).await
        && !items.is_empty()
    {
        data["pull_request_interventions"] = json!(items);
    }
    task.add_routing(&mut data, &raw["node"]).await;
    if open && let Some(assembly) = aq_machine_control::offer_assembly::current(p, id) {
        data["readiness"]["offer_assembly"] = json!(assembly);
    }
    if open
        && let Some(observation) =
            hold_observation::read(&task, a.actor.id, &data, owner_retry_operation, stamp(&s)).await
    {
        data["hold_observation"] = observation;
    }
    finish(&s, &r, a, data).await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct HistoryPage {
    cursor: Option<String>,
}

impl HistoryPage {
    async fn read(s: &AppState, w: Uuid, id: Uuid, query: &[(String, String)]) -> Result<Value> {
        // The node read fences kind: history is only served for live tasks.
        let raw = runtime(s)?
            .human_get(&format!("/v1/workspaces/{w}/nodes/{id}"), &[], 1_000_000)
            .await?;
        if raw["id"] != json!(id) {
            return Err(unavailable());
        }
        node(&raw, w, "task")?;
        runtime(s)?
            .human_get(
                &format!("/v1/workspaces/{w}/nodes/{id}/history"),
                query,
                1_000_000,
            )
            .await
    }
}
async fn history_prior(s: &AppState, scope: (Uuid, Uuid), rows: &[Value]) -> Result<Option<Value>> {
    let (w, id) = scope;
    // QA P1-08: say what changed; the oldest revision diffs against Graph's prior one.
    Ok(match aq_human_work::predecessor(rows, id) {
        Some(n) => runtime(s)?
            .human_get(
                &format!("/v1/workspaces/{w}/nodes/{id}/revisions/{n}"),
                &[],
                1_000_000,
            )
            .await
            .ok()
            .filter(|v| contract::upstream_valid("RevisionSnapshot", v))
            .map(|v| v["node"].clone()),
        None => None,
    })
}
/// `GET .../tasks/{node}/history`: Graph history entries (newest page from the
/// service order) plus the task's recorded attempts for the inspector timeline.
pub(super) async fn history(
    (State(s), Extension(r), RequireOwner(u)): OwnerRoute,
    Path((p, id)): Path<(Uuid, Uuid)>,
    q: std::result::Result<Query<HistoryPage>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Envelope>> {
    let Query(q) = q.map_err(|_| invalid())?;
    if id.is_nil() {
        return Err(invalid());
    }
    let a = access(&s, &r, u, p).await?;
    let w = a.record.binding.graph_workspace_id;
    let binding = cursor::Binding {
        actor: a.actor.id,
        project: p,
        revision: a.record.revision,
        workspace: w,
        kind: format!("history:{id}"),
        limit: HISTORY_LIMIT,
        q: None,
        label: None,
    };
    let mut query = vec![("limit".to_owned(), HISTORY_LIMIT.to_string())];
    if let Some(token) = q.cursor {
        query.push((
            "cursor".into(),
            r.cursors.decode(&token, &binding, stamp(&s))?,
        ));
    }
    let page = HistoryPage::read(&s, w, id, &query).await?;
    if !contract::upstream_valid("HistoryPage", &page) {
        return Err(unavailable());
    }
    let rows = page["items"].as_array().ok_or_else(unavailable)?;
    if rows.len() > usize::from(HISTORY_LIMIT) {
        return Err(unavailable());
    }
    let prior = history_prior(&s, (w, id), rows).await?;
    let service = s
        .agent_access
        .as_ref()
        .and_then(|rt| rt.mutation_actor.as_deref());
    let items = aq_human_work::history::items(
        &r.pool,
        service,
        (p, w),
        aq_human_work::history::TaskHistory {
            task: id,
            rows,
            prior: prior.as_ref(),
        },
    )
    .await
    .ok_or_else(unavailable)?;
    let next = match page["next_cursor"].as_str() {
        Some(c) => Some(r.cursors.encode(&binding, c, stamp(&s))?),
        None => None,
    };
    let (attempts, attempts_truncated) = aq_human_work::history::attempts(&r.pool, p, id)
        .await
        .map_err(|_| unavailable())?;
    finish(
        &s,
        &r,
        a,
        json!({"task_id":id,"items":items,"next_cursor":next,
            "attempts":attempts,"attempts_truncated":attempts_truncated}),
    )
    .await
}

/// `GET .../tasks/{node}/summary`: completion counts over the task's bounded
/// structural subtree (Graph tree, depth 5). Delivery is owned by D1 and is
/// reported as unavailable rather than fabricated.
pub(super) async fn summary(
    (State(s), Extension(r), RequireOwner(u)): OwnerRoute,
    Path((p, id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Envelope>> {
    if id.is_nil() {
        return Err(invalid());
    }
    let a = access(&s, &r, u, p).await?;
    let w = a.record.binding.graph_workspace_id;
    let tree = runtime(&s)?
        .human_get(
            &format!("/v1/workspaces/{w}/nodes/{id}/tree"),
            &[
                ("depth".into(), "5".into()),
                ("limit".into(), "200".into()),
                ("max_bytes".into(), "1048576".into()),
            ],
            1_048_576,
        )
        .await?;
    if !contract::upstream_valid("Tree", &tree) || tree["node"]["id"] != json!(id) {
        return Err(unavailable());
    }
    node(&tree["node"], w, "task")?;
    let (counts, total, complete) =
        aq_human_work::descendants(&tree, w, id).ok_or_else(unavailable)?;
    finish(
        &s,
        &r,
        a,
        json!({"task_id":id,"scope":"descendants",
            "implementation":{"total":total.to_string(),"by_state":counts,"complete":complete},
            "delivery":{"state":"unavailable","owner":"D1"}}),
    )
    .await
}

/// Open tasks a list read assesses at once: each assessment makes its reads one
/// after another, so this bounds the list's share of the four read connections.
const LIST_CONCURRENCY: usize = 3;

/// An open list task: its project's current record, ID and Graph task state.
pub(super) struct ListTask<'a> {
    pub record: &'a ProjectRecord,
    pub id: Uuid,
    pub task_state: String,
}

/// The work read's readiness of each open task, by task ID, with the Graph node
/// its Context returned. A draft's state is `draft` whatever else holds it, so
/// it is classified without the reads. Incomplete or failed assessments make
/// the list unavailable rather than inventing a state outside its five states.
pub(super) async fn list_readiness(
    s: &AppState,
    pool: &PgPool,
    requested: i64,
    tasks: Vec<ListTask<'_>>,
) -> Result<std::collections::HashMap<Uuid, (Value, Option<Value>)>> {
    use futures_util::{StreamExt, TryStreamExt};
    // Boxed as Send futures: a stream of borrowing closures is not provably Send in a handler.
    type One<'a> =
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<ListRow>> + Send + 'a>>;
    let reads: Vec<One<'_>> = tasks
        .into_iter()
        .map(|t| Box::pin(list_one(s, pool, requested, t)) as One<'_>)
        .collect();
    let rows: Vec<_> = futures_util::stream::iter(reads)
        .buffer_unordered(LIST_CONCURRENCY)
        .try_collect()
        .await?;
    let mut found = std::collections::HashMap::with_capacity(rows.len());
    let mut held = Vec::new();
    for (id, readiness, node, subject) in rows {
        found.insert(id, (readiness, node));
        held.extend(subject);
    }
    if !held.is_empty() {
        let query = sqlx::query_as::<_, (Uuid, Uuid, Uuid, i64, String)>(include_str!(
            "work/merge_queue.sql"
        ))
        .bind(Value::Array(held))
        .bind(stamp(s))
        .fetch_all(pool);
        if let Ok(result) = tokio::time::timeout(Duration::from_millis(500), query).await
            && let Ok(entries) = result
                .inspect_err(|error| tracing::debug!(%error,"Work queue observations unavailable"))
        {
            for (task, attempt, report, until, code) in entries {
                if let Some((readiness, _)) = found.get_mut(&task)
                    && let Some(reasons) = readiness["reasons"].as_array()
                    && aq_human_work::hold_observation::workspace_approval(
                        reasons,
                        Some(attempt),
                        Some(report),
                    )
                    .is_none()
                {
                    let field = if code == "merge_queued" {
                        "merge_queued_until_ms"
                    } else {
                        "awaiting_checks_until_ms"
                    };
                    readiness[field] = json!(until);
                }
            }
        }
    }
    Ok(found)
}

type ListRow = (Uuid, Value, Option<Value>, Option<Value>);

async fn list_one(s: &AppState, pool: &PgPool, requested: i64, t: ListTask<'_>) -> Result<ListRow> {
    let mut node = None;
    let mut subject = None;
    let readiness = if t.task_state == "active" {
        let assessed = assess(s, pool, t.record, requested, t.id).await?;
        if assessed.readiness["state"] == "held"
            && let Some(attempt) = assessed.execution["attempt_id"].as_str()
        {
            let b = &t.record.binding;
            subject = Some(
                json!({"task": t.id, "attempt": attempt, "project": b.project_id,
                "workspace": b.graph_workspace_id, "repository": b.repository_id,
                "generation": b.repository_binding_generation, "version": assessed.root["version"]}),
            );
        }
        node = Some(assessed.raw["node"].clone());
        assessed.readiness
    } else {
        aq_human_work::readiness(
            Some(&t.task_state),
            None,
            [],
            aq_human_work::TaskDependencies::new(Vec::new(), true),
        )
    };
    if aq_human_work::list_states::state(&readiness).is_none() {
        return Err(unavailable());
    }
    Ok((t.id, readiness, node, subject))
}
