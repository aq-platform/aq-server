//! Bounded native profile: one worker slot, one task per poll from fairly
//! ordered projects, failed-attempt replacement within budget, and an exact
//! commit frozen at offer time. It never calls a model provider.
use super::{
    artifacts::{ArtifactBody, canonical, retain_request},
    build, compose, fairness, now, on_heap, publication, refused,
};
use crate::{
    AppState,
    error::AppError,
    intelligence::resolver::{self, ReplacementBudget, ResolveRequest},
    profiled_execution::{
        artifacts::OwnerKind,
        registration,
        replacement::{self, Assessment},
        source, source_exports,
    },
    source_retention::profiled_base,
    worker_api::AuthenticatedNode,
};
use aq_admission::{
    ArtifactKind, SourceSelection,
    control::NativePollPage,
    transport::{Poll, TransportDocument},
};
use aq_machine_control::{hold_memo, holds, skip_memo};
use aq_profiled_state::git_author::PollDelivery;
use aq_role_settings::refusals::{OfferRefusal, RefusedTask, SlotResources as Slot, SourceFailure};
use aq_routing::Placement;
use aq_selection::{CapabilitySnapshot, ExecutionTarget, TaskLineage};
use sqlx::Row;
use uuid::Uuid;
/// Bounded Graph reads per poll while looking for a project with ready work.
const MAX_PROJECTS_PER_POLL: usize = 4;

/// Resume each project's ready scan after the last page considered.
mod rotation {
    use std::{collections::BTreeMap, sync::Mutex};
    use uuid::Uuid;
    static NEXT: Mutex<BTreeMap<Uuid, String>> = Mutex::new(BTreeMap::new());
    pub(super) fn get(project: Uuid) -> Option<String> {
        NEXT.lock().ok()?.get(&project).cloned()
    }
    pub(super) fn advance(project: Uuid, observed: Option<&str>, cursor: Option<String>) {
        if let Ok(mut next) = NEXT.lock()
            && next.get(&project).map(String::as_str) == observed
        {
            match cursor {
                Some(cursor) => next.insert(project, cursor),
                None => next.remove(&project),
            };
        }
    }

    #[cfg(test)]
    #[test]
    fn seven_continuously_eligible_pages_wrap_without_rewinding_on_racing_reads() {
        let project = Uuid::new_v4();
        for _ in 0..2 {
            for page in 0..7 {
                let cursor = get(project);
                assert_eq!(cursor, (page > 0).then(|| page.to_string()));
                let next = (page < 6).then(|| (page + 1).to_string());
                advance(project, cursor.as_deref(), next.clone());
                advance(project, cursor.as_deref(), None);
                assert_eq!(get(project), next);
            }
        }
    }
}
/// Projects this process last saw skipped whole (a history-capacity hold, a
/// pause), each with its reason, so the skip is logged once when it begins.
mod project_skips {
    use std::{collections::BTreeMap, sync::Mutex};
    use uuid::Uuid;
    static REPORTED: Mutex<BTreeMap<Uuid, &'static str>> = Mutex::new(BTreeMap::new());
    /// Logs each project newly skipped for `reason` among `considered`; one
    /// that is no longer skipped is forgotten, so a later skip logs again.
    pub(super) fn report(considered: &[Uuid], skipped: &[(Uuid, &'static str)]) {
        let Ok(mut reported) = REPORTED.lock() else {
            return;
        };
        reported.retain(|id, _| {
            !considered.contains(id) || skipped.iter().any(|(project, _)| project == id)
        });
        for (project, reason) in skipped {
            if reported.insert(*project, reason) != Some(*reason) {
                tracing::info!(project_id = %project, reason = *reason,
                    "project skipped by the scheduler: its ready tasks are not offered");
            }
        }
    }
}
mod inventory_renewal;
const MAX_SKIPPED: usize = 8;
use crate::error::db;
async fn runtime(
    state: &AppState,
    auth: &AuthenticatedNode,
    request: &Poll,
    diagnostics: &PollDiagnostics<'_>,
) -> Result<
    (
        registration::RegisteredRuntime,
        CapabilitySnapshot,
        Vec<&'static str>,
    ),
    AppError,
> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    crate::worker_api::lock_current_node(&mut tx, auth).await?;
    if auth.id() != request.identity.node_id {
        return Err(refused("authenticated poll node mismatch"));
    }
    let version: String =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
    if version
        .parse::<u32>()
        .map_err(|_| refused("state format version parse"))?
        < 27
    {
        return Err(refused("state format predates native offers"));
    }
    let runtime =
        registration::current_runtime_locked(state, &mut tx, auth.id(), request.identity.boot_id)
            .await?;
    let admitted =
        registration::admitted_runtime_locked(&mut tx, auth.id(), request.identity.boot_id).await?;
    let qualified = state
        .config
        .profiled_execution
        .as_ref()
        .ok_or_else(|| refused("profiled configuration missing"))?
        .qualified(&admitted.request)
        .map_err(|_| refused("runtime qualification"))?;
    for feature in [
        aq_admission::transport::Feature::ArtifactTransferV1,
        aq_admission::transport::Feature::ServerMaterialV1,
        aq_admission::transport::Feature::DurableHostJournalV1,
    ] {
        if !admitted.request.features.contains(&feature) || !qualified.features.contains(&feature) {
            return Err(refused("runtime transport features missing"));
        }
    }
    let has = |cap: &str| {
        admitted
            .request
            .capabilities
            .iter()
            .any(|c| c.id.as_str() == cap && c.version == 1)
            && qualified
                .capabilities
                .iter()
                .any(|c| c.id.as_str() == cap && c.version == 1)
    };
    for cap in [
        "aq.profiled-launch",
        "aq.terminal",
        "aq.harness.startup-context",
        "aq.harness.stop",
    ] {
        if !has(cap) {
            return Err(refused("runtime capability missing"));
        }
    }
    // Assembly rechecks the confinement mode pinned by the manifest.
    let modes: Vec<&'static str> = [
        aq_selection::ConfinementMode::Native.capability(),
        aq_selection::ConfinementMode::Container.capability(),
    ]
    .into_iter()
    .filter(|cap| has(cap))
    .collect();
    if modes.is_empty() {
        return Err(refused("runtime confinement capability missing"));
    }
    let row = sqlx::query("SELECT boot_id,sequence,snapshot FROM intelligence_node_snapshots WHERE node_id=$1 FOR SHARE").bind(auth.id()).fetch_optional(&mut *tx).await.map_err(db)?;
    // No usable inventory is a wait of its own, not an unexplained refusal: when the
    // node's latest inventory was rejected (e.g. at `commit_inventory`) the poll says so.
    let Some(row) = row else {
        diagnostics.record(None, inventory_reason(state, auth, "inventory_missing"));
        return Err(refused("node inventory missing"));
    };
    let snapshot: CapabilitySnapshot = serde_json::from_value(row.get("snapshot"))
        .map_err(|_| refused("node inventory JSON shape"))?;
    if row.get::<Uuid, _>("boot_id") != request.identity.boot_id
        || (row.get::<i64, _>("sequence") as u64) < request.inventory_sequence
        || snapshot.target
            != (ExecutionTarget::Worker {
                node_id: auth.id(),
                boot_id: request.identity.boot_id,
            })
        || now(state)? >= snapshot.expires_at_ms
    {
        diagnostics.record(None, inventory_reason(state, auth, "inventory_stale"));
        return Err(refused("node inventory boot/sequence/target/expiry"));
    }
    tx.commit().await.map_err(db)?;
    Ok((runtime, snapshot, modes))
}
async fn reservation(
    state: &AppState,
    compiled: &compose::Compiled,
    operation: Uuid,
    task: Uuid,
    observed: source::Observation,
    slot: &tokio::sync::SemaphorePermit<'_>,
) -> Result<source_exports::Reservation, AppError> {
    let project = compiled.frozen.project.binding.project_id;
    if let Some(old) = source_exports::recover_existing(state, operation, project)
        .await
        .map_err(export_error)?
    {
        let token = match &old {
            source_exports::Reservation::Pending(token)
            | source_exports::Reservation::Verified {
                reservation: token, ..
            } => token,
        };
        source::require_base(state, task, &observed, token.request()).await?;
        // Named-ref refresh can replace the checkpoint for an unchanged head.
        // Replaying a fixed source still requires its original pin.
        if matches!(
            observed.admission.selection,
            SourceSelection::Immutable { .. }
        ) && observed.retention_handle != token.request().source_retention_handle
        {
            return Err(AppError::SourceObservation(
                SourceFailure::RetainedObjectMismatch,
            ));
        }
        if matches!(&old, source_exports::Reservation::Pending(_)) {
            source_exports::check_replay_flight(state, token).await?;
        }
        return Ok(old);
    }
    // Original proposal remains Context. Final Source owner publication is a
    // separate receipt of the actual admission observation, not the Git bundle.
    let until = now(state)?
        .checked_add(7 * 86_400_000)
        .ok_or_else(|| refused("source reservation retention deadline overflow"))?;
    let body = ArtifactBody::new(
        ArtifactKind::Context,
        observed.artifact.clone(),
        &observed.bytes,
    );
    let proposal = retain_request(project, until, OwnerKind::SourceRetention, body)?;
    let binding = &compiled.frozen.project.binding;
    let identity = source::repository_identity(
        state,
        binding.repository_id,
        binding.repository_binding_generation,
    )
    .await?;
    source_exports::reserve_with_observation(
        state,
        source_exports::Request {
            schema_version: 1,
            operation_id: operation,
            project_id: project,
            project_revision: compiled.frozen.project.revision,
            repository_id: binding.repository_id,
            logical_identity: identity,
            binding_generation: binding.repository_binding_generation,
            base: aq_worker_protocol::ObjectId {
                algorithm: aq_worker_protocol::ObjectAlgorithm::Sha1,
                hex: observed.admission.resolved_object.hex.clone(),
            },
            source_retention_handle: observed.retention_handle,
            source_observation: observed.artifact,
        },
        proposal,
        slot,
    )
    .await
    .map_err(export_error)
}
async fn selection(
    state: &AppState,
    task: &aq_admission::TaskRevision,
    compiled: &compose::Compiled,
    replacement: Option<&replacement::Replacement>,
    source_capabilities: &[aq_session_protocol::Capability],
) -> Result<resolver::Decision, AppError> {
    let lineage = TaskLineage {
        project_id: compiled.frozen.project.binding.project_id,
        workspace_id: task.workspace_id,
        task_id: task.task_id,
    };
    let replacement = replacement
        .map(|r| {
            Ok::<_, AppError>(ReplacementBudget {
                attempts_started: r.attempts_started,
                exempt_attempts: r.exempt_attempts,
                elapsed_ms: r.elapsed_ms,
                evidence: replacement::evidence(r, lineage.clone(), now(state)?)
                    .ok_or(AppError::Internal)?,
            })
        })
        .transpose()?;
    resolver::resolve_for_scheduler(
        state,
        ResolveRequest {
            operation_id: Uuid::new_v4(),
            lineage,
            project: compiled.frozen.clone(),
            launches: compiled.prepared.iter().map(|p| p.launch.clone()).collect(),
            replacement,
            record_refused: false,
            route: compiled.route.clone(),
        },
        &compiled.snapshot,
        compiled.workspace_alternative,
        source_capabilities,
    )
    .await
}
/// The reason a node has no usable inventory while its latest inventory report is
/// still refused (an acceptance newer than the refusal, or one still live, clears it).
fn inventory_rejection_reason(state: &AppState, auth: &AuthenticatedNode) -> Option<&'static str> {
    let at = u64::try_from((state.clock)().timestamp_millis()).ok()?;
    state
        .store
        .inventory_diagnostics
        .unresolved_reason(auth.id(), at)
}

fn inventory_reason(
    state: &AppState,
    auth: &AuthenticatedNode,
    otherwise: &'static str,
) -> &'static str {
    inventory_rejection_reason(state, auth).unwrap_or(otherwise)
}

/// Graph's aggregate gates every offer, including replacements. Even a complete
/// local Context can omit cross-project prerequisites, and so can the aggregate
/// itself, so Graph's cross-project dependency list gates the offer too. A
/// failed read withholds the offer; a truncated Context also records its
/// existing refusal.
async fn readiness_withheld(
    state: &AppState,
    graph: &crate::agent_access::Runtime,
    diagnostics: &PollDiagnostics<'_>,
    project: Uuid,
    task: &aq_admission::TaskRevision,
    context: &aq_profiled_state::native_offer::TaskContext,
) -> bool {
    match on_heap(|| graph.scheduling_readiness_gated(task, project, state.clock.as_ref())).await {
        Ok(summary) if summary.ready => false,
        Ok(_) => {
            diagnostics.record(Some(task.task_id), "blocked");
            true
        }
        Err(_) if !context.truncated => {
            diagnostics.record(Some(task.task_id), "graph_readiness_unavailable");
            true
        }
        Err(_) => {
            diagnostics.context_truncated(task.task_id, true);
            aq_role_settings::refusals::record(
                &state.store.pool,
                aq_role_settings::refusals::RefusedTask {
                    task: task.task_id,
                    project,
                },
                &aq_role_settings::refusals::OfferRefusal::ContextTruncated,
                (state.clock)().timestamp_millis(),
            )
            .await;
            true
        }
    }
}

