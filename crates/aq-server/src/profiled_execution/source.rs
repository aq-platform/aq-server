//! Fixed public Git observations for a configured project source policy.
//! These facts are proposals until retained and fenced with the actual offer.
use super::config::ProjectPolicyRecord;
use crate::{
    AppState, agent_access::scheduling::TaskContext, error::AppError,
    project_bindings::domain::FrozenProjectBinding,
};
use AppError::SourceObservation as Failure;
use aq_admission::{ArtifactRef, ObjectFormat, ObjectId, SourceAdmission, SourceSelection};
use aq_delivery::main_sync::{MainSync, RetainProgress};
use aq_delivery::source_checks::Repository;
use aq_machine_control::offer_assembly::TaskClaim;
use aq_role_settings::refusals::SourceFailure;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tracing::Instrument;
use uuid::Uuid;
#[track_caller]
fn refused() -> AppError {
    tracing::debug!(target: "aq_refusal", at = %std::panic::Location::caller(), "profiled refusal");
    AppError::Conflict("configured source observation unavailable or inconsistent".into())
}
pub struct Observation {
    pub admission: SourceAdmission,
    pub retention_handle: Uuid,
    pub artifact: ArtifactRef,
    pub bytes: Vec<u8>,
}

pub(super) struct OfferObservation {
    pub source: Observation,
    pub renewed_binding: Option<Box<FrozenProjectBinding>>,
    pub recovered_main: Option<RecoveredMain>,
}

async fn read(
    state: &AppState,
    repository: Repository,
    operation: &str,
    params: Value,
) -> Result<Value, AppError> {
    use aq_delivery::offer_source::ReadError;
    let runtime = state
        .source_retention
        .as_ref()
        .ok_or(Failure(SourceFailure::GitServiceUnavailable))?;
    aq_delivery::offer_source::read(&runtime.config.git_socket, repository, operation, params)
        .await
        .map_err(|error| {
            Failure(match error {
                ReadError::Unreachable => SourceFailure::GitServiceUnavailable,
                ReadError::Busy => SourceFailure::GitReadBusy,
                ReadError::Failed => SourceFailure::GitOperationFailed,
            })
        })
}
/// Initial source mode requires an exact retained SHA1 commit. Annotated tags,
/// SHA256 and retention of an ancestor through a descendant handle refuse here.
/// Enrolled named refs refresh as needed; local fast-forward admission refreshes now.
pub async fn observe(
    state: &AppState,
    project: &FrozenProjectBinding,
    policy: &ProjectPolicyRecord,
    enrolled: bool,
) -> Result<Observation, AppError> {
    Observer::new(state, project, policy)
        .observe(None, enrolled, None)
        .await
}

/// Readiness recovery only: check the configured source again without allocating
/// an export or granting admission. Publication still observes its exact base.
pub(crate) async fn reobserve_readiness(
    state: &AppState,
    binding: &crate::project_bindings::domain::ProjectBinding,
) -> Result<(), AppError> {
    let _permit = source_permit().await?;
    let runtime = state
        .source_retention
        .as_ref()
        .ok_or(Failure(SourceFailure::GitServiceUnavailable))?;
    let policy = super::config::effective::record(state, &state.store.pool, binding.project_id)
        .await
        .map_err(|error| match error {
            AppError::Conflict(_) => Failure(SourceFailure::PolicyChanged),
            error => error,
        })?;
    if !binding.enabled || !policy.enabled {
        return Err(Failure(SourceFailure::BindingUnverified));
    }
    let repository = Repository {
        id: binding.repository_id,
        generation: binding.repository_binding_generation,
    };
    let (hex, handle) = match &policy.source {
        SourceSelection::Immutable { object } if object.format == ObjectFormat::Sha1 => {
            (object.hex.clone(), policy.retention_handle)
        }
        SourceSelection::Immutable { .. } => return Err(Failure(SourceFailure::CommitMismatch)),
        SourceSelection::NamedRef { reference } => {
            let scope = aq_delivery::main_sync::Scope::new(
                binding.project_id,
                repository.id,
                repository.generation,
                reference.as_str(),
            );
            let follower = aq_delivery::main_sync::MainFollower::new(
                &state.store.pool,
                &runtime.config.git_socket,
                || (state.clock)().timestamp_millis().max(0) as u64,
            );
            let sync = follower.current(&scope).await.map_err(git_error)?;
            (sync.head, sync.retention_handle)
        }
    };
    let inspected = read(
        state,
        repository,
        "inspect",
        json!({"oid":{"algorithm":"sha1","hex":hex}}),
    )
    .await?;
    if !aq_delivery::source_checks::commit_matches(&inspected, &hex) {
        return Err(Failure(SourceFailure::CommitMismatch));
    }
    let retained = read(
        state,
        repository,
        "retention.inspect",
        json!({"handle_id":handle,"limit":1}),
    )
    .await?;
    if !aq_delivery::source_checks::retention_holds(&retained, handle, repository, &hex) {
        return Err(Failure(SourceFailure::RetainedObjectMismatch));
    }
    if runtime.bulk().available_permits() == 0 {
        return Err(Failure(SourceFailure::ExportCapacityBusy));
    }
    Ok(())
}

