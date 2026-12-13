//! Execute a validated Graph action against the observed subject and retain its native intent.
use super::*;
use crate::agent_access::{dependencies, settlement_post, settlement_service_identity};
/// Graph refused the change itself (for example an open child of a task being completed).
const GRAPH_REJECTED: &str = "graph_rejected";
pub(super) struct Dispatch<'a, P> {
    pub action: &'a GraphAction<P>,
    pub state: &'a AppState,
    pub user: &'a User,
    pub request: &'a ActionRequest,
    pub payload: &'a P,
}
struct Subject {
    id: Uuid,
    workspace: Uuid,
    version: u64,
    node: Value,
}
type DependencyTransaction = sqlx::Transaction<'static, sqlx::Postgres>;
impl Subject {
    /// Sets or clears the task's route; the stale check is the same as a patch's.
    async fn route(&self, state: &AppState, change: RouteChange) -> Result<Outcome> {
        let written = match change {
            RouteChange::Set(route) => {
                crate::routing::write(state, self.workspace, self.id, self.version, &route).await?
            }
            RouteChange::Clear => {
                crate::routing::clear(
                    state,
                    self.workspace,
                    self.id,
                    self.version,
                    aq_routing::Source::Owner,
                )
                .await?
            }
        };
        let rt = runtime(state)?;
        Ok(match written {
            crate::routing::Written::Routed { sequence } => Outcome::confirmed(
                vec![existing::entity(
                    "task_route",
                    self.id,
                    Some(sequence.to_string()),
                )],
                vec![existing::entity(
                    "task",
                    self.id,
                    Some((self.version + 1).to_string()),
                )],
            ),
            crate::routing::Written::Stale => {
                match current(rt, self.workspace, self.id, "task").await {
                    Ok(n) => n["version"]
                        .as_u64()
                        .map_or_else(|| Outcome::conflict(BTreeMap::new()), |v| stale("task", v)),
                    Err(_) => Outcome::conflict(BTreeMap::new()),
                }
            }
        })
    }
    async fn conflict<P: GraphPayload>(&self, graph: &Runtime) -> Outcome {
        if P::ACTIVATE_SUBTREE {
            return Outcome::conflict(BTreeMap::new());
        }
        if P::ENTITY == "project" {
            return existing::disposition(Disposition::Conflict);
        }
        // A matching version means Graph rejected the change itself, e.g. an open child.
        match current(graph, self.workspace, self.id, P::ENTITY).await {
            Ok(node) if node["version"].as_u64() == Some(self.version) => {
                Outcome::refused(GRAPH_REJECTED)
            }
            Ok(node) => node["version"].as_u64().map_or_else(
                || Outcome::conflict(BTreeMap::new()),
                |v| stale(P::ENTITY, v),
            ),
            Err(_) => Outcome::conflict(BTreeMap::new()),
        }
    }
    async fn outcome<P: GraphPayload>(
        &self,
        graph: &Runtime,
        posted: (StatusCode, Value),
        operations: &[Value],
    ) -> Outcome {
        let (status, raw) = posted;
        match status.as_u16() {
            200..=299 if P::ACTIVATE_SUBTREE => subtree::confirmed(&raw, operations),
            200..=299 => confirmed(
                &raw,
                operations.len(),
                aq_human_work::task_graph::leading_guards(operations),
            ),
            409 if code(&raw) == Some("conflict") => self.conflict::<P>(graph).await,
            400 | 401 | 403 | 404 | 422 if code(&raw).is_some() => Outcome::refused(GRAPH_REJECTED),
            _ => Outcome::unknown(),
        }
    }
}
impl<P: GraphPayload> Dispatch<'_, P> {
    pub(super) async fn run(&self) -> Result<Outcome> {
        let subject: Uuid = self.request.subject.id.parse().map_err(|_| invalid())?;
        let expected = version(self.payload.expected()).ok_or_else(invalid)?;
        let record = self
            .action
            .project(self.state, self.user, self.payload.project_id())
            .await?;
        let graph = runtime(self.state)?;
        let subject = self.subject(graph, &record, subject).await?;
        if subject.version != expected {
            return Ok(stale(P::ENTITY, subject.version));
        }
        if let Some(change) = self.payload.route_change() {
            return subject.route(self.state, change).await;
        }
        let mutations = match self.mutations(graph, &subject).await? {
            Ok(mutations) => mutations,
            Err(outcome) => return Ok(outcome),
        };
        if let Some(reason) = self.blocked(subject.id).await? {
            return Ok(Outcome::refused(reason));
        }
        let edge = async {
            // Serialize cycle checks with both kinds of dependency writes.
            // Queue locally before acquiring a connection so writers waiting
            // on PostgreSQL leave connections for the active writer's reads.
            let _writer;
            let _lock = if let Some(change) = self.payload.dependency()
                && dependencies::available(self.state)
            {
                _writer = graph.dependency_writes.lock().await;
                let tx = dependencies::lock(&self.state.store.pool)
                    .await
                    .map_err(crate::error::db)?;
                match self.write_dependency(graph, &subject, tx, change).await? {
                    Ok(outcome) => return Ok(outcome),
                    Err(tx) => Some(tx),
                }
            } else {
                None
            };
            let operations:Vec<_>=self.action.guards.iter().map(|(id,version)|json!({"op":"update_node","id":id,"expected_version":version,"patch":{}})).chain(mutations).collect();
            let id = self.payload.operation_id();
            let bytes = self.body(id, &operations)?;
            let service = settlement_service_identity(graph, subject.workspace)?;
            let recovery = self
                .payload
                .reopen_unretained()
                .map(|report| journal::Reopen {
                    task: subject.id,
                    report,
                    content_revision: subject.node["content_revision"].as_u64(),
                    reason: self.request.reason.as_deref().unwrap_or_default(),
                });
            if let Some(reason) = (journal::Admission {
                id,
                record: &record,
                service: &service,
                body: &bytes,
                recovery,
                #[cfg(feature = "project_environments")]
                needs_task: (P::KIND == needs::ACTION).then_some((
                    subject.id,
                    self.action.supervisor.is_none() && self.action.agent.is_none(),
                )),
            })
            .retain(self.state, self.user)
            .await?
            {
                return Ok(Outcome::refused(reason));
            }
            // After retaining the intent, a transport failure leaves the effect unknown.
            let posted = tokio::time::timeout(
                Duration::from_secs(3),
                settlement_post(graph, subject.workspace, bytes),
            )
            .await;
            match posted {
                Ok(Ok(response)) => Ok(subject.outcome::<P>(graph, response, &operations).await),
                _ => Ok(Outcome::unknown()),
            }
        };
        let Some(blocker) = self.payload.resume_held() else {
            return edge.await;
        };
        let at = (&record, subject.workspace, subject.id, blocker);
        let caller = (self.state, self.user, self.request);
        super::super::task_execution::resume_held(caller, at, edge).await
    }
    async fn write_dependency(
        &self,
        graph: &Runtime,
        subject: &Subject,
        mut tx: DependencyTransaction,
        change: dependency::Change,
    ) -> Result<std::result::Result<Outcome, DependencyTransaction>> {
        let project = self.payload.project_id();
        let write = dependency::Write {
            subject: (project, subject.id),
            operation: self.payload.operation_id(),
        };
        let blocker = match change {
            dependency::Change::Remove { id, version } => {
                if let Some(outcome) = write.remove(&mut tx, id, version).await? {
                    if outcome.disposition == Disposition::Confirmed
                        && let Some(refusal) = self.cross_subject(graph, subject).await?
                    {
                        return Ok(Ok(refusal));
                    }
                    tx.commit().await.map_err(crate::error::db)?;
                    return Ok(Ok(outcome));
                }
                return Ok(Err(tx));
            }
            dependency::Change::Add { project, blocker } => (project, blocker),
        };
        let cross = blocker.0 != project;
        let workspace = if cross {
            match self
                .action
                .blocker(self.state, blocker.0, blocker.1, false)
                .await
            {
                Ok(workspace) => workspace,
                Err(error) if error.status() == StatusCode::NOT_FOUND => {
                    return Ok(Ok(Outcome::refused("blocker_not_found")));
                }
                Err(_) => return Err(unavailable()),
            }
        } else {
            subject.workspace
        };
        if dependencies::closes_cycle(
            &mut tx,
            self.state,
            graph,
            ((workspace, blocker.1), (subject.workspace, subject.id)),
            cross,
        )
        .await?
        {
            return Ok(Ok(Outcome::refused("dependency_cycle")));
        }
        if !cross {
            return Ok(Err(tx));
        }
        if let Some(refusal) = self.cross_subject(graph, subject).await? {
            return Ok(Ok(refusal));
        }
        let actor = self
            .action
            .supervisor
            .as_ref()
            .map(|p| p.actor_id)
            .or_else(|| aq_supervisor_control::read::acting_supervisor().map(|p| p.actor_id))
            .unwrap_or(self.user.id);
        write
            .add(tx, blocker, actor, self.payload.resume_held().is_some())
            .await
            .map(Ok)
    }
    async fn cross_subject(&self, graph: &Runtime, subject: &Subject) -> Result<Option<Outcome>> {
        let live = current(graph, subject.workspace, subject.id, "task").await?;
        let version = live["version"].as_u64().ok_or_else(unavailable)?;
        if version != subject.version {
            return Ok(Some(stale(P::ENTITY, version)));
        }
        if live["metadata"]
            .get("aq:project_id")
            .is_some_and(|p| p != &json!(self.payload.project_id()))
        {
            return Ok(Some(Outcome::refused("subject_outside_project")));
        }
        for (&task, &version) in &self.action.guards {
            let guard = current(graph, subject.workspace, task, "task").await?;
            if guard["version"].as_u64() != Some(version) {
                return Ok(Some(Outcome::conflict(BTreeMap::new())));
            }
        }
        Ok(None)
    }
    async fn subject(&self, rt: &Runtime, record: &ProjectRecord, id: Uuid) -> Result<Subject> {
        let workspace = record.binding.graph_workspace_id;
        let (node, live) = if P::ENTITY == "project" {
            (Value::Null, record.revision)
        } else {
            let raw = current(rt, workspace, id, P::ENTITY).await?;
            let v = raw["version"].as_u64().ok_or_else(unavailable)?;
            (raw, v)
        };
        Ok(Subject {
            id,
            workspace,
            version: live,
            node,
        })
    }
    async fn mutations(
        &self,
        rt: &Runtime,
        subject: &Subject,
    ) -> Result<std::result::Result<Vec<Value>, Outcome>> {
        let payload = self.payload;
        if let Some(action) = payload.retirement() {
            let reads = retirement::GraphReads {
                graph: rt,
                pool: &self.state.store.pool,
            };
            return retirement::plan(
                reads,
                (subject.workspace, self.user.id, payload.project_id()),
                &subject.node,
                action,
            )
            .await;
        }
        if P::ACTIVATE_SUBTREE {
            return subtree::plan(rt, subject.workspace, subject.id, subject.version).await;
        }
        let current = Current {
            subject: subject.id,
            actor: self.user.id,
            supervisor_actor: self.action.supervisor.as_ref().map(|p| p.actor_id),
            agent: self.action.agent.map(|ids| (ids.attempt_id, ids.task_id)),
            project: payload.project_id(),
            version: subject.version,
            node: &subject.node,
        };
        if let Some(reason) = payload.refusal(&current) {
            return Ok(Err(Outcome::refused(reason)));
        }
        if let Some(parent) = payload.parent_set() {
            let at = (subject.workspace, &subject.node);
            if let Some(reason) = parent::refusal(self.state, rt, at, parent).await? {
                return Ok(Err(Outcome::refused(reason)));
            }
        }
        payload.operations(&current).map(Ok).map_err(|_| invalid())
    }
    /// Why the action is refused before Graph is called, as a reason code (11ea08ad:
    /// a `task.complete` refused while a new attempt holds the task said nothing).
    async fn blocked(&self, subject: Uuid) -> Result<Option<&'static str>> {
        let never_attempted = P::never_attempted() && self.payload.reopen_unretained().is_none();
        if never_attempted || P::not_held() {
            let attempted: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM execution_attempts WHERE task_id=$1 AND ($2 OR holds_task))",
            )
            .bind(subject)
            .bind(never_attempted)
            .fetch_one(&self.state.store.pool)
            .await
            .map_err(|_| AppError::Internal)?;
            if attempted {
                return Ok(Some(if never_attempted {
                    "task_has_attempts"
                } else {
                    "task_held_by_attempt"
                }));
            }
        }
        if P::never_granted()
            && crate::role_settings::granted(&self.state.store.pool, subject).await?
        {
            return Ok(Some("task_attempt_granted"));
        }
        Ok(None)
    }
    fn body(&self, id: Uuid, operations: &[Value]) -> Result<Vec<u8>> {
        let reason = self
            .request
            .reason
            .clone()
            .unwrap_or_else(|| format!("AQ dashboard action {} {id}", P::KIND));
        let body = json!({"idempotency_key":format!("aq-dashboard-action:{id}"),"reason":reason,"operations":operations});
        if !contract::upstream_valid("MutationRequest", &body) {
            return Err(invalid());
        }
        // This is native Graph JSON, which can include fractional metadata.
        // Integer-only canonical hashing belongs to the action request boundary.
        serde_json::to_vec(&body).map_err(|_| invalid())
    }
}