struct PollDiagnostics<'a> {
    capture: Option<&'a crate::scheduling_diagnostics::Capture>,
    clock: &'a crate::Clock,
    operation: Uuid,
    known: std::sync::atomic::AtomicBool,
    /// Held tasks answered from memory this poll: they record no decision of their own.
    unchanged: std::sync::Mutex<Vec<Uuid>>,
    /// Each task's latest reason this poll, kept with capture off too ([`skip_memo`]).
    reasons: std::sync::Mutex<std::collections::BTreeMap<Uuid, &'static str>>,
}

impl<'a> PollDiagnostics<'a> {
    fn new(state: &'a AppState, request: &Poll) -> Self {
        Self {
            capture: state.store.scheduling_diagnostics.as_ref(),
            clock: &state.clock,
            operation: request.operation_id,
            known: Default::default(),
            unchanged: Default::default(),
            reasons: Default::default(),
        }
    }

    /// `task` is held for the reason it was last assessed with ([`hold_memo`]): the poll
    /// is not empty, and the decision was recorded when the hold was assessed.
    fn unchanged(&self, task: Uuid) {
        self.known.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut unchanged) = self.unchanged.lock() {
            unchanged.push(task);
        }
    }

    fn record(&self, task: Option<Uuid>, reason: &'static str) {
        self.record_with_assembly(task, reason, None);
    }

    fn record_with_assembly(
        &self,
        task: Option<Uuid>,
        reason: &'static str,
        assembly: Option<Box<aq_machine_control::offer_assembly::Observation>>,
    ) {
        self.record_full(task, reason, None, assembly);
    }

    /// `composition_refused`, with the refusal's code as its cause.
    fn record_refused(&self, task: Uuid, refusal: &str) {
        self.record_full(
            Some(task),
            "composition_refused",
            Some(refusal_cause(refusal)),
            None,
        );
    }

    fn record_full(
        &self,
        task: Option<Uuid>,
        reason: &'static str,
        cause: Option<String>,
        assembly: Option<Box<aq_machine_control::offer_assembly::Observation>>,
    ) {
        if let (Some(task), Ok(mut reasons)) = (task, self.reasons.lock()) {
            reasons.insert(task, reason);
        }
        if let Some(capture) = self.capture {
            self.known.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(task) = task
                && self.unchanged.lock().is_ok_and(|u| u.contains(&task))
            {
                return;
            }
            capture.decision(
                self.operation,
                task,
                reason,
                cause,
                (self.clock)().timestamp_millis(),
                assembly,
            );
        }
    }

    fn context_truncated(&self, task: Uuid, truncated: bool) -> bool {
        if truncated {
            self.record(Some(task), "context_truncated");
        }
        truncated
    }

    /// Remembers the tasks this poll skipped after choosing them, each for this node and with
    /// its reason, so the node's next polls pass over them and reach the ready tasks behind.
    /// Only a scan that exhausted its skip budget needs this across polls.
    /// A sibling assembling a task or exporting its source may finish at any time.
    fn reached_skip_limit(
        &self,
        node: Uuid,
        skipped: &std::collections::BTreeSet<Uuid>,
        at: u64,
    ) -> bool {
        if !skips_spent(skipped) {
            return false;
        }
        let Ok(reasons) = self.reasons.lock() else {
            return true;
        };
        for &task in skipped {
            if let Some(&reason) = reasons.get(&task)
                && !matches!(
                    reason,
                    "task_assembly_contention"
                        | "source_export_in_flight"
                        | replacement::OWNER_QUESTION_PENDING
                )
            {
                skip_memo::remember(node, task, reason, at);
            }
        }
        true
    }

    // Dispositions with their own retry policy must bypass the node's skip memo.
    fn forget_skip_reason(&self, task: Uuid) {
        if let Ok(mut reasons) = self.reasons.lock() {
            reasons.remove(&task);
        }
    }

    fn harness_unavailable(&self, task: Uuid) {
        self.record(Some(task), "route_all_excluded");
        // Inventory owns the wake, so it must bypass the node's skip memo.
        self.forget_skip_reason(task);
    }

    fn empty(&self) {
        if !self.known.load(std::sync::atomic::Ordering::Relaxed) {
            self.record(None, "unknown");
        }
    }
}

async fn record_source_failure(
    state: &AppState,
    diagnostics: &PollDiagnostics<'_>,
    refused: RefusedTask,
    claim: &aq_machine_control::offer_assembly::TaskClaim,
    reason: SourceFailure,
) {
    record_source_failure_naming(state, diagnostics, refused, claim, reason, None).await;
}
/// [`record_source_failure`] of a retained or handoff source, naming the exact object it
/// selected ([`aq_role_settings::refusals::RetainedSource`], task b56041f3).
async fn record_source_failure_naming(
    state: &AppState,
    diagnostics: &PollDiagnostics<'_>,
    refused: RefusedTask,
    claim: &aq_machine_control::offer_assembly::TaskClaim,
    reason: SourceFailure,
    retained_source: Option<aq_role_settings::refusals::RetainedSource>,
) {
    let assembly = claim.observation();
    let refusal = assembly.git_refusal.as_ref();
    tracing::warn!(
        task_id = %refused.task, project = %refused.project, claim_id = %assembly.claim_id,
        poll_operation = %assembly.poll_operation_id, owner_node = %assembly.owner_node,
        owner_slot = assembly.owner_slot, stage = assembly.stage, stage_ms = assembly.stage_ms,
        git_operation = ?assembly.git_operation_id, waiting_for = assembly.waiting_for,
        git_error_code = refusal.and_then(|r| r.code.as_deref()),
        git_operation_state = refusal.and_then(|r| r.operation_state),
        git_retry_after_ms = refusal.and_then(|r| r.retry_after_ms),
        wait_ms = assembly.wait_ms,
        retained_commit = retained_source.as_ref().map(|r| r.commit.as_str()),
        retained_handle = ?retained_source.as_ref().map(|r| r.retention_handle),
        reason = reason.code(), "offer source observation refused"
    );
    if crate::role_settings::tables(state) {
        aq_role_settings::refusals::record(
            &state.store.pool,
            refused,
            &OfferRefusal::SourceObservation {
                reason,
                claim_id: Some(assembly.claim_id),
                stage: Some(assembly.stage.into()),
                git_operation_id: assembly.git_operation_id,
                git_refusal: refusal.map(|r| aq_role_settings::refusals::SourceGitRefusal {
                    code: r.code.clone(),
                    operation_state: r.operation_state.map(str::to_owned),
                    retry_after_ms: r.retry_after_ms,
                }),
                retained_source,
            },
            (state.clock)().timestamp_millis(),
        )
        .await;
    }
    diagnostics.record_with_assembly(Some(refused.task), reason.code(), Some(Box::new(assembly)));
}

/// Central custody of the export's tracked Git LFS objects, from local
/// custody under the source handle or the named ref's upstream observation.
async fn lfs_custody(
    state: &AppState,
    request: &source_exports::Request,
    upstream: Option<&str>,
) -> Result<(), AppError> {
    use crate::profiled_execution::git_grant::workspaces::extensions::registered;
    registered::prepare(
        state,
        registered::Custody {
            repo: aq_delivery::source_checks::Repository {
                id: request.repository_id,
                generation: request.binding_generation,
            },
            head: &request.base.hex,
            handle: request.source_retention_handle,
            operation: request.operation_id,
            upstream: upstream.map_or(registered::Upstream::Local, registered::Upstream::Ref),
        },
    )
    .await
}
fn export_error(error: AppError) -> AppError {
    match error {
        AppError::UpdatesUnavailable(_) => {
            AppError::SourceObservation(SourceFailure::ExportUnavailable)
        }
        // A sibling reserving this source is a scheduling wait. Preserve it
        // for the poll loop before classifying verification conflicts.
        AppError::Conflict(ref reason) if reason.starts_with(source_exports::IN_FLIGHT) => error,
        AppError::Conflict(_) => AppError::SourceObservation(SourceFailure::ExportMismatch),
        other => other,
    }
}
fn not_offered(reason: &str) -> bool {
    aq_role_settings::refusals::is_refusal(reason) || reason.starts_with(compose::INELIGIBLE)
}

/// The code a [`not_offered`] refusal names: the offer refusal's code, or the
/// binding's eligibility reasons. At most 96 characters, as stored.
fn refusal_cause(reason: &str) -> String {
    let cause = match reason.strip_prefix(compose::INELIGIBLE) {
        Some(reasons) => reasons,
        None => aq_role_settings::refusals::refusal_code(reason).unwrap_or(reason),
    };
    cause.chars().take(96).collect()
}
/// Review I5: a poll skips at most MAX_SKIPPED refused successors.
fn skips_spent(skipped: &std::collections::BTreeSet<Uuid>) -> bool {
    skipped.len() >= MAX_SKIPPED
}

// A node can skip a poll because its OpenCode candidates are unavailable.
// Only a failure within the task's route belongs in its stored refusal.
fn node_opencode_refusal(
    decision: &resolver::Decision,
) -> (bool, Option<&aq_selection::CandidateTrace>) {
    let installation = decision.inputs.balancing.as_ref().map(|s| &s.policy);
    let policy = decision
        .inputs
        .route
        .as_ref()
        .and_then(|route| route.balancing.as_ref())
        .or(installation);
    let installation = installation.filter(|_| policy.is_some_and(|p| p.qualification.is_some()));
    let mut failures = decision
        .outcome
        .traces
        .iter()
        .filter(|trace| {
            trace.reason_codes.iter().any(|code| {
                matches!(
                    code.as_str(),
                    "node_does_not_advertise_opencode_on_ollama"
                        | "node_does_not_advertise_opencode_on_openai"
                        | "node_does_not_advertise_ollama_model"
                        | "node_does_not_advertise_magnitude_model"
                )
            })
        })
        .peekable();
    let observed = failures.peek().is_some();
    // These codes describe OpenCode even before an installed harness is resolved.
    let relevant = failures.find(|trace| {
        policy
            .into_iter()
            .chain(installation)
            .all(|p| p.allows_composition("opencode", &trace.provider))
    });
    (observed, relevant)
}