pub(super) async fn require_base(
    state: &AppState,
    task: Uuid,
    source: &Observation,
    export: &super::source_exports::Request,
) -> Result<(), AppError> {
    let admission = &source.admission;
    let observed_base = (
        admission.project_id,
        admission.project_revision,
        admission.repository_id,
        admission.repository_binding_generation,
        admission.resolved_object.hex.as_str(),
    );
    if observed_base
        == (
            export.project_id,
            export.project_revision,
            export.repository_id,
            export.binding_generation,
            export.base.hex.as_str(),
        )
    {
        return Ok(());
    }
    if serde_json::from_slice::<Value>(&source.bytes)
        .is_ok_and(|body| body["evidence"].get("main_sync").is_some())
    {
        return Err(ancestry_wait(
            state,
            admission.project_id,
            task,
            DeliveryAncestryWait::SourceBaseChanged,
        )
        .await);
    }
    Err(Failure(SourceFailure::RetainedObjectMismatch))
}

use aq_role_settings::refusals::{DeliveryAncestryWait, OfferRefusal};

async fn ancestry_wait(
    state: &AppState,
    project: Uuid,
    task: Uuid,
    wait: DeliveryAncestryWait,
) -> AppError {
    if let DeliveryAncestryWait::MainSyncFailed { failure } = wait {
        return Failure(failure);
    }
    let refusal = OfferRefusal::DeliveryAncestry { wait };
    tracing::info!(%task, %project, ?refusal, "waiting for delivery ancestry");
    if crate::role_settings::tables(state) {
        aq_role_settings::refusals::record(
            &state.store.pool,
            aq_role_settings::refusals::RefusedTask { task, project },
            &refusal,
            (state.clock)().timestamp_millis(),
        )
        .await;
    }
    AppError::Conflict(refusal.refusal())
}
pub(super) struct RecoveredMain {
    sync: MainSync,
    project_revision: u64,
    policy: ArtifactRef,
}

