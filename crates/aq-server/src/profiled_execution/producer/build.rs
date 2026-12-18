//! Assemble only from real owned observations/decisions and retained bytes.
use super::{
    artifacts::{ArtifactBody, RetainedSet, canonical, reference},
    compose::Compiled,
    now, on_heap, refused, refused_validation, startup,
};
use crate::{
    AppState,
    agent_access::scheduling::{ReadyPage, TaskContext},
    error::AppError,
    execution::profiled::{Effects, ProfiledState, Retention, Status, Stop},
    intelligence::resolver::Decision,
    profiled_execution::{
        artifacts::OwnerKind, registration::RegisteredRuntime, source::Observation,
    },
};
use aq_admission::{
    ArtifactKind, ArtifactRef, Digest, SourceSelection, TaskRevision, Text,
    execution_spec::ProfiledExecutionSpec,
    outcome::{Criterion, ExpectedOutcomeDefinition, OutcomeKind, SourceAnchor},
    startup::NativeOffer,
    transport::{DeliveryClock, Feature, OfferedLaunch},
};
use aq_selection::ResolvedSelection;
use aq_session_protocol as wire;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;
pub struct Built {
    pub runtime: RegisteredRuntime,
    pub native: NativeOffer,
    pub spec: ProfiledExecutionSpec,
    pub state: ProfiledState,
    pub retained: RetainedSet,
    pub graph_profile: Value,
    pub work_kind: Option<String>,
    pub context: Value,
    pub read_provenance: super::observation::ReadProvenance,
    pub source: Observation,
    pub decision: Decision,
    pub deadline: u64,
    pub supports_git_author: bool,
    pub workspace: crate::task_workspace_resume::Scope,
    /// Spec 0016 §5.2: recorded with the attempt and served by `/v1/git/grants`.
    pub git: Option<aq_delivery::git_grant::GitGrant>,
    pub policy_retry_pin: Option<Digest>,
}
fn scope(p: &aq_session_api::Permission) -> Result<wire::Scope, AppError> {
    Ok(wire::Scope {
        operation: Text::new(&p.operation).map_err(|_| refused("permission operation text"))?,
        resource: Text::new(&p.scope_reference).map_err(|_| refused("permission scope text"))?,
    })
}
/// Offer capabilities; `[2..]` is the manifest's harness list, which carries
/// exactly one confinement capability for the frozen confinement mode.
fn capabilities(mode: aq_selection::ConfinementMode) -> Result<Vec<wire::Capability>, AppError> {
    [
        "aq.profiled-launch",
        "aq.terminal",
        "aq.harness.startup-context",
        mode.capability(),
        "aq.harness.stop",
    ]
    .into_iter()
    .map(|id| {
        Ok(wire::Capability {
            id: Text::new(id).map_err(|_| refused("capability id text"))?,
            version: 1,
        })
    })
    .collect()
}
fn criteria(context: &Value, task: Uuid) -> Result<Vec<Criterion>, AppError> {
    let root = context["nodes"]
        .as_array()
        .and_then(|a| a.iter().find(|n| n["id"] == task.to_string()))
        .ok_or_else(|| refused("root task missing from context"))?;
    let acceptance = root["acceptance_criteria"]
        .as_str()
        .ok_or_else(|| refused("task acceptance criteria missing"))?;
    let body = if acceptance.trim().is_empty() {
        root["body"]
            .as_str()
            .ok_or_else(|| refused("task body missing"))?
    } else {
        acceptance
    };
    if body.trim().is_empty() || body.len() > 16384 {
        return Err(refused("task criterion blank or oversized"));
    }
    let mut result = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let mut end = rest.len().min(8192);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        result.push(Criterion {
            id: aq_admission::Label::new(format!("authorized-task-text-{}", result.len() + 1))
                .map_err(|_| refused("criterion label"))?,
            text: rest[..end].into(),
        });
        rest = &rest[end..];
    }
    Ok(result)
}
/// The manifest's profile references and their retained bodies, on the
/// unchanged wire (spec 0014 §8 renames the fields with the protocol):
/// `catalog` is the role snapshot, and `agent_profile`, `intelligence_profile`
/// and `execution_profile` are the role, the level and the execution profile
/// by document id, each versioned by the snapshot digest.
struct Profiles {
    catalog: ArtifactRef,
    role: ArtifactRef,
    intelligence: ArtifactRef,
    execution: ArtifactRef,
}
async fn snapshot_definitions(
    state: &AppState,
    set: &mut RetainedSet,
    compiled: &Compiled,
) -> Result<Profiles, AppError> {
    let snapshot = &compiled.snapshot;
    let launch = compiled.launch()?;
    let bytes = snapshot.canonical_bytes();
    let catalog = ArtifactRef {
        id: Text::new("aq.role-snapshot").map_err(|_| refused("role snapshot id"))?,
        version: Text::new(snapshot.digest()).map_err(|_| refused("role snapshot version"))?,
        digest: Digest::of(bytes),
    };
    let artifact_body = ArtifactBody::new(ArtifactKind::Definition, catalog.clone(), bytes);
    set.retain(state, OwnerKind::Catalog, artifact_body).await?;
    // The execution profile keeps the confinement object the worker's mirror
    // of it reads (`permit_container`, `require_native`, `require_container`).
    let mut execution = serde_json::to_value(launch.execution).map_err(|_| AppError::Internal)?;
    execution["confinement"] =
        serde_json::to_value(launch.execution.confinement.execution_confinement())
            .map_err(|_| AppError::Internal)?;
    // The level carries the selection policy in effect for this launch, so
    // everything after launch reads it from the attempt's own retained body.
    let mut intelligence =
        serde_json::to_value(launch.intelligence).map_err(|_| AppError::Internal)?;
    intelligence["selection_policy"] =
        serde_json::to_value(&launch.selection_policy).map_err(|_| AppError::Internal)?;
    let mut out = Vec::new();
    for (kind, id, value) in [
        (
            "role",
            &launch.role.id,
            serde_json::to_value(launch.role).map_err(|_| AppError::Internal)?,
        ),
        ("intelligence", &launch.intelligence.id, intelligence),
        ("execution", &launch.execution.id, execution),
    ] {
        let bytes = canonical(&value)?;
        let r = ArtifactRef {
            id: Text::new(format!("{kind}:{id}")).map_err(|_| refused("definition id"))?,
            version: Text::new(snapshot.digest()).map_err(|_| refused("definition version"))?,
            digest: Digest::of(&bytes),
        };
        let artifact_body = ArtifactBody::new(ArtifactKind::Definition, r.clone(), &bytes);
        set.retain(state, OwnerKind::Catalog, artifact_body).await?;
        out.push(r);
    }
    let [role, intelligence, execution] = <[ArtifactRef; 3]>::try_from(out)
        .map_err(|_| refused("role/intelligence/execution definition count"))?;
    Ok(Profiles {
        catalog,
        role,
        intelligence,
        execution,
    })
}
pub struct Assembly<'a> {
    pub stage: Uuid,
    pub state: &'a AppState,
    pub runtime: &'a RegisteredRuntime,
    pub compiled: Compiled,
    pub decision: Decision,
    pub task: &'a TaskRevision,
    pub context: &'a TaskContext,
    pub ready: &'a ReadyPage,
    pub source: Observation,
    pub source_operation: Uuid,
    pub logical_identity: &'a str,
    pub generation: u64,
    pub enrolled: bool,
    pub supports_git_author: bool,
    pub workspace: crate::task_workspace_resume::Scope,
    pub git: Option<aq_delivery::git_grant::GitGrant>,
}
/// Re-derives the frozen confinement mode from the selection's placement facts
/// and the role's execution profile.
fn confinement_mode(
    compiled: &Compiled,
    decision: &Decision,
    harness: &aq_selection::InstalledHarness,
) -> Result<aq_selection::ConfinementMode, AppError> {
    let confinement = compiled
        .launch()?
        .execution
        .confinement
        .execution_confinement();
    aq_selection::admit_confinement(decision.inputs.placement.as_ref(), &confinement, harness)
        .map_err(|_| refused("selected confinement admission"))
}
pub(super) async fn checkout(
    state: &AppState,
    compiled: &Compiled,
    source: &Observation,
    task: &TaskRevision,
    workspace: &crate::task_workspace_resume::Scope,
    generation: u64,
    enrolled: bool,
) -> Result<
    (
        crate::task_workspace_resume::Scope,
        Option<aq_delivery::git_grant::GitGrant>,
    ),
    AppError,