/// Spec 0007 Q1 backstop: selection refused a successor. That is no offer this
/// poll; first-attempt capacity waits also skip, while other refusals are retained.
/// A refused replacement joins `skipped`: the poll goes on without it, its hold or skip
/// recorded (R6, #116 I1).
async fn refused_successor(
    state: &AppState,
    decision: &resolver::Decision,
    diagnostics: &PollDiagnostics<'_>,
    successor: Option<holds::Successor>,
    skipped: &mut std::collections::BTreeSet<Uuid>,
) -> bool {
    use aq_swarm_settings::admission;

    #[cfg(feature = "provider_records")]
    if decision.outcome.resolved.is_none() {
        let harnesses: Vec<_> = decision
            .outcome
            .traces
            .iter()
            .map(|t| t.harness.clone())
            .collect();
        if let Some(refusal) = state
            .config
            .provider_records
            .bundle_refusal(decision.project.node_id, &harnesses)
        {
            aq_role_settings::refusals::record(
                &state.store.pool,
                RefusedTask {
                    task: decision.inputs.project.lineage.task_id,
                    project: decision.inputs.project.lineage.project_id,
                },
                &refusal,
                (state.clock)().timestamp_millis(),
            )
            .await;
            skipped.insert(decision.inputs.project.lineage.task_id);
            return true;
        }
    }
    let codes = &decision.outcome.reason_codes;
    let waiting = admission::is_wait(codes);
    if !waiting
        && decision.outcome.resolved.is_none()
        && let ExecutionTarget::Worker { node_id, .. } = decision.inputs.node.target
        && let (true, refusal) = node_opencode_refusal(decision)
    {
        let task = decision.inputs.project.lineage.task_id;
        if let Some(trace) = refusal {
            aq_role_settings::refusals::record(
                &state.store.pool,
                RefusedTask {
                    task,
                    project: decision.inputs.project.lineage.project_id,
                },
                &OfferRefusal::NodeOpenCodeRouteUnavailable {
                    node_id,
                    provider: trace.provider.clone(),
                    model: trace.model.clone(),
                },
                (state.clock)().timestamp_millis(),
            )
            .await;
        }
        diagnostics.record(Some(task), "node_opencode_route_unavailable");
        skipped.insert(task);
        return true;
    }
    // Spec 0011 §4: a route this node cannot serve skips a first attempt for the poll; so does
    // a routed task no candidate resolves for (a refused poll took the node out of service).
    let unresolved = decision.inputs.route.is_some() && decision.outcome.resolved.is_none();
    let route_refusal = unservable_route(decision);
    let unservable = successor.is_none() && (route_refusal.is_some() || unresolved);
    if unservable {
        tracing::warn!(task_id = %decision.inputs.project.lineage.task_id, reasons = ?decision.outcome.reason_codes, "no candidate serves this routed task on the polling node; skipped");
    }
    let harness_unavailable = codes
        .iter()
        .any(|code| code == admission::HARNESS_UNAVAILABLE);
    if harness_unavailable || waiting || unservable {
        let task = decision.inputs.project.lineage.task_id;
        if harness_unavailable {
            diagnostics.harness_unavailable(task);
        } else {
            let reason = match route_refusal {
                _ if waiting => "admission_wait",
                Some(aq_selection::RouteRefusal::ProviderPinned) => "route_provider_pinned",
                Some(aq_selection::RouteRefusal::AllExcluded) => "route_all_excluded",
                None => "route_unserved",
            };
            diagnostics.record(Some(task), reason);
        }
        skipped.insert(task);
        return true;
    }
    // A sibling can finish publishing and release its task claim between
    // our fresh assessment and claim_task. Selection re-reads the attempt
    // count. Skip this stale first attempt and let the next poll assess
    // the predecessor. Never infer replacement authority from a count.
    if successor.is_none()
        && decision.outcome.resolved.is_none()
        && decision.inputs.budget.attempts_started > 0
    {
        let task = decision.inputs.project.lineage.task_id;
        diagnostics.record(Some(task), "task_assembly_contention");
        skipped.insert(task);
        return true;
    }
    let (None, Some(s)) = (&decision.outcome.resolved, successor) else {
        return false;
    };
    diagnostics.record(Some(s.task), "successor_selection_refused");
    let (pool, reasons) = (&state.store.pool, &decision.outcome.reason_codes);
    holds::selection_refused(pool, s, reasons, (state.clock)()).await;
    // The durable handoff counter needs a fresh observation on each poll.
    diagnostics.forget_skip_reason(s.task);
    skipped.insert(s.task)
}
/// The route reason selection refused a routed task for: no candidate can serve its route
/// on this node now (spec 0011 §4).
pub(crate) fn unservable_route(
    decision: &resolver::Decision,
) -> Option<aq_selection::RouteRefusal> {
    decision.inputs.route.as_ref()?;
    aq_selection::route_refusal(&decision.outcome)
}
/// The commit frozen into the export operation key. An immutable policy keeps
/// its historical key; a named ref adds the commit it resolved to at offer
/// time, so a moved ref is a different export and never a followed one.
fn frozen_commit<'a>(
    policy: &SourceSelection,
    observed: &'a source::Observation,
) -> Option<&'a str> {
    match (policy, &observed.admission.selection) {
        (SourceSelection::Immutable { .. }, SourceSelection::Immutable { .. }) => {
            #[cfg(feature = "research_loops")]
            if aq_research::base::Origin::from_observation(&observed.bytes).is_some() {
                return Some(observed.admission.resolved_object.hex.as_str());
            }
            None
        }
        _ => Some(observed.admission.resolved_object.hex.as_str()),
    }
}
async fn first_eligible_task<F, Fut>(
    ready: &crate::agent_access::scheduling::ReadyPage,
    skipped: &std::collections::BTreeSet<Uuid>,
    diagnostics: Option<&PollDiagnostics<'_>>,
    mut assess: F,
) -> Result<Option<(aq_admission::TaskRevision, Assessment)>, AppError>
where
    F: FnMut(Uuid) -> Fut,
    Fut: std::future::Future<Output = Result<Assessment, AppError>>,
{
    // Priority is AQ policy carried in Graph metadata. Order only this bounded
    // page; stable sorting retains Graph order for ties and neutral priorities.
    // Missing or non-integer values use zero, so arbitrary Graph metadata cannot
    // prevent otherwise eligible tasks from being considered.
    let mut candidates = ready.items.iter().collect::<Vec<_>>();
    candidates.sort_by_key(|candidate| {
        std::cmp::Reverse(
            candidate.node["metadata"]["aq:priority"]
                .as_i64()
                .unwrap_or(0),
        )
    });
    for candidate in candidates
        .into_iter()
        .filter(|c| !skipped.contains(&c.revision.task_id))
    {
        // Graph readiness is independent of AQ's retained task claims. A held
        // task, an exhausted retry/time/sandbox budget or an uncertain prior
        // must not starve later tasks on this same bounded page.
        match assess(candidate.revision.task_id).await? {
            Assessment::Blocked(reason) => {
                if let Some(diagnostics) = diagnostics {
                    diagnostics.record(Some(candidate.revision.task_id), reason);
                }
                tracing::debug!(task_id = %candidate.revision.task_id, reason, "ready task not offered");
            }
            admitted => return Ok(Some((candidate.revision.clone(), admitted))),
        }
    }
    Ok(None)
}
/// Authenticated daemon-owned scheduling entry. The public request carries only
/// this worker's inventory revision/capacity, never task/composition/source facts.
pub async fn poll(
    state: &AppState,
    auth: &AuthenticatedNode,
    request: &Poll,
) -> Result<NativePollPage, AppError> {
    poll_slot(state, auth, request, 1, PollSupport::default())
        .await
        .map(PollDelivery::into_native)
}

#[derive(Default)]
pub(super) struct PollSupport {
    pub git_author: bool,
    pub workspace: bool,
    pub history: bool,
}

pub(super) async fn poll_slot(
    state: &AppState,
    auth: &AuthenticatedNode,
    request: &Poll,
    slot: u32,
    support: PollSupport,
) -> Result<PollDelivery, AppError> {
    TransportDocument::Poll(request.clone())
        .validate()
        .map_err(|_| AppError::BadRequest("invalid native poll".into()))?;
    let cancellations = super::super::cancellation::pending(state, auth, &request.identity).await?;
    let page = PollDelivery {
        schema_version: 1,
        operation_id: request.operation_id,
        identity: request.identity.clone(),
        server_time_ms: now(state)?,
        offers: vec![],
        cancellations,
        next_after: None,
    };
    let diagnostics = PollDiagnostics::new(state, request);
    // Hosted workspace evidence: an admitted node may have no idle slot.
    if auth.id() == request.identity.node_id {
        aq_machine_control::worker_runtime::polled(
            auth.id(),
            aq_machine_control::worker_runtime::SlotPoll {
                boot: request.identity.boot_id,
                slot,
                available: request.available.slots,
                observed_at_ms: page.server_time_ms as i64,
            },
        );
    }
    // A zero-slot or contended poll never reaches `offers`, which checks the
    // runtime and records it in full. Renewing the boot's last full poll keeps
    // a node whose slots are busy or held, or that is answered again after
    // 503 `database_busy`, from being reported `poll_stale` (task 5753153e).
    let (workspace, answered_at) = (support.workspace, page.server_time_ms as i64);
    let renew = || {
        if auth.id() == request.identity.node_id {
            aq_machine_control::worker_runtime::renew(
                auth.id(),
                request.identity.boot_id,
                workspace,
                answered_at,
            );
        }
    };
    // Zero-capacity polls deliver cancellation without depending on inventory.
    if request.available.slots == 0 {
        renew();
        // A node whose inventory the server last refused advertises nothing to offer
        // against; that is the reason, not the zero it then reports.
        let reason = inventory_rejection_reason(state, auth).unwrap_or("zero_available_slots");
        diagnostics.record(None, reason);
        page.validate_for(request)
            .map_err(|error| super::refused_validation("cancellation page validation", error))?;
        return Ok(page);
    }
    // Retain one assembler per node/slot across polls.
    let Some(permit) = aq_machine_control::offer_assembly::enter(auth.id(), slot) else {
        renew();
        diagnostics.record(None, "offer_assembly_contention");
        return Ok(page);
    };
    let mut assembly = tokio::spawn({
        let state = state.clone();
        let auth = auth.clone();
        let request = request.clone();
        let page = page.clone();
        async move {
            let _permit = permit;
            let result = Box::pin(offers(&state, &auth, &request, page, slot, support)).await;
            if let Err(error) = &result {
                tracing::warn!(node_id = %auth.id(), ?error, "background offer assembly refused");
            }
            result
        }
    });
    match tokio::time::timeout(std::time::Duration::from_millis(750), &mut assembly).await {
        // Contention with a sibling slot is no offer this poll, not a failed poll.
        Ok(Ok(Err(AppError::Busy))) => {
            diagnostics.record(None, "offer_assembly_contention");
            Ok(page)
        }
        Err(_) => {
            diagnostics.record(None, "offer_assembly_pending");
            Ok(page)
        }
        Ok(Ok(result)) if page.cancellations.is_empty() => result,
        Ok(Ok(Ok(scheduled))) => Ok(scheduled),
        _ => Ok(page),
    }
}