/// A fixed commit and its central retention handle; `evidence` names its origin.
struct Fixed {
    selection: Option<SourceSelection>,
    hex: String,
    retention_handle: Uuid,
    evidence: Option<(&'static str, Value)>,
    /// A replacement's base, retained again when its handle lost it ([`recovery`]).
    recovery: Option<recovery::Recovery>,
}

/// A replacement observes the predecessor's exact retained commit and handle.
/// Within the same repository generation it keeps that commit. A changed
/// repository uses the current configured source. `repin` identifies the predecessor
/// when exporting its retained source under current settings, or again after central
/// aq-git lost the predecessor's export: a base its handle no longer holds is then
/// retained again by commit id ([`recovery`]).
pub async fn observe_retained(
    state: &AppState,
    project: &FrozenProjectBinding,
    policy: &ProjectPolicyRecord,
    retained: &super::source_exports::Request,
    repin: Option<Uuid>,
) -> Result<Observation, AppError> {
    retained
        .validate()
        .map_err(|_| Failure(SourceFailure::RetainedObjectMismatch))?;
    let binding = &project.project.binding;
    if binding.project_id != retained.project_id {
        return Err(Failure(SourceFailure::RetainedObjectMismatch));
    }
    if (binding.repository_id, binding.repository_binding_generation)
        != (retained.repository_id, retained.binding_generation)
    {
        // A retained handle belongs to its repository generation. Observe the
        // current configured source when settings select a different repository.
        return observe(state, project, policy, false).await;
    }
    if repin.is_none() && project.project.revision != retained.project_revision {
        return Err(Failure(SourceFailure::RetainedObjectMismatch));
    }
    let fixed = Fixed {
        selection: None,
        hex: retained.base.hex.clone(),
        retention_handle: retained.operation_id,
        evidence: repin.map(|p| ("retained", json!({ "predecessor": p }))),
        recovery: repin.map(|p| recovery::Recovery::of(p, retained)),
    };
    Observer::new(state, project, policy)
        .observe(Some(fixed), false, None)
        .await
}

/// A successor observes the predecessor's saved commit under its central
/// checkpoint or handoff candidate handle.
pub async fn observe_handoff(
    state: &AppState,
    project: &FrozenProjectBinding,
    policy: &ProjectPolicyRecord,
    base: &super::handoff::HandoffBase,
) -> Result<Observation, AppError> {
    let evidence = match base.checkpoint_operation {
        Some(operation) => (
            "managed_checkpoint",
            json!({"predecessor": base.predecessor, "import_operation_id": operation}),
        ),
        None => (
            "handoff",
            json!({"predecessor": base.predecessor, "candidate_operation_id": base.retention_handle}),
        ),
    };
    let fixed = Fixed {
        selection: None,
        hex: base.oid.clone(),
        retention_handle: base.retention_handle,
        evidence: Some(evidence),
        recovery: None,
    };
    Observer::new(state, project, policy)
        .observe(Some(fixed), false, None)
        .await
}

#[derive(Clone, Copy)]
pub(super) struct Observer<'a> {
    state: &'a AppState,
    project: &'a FrozenProjectBinding,
    policy: &'a ProjectPolicyRecord,
    claim: Option<&'a TaskClaim>,
    retain_progress: Option<&'a (dyn Fn(Uuid, RetainProgress) + Sync)>,
}
impl<'a> Observer<'a> {
    pub(super) fn new(
        state: &'a AppState,
        project: &'a FrozenProjectBinding,
        policy: &'a ProjectPolicyRecord,
    ) -> Self {
        Self {
            state,
            project,
            policy,
            claim: None,
            retain_progress: None,
        }
    }
    pub(super) async fn for_offer(
        self,
        context: &TaskContext,
        enrolled: bool,
        recovered: Option<&RecoveredMain>,
        claim: &'a TaskClaim,
    ) -> Result<OfferObservation, AppError> {
        let state = self.state;
        let progress = |operation, progress| match progress {
            RetainProgress::Reading => claim.waiting_for_git("repo.retain_ref", operation),
            RetainProgress::Recording => {
                claim.waiting_for_git("recording retained main", operation)
            }
            RetainProgress::Refused(refusal) => {
                claim.git_refused(operation, refusal.code, refusal.operation_state, None)
            }
            // The scope's busy budget is spent: no Git request until the park ends.
            RetainProgress::Parked(park) => {
                claim.waiting_for_git("repo.retain_ref", operation);
                claim.git_refused(
                    operation,
                    park.refusal.code,
                    park.refusal.operation_state,
                    Some(park.until_ms),
                );
            }
            RetainProgress::Retrying(reason) => {
                if let Some(capture) = &state.store.scheduling_diagnostics {
                    let assembly = claim.observation();
                    capture.decision(
                        assembly.poll_operation_id,
                        Some(claim.task_id()),
                        reason.code(),
                        None,
                        (state.clock)().timestamp_millis(),
                        Some(Box::new(assembly)),
                    );
                }
            }
        };
        let observer = Observer {
            claim: Some(claim),
            retain_progress: Some(&progress),
            ..self
        };
        let assembly = claim.observation();
        observer
            .observe_source(None, enrolled, Some(context), recovered)
            .instrument(tracing::info_span!(
                "offer_source", task_id = %context.revision.task_id,
                claim_id = %assembly.claim_id, poll_operation = %assembly.poll_operation_id,
            ))
            .await
    }