> {
    let mut workspace = workspace.clone();
    // The persisted grant and the review requirement are published together.
    let mut git = if enrolled {
        #[cfg(feature = "research_loops")]
        if let Some(base_task) = aq_research::base::Origin::from_observation(&source.bytes)
            .and_then(|base| base.pushed_from)
        {
            let retention = state
                .source_retention
                .as_ref()
                .ok_or_else(|| refused("source retention unavailable"))?;
            let current = aq_delivery::git_grant::base_task_ref_matches(
                &retention.config.git_socket,
                &source.admission,
                base_task,
            )
            .await;
            if !matches!(current, Ok(true)) {
                return Err(refused("research base task ref unavailable or moved"));
            }
        }
        Some(super::super::git_grant::offer(state, source, task.task_id).await?)
    } else {
        None
    };
    let project = &compiled.frozen.project.binding;
    let returned = if let Some(grant) = &mut git {
        let main_ref = project
            .publication
            .as_ref()
            .map_or("refs/heads/main", |p| p.target.as_str());
        super::super::git_grant::workspaces::extensions::prepare_return(
            state,
            source,
            task.task_id,
            main_ref,
            grant,
        )
        .await?
    } else {
        None
    };
    let sources: Vec<super::super::git_grant::workspaces::Source> =
        serde_json::from_value(workspace.evidence["sources"].clone())
            .map_err(|_| refused("workspace source identities"))?;
    workspace.extensions = super::super::git_grant::workspaces::extensions::discover(
        state,
        source,
        git.as_ref(),
        &sources,
        generation as i64,
        task.task_id,
    )
    .await?;
    workspace.extensions.returned = returned;
    if workspace.extensions.has_resources() {
        workspace.requires_workspace = true;
    }
    Ok((workspace, git))
}