async fn offers(
    state: &AppState,
    auth: &AuthenticatedNode,
    request: &Poll,
    mut page: PollDelivery,
    slot: u32,
    support: PollSupport,
) -> Result<PollDelivery, AppError> {
    let PollSupport {
        git_author: supports_git_author,
        workspace: supports_workspace,
        history: supports_history,
    } = support;
    let diagnostics = PollDiagnostics::new(state, request);
    let (runtime, mut snapshot, modes) =
        on_heap(|| runtime(state, auth, request, &diagnostics)).await?;
    // Hosted workspace evidence for task.admission.inspect between polls.
    aq_machine_control::worker_runtime::observe(
        auth.id(),
        aq_machine_control::worker_runtime::Observed {
            boot: request.identity.boot_id,
            docker_local: runtime.backend_kind == Some(aq_selection::BackendKind::DockerLocal),
            container: modes.contains(&aq_selection::ConfinementMode::Container.capability()),
            workspace_bind_paths: supports_workspace,
            observed_at_ms: (state.clock)().timestamp_millis(),
        },
    );
    if request.available.slots == 0 {
        return Ok(page);
    }
    // Preparing/granted rows are not offers; their control owners fence recovery.
    if let Some(native) =
        on_heap(|| super::redelivery::existing(state, auth, request, slot)).await?
    {
        if native.git_author.is_some() && !supports_git_author {
            diagnostics.record(
                Some(native.native.offered.offer.manifest.bindings.task_id),
                "git_author_unsupported",
            );
            return Ok(page);
        }
        let offer = &native.native.offered.offer;
        let binding = &offer.manifest.bindings;
        let mut connection = state.store.pool.acquire().await.map_err(db)?;
        if let Some(reason) = crate::task_workspace_resume::still_current(
            &mut connection,
            binding.project_id,
            binding.task_id,
            offer.binding.attempt_id,
            supports_workspace,
            supports_history,
        )
        .await?
        {
            diagnostics.record(Some(binding.task_id), reason);
            return Ok(page);
        }
        let mut tx = state.store.pool.begin().await.map_err(db)?;
        if super::super::git_grant::workspaces::extensions::fence_locked(
            state,
            &mut tx,
            offer.binding.attempt_id,
            auth.id(),
        )
        .await
        .is_err()
        {
            diagnostics.record(
                Some(binding.task_id),
                "workspace_source_feature_unsupported",
            );
            return Ok(page);
        }
        tx.commit().await.map_err(db)?;
        page.server_time_ms = native.native.offered.clock.server_time_ms;
        page.offers.push(native);
        page.validate_for(request)
            .map_err(|error| super::refused_validation("redelivery page validation", error))?;
        return Ok(page);
    }
    let mut gate = state
        .store
        .pool
        .acquire()
        .await
        .map_err(|_| refused("offer gate connection"))?;
    let hold = aq_machine_control::recent::offer_hold(&mut gate, auth.id());
    if let Some(reason) = hold.await.map_err(|_| refused("node offer hold lookup"))? {
        diagnostics.record(None, "node_offer_hold");
        tracing::info!(node_id = %auth.id(), "{reason}; no new offers");
        return Ok(page);
    }
    drop(gate);
    let mut occupancy = state.store.pool.begin().await.map_err(db)?;
    crate::worker_api::lock_current_node(&mut occupancy, auth).await?;
    let free = aq_machine_control::recent::poll_free(&mut occupancy, auth.id(), slot);
    let free = free.await.map_err(crate::machine_api::mapped)?;
    occupancy.commit().await.map_err(db)?;
    if !free {
        diagnostics.record(None, "slot_occupied");
        return Ok(page);
    }
    // R33: during a worker rollout one node still on the previous build keeps
    // its last idle slots for repair tasks. The reserve ends with the rollout.
    let repair_reserve = crate::recovery_repairs::supported(state)
        && crate::server_control::repair_reserve(state, auth.id()).await?;
    if repair_reserve && !crate::recovery_repairs::open_repair(&state.store.pool, None).await? {
        diagnostics.record(None, "worker_rollout_repair_reserve");
        return Ok(page);
    }
    // Node/server holds end the poll; a project hold skips that project.
    let mut conn = state
        .store
        .pool
        .acquire()
        .await
        .map_err(|_| refused("staging limits connection"))?;
    use super::super::config::effective;
    let projects = effective::projects(state, &mut *conn).await.map_err(db)?;
    let enabled_projects: Vec<_> = projects
        .iter()
        .filter(|p| p.enabled)
        .map(|p| p.project_id)
        .collect();
    let staging = if state.source_retention.is_some() {
        let limits = crate::source_retention::limits(&mut conn).await;
        let limits = limits.map_err(|_| refused("source retention limits lookup"))?;
        Some((limits.max_staging_bytes, limits.max_bundle_bytes))
    } else {
        None
    };
    let observed_at = now(state)?;
    let gate = aq_history_caps::poll_gate(
        &mut conn,
        auth.id(),
        &enabled_projects,
        aq_history_caps::Snapshot::new(observed_at, staging),
    )
    .await
    .map_err(|_| refused("history admission gate"))?;
    if gate.admission_held {
        crate::stall::followthrough::wake_for_admission(state, &mut conn, observed_at).await;
    }
    drop(conn);
    if let Some(h) = &gate.stop {
        diagnostics.record(None, "history_capacity_hold");
        tracing::info!(node_id = %auth.id(), "{}; no new offers", h.log_line());
        return Ok(page);
    }
    let mut candidates = projects
        .iter()
        .filter(|p| p.enabled && !gate.is_held(p.project_id))
        .map(|p| fairness::Candidate {
            project_id: p.project_id,
            priority: p.priority,
        })
        .collect::<Vec<_>>();
    // A project disabled with `project.disable` is skipped up front, before
    // any Graph read or per-task assessment, and reported once, not per pass.
    let ids: Vec<Uuid> = candidates.iter().map(|c| c.project_id).collect();
    let off = on_heap(|| fairness::disabled(&state.store.pool, &ids))
        .await
        .map_err(db)?;
    fairness::report_disabled(&ids, &off);
    candidates.retain(|c| !off.contains(&c.project_id));
    // A paused project admits no new attempt: skipped like a disabled one.
    let paused = crate::project_bindings::pause::paused_among(state, &ids).await?;
    candidates.retain(|c| !paused.contains(&c.project_id));
    let graph = state
        .agent_access
        .as_ref()
        .ok_or_else(|| refused("Graph access unavailable"))?;
    // A project skipped whole names its ready tasks with the reason, so no
    // ready task is skipped silently (2026-12-07: a held project's routed
    // task was never offered and no record named it).
    let considered: Vec<Uuid> = enabled_projects;
    let whole: Vec<(Uuid, &'static str)> = (considered.iter())
        .filter_map(|&project| match () {
            _ if gate.is_held(project) => Some((project, "project_history_capacity_hold")),
            _ if paused.contains(&project) => Some((project, "project_paused")),
            _ => None,
        })
        .collect();
    project_skips::report(&considered, &whole);
    if diagnostics.capture.is_some() {
        for &(project, reason) in &whole {
            diagnostics.record(None, reason);
            // A diagnostic read failure must not block other projects.
            let Ok(record) = on_heap(|| crate::project_bindings::current(state, project)).await
            else {
                continue;
            };
            let ready = on_heap(|| graph.scheduling_ready_for_project(&record, 8, None, state));
            if let Ok(ready) = ready.await {
                for task in ready.items {
                    diagnostics.record(Some(task.revision.task_id), reason);
                }
            }
        }
    }
    let polled_at = now(state)?;
    let recorded = on_heap(|| fairness::recorded(&state.store.pool))
        .await
        .map_err(db)?;
    let served = if recorded {
        on_heap(|| fairness::served(&state.store.pool))
            .await
            .map_err(db)?
    } else {
        Default::default()
    };
    // Fair share (§8.2): priority plus aging. A project is charged a turn
    // before its Graph read, so one with no work or a failing owner read
    // cannot hold the head of the order and starve the others.
    // Review I5: a successor refused at a backstop is skipped and selection
    // goes on with the next eligible task, at most MAX_SKIPPED times a poll.
    let mut skipped = std::collections::BTreeSet::new();
    let mut retry_pages = std::collections::BTreeMap::new();
    loop {
        if diagnostics.reached_skip_limit(auth.id(), &skipped, polled_at) {
            diagnostics.record(None, "poll_skip_limit");
            return Ok(page);
        }
        let mut chosen = None;
        'projects: for candidate in fairness::order(&candidates, &served, polled_at)
            .into_iter()
            .take(MAX_PROJECTS_PER_POLL)
        {
            let policy = projects
                .iter()
                .find(|p| p.project_id == candidate.project_id)
                .ok_or_else(|| refused("project policy missing"))?;
            if recorded {
                on_heap(|| fairness::record(&state.store.pool, policy.project_id, polled_at))
                    .await
                    .map_err(db)?;
            }
            let record =
                on_heap(|| crate::project_bindings::current(state, policy.project_id)).await?;
            if !(record.binding).eligible_node(&state.config.projects, auth.id()) {
                // Keep the rejected project's observed ready task IDs so the
                // global digest can explain which work this node cannot run.
                // A diagnostic read failure must not block other projects.
                if diagnostics.capture.is_some()
                    && let Ok(ready) =
                        on_heap(|| graph.scheduling_ready_for_project(&record, 8, None, state))
                            .await
                {
                    for task in ready.items {
                        diagnostics.record(Some(task.revision.task_id), "project_node_ineligible");
                    }
                }
                continue;
            }
            // Worker repository seeding: not while this node is still seeding
            // the repository; briefly yield it to a ready peer.
            let seeding =
                on_heap(|| crate::repository_seeds::poll_gate(state, auth.id(), &record.binding));
            if let Some(reason) = seeding.await? {
                diagnostics.record(None, reason);
                continue;
            }
            // The shared cursor serves the next worker poll. If this poll
            // rejected a candidate during assembly, exhaust the other eligible
            // tasks on its page before moving on.
            let mut cursor = retry_pages
                .remove(&policy.project_id)
                .unwrap_or_else(|| rotation::get(policy.project_id));
            for _ in 0..2 {
                let read = on_heap(|| {
                    graph.scheduling_ready_for_project(&record, 8, cursor.as_deref(), state)
                })
                .await;
                let mut ready = match read {
                    Ok(ready) => ready,
                    // A cursor the graph no longer takes: start over next poll.
                    Err(error) if cursor.is_some() => {
                        diagnostics.record(None, "ready_page_unreadable");
                        tracing::info!(project_id = %policy.project_id, ?error,
                            "further ready page unreadable; rotation restarts next poll");
                        rotation::advance(policy.project_id, cursor.as_deref(), None);
                        break;
                    }
                    Err(_) => return Err(refused("Graph ready page read")),
                };
                let next = ready.next_cursor.clone();
                rotation::advance(policy.project_id, cursor.as_deref(), next.clone());
                // Spec 0011 §4, before any context read: a task's route, or its wait for one.
                let placements =
                    on_heap(|| crate::routing::placements(state, &record, &ready.items));
                let placements = placements.await?;
                // A parked route stays out of admission until a matching
                // inventory commits or the task's harness requirement changes.
                let routed: Vec<_> = placements
                    .iter()
                    .filter_map(|(&task, placement)| {
                        matches!(placement, Placement::Routed(_)).then_some(task)
                    })
                    .collect();
                if !routed.is_empty() {
                    use aq_swarm_settings::admission;
                    let parked = admission::parked_harnesses(&state.store.pool, &routed)
                        .await
                        .map_err(db)?;
                    ready.items.retain(|item| {
                        let task = &item.revision.task_id;
                        let (Some(parked), Some(Placement::Routed(route))) =
                            (parked.get(task), placements.get(task))
                        else {
                            return true;
                        };
                        let excluded = route.limits().balancing.is_some_and(|policy| {
                            policy.valid()
                                && admission::same_harness_requirement(
                                    parked,
                                    &policy.required_harnesses,
                                )
                        });
                        if excluded {
                            diagnostics.record(Some(*task), admission::HARNESS_UNAVAILABLE);
                        }
                        !excluded
                    });
                }
                for candidate in &mut ready.items {
                    if !aq_machine_control::launch::eligible(
                        &state.store.pool,
                        candidate.revision.task_id,
                        auth.id(),
                        &candidate.node["metadata"],
                    )
                    .await
                    .map_err(db)?
                    {
                        diagnostics.record(Some(candidate.revision.task_id), "launch_gate_blocked");
                        skipped.insert(candidate.revision.task_id);
                    }
                }
                // Spec 0014 §5.5, §5.2: a task whose effective role is disabled
                // or missing, or whose level has no document, gets no offer.
                let nodes = ready.items.iter().map(|c| {
                    let class = match placements.get(&c.revision.task_id) {
                        Some(Placement::Routed(route)) => Some(route.c.to_string()),
                        _ => None,
                    };
                    (c.revision.task_id, &c.node, class)
                });
                let role_held = crate::role_settings::held(state, &record.binding, nodes).await?;
                let (revision, project, workspace) = (
                    record.revision,
                    policy.project_id,
                    record.binding.graph_workspace_id,
                );
                let ready_ids: Vec<_> = ready
                    .items
                    .iter()
                    .map(|item| item.revision.task_id)
                    .collect();
                let workspace_tasks = crate::task_workspace_resume::tasks_with_requirements(
                    &state.store.pool,
                    project,
                    &ready_ids,
                )
                .await?;
                let workspace_tasks = &workspace_tasks;
                let versions: std::collections::BTreeMap<Uuid, u64> = ready
                    .items
                    .iter()
                    .map(|item| (item.revision.task_id, item.revision.version))
                    .collect();
                let versions = &versions;
                let (placed, items, role_held) = (&placements, &ready.items, &role_held);
                let (polled, node) = (&diagnostics, auth.id());
                if let Some((task, assessment)) = on_heap(|| {
                    first_eligible_task(&ready, &skipped, Some(&diagnostics), |task| async move {
                        // Skipped by this node's recent poll: the tasks behind it come first.
                        if let Some(reason) = skip_memo::recall(node, task, polled_at) {
                            return Ok(Assessment::Blocked(reason));
                        }
                        if let Some(code) = role_held.get(&task) {
                            return Ok(Assessment::Blocked(code));
                        }
                        let placement = placed.get(&task);
                        if placement == Some(&Placement::Wait) {
                            return Ok(Assessment::Blocked("route_missing"));
                        }
                        let (pool, at) = (&state.store.pool, (state.clock)());
                        // A worker's wire support is local to this poll.
                        // Keep scanning without persisting a hold on the task.
                        if !supports_git_author
                            && super::task_git_author(state, pool, project, workspace, task)
                                .await?
                                .is_some()
                        {
                            return Ok(Assessment::Blocked("git_author_unsupported"));
                        }
                        if workspace_tasks.contains(&task)
                            && let Some(reason) =
                                crate::task_workspace_resume::scope_at_poll(state, project, task)
                                    .await?
                                    .blocker(supports_workspace)
                            && (reason != crate::task_workspace_resume::UNSUPPORTED
                                || !state
                                    .config
                                    .projects
                                    .hosted_git_postgres_projects
                                    .contains(&project))
                        {
                            return Ok(Assessment::Blocked(reason));
                        }
                        // Every hold names what ends it: end one whose event has happened.
                        let version = versions.get(&task).copied();
                        if let Some(version) = version {
                            let under = replacement::under_retry_limit(pool, task).await?;
                            holds::recheck(pool, task, version, under, at).await;
                        }
                        if holds::paused(pool, task).await {
                            return Ok(Assessment::Blocked(holds::PAUSED));
                        }
                        // A hold whose evidence is unchanged is not assessed again (R6; the
                        // fingerprint is read on every poll, so new evidence is seen at once).
                        let print = hold_memo::fingerprint(pool, task, project).await;
                        if let Some(print) = &print
                            && let Some(reason) =
                                hold_memo::recall(task, revision, print, polled_at)
                        {
                            polled.unchanged(task);
                            return Ok(Assessment::Blocked(reason));
                        }
                        let seen = holds::history(pool, task).await;
                        let a =
                            replacement::assess_task_for_revision(state, task, polled_at, revision);
                        let mut a = a.await?;
                        if !matches!(a, Assessment::Blocked(_)) {
                            let mut conn = pool.acquire().await.map_err(db)?;
                            let predecessor = a.replacement().map(|r| r.predecessor);
                            if let Some(code) =
                                replacement::result_hold(&mut conn, task, predecessor).await?
                            {
                                a = Assessment::Blocked(code);
                            }
                        }
                        match (&a, print) {
                            (Assessment::Blocked(reason), Some(print)) => {
                                hold_memo::remember(task, revision, print, reason, polled_at)
                            }
                            _ => hold_memo::forget(task),
                        }
                        if let Some(replacement) = a.replacement() {
                            let mut connection = pool.acquire().await.map_err(db)?;
                            if replacement::pending_publication_owner(
                                &mut connection,
                                replacement.predecessor,
                            )
                            .await?
                            .is_some()
                            {
                                return Ok(Assessment::Blocked("owner_retry_pending"));
                            }
                        }
                        if let Assessment::Blocked(reason) = a {
                            use crate::agent_access::human::task_execution::recovery_notice;
                            holds::selection_hold(
                                pool,
                                seen,
                                holds::SelectionRefusal {
                                    project,
                                    task,
                                    reason,
                                },
                                at,
                            )
                            .await;
                            if recovery_notice::available(state)
                                && let Err(error) = recovery_notice::track(
                                    pool,
                                    (project, revision),
                                    &[task],
                                    reason,
                                    at.timestamp_millis(),
                                )
                                .await
                            {
                                tracing::warn!(%task, ?error, "attempt recovery tracking deferred");
                            }
                        } else if placement == Some(&Placement::Reroute) {
                            let attempt = a.replacement().map(|r| (r.predecessor, seen));
                            let r = crate::routing::reroute(state, project, items, task, attempt);
                            r.await;
                            return Ok(Assessment::Blocked("route_unreadable"));
                        }
                        Ok(a)
                    })
                })
                .await?
                {
                    let route = match placements.get(&task.task_id) {
                        Some(Placement::Routed(route)) => Some(route.clone()),
                        _ => None,
                    };
                    retry_pages.insert(policy.project_id, cursor);
                    chosen = Some((policy, record, ready, task, assessment, route));
                    break 'projects;
                }
                cursor = next;
                if cursor.is_none() {
                    break;
                }
            }
        }
        let Some((policy, record, ready, task, assessment, route)) = chosen else {
            diagnostics.empty();
            return Ok(page);
        };
        // An unavailable retention read must recover on the exact handle before
        // assembly may reserve another export. Readiness housekeeping probes it
        // without charging quota, including after the orphan reaper runs.
        if crate::role_settings::tables(state) {
            let held: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM task_offer_refusals WHERE task_id=$1 AND project_id=$2 AND refusal->>'code'='source_observation' AND refusal->>'reason'='retention_inspection_unavailable')",
            ).bind(task.task_id).bind(policy.project_id)
                .fetch_one(&state.store.pool).await.map_err(db)?;
            if held {
                diagnostics.record(
                    Some(task.task_id),
                    SourceFailure::RetentionInspectionUnavailable.code(),
                );
                skipped.insert(task.task_id);
                continue;
            }
        }
        if repair_reserve
            && !crate::recovery_repairs::open_repair(&state.store.pool, Some(task.task_id)).await?
        {
            diagnostics.record(Some(task.task_id), "worker_rollout_repair_reserve");
            skipped.insert(task.task_id);
            continue;
        }
        // A sibling slot is assembling this task: this slot takes the next one.
        let refused_task = RefusedTask {
            task: task.task_id,
            project: policy.project_id,
        };
        #[cfg(feature = "test-support")]
        if let Some(pause) = &state.store.pause_before_claim {
            pause.once().await;
        }
        let claim = match aq_machine_control::offer_assembly::claim_task(
            policy.project_id,
            task.task_id,
            auth.id(),
            slot,
            request.operation_id,
        ) {
            Ok(claim) => claim,
            Err(contention) => {
                if let Some(assembly) = contention.observation {
                    if assembly.claim_ms >= 15_000 {
                        tracing::info!(
                            task_id = %task.task_id, claim_id = %assembly.claim_id,
                            owner_node = %assembly.owner_node, owner_slot = assembly.owner_slot,
                            stage = assembly.stage, stage_age_ms = assembly.stage_ms,
                            claim_age_ms = assembly.claim_ms, waiting_for = assembly.waiting_for,
                            git_operation = ?assembly.git_operation_id, wait_ms = assembly.wait_ms,
                            "sibling poll observed a slow task offer assembly"
                        );
                    }
                    diagnostics.record_with_assembly(
                        Some(task.task_id),
                        "task_assembly_contention",
                        Some(assembly),
                    );
                } else {
                    diagnostics.unchanged(task.task_id);
                }
                skipped.insert(task.task_id);
                continue;
            }
        };
        let route = route.as_ref();
        #[cfg(feature = "provider_records")]
        if let Some(route) = route
            && let Some(refusal) = state
                .config
                .provider_records
                .bundle_refusal(auth.id(), &route.h)
        {
            aq_role_settings::refusals::record(
                &state.store.pool,
                RefusedTask {
                    task: task.task_id,
                    project: policy.project_id,
                },
                &refusal,
                now(state)? as i64,
            )
            .await;
            diagnostics.record(Some(task.task_id), "node_harness_bundle_unavailable");
            skipped.insert(task.task_id);
            continue;
        }
        if let Some(route) = route
            && let Some(policy) = route.limits().balancing
            && policy.valid()
            && !policy.required_harnesses.is_empty()
            && !snapshot
                .harnesses
                .iter()
                .any(|h| policy.required_harnesses.contains(&h.harness))
            && aq_swarm_settings::admission::park_unadvertised_route(
                &state.store.pool,
                task.task_id,
                &route.c.to_string(),
                &policy.required_harnesses,
                now(state)? as i64,
            )
            .await
            .map_err(db)?
        {
            diagnostics.harness_unavailable(task.task_id);
            skipped.insert(task.task_id);
            continue;
        }
        let enrolled =
            super::super::delivery_enrolled(state, policy.project_id, task.task_id).await?;
        let replacement = assessment.replacement().cloned();
        // R6: a successor's hold is recorded against the attempt count read before its refusal.
        let successor = match &replacement {
            Some(r) => Some(holds::Successor {
                project: policy.project_id,
                task: task.task_id,
                predecessor: r.predecessor,
                seen: holds::history(&state.store.pool, task.task_id).await,
            }),
            None => None,
        };
        // A read share of a project whose task this one waited on moves to that
        // project's current head once the dependency is satisfied (f8adbcb2).
        let advanced = crate::project_bindings::workspace::dependency::advance(
            state,
            graph,
            policy.project_id,
            &task,
        );
        if let Err(error) = Box::pin(advanced).await {
            tracing::warn!(task = %task.task_id, ?error, "workspace dependency advance deferred");
        }
        let mut workspace =
            crate::task_workspace_resume::scope_at_poll(state, policy.project_id, task.task_id)
                .await?;
        let item = ready
            .items
            .iter()
            .find(|r| r.revision == task)
            .ok_or_else(|| refused("ready task metadata missing"))?;
        let node = &item.node;
        let metadata = node["metadata"].clone();
        let requested_branches = super::super::git_grant::history::requests_branches(node);
        // P9: a repair task starts on another task's branch; a node whose worker does not
        // register leased_branch_v1 skips it, so another worker can pick it up.
        let pair = (auth.id(), request.identity.boot_id);
        use crate::playbooks::host_adapters::delivery_repairs::node_lacks_leased_branch;
        if node_lacks_leased_branch(state, task.task_id, pair).await? {
            let refusal = OfferRefusal::NodeLacksCapability {
                node_id: auth.id(),
                capability:
                    crate::profiled_execution::git_grant::workspaces::extensions::LEASED_BRANCH
                        .into(),
            };
            let at = now(state)? as i64;
            aq_role_settings::refusals::record(&state.store.pool, refused_task, &refusal, at).await;
            diagnostics.record(Some(task.task_id), refusal.code());
            skipped.insert(task.task_id);
            continue;
        }
        // A legacy poll is a local skip, so another worker can pick up the task.
        if !supports_history && requested_branches {
            diagnostics.record(Some(task.task_id), "git_history_unsupported");
            skipped.insert(task.task_id);
            continue;
        }
        let git_enabled = enrolled
            && state.source_retention.is_some()
            && state
                .config
                .delivery
                .as_ref()
                .is_some_and(|d| d.git_http_socket.is_some());
        let history_available = git_enabled
            && supports_workspace
            && runtime.backend_kind == Some(aq_selection::BackendKind::DockerLocal)
            && modes.contains(&aq_selection::ConfinementMode::Container.capability());
        workspace.apply_project_defaults(
            &state.config.projects,
            policy.project_id,
            &metadata,
            history_available && supports_history,
        );
        let route_requires_git = route
            .and_then(|r| r.balancing.as_ref())
            .and_then(|p| p.qualification.as_ref())
            .is_some_and(|q| q.capabilities.iter().any(|c| c == "git_history"));
        workspace.history.optional_history = workspace.read_only_git
            && !workspace.hosted_postgres
            && !requested_branches
            && !route_requires_git;
        #[cfg(feature = "project_environments")]
        if workspace.hosted_postgres {
            let environment = crate::task_workspace_resume::hosted_environment(
                &record.binding.allowed_environments,
                &metadata,
            );
            if record
                .binding
                .allowed_environments
                .iter()
                .any(|e| e == environment)
                && crate::task_workspace_resume::hosted_definition_conflict(state, environment)
                    .await?
            {
                let refusal = OfferRefusal::HostedEnvironmentIdentityConflict {
                    environment: environment.into(),
                };
                crate::role_settings::offer_refused(
                    state,
                    task.task_id,
                    policy.project_id,
                    &refusal,
                )
                .await;
                diagnostics.record(Some(task.task_id), refusal.code());
                skipped.insert(task.task_id);
                continue;
            }
        }
        let hosted_workspace_enabled = cfg!(feature = "project_environments") && git_enabled;
        // Each cause has its own decision, in the order and with the evidence
        // names of `task.admission.inspect`.
        let hosted_shortfall = if !workspace.hosted_postgres {
            None
        } else if !hosted_workspace_enabled {
            Some(compose::HostedShortfall::Task(
                "hosted_workspace_git_home_unavailable",
            ))
        } else if runtime.backend_kind != Some(aq_selection::BackendKind::DockerLocal) {
            Some(compose::HostedShortfall::Node(
                "hosted_workspace_backend_not_docker_local",
            ))
        } else if !modes.contains(&aq_selection::ConfinementMode::Container.capability()) {
            Some(compose::HostedShortfall::Node(
                "hosted_workspace_container_confinement_unavailable",
            ))
        } else if !supports_workspace {
            Some(compose::HostedShortfall::Node(
                "hosted_workspace_bind_paths_unadvertised",
            ))
        } else {
            None
        };
        if let Some(shortfall) = hosted_shortfall {
            if !hosted_workspace_enabled {
                crate::role_settings::offer_refused(
                    state,
                    task.task_id,
                    policy.project_id,
                    &OfferRefusal::HostedWorkspaceCapacityUnavailable,
                )
                .await;
            } else {
                compose::hosted_unavailable(
                    state,
                    &record.binding,
                    auth.id(),
                    task.task_id,
                    &metadata,
                    shortfall,
                )
                .await;
            }
            diagnostics.record(Some(task.task_id), shortfall.code());
            skipped.insert(task.task_id);
            continue;
        }
        if let Some(reason) = workspace.blocker(supports_workspace) {
            diagnostics.record(Some(task.task_id), reason);
            skipped.insert(task.task_id);
            continue;
        }
        let context = on_heap(|| graph.scheduling_context_current(&task, 1, 1_048_576, state))
            .await
            .map_err(|_| refused("Graph task context read"))?;
        if readiness_withheld(
            state,
            graph,
            &diagnostics,
            policy.project_id,
            &task,
            &context,
        )
        .await
        {
            skipped.insert(task.task_id);
            continue;
        }
        claim.stage("initial composition");
        let compile = || {
            compose::compile(
                state,
                &record,
                auth.id(),
                &snapshot,
                &context,
                &metadata,
                route,
                replacement.as_ref().map(|r| r.predecessor),
                &workspace,
            )
        };
        let compiled = match on_heap(compile).await {
            Err(AppError::SourceObservation(reason)) => {
                record_source_failure(state, &diagnostics, refused_task, &claim, reason).await;
                if reason.node_wide() {
                    return Ok(page);
                }
                skipped.insert(task.task_id);
                continue;
            }
            // A hosted workspace shortfall names its cause; any hold is recorded.
            Err(AppError::Conflict(reason)) if compose::hosted_code(&reason).is_some() => {
                let code = compose::hosted_code(&reason).unwrap_or("composition_refused");
                diagnostics.record(Some(task.task_id), code);
                skipped.insert(task.task_id);
                continue;
            }
            // Spec 0014 §6.1: a startup text over its byte limit, or an environment
            // without platform text, is refused and recorded for the task's work
            // read; the poll goes on with the next task.
            Err(AppError::Conflict(reason)) if not_offered(&reason) => {
                tracing::warn!(task_id = %task.task_id, %reason, "task not offered");
                diagnostics.record_refused(task.task_id, &reason);
                skipped.insert(task.task_id);
                continue;
            }
            compiled => compiled?,
        };
        if crate::role_settings::tables(state) {
            aq_role_settings::refusals::clear_after_compose(&state.store.pool, task.task_id).await;
        }
        super::observation::ReadProvenance::capture(
            &task,
            aq_profiled_state::native_offer::GraphReads {
                ready: &ready,
                context: &context,
            },
            compiled.projection.artifact.digest.clone(),
            now(state)?,
        )
        .map_err(|_| refused("captured read provenance"))?;
        let original_ready_node = canonical(node)?;
        claim.stage("initial selection");
        let decision =
            on_heap(|| selection(state, &task, &compiled, replacement.as_ref(), &[])).await?;
        if refused_successor(state, &decision, &diagnostics, successor, &mut skipped).await {
            continue;
        }
        let selected = decision
            .outcome
            .resolved
            .as_ref()
            .ok_or_else(|| refused("selection unresolved"))?;
        compiled
            .prepared
            .iter()
            .find(|p| p.launch.digest == selected.choice.launch_digest)
            .ok_or_else(|| refused("selected launch missing"))?;
        // Self-repair P46, R16: the node must have passed the project's node_check
        // for the selected harness, in a sandbox set up as this attempt's. Asked
        // before launch health, so a failing pair still gets its check: a pass
        // ends its streak.
        #[cfg(feature = "project_environments")]
        if let Some(refusal) = super::qualification::refusal(
            state,
            (auth.id(), request.identity.boot_id),
            policy.project_id,
            &selected.choice,
            workspace.hosted_postgres,
        )
        .await?
        {
            crate::role_settings::offer_refused(state, task.task_id, policy.project_id, &refusal)
                .await;
            diagnostics.record(Some(task.task_id), refusal.code());
            skipped.insert(task.task_id);
            continue;
        }
        // P5: a node and harness past its launch failure streak gets one offer at a time,
        // spaced by the backoff; the task stays free for every other pair.
        let pair = (
            auth.id(),
            selected.choice.harness.as_str(),
            request.identity.boot_id,
        );
        let defaults = compiled.snapshot.selection_defaults();
        let failing = super::super::launch_health::backing_off(state, pair, task.task_id, defaults);
        if let Some(error) = failing.await? {
            tracing::info!(task_id = %task.task_id, node_id = %auth.id(), harness = %selected.choice.harness, %error,
                "node and harness past the launch failure streak; task left to other pairs");
            diagnostics.record(
                Some(task.task_id),
                aq_machine_control::launch_health::FAILING,
            );
            skipped.insert(task.task_id);
            continue;
        }
        let policy_record = effective::record(state, &state.store.pool, policy.project_id).await?;
        if let Some(replacement) = &replacement {
            // Composition and selection must succeed before admission releases
            // the predecessor. Unofferable tasks leave no replacement admission.
            match on_heap(|| replacement::release(state, task.task_id, replacement)).await {
                Err(AppError::Conflict(reason)) => {
                    use crate::checkpoint_feedback::recovery::BLOCKED;
                    let code = match reason.as_str() {
                        replacement::OWNER_QUESTION_PENDING => replacement::OWNER_QUESTION_PENDING,
                        BLOCKED => BLOCKED,
                        aq_delivery::git_grant::PUBLICATION_REDISPATCH_PENDING => {
                            aq_delivery::git_grant::PUBLICATION_REDISPATCH_PENDING
                        }
                        "delivery_result_held" => "delivery_result_held",
                        code => match holds::gate_code(code) {
                            Some(hold) => hold,
                            None => return Err(AppError::Conflict(reason)),
                        },
                    };
                    diagnostics.record(Some(task.task_id), code);
                    skipped.insert(task.task_id);
                    continue;
                }
                result => result?,
            }
            // This poll or another may have released the predecessor since placement.
            // Let routing refresh the task before publishing an offer pinned to its revision.
            if route.is_some_and(|r| r.s == aq_routing::Source::Router) {
                let placement = on_heap(|| {
                    crate::routing::placements(state, &record, std::slice::from_ref(item))
                })
                .await?;
                if matches!(
                    placement.get(&task.task_id),
                    Some(Placement::Wait | Placement::Reroute)
                ) {
                    skipped.insert(task.task_id);
                    continue;
                }
            }
            if replacement.needs_release {
                tracing::info!(
                    task_id = %task.task_id,
                    predecessor = %replacement.predecessor,
                    attempts_started = replacement.attempts_started,
                    lineage_elapsed_ms = replacement.elapsed_ms,
                    "replacement attempt admitted within the retry budget"
                );
            }
        }
        let generation =
            on_heap(|| super::super::no_grant::next_generation(&state.store.pool, task.task_id))
                .await?;
        let handoff = match &replacement {
            Some(r) => {
                match on_heap(|| super::super::handoff::successor_base(state, task.task_id, r))
                    .await
                {
                    // The handoff candidate is not ready: the task is held with
                    // its recorded reason and nothing starts from the original
                    // base. A later poll resumes the same candidate.
                    Err(AppError::Conflict(reason)) if not_offered(&reason) => {
                        diagnostics.record(Some(task.task_id), "handoff_candidate_not_ready");
                        skipped.insert(task.task_id);
                        continue;
                    }
                    handoff => handoff?,
                }
            }
            None => None,
        };
        if handoff.is_none()
            && let Some(r) = &replacement
        {
            let mut connection = state.store.pool.acquire().await.map_err(db)?;
            if crate::task_workspace_resume::checkpoint_required(&mut connection, r.predecessor)
                .await?
                && !super::super::has_delivery_grant(&mut *connection, r.predecessor).await?
            {
                diagnostics.record(Some(task.task_id), crate::task_workspace_resume::CHECKPOINT);
                skipped.insert(task.task_id);
                continue;
            }
        }
        let retained = match replacement.as_ref().filter(|_| handoff.is_none()) {
            Some(r) => {
                Some(on_heap(|| replacement::retained_source(state, task.task_id, r)).await?)
            }
            None => None,
        };
        let fresh_base = match replacement.as_ref().filter(|_| retained.is_some()) {
            Some(r) if enrolled => {
                let fresh = || {
                    replacement::fresh_base(state, task.task_id, r.predecessor, &context.context)
                };
                on_heap(fresh).await?
            }
            _ => false,
        };
        let retained = retained.filter(|_| !fresh_base);
        // Export retained source again under the current settings, or when central aq-git
        // lost the predecessor's export (its base is then retained again by commit id).
        let repin = match retained.as_ref().map(|r| r.token().request().clone()) {
            Some(r) if r.project_revision != compiled.frozen.project.revision => Some(r),
            Some(r) if on_heap(|| source::retained_export_lost(state, &r)).await => Some(r),
            _ => None,
        };
        let mut export_owner = None;
        let mut invalid_export = false;
        let stop_poll: Result<bool, AppError> = async {
            let mut recovered_main = None;
            let (token, fact) = if let Some(retained) = retained.filter(|_| repin.is_none()) {
                // Reuse the exact verified export and its operation identity.
                retained.into_parts()
            } else {
                // Freeze the configured source, or a fresh export of a fixed commit.
                let fresh = async {
                    let runtime =
                        state
                            .source_retention
                            .as_ref()
                            .ok_or(AppError::SourceObservation(
                                SourceFailure::GitServiceUnavailable,
                            ))?;
                    // Queue before observing source or charging quota. Keep the same
                    // permit through verification so another export cannot take it.
                    claim.stage("source export reservation");
                    let bulk = match runtime.bulk().try_acquire() {
                        Ok(permit) => permit,
                        Err(_) => {
                            record_source_failure(
                                state,
                                &diagnostics,
                                refused_task,
                                &claim,
                                SourceFailure::ExportCapacityBusy,
                            )
                            .await;
                            runtime.bulk().acquire().await.map_err(|_| AppError::Busy)?
                        }
                    };
                    let predecessor = replacement.as_ref().map(|r| r.predecessor);
                    let frozen = &compiled.frozen;
                    claim.stage("initial source read");
                    let observed = match (&handoff, &repin) {
                        (Some(base), _) => {
                            on_heap(|| source::observe_handoff(state, frozen, &policy_record, base))
                                .await?
                        }
                        (None, Some(r)) => {
                            let observe = source::observe_retained;
                            on_heap(|| observe(state, frozen, &policy_record, r, predecessor))
                                .await?
                        }
                        (None, None) => {
                            let observed = on_heap(|| {
                                source::Observer::new(state, frozen, &policy_record)
                                    .for_offer(&context, enrolled, None, &claim)
                            })
                            .await?;
                            recovered_main = observed.recovered_main;
                            observed.source
                        }
                    };
                    let frozen = match (&handoff, &repin) {
                        (Some(base), _) => Some(base.oid.as_str()),
                        (None, Some(r)) => Some(r.base.hex.as_str()),
                        (None, None) => frozen_commit(&policy_record.source, &observed),
                    };
                    let operation = aq_delivery::offer_source::export_operation(
                        aq_delivery::offer_source::ExportScope {
                            project: policy.project_id,
                            revision: record.revision,
                            generation,
                            enrolled,
                        },
                        &task,
                        observed.admission.policy.clone(),
                        frozen,
                    )
                    .map_err(|_| AppError::Internal)?;
                    // Keep this owner through the launch link or allow a later offer to adopt it.
                    claim.stage("source export ownership");
                    let permit = state
                        .store
                        .offer_export_owners
                        .acquire()
                        .await
                        .map_err(|_| AppError::Busy)?;
                    let (owner, operation) = source_exports::orphans::own_scheduled_offer(
                        state,
                        operation,
                        &observed.admission,
                        task.task_id,
                        (handoff.is_some() || repin.is_some()).then_some(observed.retention_handle),
                    )
                    .await?;
                    export_owner = Some((owner, operation, permit));
                    // Only a named ref's observation may supply missing Git
                    // LFS bytes. Fixed, handoff and retained work stays local.
                    let lfs_upstream = match &observed.admission.selection {
                        SourceSelection::NamedRef { reference } => {
                            Some(reference.as_str().to_owned())
                        }
                        SourceSelection::Immutable { .. } => None,
                    };
                    claim.stage("source export reservation");
                    let reserved = on_heap(|| {
                        reservation(state, &compiled, operation, task.task_id, observed, &bulk)
                    });
                    Ok(match reserved.await? {
                        source_exports::Reservation::Pending(token) => {
                            // Git LFS L9d: the export covers the revision's
                            // tracked objects, so they must be in central
                            // custody before the first export.
                            claim.stage("source Git LFS custody");
                            on_heap(|| {
                                lfs_custody(state, token.request(), lfs_upstream.as_deref())
                            })
                            .await?;
                            claim.stage("source export verification");
                            claim.waiting_for_git("artifact.export verification", operation);
                            let fact = on_heap(|| {
                                profiled_base::verify_export_with_slot(state, &token, &bulk)
                            })
                            .await
                            .map_err(|error| {
                                invalid_export = matches!(error, AppError::Conflict(_));
                                export_error(error)
                            })?;
                            // A failed commit can leave either a pending row
                            // or the verified fact. Both recover by operation ID.
                            on_heap(|| source_exports::finalize(state, &token, &fact))
                                .await
                                .map_err(export_error)?;
                            (token, fact)
                        }
                        source_exports::Reservation::Verified {
                            reservation,
                            canonical_verified,
                        } => {
                            let fact = profiled_base::VerifiedExport::decode_stored(
                                &reservation,
                                &canonical_verified,
                            )
                            .map_err(export_error)?;
                            (reservation, fact)
                        }
                    })
                }
                .await;
                match fresh {
                    // Git LFS assets the export needs are unavailable: an
                    // exact, recorded refusal of this task only.
                    Err(AppError::WorkspaceSource(detail)) => {
                        let refusal = OfferRefusal::WorkspaceSourceUnavailable { detail };
                        crate::role_settings::offer_refused(
                            state,
                            task.task_id,
                            policy.project_id,
                            &refusal,
                        )
                        .await;
                        diagnostics.record(Some(task.task_id), refusal.code());
                        skipped.insert(task.task_id);
                        return Ok(false);
                    }
                    // Another live owner exports exactly this source: no second
                    // reservation; the task waits for a later poll.
                    Err(AppError::Conflict(reason))
                        if reason.starts_with(source_exports::IN_FLIGHT) =>
                    {
                        diagnostics.record(Some(task.task_id), "source_export_in_flight");
                        skipped.insert(task.task_id);
                        return Ok(false);
                    }
                    Err(AppError::SourceObservation(reason)) => {
                        // Task b56041f3: a refused retained or handoff source names the exact
                        // commit and handle it selected, and the recovery AQ supports.
                        let retained_refusal = reason.about_retained_source();
                        let selected = match (&handoff, &repin, &replacement) {
                            _ if !retained_refusal => None,
                            (Some(b), _, _) => {
                                Some((b.predecessor, &b.oid, b.retention_handle, None))
                            }
                            (None, Some(e), Some(r)) => Some((
                                r.predecessor,
                                &e.base.hex,
                                e.operation_id,
                                Some(e.recovered_base_handle()),
                            )),
                            _ => None,
                        };
                        let named = match selected {
                            Some((predecessor, commit, handle, again)) => Some(
                                on_heap(|| {
                                    source::named_retained(
                                        state,
                                        predecessor,
                                        commit,
                                        handle,
                                        again,
                                    )
                                })
                                .await,
                            ),
                            None => None,
                        };
                        let detail = named.as_ref().and_then(|n| n.explain(reason));
                        record_source_failure_naming(
                            state,
                            &diagnostics,
                            refused_task,
                            &claim,
                            reason,
                            named,
                        )
                        .await;
                        if reason.node_wide() {
                            return Ok(true);
                        }
                        if (handoff.is_some() || repin.is_some())
                            && matches!(
                                reason,
                                SourceFailure::RetainedObjectMismatch
                                    | SourceFailure::CommitMismatch
                                    | SourceFailure::ExportMismatch
                            )
                            && let Some(s) = successor
                        {
                            let (pool, now) = (&state.store.pool, (state.clock)());
                            holds::skipped_naming(pool, s, reason.code(), detail.as_deref(), now)
                                .await;
                            diagnostics.forget_skip_reason(s.task);
                        }
                        skipped.insert(task.task_id);
                        return Ok(false);
                    }
                    Err(AppError::Conflict(reason)) if not_offered(&reason) => {
                        diagnostics.record(Some(task.task_id), "source_refused");
                        skipped.insert(task.task_id);
                        return Ok(false);
                    }
                    // Q1 (live acceptance D5): a refused handoff export skips the task.
                    // #116 I1, M1: a counted skip; held as `handoff_successor_stuck` once stuck.
                    Err(error @ AppError::Conflict(_)) if handoff.is_some() || repin.is_some() => {
                        diagnostics.record(Some(task.task_id), "successor_source_refused");
                        let why = format!("successor export refused: {error:?}");
                        if let Some(s) = successor {
                            holds::skipped(&state.store.pool, s, &why, (state.clock)()).await;
                            diagnostics.forget_skip_reason(s.task);
                        }
                        skipped.insert(task.task_id);
                        return Ok(false);
                    }
                    fresh => fresh?,
                }
            };
            claim.stage("inventory renewal");
            let source_operation = token.request().operation_id;
            if !aq_machine_control::offer_assembly::deliverable(&snapshot, now(state)?) {
                // Source retention can outlive the poll's initial inventory report.
                // Read the worker's real heartbeat before recompiling and selecting.
                let minimum = i64::try_from(request.inventory_sequence)
                    .map_err(|_| refused("inventory sequence overflow"))?;
                let read = || async {
                    let report = sqlx::query_scalar::<_, sqlx::types::Json<CapabilitySnapshot>>(
                        "SELECT snapshot FROM intelligence_node_snapshots
                         WHERE node_id=$1 AND boot_id=$2 AND sequence >= $3",
                    )
                    .bind(auth.id())
                    .bind(request.identity.boot_id)
                    .bind(minimum)
                    .fetch_optional(&state.store.pool)
                    .await
                    .map_err(db)?;
                    Ok((report.map(|row| row.0), now(state)?))
                };
                if let Some(reason) = inventory_renewal::wait(&mut snapshot, read).await? {
                    diagnostics.record(Some(task.task_id), reason);
                    return Ok(true);
                }
            }
            claim.stage("graph recheck");
            let ready =
                on_heap(|| graph.scheduling_task_ready_current(&task, state.clock.as_ref()))
                    .await
                    .map_err(|_| refused("Graph ready task recheck"))?;
            if canonical(
                &ready
                    .items
                    .iter()
                    .find(|r| r.revision == task)
                    .ok_or_else(|| refused("task missing from ready recheck"))?
                    .node,
            )? != original_ready_node
            {
                return Err(refused("ready task node changed"));
            }
            let context = on_heap(|| graph.scheduling_context_current(&task, 1, 1_048_576, state))
                .await
                .map_err(|_| refused("Graph context recheck"))?;
            if readiness_withheld(
                state,
                graph,
                &diagnostics,
                policy.project_id,
                &task,
                &context,
            )
            .await
            {
                skipped.insert(task.task_id);
                return Ok(false);
            }
            claim.stage("final composition");
            let compile = || {
                compose::compile(
                    state,
                    &record,
                    auth.id(),
                    &snapshot,
                    &context,
                    &metadata,
                    route,
                    replacement.as_ref().map(|r| r.predecessor),
                    &workspace,
                )
            };
            let mut compiled = match on_heap(compile).await {
                Err(AppError::SourceObservation(reason)) => {
                    record_source_failure(state, &diagnostics, refused_task, &claim, reason).await;
                    if reason.node_wide() {
                        return Ok(true);
                    }
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
                Err(AppError::Conflict(reason)) if compose::hosted_code(&reason).is_some() => {
                    let code = compose::hosted_code(&reason).unwrap_or("composition_refused");
                    diagnostics.record(Some(task.task_id), code);
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
                Err(AppError::Conflict(reason)) if not_offered(&reason) => {
                    diagnostics.record_refused(task.task_id, &reason);
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
                compiled => compiled?,
            };
            claim.stage("source recheck");
            let observed = async {
                let (source, renewed) = if replacement.is_some() && !fresh_base {
                    let source = on_heap(|| {
                        source::observe_retained(
                            state,
                            &compiled.frozen,
                            &policy_record,
                            token.request(),
                            None,
                        )
                    })
                    .await?;
                    (source, None)
                } else {
                    let observed =
                        on_heap(|| {
                            source::Observer::new(state, &compiled.frozen, &policy_record)
                                .for_offer(&context, enrolled, recovered_main.as_ref(), &claim)
                        })
                        .await?;
                    (observed.source, observed.renewed_binding)
                };
                source::require_base(state, task.task_id, &source, token.request()).await?;
                Ok((source, renewed))
            }
            .await;
            let (source, renewed) = match observed {
                Err(AppError::SourceObservation(reason)) => {
                    // Task b56041f3: a replacement's retained export names its exact commit.
                    let retained_refusal = !fresh_base && reason.about_retained_source();
                    let named = match replacement.as_ref().filter(|_| retained_refusal) {
                        Some(r) => {
                            let export = token.request();
                            let (commit, handle) = (&export.base.hex, export.operation_id);
                            // Only the predecessor's own export is retained again by AQ.
                            let again = repin.is_none().then(|| export.recovered_base_handle());
                            let predecessor = r.predecessor;
                            let named = || {
                                source::named_retained(state, predecessor, commit, handle, again)
                            };
                            Some(on_heap(named).await)
                        }
                        None => None,
                    };
                    record_source_failure_naming(
                        state,
                        &diagnostics,
                        refused_task,
                        &claim,
                        reason,
                        named,
                    )
                    .await;
                    if reason.node_wide() {
                        return Ok(true);
                    }
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
                Err(AppError::Conflict(reason)) if not_offered(&reason) => {
                    diagnostics.record(Some(task.task_id), "source_refused");
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
                observed => observed?,
            };
            // Seal the binding observed during source recheck into the decision.
            if let Some(renewed) = renewed {
                compiled.frozen = *renewed;
            }
            claim.stage("workspace source selection");
            let checked = on_heap(|| {
                build::checkout(
                    state,
                    &compiled,
                    &source,
                    &task,
                    &context.context,
                    &workspace,
                    generation,
                    enrolled,
                )
            })
            .await;
            let checked = match checked {
                // Source preparation changed the task's standing child
                // sources: the next poll replans from the changed scope.
                Err(AppError::Conflict(reason))
                    if reason == crate::task_workspace_resume::CHANGED =>
                {
                    diagnostics.record(Some(task.task_id), crate::task_workspace_resume::CHANGED);
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
                // A recorded, actionable refusal (for example a child source
                // the parent commit cannot mount): skip only this task.
                Err(AppError::Conflict(reason)) if not_offered(&reason) => {
                    let code = if reason.starts_with("offer_refused submodule_source") {
                        "submodule_source"
                    } else {
                        "offer_refused"
                    };
                    diagnostics.record(Some(task.task_id), code);
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
                checked => checked,
            };
            let source_selection = async {
                let (workspace, git) = checked?;
                claim.stage("final selection");
                let requirements = workspace.extensions.required();
                let decision = on_heap(|| {
                    selection(state, &task, &compiled, replacement.as_ref(), &requirements)
                })
                .await?;
                Ok::<_, AppError>((workspace, git, decision))
            }
            .await;
            let (workspace, git, decision) = match source_selection {
                Err(AppError::WorkspaceSource(detail)) => {
                    let refusal = OfferRefusal::WorkspaceSourceUnavailable { detail };
                    crate::role_settings::offer_refused(
                        state,
                        task.task_id,
                        policy.project_id,
                        &refusal,
                    )
                    .await;
                    diagnostics.record(Some(task.task_id), refusal.code());
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
                result => result?,
            };
            if refused_successor(state, &decision, &diagnostics, successor, &mut skipped).await {
                return Ok(false);
            }
            if replacement.is_some() {
                holds::cleared(&state.store.pool, task.task_id).await;
            }
            let stage = Uuid::new_v4();
            let assemble = async {
                claim.stage("manifest assembly");
                let built = on_heap(|| {
                    build::assemble(build::Assembly {
                        stage,
                        state,
                        runtime: &runtime,
                        compiled,
                        decision,
                        task: &task,
                        context: &context,
                        ready: &ready,
                        source,
                        source_operation,
                        logical_identity: &token.request().logical_identity,
                        generation,
                        enrolled,
                        supports_git_author,
                        workspace,
                        git,
                    })
                })
                .await?;
                if let Some(reason) = built.workspace.blocker(supports_workspace) {
                    return Err(refused(reason));
                }
                if !built
                    .native
                    .offered
                    .offer
                    .manifest
                    .harness
                    .required_capabilities
                    .iter()
                    .any(|c| c.version == 1 && modes.contains(&c.id.as_str()))
                {
                    return Err(refused("manifest confinement capability mismatch"));
                }
                let need = &built.native.offered.offer.manifest.resources;
                let disk = fact
                    .bundle_bytes()
                    .saturating_add(built.workspace.extensions.extra_disk_bytes());
                let need = Slot::new(need.cpu_millis, need.memory_bytes, disk);
                let have = &request.available;
                let have = Slot::new(have.cpu_millis, have.memory_bytes, have.disk_bytes);
                if let Some(short) = need.short_on(have, auth.id()) {
                    diagnostics.record(Some(task.task_id), "slot_resources_insufficient");
                    crate::role_settings::offer_refused(
                        state,
                        task.task_id,
                        policy.project_id,
                        &short,
                    )
                    .await;
                    if built.workspace.extensions.source_bytes.is_some() {
                        return Ok(publication::Outcome::TaskBlocked(
                            "slot_resources_insufficient",
                        ));
                    }
                    return Err(refused("slot resources insufficient"));
                }
                claim.stage("retained source inspection");
                claim.waiting_for_git("retention.inspect", source_operation);
                let inspection =
                    on_heap(|| profiled_base::inspect_retained_for_offer(state, &token, &fact))
                        .await
                        .map_err(|error| {
                            invalid_export = matches!(error, AppError::Conflict(_));
                            export_error(error)
                        })?;
                // Publish only while the owner lock still fences orphan cleanup:
                // PostgreSQL ends an owner idle past `OWNER_IDLE`.
                if let Some((owner, ..)) = export_owner.as_mut() {
                    source_exports::orphans::confirm_owner(owner).await?;
                }
                // A definitive database rollback permits retry with the same artifacts and expiry.
                claim.stage("offer publication");
                let publish =
                    || publication::publish(state, auth, &built, &token, &fact, &inspection, slot);
                let mut offer = on_heap(publish).await;
                for delay in [50, 150] {
                    if !matches!(offer, Err(AppError::Busy)) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                    offer = on_heap(publish).await;
                }
                offer
            };
            let offer = Box::pin(assemble).await;
            if let Err(error) =
                aq_history_caps::offer_stage::close(&state.store.pool, stage, now(state)?).await
            {
                tracing::warn!(%stage, %error, "offer staging cleanup deferred until expiry");
            }
            // Another slot can take the last provider reservation after selection.
            // The publication transaction rolled back. Keep polling other tasks and
            // reconsider this task with fresh capacity on a later poll.
            let offer = match offer {
                Err(AppError::WorkspaceSource(detail)) => {
                    let refusal = OfferRefusal::WorkspaceSourceUnavailable { detail };
                    crate::role_settings::offer_refused(
                        state,
                        task.task_id,
                        policy.project_id,
                        &refusal,
                    )
                    .await;
                    diagnostics.record(Some(task.task_id), refusal.code());
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
                Err(AppError::SourceObservation(reason)) => {
                    record_source_failure(state, &diagnostics, refused_task, &claim, reason).await;
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
                Err(AppError::Conflict(reason))
                    if aq_swarm_settings::admission::is_wait_reason(&reason) =>
                {
                    diagnostics.record(Some(task.task_id), "admission_wait");
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
                // Assembly recorded a typed hold (requested Git history or a
                // retained verification result): skip only this task.
                Err(AppError::Conflict(reason)) if not_offered(&reason) => {
                    diagnostics.record_refused(task.task_id, &reason);
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
                result => result?,
            };
            aq_machine_control::recent::forget(auth.id()).await;
            let offer = match offer {
                publication::Outcome::Published(offer) => {
                    // The offer and export link committed together.
                    drop(export_owner.take());
                    *offer
                }
                publication::Outcome::Expired | publication::Outcome::Unavailable => {
                    diagnostics.record(Some(task.task_id), "publication_unavailable");
                    return Ok(true);
                }
                #[cfg(feature = "project_environments")]
                publication::Outcome::HostedWorkspaceUnavailable => {
                    let shortfall = compose::HostedShortfall::Node(
                        "hosted_workspace_template_not_ready_on_boot",
                    );
                    compose::hosted_unavailable(
                        state,
                        &record.binding,
                        auth.id(),
                        task.task_id,
                        &metadata,
                        shortfall,
                    )
                    .await;
                    diagnostics.record(Some(task.task_id), shortfall.code());
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
                publication::Outcome::TaskBlocked(reason) => {
                    diagnostics.record(Some(task.task_id), reason);
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
                publication::Outcome::NeedsGitAuthor => {
                    diagnostics.record(Some(task.task_id), "git_author_unsupported");
                    skipped.insert(task.task_id);
                    return Ok(false);
                }
            };
            tracing::info!(
                task_id = %task.task_id,
                attempt_id = %offer.native.offered.lifecycle_binding.attempt_id,
                source_commit = %token.request().base.hex,
                %source_operation,
                "offer assembly: offer published"
            );
            skip_memo::forget(task.task_id);
            if crate::role_settings::tables(state) {
                aq_role_settings::refusals::clear(&state.store.pool, task.task_id).await;
            }
            page.server_time_ms = offer.native.offered.clock.server_time_ms;
            page.offers.push(offer);
            page.validate_for(request).map_err(|error| {
                super::refused_validation("published offer page validation", error)
            })?;
            Ok(true)
        }
        .await;
        if let Some((owner, operation, _permit)) = export_owner {
            // Release only an export Git refused. A valid one stays charged for
            // the next offer on this base to adopt; orphan reconciliation settles
            // it if no offer does.
            if invalid_export {
                claim.stage("source export release");
                on_heap(|| {
                    source_exports::orphans::release_offer(
                        state,
                        owner,
                        operation,
                        policy.project_id,
                    )
                })
                .await?;
            } else if let Err(error) = owner.rollback().await {
                tracing::warn!(%operation, %error, "source export ownership rollback failed");
            }
        }
        if stop_poll? {
            return Ok(page);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_access::scheduling::{GraphReadStamp, ReadyPage, ReadyTask},
        profiled_execution::no_grant::AttemptCounts,
    };

    #[test]
    fn composition_refusals_record_their_own_cause() {
        let offer = aq_role_settings::refusals::OfferRefusal::RouteApprovalMissing.refusal();
        let binding = format!(
            "{}node_not_eligible,environment_denied",
            compose::INELIGIBLE
        );
        assert!(not_offered(&offer) && not_offered(&binding));
        assert_eq!(refusal_cause(&offer), "route_approval_missing");
        assert_eq!(
            refusal_cause(&binding),
            "node_not_eligible,environment_denied"
        );
        let long = format!("{}{}", compose::INELIGIBLE, "x".repeat(200));
        assert_eq!(refusal_cause(&long).len(), 96);
    }

    fn ready(count: usize) -> ReadyPage {
        let workspace_id = Uuid::new_v4();
        ReadyPage {
            workspace_id,
            items: (0..count)
                .map(|_| ReadyTask {
                    revision: aq_admission::TaskRevision {
                        workspace_id,
                        task_id: Uuid::new_v4(),
                        version: 1,
                        content_revision: 1,
                    },
                    node: serde_json::json!({}),
                })
                .collect(),
            next_cursor: None,
            stamp: GraphReadStamp {
                requested_at_ms: 1,
                received_at_ms: 1,
                expires_at_ms: 2,
                response_digest: "a".repeat(64),
            },
        }
    }

    #[tokio::test]
    async fn ready_selection_uses_descending_priority_and_preserves_graph_order_for_ties() {
        for (priorities, expected) in [
            (vec![0, 10, 30, 20], 2),
            (vec![10, 30, 30, 20], 1),
            (vec![0, 0, 0, 0], 0),
            (vec![-30, -10, -20, -40], 1),
            (vec![i64::MIN, 0, i64::MAX, -1], 2),
        ] {
            let mut ready = ready(priorities.len());
            for (candidate, priority) in ready.items.iter_mut().zip(priorities) {
                candidate.node = serde_json::json!({"metadata":{"aq:priority":priority}});
            }
            let original = serde_json::to_value(&ready).unwrap();
            let selected = first_eligible_task(&ready, &Default::default(), None, |_| {
                std::future::ready(Ok(Assessment::Fresh))
            })
            .await
            .unwrap();
            assert_eq!(
                selected,
                Some((ready.items[expected].revision.clone(), Assessment::Fresh))
            );
            assert_eq!(serde_json::to_value(&ready).unwrap(), original);
        }
    }

    #[tokio::test]
    async fn ready_selection_treats_missing_and_noninteger_priorities_as_zero() {
        use serde_json::json;
        for metadata in [
            json!({}),
            json!({"other:priority":100}),
            json!({"aq:priority":null}),
            json!({"aq:priority":"100"}),
            json!({"aq:priority":1.5}),
            json!({"aq:priority":true}),
            json!({"aq:priority":[]}),
            json!({"aq:priority":{}}),
            json!({"aq:priority":u64::MAX}),
        ] {
            let mut ready = ready(3);
            ready.items[0].node = json!({"metadata":{"aq:priority":-1}});
            ready.items[1].node = json!({"metadata":metadata});
            ready.items[2].node = json!({"metadata":{"aq:priority":0}});
            let selected = first_eligible_task(&ready, &Default::default(), None, |_| {
                std::future::ready(Ok(Assessment::Fresh))
            })
            .await
            .unwrap();
            assert_eq!(
                selected,
                Some((ready.items[1].revision.clone(), Assessment::Fresh))
            );
        }
    }

    #[tokio::test]
    async fn ready_selection_skips_held_and_exhausted_tasks_without_starving_later_retry() {
        let mut ready = ready(4);
        for (candidate, priority) in ready.items.iter_mut().zip([20, 30, 10, 0]) {
            candidate.node = serde_json::json!({"metadata":{"aq:priority":priority}});
        }
        let counts = [
            // `started` includes held offers, not only actual kernel starts.
            AttemptCounts {
                started: 1,
                history: 1,
                never_granted: 0,
                admission_races: 0,
                launch_failures: 0,
                max_never_granted: 8,
            },
            AttemptCounts {
                started: 0,
                history: 8,
                never_granted: 8,
                admission_races: 0,
                launch_failures: 0,
                max_never_granted: 8,
            },
            // An owner-verified never-granted closure may retry below the cap.
            AttemptCounts {
                started: 0,
                history: 1,
                never_granted: 1,
                admission_races: 0,
                launch_failures: 0,
                max_never_granted: 8,
            },
        ];
        let mut observed = Vec::new();
        let selected = first_eligible_task(&ready, &Default::default(), None, |task| {
            let index = ready
                .items
                .iter()
                .position(|r| r.revision.task_id == task)
                .unwrap();
            observed.push(task);
            // A started (held) attempt is not decided by counts; its history
            // shows a running predecessor, which blocks replacement.
            std::future::ready(Ok(replacement::precheck(&counts[index])
                .unwrap_or(Assessment::Blocked("replacement_prior_execution_uncertain"))))
        })
        .await
        .unwrap();
        assert_eq!(
            selected,
            Some((ready.items[2].revision.clone(), Assessment::Fresh))
        );
        assert_eq!(
            observed,
            [1, 0, 2]
                .into_iter()
                .map(|index| ready.items[index].revision.task_id)
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn delivery_waits_are_not_counted_or_polled_and_do_not_hide_ready_work() {
        use crate::agent_access::scheduling::exclude_delivery_waits;

        let mut page = ready(3);
        let waiting: Vec<_> = page.items[..2].iter().map(|r| r.revision.task_id).collect();
        let admissible = page.items[2].revision.clone();
        page.next_cursor = Some("next-page".into());
        let original = page.clone();
        for _ in 0..3 {
            let mut page = original.clone();
            exclude_delivery_waits(&mut page, &waiting);
            assert_eq!(page.items.len(), 1); // The same page feeds capacity counts.
            assert_eq!(page.next_cursor.as_deref(), Some("next-page"));
            let mut polled = Vec::new();
            let chosen = first_eligible_task(&page, &Default::default(), None, |task| {
                polled.push(task);
                std::future::ready(Ok(Assessment::Fresh))
            })
            .await
            .unwrap();
            assert_eq!(chosen, Some((admissible.clone(), Assessment::Fresh)));
            assert_eq!(polled, vec![admissible.task_id]);
        }
        exclude_delivery_waits(
            &mut page,
            &original
                .items
                .iter()
                .map(|r| r.revision.task_id)
                .collect::<Vec<_>>(),
        );
        assert!(page.items.is_empty());
        assert_eq!(page.next_cursor.as_deref(), Some("next-page"));
        // Once the owner reconciles delivery, the next read restores the task.
        let mut page = original;
        exclude_delivery_waits(&mut page, &[]);
        assert_eq!(page.items.len(), 3);
    }

    #[tokio::test]
    async fn blocked_decisions_leave_selection_unchanged_with_capture_disabled_or_unavailable() {
        use crate::scheduling_diagnostics::{Capture, Observation};

        let ready = ready(2);
        let blocked = ready.items[0].revision.task_id;
        let clock = crate::system_clock();
        let operation = Uuid::new_v4();
        let (enabled, mut receiver) = Capture::channel(1);
        let (unavailable, closed) = Capture::channel(1);
        drop(closed);
        for capture in [None, Some(&enabled), Some(&unavailable)] {
            let diagnostics = PollDiagnostics {
                capture,
                clock: &clock,
                operation,
                known: Default::default(),
                unchanged: Default::default(),
                reasons: Default::default(),
            };
            let selected =
                first_eligible_task(&ready, &Default::default(), Some(&diagnostics), |task| {
                    std::future::ready(Ok(if task == blocked {
                        Assessment::Blocked("route_missing")
                    } else {
                        Assessment::Fresh
                    }))
                })
                .await
                .unwrap();
            assert_eq!(
                selected,
                Some((ready.items[1].revision.clone(), Assessment::Fresh))
            );
        }
        assert!(matches!(
            receiver.try_recv().unwrap(),
            Observation::Decision { operation_id, task_id: Some(task), reason: "route_missing", .. }
                if operation_id == operation && task == blocked
        ));
    }

    #[test]
    fn truncated_context_records_a_task_decision_and_complete_context_does_not() {
        use crate::scheduling_diagnostics::{Capture, Observation};
        let clock = crate::system_clock();
        let operation = Uuid::new_v4();
        let task = Uuid::new_v4();
        let (capture, mut receiver) = Capture::channel(2);
        let diagnostics = PollDiagnostics {
            capture: Some(&capture),
            clock: &clock,
            operation,
            known: Default::default(),
            unchanged: Default::default(),
            reasons: Default::default(),
        };
        assert!(!diagnostics.context_truncated(task, false));
        assert!(receiver.try_recv().is_err());
        assert!(diagnostics.context_truncated(task, true));
        diagnostics.empty();
        assert!(matches!(receiver.try_recv().unwrap(),
            Observation::Decision { operation_id, task_id: Some(id), reason: "context_truncated", .. }
                if operation_id == operation && id == task));
        assert!(
            receiver.try_recv().is_err(),
            "no anonymous unknown decision"
        );
    }

    #[test]
    fn a_concurrent_source_export_survives_reservation_error_classification() {
        let pending = format!("{}{}", source_exports::IN_FLIGHT, Uuid::new_v4());
        assert!(matches!(
            export_error(AppError::Conflict(pending.clone())),
            AppError::Conflict(reason) if reason == pending
        ));
        assert!(matches!(
            export_error(AppError::Conflict("different reservation".into())),
            AppError::SourceObservation(SourceFailure::ExportMismatch)
        ));
    }

    /// rm CP5/G3 (2026-12-07): a poll spent its skips on the head page's tasks, which only
    /// failed after they were chosen, and ended; the next poll chose the same tasks again, so a
    /// ready task on a further page was never assessed while the node had an idle slot.
    #[tokio::test]
    async fn skips_on_one_poll_let_the_next_poll_reach_the_ready_task_behind_them() {
        let clock = crate::system_clock();
        let (laptop, desktop) = (Uuid::new_v4(), Uuid::new_v4());
        let head = ready(MAX_SKIPPED);
        let further = ready(1);
        let behind = further.items[0].revision.clone();
        let diagnostics = |operation| PollDiagnostics {
            capture: None,
            clock: &clock,
            operation,
            known: Default::default(),
            unchanged: Default::default(),
            reasons: Default::default(),
        };
        // What the poll asks first of every ready task (`offers`).
        let assess = |node| {
            move |task| {
                std::future::ready(Ok(match skip_memo::recall(node, task, 2_000) {
                    Some(reason) => Assessment::Blocked(reason),
                    None => Assessment::Fresh,
                }))
            }
        };
        // First poll from the laptop's idle slot: every head task is chosen, then skipped
        // (no candidate serves its route on the laptop), until the poll's skips are spent.
        let first = diagnostics(Uuid::new_v4());
        let mut skipped = std::collections::BTreeSet::new();
        while !skips_spent(&skipped) {
            let (task, _) = first_eligible_task(&head, &skipped, Some(&first), assess(laptop))
                .await
                .unwrap()
                .expect("a head task is chosen");
            first.record(Some(task.task_id), "route_unserved");
            skipped.insert(task.task_id);
        }
        assert!(first.reached_skip_limit(laptop, &skipped, 1_000));
        // The laptop's next poll passes over the head page and offers the task behind it.
        let next = diagnostics(Uuid::new_v4());
        let (empty, none) = (Default::default(), Some(&next));
        assert_eq!(
            first_eligible_task(&head, &empty, none, assess(laptop))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            first_eligible_task(&further, &empty, none, assess(laptop))
                .await
                .unwrap(),
            Some((behind.clone(), Assessment::Fresh))
        );
        // Each passed-over task still names why in the poll's scheduling decisions.
        let reasons = next.reasons.lock().unwrap().clone();
        assert!(
            head.items
                .iter()
                .all(|t| reasons[&t.revision.task_id] == "route_unserved")
        );
        // The skips are the laptop's: the other node still assesses the head page in full.
        assert_eq!(
            first_eligible_task(&head, &empty, None, assess(desktop))
                .await
                .unwrap(),
            Some((head.items[0].revision.clone(), Assessment::Fresh))
        );
        // A sibling's assembly says nothing about this node, and an offer ends every skip.
        let contended = Uuid::new_v4();
        first.record(Some(contended), "context_truncated");
        assert!(!first.reached_skip_limit(laptop, &[contended].into(), 1_000));
        assert_eq!(skip_memo::recall(laptop, contended, 2_000), None);
        skipped.insert(contended);
        for reason in ["task_assembly_contention", "source_export_in_flight"] {
            first.record(Some(contended), reason);
            assert!(first.reached_skip_limit(laptop, &skipped, 1_000));
            assert_eq!(skip_memo::recall(laptop, contended, 2_000), None);
        }
        for task in &head.items {
            skip_memo::forget(task.revision.task_id);
            assert_eq!(
                skip_memo::recall(laptop, task.revision.task_id, 2_000),
                None
            );
        }
    }

    #[test]
    fn a_poll_skips_at_most_max_skipped_refused_successors() {
        let mut skipped = std::collections::BTreeSet::new();
        while !skips_spent(&skipped) {
            skipped.insert(Uuid::new_v4());
        }
        assert_eq!(skipped.len(), MAX_SKIPPED);
    }
    #[tokio::test]
    async fn ready_selection_returns_empty_when_blocked_but_never_skips_owner_read_errors() {
        let ready = ready(2);
        let held = AttemptCounts {
            started: 1,
            history: 1,
            never_granted: 0,
            admission_races: 0,
            launch_failures: 0,
            max_never_granted: 8,
        };
        assert!(replacement::precheck(&held).is_none());
        assert!(
            first_eligible_task(&ready, &Default::default(), None, |_| {
                std::future::ready(Ok(Assessment::Blocked(
                    "replacement_prior_execution_uncertain",
                )))
            })
            .await
            .unwrap()
            .is_none()
        );
        let mut reads = 0;
        let result = first_eligible_task(&ready, &Default::default(), None, |_| {
            reads += 1;
            std::future::ready(Err(AppError::Internal))
        })
        .await;
        assert!(matches!(result, Err(AppError::Internal)));
        assert_eq!(
            reads, 1,
            "a failed owner read cannot make another task eligible"
        );
    }
}