    fn waiting_for(self, operation: &'static str) {
        if let Some(claim) = self.claim {
            claim.waiting_for(operation);
        }
    }
    async fn recovered_source(
        self,
        recovered: &RecoveredMain,
        context: &TaskContext,
    ) -> Result<Fixed, AppError> {
        let binding = &self.project.project.binding;
        let sync = &recovered.sync;
        if recovered.project_revision != self.project.project.revision
            || sync.project_id != binding.project_id
            || sync.repository_id != binding.repository_id
            || sync.binding_generation != binding.repository_binding_generation
        {
            return Err(Failure(SourceFailure::BindingChanged));
        }
        if self.policy.artifact().map_err(|_| AppError::Internal)? != recovered.policy {
            return Err(Failure(SourceFailure::PolicyChanged));
        }
        let pool = &self.state.store.pool;
        let scope = sync.scope();
        self.waiting_for("retained main evidence");
        let limits = aq_delivery::main_sync::limits(pool)
            .await
            .map_err(git_error)?;
        let latest = aq_delivery::main_sync::latest(pool, &scope)
            .await
            .map_err(git_error)?;
        let same_head = latest.is_some_and(|latest| {
            latest.head == sync.head && latest.retention_handle == sync.retention_handle
        });
        if !same_head {
            return Err(ancestry_wait(
                self.state,
                scope.project_id,
                context.revision.task_id,
                DeliveryAncestryWait::SourceBaseChanged,
            )
            .await);
        }
        if !sync.fresh(self.now()?, limits.main_freshness_ms) {
            return Err(Failure(SourceFailure::ObservationExpired));
        }
        self.prove_synced_ancestry(sync, context).await?;
        fixed_main(sync)
    }