pub async fn assemble(input: Assembly<'_>) -> Result<Built, AppError> {
    let Assembly {
        stage,
        state,
        runtime,
        mut compiled,
        decision,
        task,
        context,
        ready,
        source,
        source_operation,
        logical_identity,
        generation,
        enrolled,
        supports_git_author,
        mut workspace,
        git,
    } = input;
    let selected: &ResolvedSelection = decision
        .outcome
        .resolved
        .as_ref()
        .ok_or_else(|| refused("selection unresolved"))?;
    if (decision.inputs.budget.attempts_started != 0 && decision.inputs.replacement.is_none())
        || decision
            .inputs
            .project
            .ceilings
            .require_hard_cost_enforcement
    {
        return Err(refused(
            "replacement budget or hard cost enforcement unsupported",
        ));
    }
    // A named ref is admitted as the exact commit it resolved to at offer time:
    // that commit is frozen into the export operation key, and the workflow
    // refuses an admission whose commit differs from the export's base (D1:
    // a ref-following project source; also a replacement on a fresh base).
    // Anything else stays refused.
    if let SourceSelection::NamedRef { .. } = &source.admission.selection
        && source.admission.resolved_object.format != aq_admission::ObjectFormat::Sha1
    {
        return Err(refused("named-ref source must resolve to SHA-1"));
    }
    let index = compiled
        .prepared
        .iter()
        .position(|p| p.launch.digest == selected.choice.launch_digest)
        .ok_or_else(|| refused("selected launch missing from prepared set"))?;
    let prepared = compiled.prepared.swap_remove(index);
    let policy = prepared.policy.clone();
    #[cfg_attr(feature = "project_environments", allow(unused_variables))]
    let configuration = state
        .config
        .profiled_execution
        .as_ref()
        .ok_or_else(|| refused("profiled configuration missing"))?;
    let (counted, renderer) =
        crate::profiled_execution::context_budget::count(&prepared.startup, selected)
            .map_err(|_| refused("startup context budget count"))?;
    let until = (now(state)? / 86_400_000)
        .checked_add(8)
        .and_then(|n| n.checked_mul(86_400_000))
        .ok_or_else(|| refused("retention deadline overflow"))?;
    let mut set = RetainedSet::new(source.admission.project_id, until);
    let harness = decision
        .inputs
        .node
        .harnesses
        .iter()
        .find(|h| {
            h.harness == selected.choice.harness
                && h.cli_version == selected.choice.cli_version
                && h.adapter == selected.choice.adapter
                && h.environment == selected.choice.environment
        })
        .ok_or_else(|| refused("selected harness missing from project policy"))?;
    let mut needed = vec![
        runtime.runtime.clone(),
        runtime.qualification.clone(),
        harness.qualification.clone(),
        selected.choice.adapter.clone(),
        selected.choice.environment.clone(),
    ];
    if !selected.choice.is_local_ollama() {
        needed.push(selected.choice.credential_profile.clone());
    }
    let project = &compiled.frozen.project.binding;
    let validation = ArtifactRef {
        id: Text::new(&project.policy.identity).map_err(|_| refused("project policy id"))?,
        version: Text::new(&project.policy.revision)
            .map_err(|_| refused("project policy revision"))?,
        digest: serde_json::from_value(json!(project.policy.digest))
            .map_err(|_| refused("project policy digest"))?,
    };
    let validation_only = !needed.contains(&validation);
    needed.push(validation.clone());
    let mut unique = Vec::new();
    let mut keys = BTreeSet::new();
    for r in needed {
        if keys.insert((r.id.clone(), r.version.clone())) {
            unique.push(r);
        } else if unique
            .iter()
            .any(|old: &ArtifactRef| old.id == r.id && old.version == r.version && old != &r)
        {
            return Err(refused("conflicting definition with same id/version"));
        }
    }
    let node = match selected.target {
        aq_selection::ExecutionTarget::Worker { node_id, boot_id } => (node_id, boot_id),
        _ => return Err(refused("selection target must be worker")),
    };
    let attempt_id = Uuid::new_v5(
        &source_operation,
        &canonical(&(decision.decision_id, node, generation))?,
    );
<<<<<<< HEAD
=======
    // The persisted grant and the review requirement are published together.
    let git = if enrolled {
        #[cfg(feature = "research_loops")]
        if let Some(base_task) = aq_research::base::Origin::from_observation(&source.bytes)
            .and_then(|base| base.pushed_from)
        {
            let retention = state
                .source_retention
                .as_ref()
                .ok_or_else(|| refused("source retention unavailable"))?;
            let current = aq_delivery::git_grant::base_task_ref_matches(
                &retention.config.git_socket,
                &source.admission,
                base_task,
            )
            .await;
            if !matches!(current, Ok(true)) {
                return Err(refused("research base task ref unavailable or moved"));
            }
        }
        Some(super::super::git_grant::offer(state, &source, task.task_id, attempt_id).await?)
    } else {
        None
    };
    let ready_node = ready
        .items
        .iter()
        .find(|r| &r.revision == task)
        .map(|r| &r.node)
        .ok_or_else(|| refused("ready task metadata missing"))?;
    let optional_history = workspace.history.optional_history;
    workspace.history = match super::super::git_grant::history::offer(
        state,
        &source,
        ready_node,
        &compiled.effective,
        workspace.read_only_git && git.is_some(),
    )
    .await
    {
        Ok(history) => history,
        Err(tool) => {
            let reason = aq_role_settings::refusals::OfferRefusal::RouteToolUnavailable { tool };
            return Err(crate::role_settings::offer_refused(
                state,
                task.task_id,
                source.admission.project_id,
                &reason,
            )
            .await);
        }
    };
    workspace.history.optional_history = optional_history;
    {
        let sources: Vec<super::super::git_grant::workspaces::Source> =
            serde_json::from_value(workspace.evidence["sources"].clone())
                .map_err(|_| refused("workspace source identities"))?;
        workspace.extensions = super::super::git_grant::workspaces::extensions::discover(
            state,
            &source,
            git.as_ref(),
            &sources,
            generation as i64,
            task.task_id,
        )
        .await?;
        if workspace.extensions.has_resources() {
            workspace.requires_workspace = true;
        }
    }
>>>>>>> refs/remotes/central/main
    let policy_retry_pin = if let Some((input, pin)) = &compiled.policy_retry {
        if git
            .as_ref()
            .is_some_and(|grant| !input.accepts_checkout(grant.lease.as_deref(), &grant.base))
        {
            return Err(AppError::Conflict(
                super::super::policy_retry::MISMATCH.into(),
            ));
        }
        Some(pin.clone())
    } else {
        None
    };
    #[cfg(feature = "project_environments")]
    let catalog = super::super::definitions::catalog(state, &state.store.pool).await?;
    #[cfg(feature = "project_environments")]
    let generated = super::super::definitions::with_generated(state, &[]);
    #[cfg(feature = "project_environments")]
    let body = |r: &ArtifactRef| {
        let mut bodies = generated.iter();
        (catalog.definition(r)).or_else(|| bodies.find(|d| d.artifact() == r).map(|d| d.body()))
    };
    #[cfg(not(feature = "project_environments"))]
    let all = super::super::definitions::with_generated(state, &configuration.definition_bodies);
    #[cfg(not(feature = "project_environments"))]
    let body = |r: &ArtifactRef| {
        let mut bodies = all.iter();
        bodies.find(|d| d.artifact() == r).map(|d| d.body())
    };
    // Dashboard v1 pins its validation policy to the exact public ceilings.
    // Resolve it only for the current delivery enrollment, never for any
    // other required artifact or for non-delivery settlement.
    let dashboard = if enrolled
        && validation_only
        && body(&validation).is_none()
        && let Some(bytes) = aq_delivery::repository_onboarding::projects::validation_body(
            project.project_id,
            project.repository_id,
            &validation,
            &project.ceilings,
        )
        && aq_delivery::project_execution::enrolled(&state.store.pool, Some(project.project_id))
            .await
            .map_err(crate::error::db)?
            .contains(&project.project_id)
    {
        Some(bytes)
    } else {
        None
    };
    let body =
        |r: &ArtifactRef| body(r).or_else(|| dashboard.as_deref().filter(|_| *r == validation));
    let review = if enrolled {
        aq_admission::outcome::ReviewRequirement::PolicyActor
    } else {
        let review = body(&validation).map(super::super::settlement::review_requirement);
        review.ok_or_else(|| refused("review policy unavailable"))?
    };
    // Check every required actual body before writing any retained artifact.
    let definitions = (unique.iter())
        .map(|r| {
            body(r)
                .map(|b| (r, b))
                .ok_or_else(|| refused("required definition body missing"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let staged = aq_history_caps::offer_stage::open(
        &state.store.pool,
        stage,
        attempt_id,
        set.project,
        now(state)?,
    )
    .await
    .map_err(crate::error::db)?;
    set.stage = staged.then_some(stage);
    for (artifact, body) in definitions {
        on_heap(|| {
            let artifact_body =
                ArtifactBody::new(ArtifactKind::Definition, artifact.clone(), body.as_bytes());
            set.retain(state, OwnerKind::Composition, artifact_body)
        })
        .await?;
    }
    let profiles = on_heap(|| snapshot_definitions(state, &mut set, &compiled)).await?;
    let origin = startup::Origin {
        role: &compiled.role,
        task: compiled.projection.artifact.id.as_str(),
        thread: compiled.thread_identity.as_deref(),
        retry_evidence: if policy_retry_pin.is_some() {
            super::super::policy_retry::PROVENANCE
        } else {
            "aq.previous-delivery-check"
        },
    };
    let startup = on_heap(|| {
        startup::retain(
            state,
            &mut set,
            &prepared,
            &origin,
            &counted,
            &compiled.projection,
            &renderer,
        )
    })
    .await?;
    let mut modules = startup.modules;
    let policy_ref = policy
        .artifact()
        .map_err(|_| refused("graph policy artifact"))?;
    let policy_bytes = canonical(&policy)?;
    on_heap(|| {
        let artifact_body =
            ArtifactBody::new(ArtifactKind::Definition, policy_ref.clone(), &policy_bytes);
        set.retain(state, OwnerKind::Composition, artifact_body)
    })
    .await?;
    modules.push(policy_ref);
    // The accounting catalog entry of the selection, when there is one: the
    // worker derives its observation source identity from it.
    if let Some((module, bytes)) =
        crate::observations::catalog::effective_offer_module(state, &selected.choice)
            .await
            .map_err(|_| refused("accounting observation source module"))?
    {
        let (kind, owner) = (ArtifactKind::Definition, OwnerKind::Composition);
        on_heap(|| {
            let artifact_body = ArtifactBody::new(kind, module.clone(), &bytes);
            set.retain(state, owner, artifact_body)
        })
        .await?;
        modules.push(module);
    } else {
        // Visible in platform.diagnostics: the session will report
        // no_observation_source, and the worker only logs this at info.
        tracing::warn!(
            %attempt_id,
            provider = %selected.choice.provider,
            harness = %selected.choice.harness,
            "launch carries no observation source: the accounting catalog has no [[intelligence.accounting.sources]] entry for this provider and harness, so the session's observations are refused and stall detection cannot see its progress"
        );
    }
    let model = aq_profiles::ResolvedGraphModel {
        provider: selected.choice.provider.clone(),
        model: selected.choice.model.clone(),
        native_reasoning: selected.choice.native_reasoning.clone(),
    };
    let profile = policy
        .resolve_profile(
            &compiled.projection.context,
            aq_profiles::GraphProfileSelection {
                model: &model,
                role: &compiled.role,
                retry: &aq_profiles::GraphRetryBudget {
                    max_attempts: 1,
                    max_elapsed_ms: 5000,
                    initial_delay_ms: 1,
                    max_delay_ms: 1,
                },
            },
        )
        .map_err(|_| refused("effective graph profile generation"))?;
    let profile_bytes = canonical(&profile)?;
    let profile_ref = ArtifactRef {
        id: Text::new(
            profile["profile_id"]
                .as_str()
                .ok_or_else(|| refused("graph profile id missing"))?,
        )
        .map_err(|_| refused("graph profile id text"))?,
        version: Text::new(
            profile["revision"]
                .as_str()
                .ok_or_else(|| refused("graph profile revision missing"))?,
        )
        .map_err(|_| refused("graph profile revision text"))?,
        digest: Digest::of(&profile_bytes),
    };
    on_heap(|| {
        let artifact_body = ArtifactBody::new(
            ArtifactKind::Definition,
            profile_ref.clone(),
            &profile_bytes,
        );
        set.retain(state, OwnerKind::Composition, artifact_body)
    })
    .await?;
    let selection_bytes = canonical(selected)?;
    let selection_ref = reference("aq.sealed-selection", &selection_bytes)?;
    on_heap(|| {
        let artifact_body = ArtifactBody::new(
            ArtifactKind::Selection,
            selection_ref.clone(),
            &selection_bytes,
        );
        set.retain(state, OwnerKind::Selection, artifact_body)
    })
    .await?;
    let source_retention_id =
        Uuid::new_v5(&source_operation, &canonical(&(&source.artifact, until))?);
    let source_retained = on_heap(|| {
        crate::profiled_execution::source::retain_for(
            state,
            source_retention_id,
            &source,
            until,
            set.stage,
        )
    })
    .await?;
    if set.entries.len() >= 126
        || set
            .entries
            .iter()
            .any(|(_, r)| r.artifact.digest == source_retained.artifact.digest)
        || set
            .entries
            .iter()
            .try_fold(source_retained.bytes, |sum, (_, r)| {
                sum.checked_add(r.bytes)
            })
            .is_none_or(|n| n > 16_777_216)
    {
        return Err(refused("retained artifact size exceeds bound"));
    }
    set.entries.push((source_retention_id, source_retained));
    let session = wire::SessionIdentity::Remote {
        node_id: node.0,
        boot_id: node.1,
        attempt_id,
        assignment_generation: generation,
        session_id: Uuid::new_v5(&attempt_id, b"native-session-v1"),
    };
    let lifecycle = aq_lifecycle_api::Binding {
        project_id: project.project_id,
        task_id: task.task_id,
        lineage_id: aq_admission::transport::task_lineage_id(
            project.project_id,
            task.workspace_id,
            task.task_id,
        )
        .map_err(|_| refused("task lineage identity"))?,
        attempt_id,
        attempt_generation: generation,
        session: session.clone(),
    };
    let required_checks = if let Some(plan) = &compiled.integration {
        let validator = aq_delivery::local_integration::required_check().validator;
        set.retain(
            state,
            OwnerKind::Composition,
            ArtifactBody::new(
                ArtifactKind::Definition,
                validator,
                aq_delivery::local_integration::VALIDATOR,
            ),
        )
        .await?;
        plan.checks()
    } else {
        vec![]
    };
    let outcome = ExpectedOutcomeDefinition {
        schema_version: 1,
        kind: OutcomeKind::SourceChangeReviewed,
        project_id: project.project_id,
        project_revision: compiled.frozen.project.revision,
        task: task.clone(),
        source: SourceAnchor {
            repository_id: source.admission.repository_id,
            binding_generation: source.admission.repository_binding_generation,
            base: source.admission.resolved_object.clone(),
            artifact: source.artifact.clone(),
        },
        task_observation: compiled.projection.artifact.clone(),
        task_context: compiled.projection.artifact.clone(),
        inputs: vec![compiled.projection.artifact.clone()],
        acceptance_criteria: criteria(&compiled.projection.context, task.task_id)?,
        validation_policy: validation,
        review,
        required_checks,
    };
    outcome
        .validate()
        .map_err(|error| refused_validation("outcome.validate", error))?;
    let outcome_ref = outcome
        .artifact()
        .map_err(|error| refused_validation("outcome.artifact", error))?;
    let outcome_bytes = outcome
        .canonical_bytes()
        .map_err(|error| refused_validation("outcome.canonical_bytes", error))?;
    on_heap(|| {
        let artifact_body =
            ArtifactBody::new(ArtifactKind::Outcome, outcome_ref.clone(), &outcome_bytes);
        set.retain(state, OwnerKind::Outcome, artifact_body)
    })
    .await?;
    let spec = ProfiledExecutionSpec {
        schema_version: 1,
        lifecycle,
        project_revision: compiled.frozen.project.revision,
        task: task.clone(),
        source: source.admission.clone(),
        source_artifact: source.artifact.clone(),
        outcome_artifact: outcome_ref.clone(),
        graph_access_profile: profile_ref.clone(),
        task_observation: compiled.projection.artifact.clone(),
        task_context: compiled.projection.artifact.clone(),
        selection_digest: aq_selection::digest(selected).map_err(|_| AppError::Internal)?,
    };
    outcome
        .validate_against(&spec)
        .map_err(|error| refused_validation("outcome.validate_against", error))?;
    let spec_ref = spec
        .artifact()
        .map_err(|error| refused_validation("spec.artifact", error))?;
    let spec_bytes = spec
        .canonical_bytes()
        .map_err(|error| refused_validation("spec.canonical_bytes", error))?;
    on_heap(|| {
        let artifact_body =
            ArtifactBody::new(ArtifactKind::Composition, spec_ref.clone(), &spec_bytes);
        set.retain(state, OwnerKind::Composition, artifact_body)
    })
    .await?;
    let requested = (compiled.requested.iter())
        .map(scope)
        .collect::<Result<Vec<_>, _>>()?;
    let effective = (compiled.effective.iter())
        .map(scope)
        .collect::<Result<Vec<_>, _>>()?;
    // What the role asks for and the project's ceilings do not hold.
    let omissions = (compiled.requested.iter())
        .filter(|p| {
            !compiled
                .effective
                .iter()
                .any(|e| e.operation == p.operation && e.scope_reference == p.scope_reference)
        })
        .map(|p| {
            Text::new(format!("project_ceiling:{}", p.operation))
                .map_err(|_| refused("project ceiling permission text"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mode = confinement_mode(&compiled, &decision, harness)?;
    let required_caps = capabilities(mode)?;
    if workspace.extensions.has_resources() {
        workspace.extensions.require(&harness.capabilities)?;
        let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
        let registered =
            super::super::registration::admitted_runtime_locked(&mut tx, node.0, runtime.boot_id)
                .await?;
        workspace
            .extensions
            .require(&registered.request.capabilities)?;
        let qualified = configuration
            .qualified_runtimes
            .iter()
            .find(|q| q.runtime == runtime.runtime && q.qualification == runtime.qualification)
            .ok_or_else(|| refused("runtime qualification"))?;
        workspace.extensions.require(&qualified.capabilities)?;
        tx.commit().await.map_err(crate::error::db)?;
        let bytes = workspace.extensions.verify_objects(state).await?;
        if workspace.extensions.manifests().next().is_some() {
            workspace.extensions.source_bytes = Some(bytes);
        }
    }
    let spending_budget = project
        .ceilings
        .cost_limit_microunits
        .map(|limit| {
            Ok::<_, AppError>(wire::SpendingBudget {
                currency: Text::new(
                    project
                        .ceilings
                        .currency
                        .as_ref()
                        .ok_or_else(|| refused("spending budget currency missing"))?,
                )
                .map_err(|_| refused("spending budget currency text"))?,
                basis: wire::BudgetBasis::TaskCumulativeEstimatedCost,
                limit_microunits: limit,
            })
        })
        .transpose()?;
    let manifest = wire::LaunchManifest {
        schema_version: 1,
        catalog: profiles.catalog,
        modules,
        agent_profile: profiles.role,
        intelligence_profile: profiles.intelligence,
        execution_profile: profiles.execution,
        bindings: wire::LaunchBindings {
            session: session.clone(),
            project_id: project.project_id,
            project_revision: compiled.frozen.project.revision,
            graph_id: task.workspace_id,
            task_id: task.task_id,
            task_revision: task.version,
            attempt_id,
            assignment_generation: generation,
            source: source.artifact.clone(),
            outcome: outcome_ref,
            graph_access_profile: profile_ref.clone(),
        },
        model: wire::ModelSettings {
            provider: Text::new(&selected.choice.provider)
                .map_err(|_| refused("model provider text"))?,
            model: Text::new(&selected.choice.model).map_err(|_| refused("model name text"))?,
            reasoning: Text::new(&selected.choice.native_reasoning)
                .map_err(|_| refused("model reasoning text"))?,
            max_output_tokens: selected.choice.max_output_tokens,
            spending_budget,
        },
        harness: wire::HarnessSettings {
            harness: Text::new(&selected.choice.harness)
                .map_err(|_| refused("harness name text"))?,
            cli_version: Text::new(&selected.choice.cli_version)
                .map_err(|_| refused("harness CLI version text"))?,
            adapter: selected.choice.adapter.clone(),
            environment: selected.choice.environment.clone(),
            required_capabilities: required_caps[2..].to_vec(),
        },
        credentials: selected.choice.manifest_credentials(),
        permissions: wire::PermissionPlan {
            requested,
            effective: effective.clone(),
            required: effective,
            omissions,
        },
        context: startup.context,
        resources: wire::ResourceLimits {
            memory_bytes: selected.choice.resources.memory_bytes,
            cpu_millis: selected.choice.resources.cpu_millis,
            process_limit: selected.choice.resources.process_limit,
            wall_time_ms: selected.choice.resources.wall_time_ms,
            stop_grace_ms: 5000.min(selected.choice.resources.wall_time_ms),
        },
        terminal: wire::TerminalPolicy {
            host: wire::TerminalHost::Tmux,
            input_enabled: super::result_startup::for_adapter(state, &selected.choice.adapter)?
                .is_some_and(|reporting| reporting.interactive),
            max_input_bytes: 4096,
            max_pending_input_bytes: 32768,
            max_frame_bytes: 65536,
            replay_bytes: 1048576,
        },
        selection_explanation: selection_ref,
    };
    let binding = wire::LaunchBinding {
        schema_version: 1,
        session,
        offer_id: Uuid::new_v5(&attempt_id, b"native-offer-v1"),
        attempt_id,
        assignment_generation: generation,
        execution_spec_digest: spec_ref.digest,
        launch_manifest_digest: wire::canonical_digest(&manifest)
            .map_err(|_| refused("manifest canonical digest"))?,
        graph_access_profile_digest: profile_ref.digest.clone(),
    };
    let offer = wire::ProfiledOffer {
        binding,
        manifest,
        required_capabilities: required_caps,
    };
    let time = now(state)?;
    if !super::super::source::binding_current_at(&decision.project, time) {
        return Err(AppError::SourceObservation(
            aq_role_settings::refusals::SourceFailure::BindingExpired,
        ));
    }
    let deadline = [
        time.checked_add(30000)
            .ok_or_else(|| refused("offer deadline overflow"))?,
        source.admission.expires_at_ms,
        decision.project.binding_observation.expires_at_ms,
        selected.expires_at_ms,
        ready.stamp.expires_at_ms,
        context.stamp.expires_at_ms,
    ]
    .into_iter()
    .min()
    .ok_or_else(|| refused("offer deadline missing"))?;
    let native = NativeOffer {
        schema_version: 1,
        offered: OfferedLaunch {
            lifecycle_binding: spec.lifecycle.clone(),
            offer: offer.clone(),
            clock: DeliveryClock::new(time, deadline)
                .map_err(|_| refused("offer delivery clock"))?,
            reservation_ttl_ms: 120000,
            required_features: vec![
                Feature::ArtifactTransferV1,
                Feature::ServerMaterialV1,
                Feature::DurableHostJournalV1,
            ],
            artifacts: set.descriptors(),
        },
        startup: startup.descriptor,
    };
    native
        .validate()
        .map_err(|error| refused_validation("native.validate", error))?;
    spec.validate_retained(&offer, &native.offered.artifacts, time)
        .map_err(|error| refused_validation("spec.validate_retained", error))?;
    let source_binding = aq_worker_protocol::SourceBinding {
        repository_id: source.admission.repository_id,
        binding_generation: source.admission.repository_binding_generation,
        logical_identity: logical_identity.into(),
        base: aq_worker_protocol::ObjectId {
            algorithm: aq_worker_protocol::ObjectAlgorithm::Sha1,
            hex: source.admission.resolved_object.hex.clone(),
        },
    };
    let graph = aq_worker_protocol::GraphBinding {
        workspace_id: task.workspace_id,
        profile_id: profile["profile_id"]
            .as_str()
            .ok_or_else(|| refused("profile id missing from effective profile"))?
            .into(),
        profile_revision: profile["revision"]
            .as_str()
            .ok_or_else(|| refused("profile revision missing from effective profile"))?
            .into(),
        profile_digest: profile_ref.digest.as_str().into(),
        context_digest: compiled.projection.artifact.digest.as_str().into(),
    };
    let state_projection = ProfiledState {
        schema_version: 1,
        offer,
        status: Status::Offered,
        grant: None,
        execution_deadline_ms: None,
        source: source_binding,
        graph,
        cancellation_id: None,
        revoked: false,
        stop: Stop::Unknown,
        retention: Retention::Pending,
        effects: Effects::Unknown,
    };
    state_projection
        .validate()
        .map_err(|_| refused("profiled state projection"))?;
    let read_provenance = super::observation::ReadProvenance::capture(
        task,
        aq_profiled_state::native_offer::GraphReads { ready, context },
        compiled.projection.artifact.digest.clone(),
        time,
    )
    .map_err(|_| refused("offer read provenance"))?;
    Ok(Built {
        runtime: runtime.clone(),
        native,
        spec,
        state: state_projection,
        retained: set,
        graph_profile: profile,
        work_kind: compiled.work_kind,
        context: compiled.projection.context,
        read_provenance,
        source,
        decision,
        deadline,
        supports_git_author,
        workspace,
        git,
        policy_retry_pin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_selection::ConfinementMode::{Container, Native};

    #[test]
    fn manifest_carries_exactly_one_confinement_capability() {
        for (mode, want, other) in [
            (
                Native,
                wire::NATIVE_CONFINEMENT_CAPABILITY,
                wire::CONTAINER_CONFINEMENT_CAPABILITY,
            ),
            (
                Container,
                wire::CONTAINER_CONFINEMENT_CAPABILITY,
                wire::NATIVE_CONFINEMENT_CAPABILITY,
            ),
        ] {
            let caps = capabilities(mode).unwrap();
            let harness: Vec<&str> = caps[2..].iter().map(|c| c.id.as_str()).collect();
            assert_eq!(
                harness,
                ["aq.harness.startup-context", want, "aq.harness.stop"]
            );
            assert!(!harness.contains(&other));
            wire::require_capabilities(&caps[2..], &caps).unwrap();
        }
    }
}