    async fn unpublished_fresh_source(
        self,
        context: &TaskContext,
    ) -> Result<Option<Fixed>, AppError> {
        let task = context.revision.task_id;
        let pool = &self.state.store.pool;
        self.waiting_for("prior source eligibility");
        let fresh = {
            let mut conn = pool.acquire().await.map_err(|_| AppError::Internal)?;
            aq_profiled_state::replacement_sql::unpublished_fresh_start(&mut conn, task)
                .await
                .map_err(|_| AppError::Internal)?
        };
        if !fresh {
            return Ok(None);
        }
        let binding = &self.project.project.binding;
        let publication = binding
            .publication
            .as_ref()
            .ok_or(Failure(SourceFailure::BindingUnverified))?;
        let scope = aq_delivery::main_sync::Scope::new(
            binding.project_id,
            binding.repository_id,
            binding.repository_binding_generation,
            &publication.target,
        );
        let follower = self.follower()?;
        self.waiting_for("delivery limits");
        let limits = aq_delivery::main_sync::limits(pool)
            .await
            .map_err(git_error)?;
        let synced = follower.refresh(&scope, &limits).await.map_err(git_error)?;
        self.prove_synced_ancestry(&synced, context).await?;
        fixed_main(&synced).map(Some)
    }
    fn follower(
        self,
    ) -> Result<aq_delivery::main_sync::MainFollower<'a, impl Fn() -> u64>, AppError> {
        let state = self.state;
        let runtime = state
            .source_retention
            .as_ref()
            .ok_or(Failure(SourceFailure::GitServiceUnavailable))?;
        let clock = move || u64::try_from((state.clock)().timestamp_millis()).unwrap_or(0);
        let follower = aq_delivery::main_sync::MainFollower::new(
            &state.store.pool,
            &runtime.config.git_socket,
            clock,
        );
        Ok(match self.retain_progress {
            Some(progress) => follower.with_progress(progress),
            None => follower,
        })
    }

    async fn prove_synced_ancestry(
        self,
        synced: &MainSync,
        context: &TaskContext,
    ) -> Result<(), AppError> {
        let scope = synced.scope();
        let follower = self.follower()?;
        self.waiting_for("prerequisite ancestry");
        let verified = async {
            selection::offer_ancestry(self.state, (&scope).into(), context, true)
                .await?
                .verify_or_refresh(&follower, &synced.head, None)
                .await
        }
        .await;
        match verified {
            Ok(_) => Ok(()),
            Err(wait) => {
                Err(
                    ancestry_wait(self.state, scope.project_id, context.revision.task_id, wait)
                        .await,
                )
            }
        }
    }

    fn repository(self) -> Repository {
        let b = &self.project.project.binding;
        Repository {
            id: b.repository_id,
            generation: b.repository_binding_generation,
        }
    }
    fn now(self) -> Result<u64, AppError> {
        u64::try_from((self.state.clock)().timestamp_millis())
            .map_err(|_| Failure(SourceFailure::InvalidObservation))
    }
    async fn admit(self) -> Result<(), AppError> {
        let Self {
            state,
            project,
            policy,
            ..
        } = self;
        let configured = super::config::effective::record(
            state,
            &state.store.pool,
            project.project.binding.project_id,
        )
        .await
        .map_err(|error| match error {
            AppError::Conflict(_) => Failure(SourceFailure::PolicyChanged),
            other => other,
        })?;
        if !policy.enabled
            || serde_json::to_value(policy).map_err(|_| AppError::Internal)?
                != serde_json::to_value(configured).map_err(|_| AppError::Internal)?
        {
            return Err(Failure(SourceFailure::PolicyChanged));
        }
        let binding = &project.project.binding;
        if !binding.enabled
            || project.project.revision == 0
            || project.node_id.is_nil()
            || binding.repository_id.is_nil()
            || binding.repository_binding_generation == 0
        {
            return Err(Failure(SourceFailure::BindingUnverified));
        }
        if !binding_current_at(project, self.now()?) {
            return Err(Failure(SourceFailure::BindingExpired));
        }
        Ok(())
    }
    async fn observe(
        self,
        fixed: Option<Fixed>,
        enrolled: bool,
        offer: Option<&TaskContext>,
    ) -> Result<Observation, AppError> {
        self.observe_source(fixed, enrolled, offer, None)
            .await
            .map(|observed| observed.source)
    }

    async fn observe_source(
        self,
        fixed: Option<Fixed>,
        enrolled: bool,
        offer: Option<&TaskContext>,
        recovered: Option<&RecoveredMain>,
    ) -> Result<OfferObservation, AppError> {
        self.waiting_for("source read capacity");
        let _permit = source_permit().await?;
        let mut renewed = None;
        if offer.is_some() && !binding_current_at(self.project, self.now()?) {
            renewed = Some(self.refresh_binding().await?);
        }
        let reader = Observer {
            project: renewed.as_ref().unwrap_or(self.project),
            ..self
        };
        reader.admit().await?;
        #[cfg(feature = "research_loops")]
        let fixed = match offer {
            Some(context) => selection::research_base(reader, context.revision.task_id)
                .await?
                .or(fixed),
            None => fixed,
        };
        let fixed = match (fixed, offer, recovered) {
            (Some(fixed), _, _) => Some(fixed),
            (None, Some(context), Some(recovered)) => {
                Some(reader.recovered_source(recovered, context).await?)
            }
            (None, Some(context), None) => reader.unpublished_fresh_source(context).await?,
            _ => None,
        };
        let mut selected = Selected::new(self.policy, fixed, reader.now()?);
        let object = selected.resolve(reader, enrolled, offer).await?;
        object
            .validate()
            .map_err(|_| Failure(SourceFailure::CommitMismatch))?;
        if object.format != ObjectFormat::Sha1 {
            return Err(Failure(SourceFailure::CommitMismatch));
        }
        // Enrollment selects the result path. A first offer on either path must
        // still prove the chosen base against its completed blockers.
        let object = selected.verify_ancestry(reader, offer, object).await?;
        selected.inspect(reader, &object).await?;
        if offer.is_some() && renewed.is_none() && !binding_current_at(self.project, self.now()?) {
            renewed = Some(self.refresh_binding().await?);
        }
        let reader = Observer::new(
            self.state,
            renewed.as_ref().unwrap_or(self.project),
            self.policy,
        );
        reader.admit().await?;
        let sync = if renewed.is_some() {
            selected.synced()?
        } else {
            None
        };
        let source = selected.observation(reader, object)?;
        let recovered_main = sync.map(|sync| RecoveredMain {
            sync,
            project_revision: source.admission.project_revision,
            policy: source.admission.policy.clone(),
        });
        Ok(OfferObservation {
            source,
            renewed_binding: renewed.map(Box::new),
            recovered_main,
        })
    }

    async fn refresh_binding(self) -> Result<FrozenProjectBinding, AppError> {
        self.waiting_for("project source binding");
        let renewed =
            crate::project_bindings::refresh_source_binding(self.state, self.project).await?;
        let policy = self.policy.artifact().map_err(|_| AppError::Internal)?;
        let mut conn = self
            .state
            .store
            .pool
            .acquire()
            .await
            .map_err(crate::error::db)?;
        fence_policy(self.state, &mut conn, self.policy.project_id, &policy).await?;
        Ok(renewed)
    }
}

async fn source_permit() -> Result<tokio::sync::OwnedSemaphorePermit, AppError> {
    let gate = &aq_machine_control::limits::SOURCE_READS;
    for delay in [50, 150] {
        if let Some(permit) = gate.enter() {
            return Ok(permit);
        }
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
    }
    gate.enter().ok_or(Failure(SourceFailure::ReadContention))
}

pub(super) fn binding_current_at(project: &FrozenProjectBinding, now: u64) -> bool {
    let proof = &project.binding_observation;
    now != 0 && (proof.observed_at_ms..proof.expires_at_ms).contains(&now)
}

/// A stored runtime entry (`project.execution.set`) wins over the vault entry
/// installed in `admission_source_policies`, so it is fenced first.
pub(super) async fn fence_policy(
    _state: &AppState,
    conn: &mut sqlx::PgConnection,
    project: Uuid,
    policy: &ArtifactRef,
) -> Result<(), AppError> {
    if let Some(stored) =
        super::config::effective::stored_record_locked(_state, conn, project).await?
    {
        if stored.artifact().map_err(|_| AppError::Internal)? != *policy {
            return Err(Failure(SourceFailure::PolicyChanged));
        }
        return Ok(());
    }
    let digest: Option<String> = sqlx::query_scalar(
        "SELECT policy_digest FROM admission_source_policies WHERE project_id=$1 FOR SHARE",
    )
    .bind(project)
    .fetch_optional(&mut *conn)
    .await
    .map_err(crate::error::db)?;
    if digest.as_deref() != Some(policy.digest.as_str()) {
        return Err(Failure(SourceFailure::PolicyChanged));
    }
    Ok(())
}

fn git_error(error: aq_delivery::DeliveryError) -> AppError {
    Failure(aq_delivery::main_sync::source_failure(&error))
}

fn fixed_main(synced: &MainSync) -> Result<Fixed, AppError> {
    Ok(Fixed {
        selection: Some(SourceSelection::NamedRef {
            reference: aq_admission::Label::new(synced.reference.clone())
                .map_err(|_| Failure(SourceFailure::InvalidObservation))?,
        }),
        hex: synced.head.clone(),
        retention_handle: synced.retention_handle,
        evidence: Some((
            "main_sync",
            serde_json::to_value(synced).map_err(|_| AppError::Internal)?,
        )),
        recovery: None,
    })
}

mod default_branch_checks;

pub async fn follow_main(state: AppState, stop: tokio::sync::watch::Receiver<bool>) {
    default_branch_checks::follow(state, stop).await;
}

/// Resolve the actual configured repository's logical identity, never a path or
/// guessed UUID alias. The export owner subsequently verifies the exact name.
pub(crate) async fn repository_identity(
    state: &AppState,
    repository: Uuid,
    generation: u64,
) -> Result<String, AppError> {
    let value = read(
        state,
        Repository {
            id: repository,
            generation,
        },
        "repo.show",
        json!({}),
    )
    .await?;
    aq_delivery::source_checks::repository_identity(&value, repository, generation)
        .ok_or(Failure(SourceFailure::BindingUnverified))
}
fn resolve_ref(
    v: &Value,
    reference: &str,
    generation: u64,
    now: u64,
) -> Result<ObjectId, AppError> {
    let hex = aq_delivery::source_checks::resolve_ref(v, reference, generation, now);
    Ok(ObjectId {
        format: ObjectFormat::Sha1,
        hex: hex.ok_or(Failure(SourceFailure::InvalidObservation))?,
    })
}
mod recovery;
pub(crate) use recovery::export_lost as retained_export_lost;

/// Task b56041f3: the retained source a refused replacement (or handoff successor) read
/// selected, by its exact ids: the predecessor, the commit, the handle that should hold it, the
/// handle AQ retains it again under and the predecessor's task branch. A branch that cannot be
/// read is left out; the refusal still names the rest.
pub(crate) async fn named_retained(
    state: &AppState,
    predecessor: Uuid,
    commit: &str,
    retention_handle: Uuid,
    recovery_handle: Option<Uuid>,
) -> aq_role_settings::refusals::RetainedSource {
    let task_ref = recovery::task_ref(state, predecessor).await.ok().flatten();
    aq_role_settings::refusals::RetainedSource {
        predecessor,
        commit: commit.to_owned(),
        retention_handle,
        recovery_handle,
        task_ref,
    }
}
mod selection;
use selection::Selected;
mod ownership;
pub(super) use ownership::retain_for;
pub use ownership::{retain_admission, validate_body, validate_stored_body};
