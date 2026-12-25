//! The only native initial-offer publisher. External reads/exports finish before
//! this transaction. It neither accepts preparation nor issues a grant.
use super::{build::Built, now, observation::StoredOffer, on_heap, refused};
use crate::{
    AppState,
    error::AppError,
    profiled_execution::{artifacts, registration, source, source_exports},
    source_retention::profiled_base::{RetentionObservation, VerifiedExport},
    worker_api::AuthenticatedNode,
};
use aq_profiled_state::{
    git_author::*,
    replacement_sql::{OWNER_QUESTION_PENDING, pending_owner_question, repins_retained},
};
use aq_role_settings::refusals::SourceFailure;
use aq_selection::ExecutionTarget;

use crate::error::db;
use uuid::Uuid;

pub(super) enum Outcome {
    Published(Box<OfferDelivery>),
    Expired,
    Unavailable,
    NeedsGitAuthor,
    #[cfg(feature = "project_environments")]
    HostedWorkspaceUnavailable,
    TaskBlocked(&'static str),
}

pub(super) async fn publish(
    state: &AppState,
    auth: &AuthenticatedNode,
    built: &Built,
    export: &source_exports::ReservedExport,
    fact: &VerifiedExport,
    inspection: &RetentionObservation,
    slot: u32,
) -> Result<Outcome, AppError> {
    let at = now(state)?;
    if !source::binding_current_at(&built.decision.project, at) {
        return Err(AppError::SourceObservation(SourceFailure::BindingExpired));
    }
    if at >= inspection.expires_at_ms() || at >= built.source.admission.expires_at_ms {
        return Err(AppError::SourceObservation(
            SourceFailure::ObservationExpired,
        ));
    }
    if at >= built.deadline {
        return Ok(Outcome::Expired);
    }
    let mut digests = built
        .native
        .offered
        .artifacts
        .iter()
        .map(|a| a.artifact.digest.clone())
        .collect::<std::collections::BTreeSet<_>>();
    if digests.len() != built.native.offered.artifacts.len()
        || !digests.insert(fact.manifest_digest().clone())
        || fact.bundle_bytes() == 0
        || !digests.insert(fact.bundle_digest().clone())
    {
        return Err(refused("source descriptor count/digest mismatch"));
    }
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query("SET LOCAL lock_timeout='2s'")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query("SET LOCAL statement_timeout='5s'")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    // Recheck stop/drain/availability after the poll's early gate.
    if !aq_machine_control::lock_publishing_node(&mut tx, auth.id()).await? {
        return Err(AppError::Busy);
    }
    if aq_machine_control::offer_hold(&mut tx, auth.id())
        .await
        .map_err(crate::machine_api::mapped)?
        .is_some()
    {
        return Ok(Outcome::Unavailable);
    }
    crate::worker_api::lock_current_node(&mut tx, auth).await?;
    let (node, boot) = match built.decision.inputs.node.target {
        ExecutionTarget::Worker { node_id, boot_id } => (node_id, boot_id),
        _ => return Err(refused("selection target must be worker")),
    };
    if node != auth.id() {
        return Err(refused("authenticated publication node mismatch"));
    }
    let runtime = registration::current_runtime_locked(state, &mut tx, node, boot).await?;
    if runtime.runtime != built.runtime.runtime
        || runtime.qualification != built.runtime.qualification
    {
        return Err(refused("runtime qualification changed"));
    }
    if let Some(code) = aq_machine_control::holds::gate(&mut tx, built.spec.task.task_id)
        .await
        .map_err(crate::machine_api::mapped)?
    {
        return Ok(Outcome::TaskBlocked(code));
    }
    let predecessor = built
        .decision
        .inputs
        .replacement
        .as_ref()
        .map(|r| r.predecessor_attempt_id);
    if let Some(code) =
        super::super::replacement::result_hold(&mut tx, built.spec.task.task_id, predecessor)
            .await?
    {
        return Ok(Outcome::TaskBlocked(code));
    }
    if !aq_human_work::cross_project::lock_task(&mut tx, built.spec.task.task_id)
        .await
        .map_err(db)?
    {
        return Ok(Outcome::Unavailable);
    }
    // SERIALIZABLE and the common task-claim index arbitrate schedulers.
    let slot_free = super::super::compute::free_locked(&mut tx, node, slot).await?;
    let task_held: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM execution_attempts WHERE holds_task AND task_id=$1)",
    )
    .bind(built.spec.task.task_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if !slot_free {
        // The slot was taken since the poll's early gate: no offer, no refusal.
        aq_machine_control::recent::forget(node).await;
        return Ok(Outcome::Unavailable);
    } else if task_held {
        return Err(refused("task already held"));
    }
    if pending_owner_question(&mut tx, built.spec.task.task_id, None)
        .await
        .map_err(|_| AppError::Internal)?
        .is_some()
    {
        return Ok(Outcome::TaskBlocked(OWNER_QUESTION_PENDING));
    }
    crate::intelligence::resolver::fence_for_offer(state, &mut tx, &built.decision)
        .await
        .map_err(|error| match error {
            AppError::Conflict(reason) if reason == "binding_observation_stale" => {
                AppError::SourceObservation(SourceFailure::BindingExpired)
            }
            AppError::Conflict(reason)
                if reason == "project_revision_changed" || reason == "project_absent" =>
            {
                AppError::SourceObservation(SourceFailure::BindingChanged)
            }
            other => other,
        })?;
    source::fence_policy(
        state,
        &mut tx,
        built.source.admission.project_id,
        &built.source.admission.policy,
    )
    .await?;
    // A project paused since the poll admits no new attempt.

    crate::project_bindings::pause::fence_not_paused(
        state,
        &mut tx,
        built.decision.project.project.binding.project_id,
    )
    .await?;
    if let Some(replacement) = &built.decision.inputs.replacement {
        let retained = super::super::replacement::retained_source_locked(
            &mut tx,
            built.spec.task.task_id,
            replacement.predecessor_attempt_id,
            &replacement.retained_source_receipt,
        )
        .await?;
        let shared = retained.token().request_digest() == export.request_digest()
            && retained.fact().canonical_bytes()? == fact.canonical_bytes()?;
        // Spec 0007: a handoff successor's own export of the saved commit, or a re-pin; or an
        // export of the configured source for a changed repository or stale base.
        // A fresh research export is authorized by its batch base evidence.
        let predecessor = replacement.predecessor_attempt_id;
        let checkpoint = crate::source_retention::lost_checkpoint(&mut tx, predecessor).await?;
        let reselected = matches!(
            built.source.admission.selection,
            aq_admission::SourceSelection::NamedRef { .. }
        ) || (
            export.request().repository_id,
            export.request().binding_generation,
        ) != (
            retained.token().request().repository_id,
            retained.token().request().binding_generation,
        );
        #[cfg(feature = "research_loops")]
        let reselected = reselected
            || aq_research::base::Origin::from_observation(&built.source.bytes)
                .is_some_and(|origin| origin.task == built.spec.task.task_id);
        if let Some(checkpoint) = checkpoint {
            if checkpoint.task_id != built.spec.task.task_id
                || !checkpoint.matches_export(export.request())
            {
                return Err(refused("replacement managed checkpoint pin mismatch"));
            }
        } else if !shared
            && !reselected
            && !super::super::handoff::export_is_handoff(&mut tx, predecessor, export.request())
                .await?
            && !repins_retained(&mut tx, predecessor, export.request()).await?
        {
            return Err(refused("replacement source pin mismatch"));
        }
    }
    if crate::checkpoint_feedback::recovery::blocks_replacement(&mut tx, built.spec.task.task_id)
        .await?
    {
        return Ok(Outcome::TaskBlocked(
            crate::checkpoint_feedback::recovery::BLOCKED,
        ));
    }
    let expected_generation=sqlx::query_scalar::<_,Option<i64>>("SELECT max(COALESCE((state#>>'{offer,binding,assignment_generation}')::BIGINT,(state#>>'{offer,attempt,generation}')::BIGINT)) FROM execution_attempts WHERE task_id=$1").bind(built.spec.task.task_id).fetch_one(&mut *tx).await.map_err(db)?.unwrap_or(0).checked_add(1).ok_or_else(|| refused("assignment generation overflow"))?;
    let binding = &built.state.offer.binding;
    if expected_generation as u64 != binding.assignment_generation {
        return Err(refused("assignment generation changed"));
    }
    let m = &built.state.offer.manifest;
    let (project, workspace, task) = (
        m.bindings.project_id,
        m.bindings.graph_id,
        m.bindings.task_id,
    );
    #[cfg(feature = "project_environments")]
    {
        use crate::agent_access::human::graph_actions::needs;
        let version = i64::try_from(built.spec.task.version)
            .map_err(|_| refused("task version outside database range"))?;
        if aq_machine_control::task_needs::blocks_observation(&mut tx, (project, task, version))
            .await
            .map_err(db)?
        {
            return Ok(Outcome::TaskBlocked(needs::PENDING));
        }
    }
    let scope = crate::task_workspace_resume::scope(&mut tx, project, task).await?;
    if let Some(reason) = scope.blocker(true) {
        return Ok(Outcome::TaskBlocked(reason));
    }
    if scope.evidence != built.workspace.evidence {
        return Ok(Outcome::TaskBlocked(crate::task_workspace_resume::CHANGED));
    }
    #[cfg(feature = "project_environments")]
    if built.workspace.hosted_postgres
        && !crate::task_workspace_resume::hosted_template_ready(
            &mut *tx,
            node,
            boot,
            project,
            &m.harness.environment,
        )
        .await?
    {
        return Ok(Outcome::HostedWorkspaceUnavailable);
    }
    // Confirmation can land during assembly. Fence it inside publication
    // before recording a task or slot claim.
    let git_author = super::task_git_author(state, &mut *tx, project, workspace, task)
        .await?
        .map(|author| GitAuthor {
            name: author.name,
            email: author.email,
        });
    if git_author.is_some() && !built.supports_git_author {
        return Ok(Outcome::NeedsGitAuthor);
    }
    let time = now(state)?;
    built
        .read_provenance
        .validate_at(time)
        .map_err(|_| refused("offer read provenance"))?;
    if !source::binding_current_at(&built.decision.project, time) {
        return Err(AppError::SourceObservation(SourceFailure::BindingExpired));
    }
    if time >= built.deadline
        || !(built.source.admission.observed_at_ms..built.source.admission.expires_at_ms)
            .contains(&time)
        || !(inspection.observed_at_ms()..inspection.expires_at_ms()).contains(&time)
    {
        return Err(AppError::SourceObservation(
            SourceFailure::ObservationExpired,
        ));
    }
    // Final publication clock is sampled after locks, while absolute original
    // expiry is fixed. No persisted original is later retimed on replay.
    let mut native = built.native.clone();
    native.offered.clock = aq_admission::transport::DeliveryClock::new(time, built.deadline)
        .map_err(|error| super::refused_validation("publication delivery clock", error))?;
    let delivery = OfferDelivery {
        native,
        git_author,
        workspace_required: built.workspace.requires_workspace(),
    };
    let original = StoredOffer {
        schema_version: 1,
        read_provenance: built.read_provenance.clone(),
        native_offer: delivery.clone(),
    }
    .value()
    .map_err(|_| refused("stored original offer encoding"))?;
    let session_id = match binding.session {
        aq_session_protocol::SessionIdentity::Remote { session_id, .. } => session_id,
        _ => return Err(refused("launch session must be remote")),
    };
    // Freeze the budget anchor before the candidate's claim becomes latest.
    let integration_predecessor = if predecessor.is_none()
        && super::super::local_integration::owner_retry_ready(&mut tx, task).await?
    {
        aq_machine_control::owner_retry::predecessor(&mut tx, task)
            .await
            .map_err(|_| AppError::Internal)?
    } else {
        predecessor
    };
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,kind,state) VALUES($1,$2,$3,$4,$5,'profiled_v1',$6)").bind(binding.attempt_id).bind(built.spec.task.task_id).bind(node).bind(binding.offer_id).bind(session_id).bind(serde_json::to_value(&built.state).map_err(|_|AppError::Internal)?).execute(&mut *tx).await.map_err(db)?;
    match super::super::local_integration::bind(
        &mut tx,
        task,
        binding.attempt_id,
        integration_predecessor,
    )
    .await
    {
        Err(AppError::Conflict(reason))
            if reason == super::super::local_integration::ATTEMPT_CONFLICT =>
        {
            // Roll back the candidate attempt and let assembly skip this task,
            // freeing this node slot to consider other ready work.
            return Ok(Outcome::TaskBlocked(
                super::super::local_integration::ATTEMPT_CONFLICT,
            ));
        }
        result => result?,
    }
    crate::task_workspace_resume::freeze(&mut tx, binding.attempt_id, built.workspace.clone())
        .await?;
    if let Some(git) = &built.git {
        let record = aq_delivery::git_grant::record_locked(&mut tx, binding.attempt_id, git);
        record.await.map_err(|_| refused("Git grant recording"))?;
    }
    let observation_id = Uuid::new_v5(&binding.attempt_id, b"native-source-admission-v1");
    let source = &built.source.admission;
    let policy_revision: i64 = source
        .policy
        .version
        .as_str()
        .parse()
        .map_err(|_| refused("source policy revision"))?;
    sqlx::query("INSERT INTO admission_source_observations(observation_id,project_id,source_policy_revision,observation,observed_at_ms,expires_at_ms) VALUES($1,$2,$3,$4,$5,$6)")
        .bind(observation_id).bind(source.project_id).bind(policy_revision)
        .bind(serde_json::to_value(source).map_err(|_|AppError::Internal)?)
        .bind(source.observed_at_ms as i64).bind(source.expires_at_ms as i64)
        .execute(&mut *tx).await.map_err(db)?;
    // Catalog 2.13.0 `attempt_input_revision`: what the task gave this attempt.
    let tracked: bool =
        sqlx::query_scalar("SELECT value::int >= $1 FROM meta WHERE key='state_format_version'")
            .bind(aq_playbook_domain::delivery_input::INPUT_REVISION_FORMAT as i32)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
    let input = if tracked {
        let task_id = built.spec.task.task_id;
        let root = (built.context["nodes"].as_array().into_iter().flatten())
            .find(|n| n["id"] == task_id.to_string())
            .ok_or_else(|| refused("root task missing from context"))?;
        let blockers = aq_playbook_domain::delivery_input::blockers(&built.context, task_id);
        let input = aq_playbook_domain::delivery_input::revision(&mut tx, task_id, root, &blockers);
        Some(input.await.map_err(|_| AppError::Internal)?)
    } else {
        None
    };
    let columns = if tracked {
        ",input_revision) VALUES("
    } else {
        ") VALUES("
    };
    let values = if tracked { ",$12)" } else { ")" };
    let insert = format!(
        "INSERT INTO profiled_launches(attempt_id,decision_id,source_observation_id,launch_binding,launch_manifest,manifest_digest,execution_spec,execution_spec_digest,graph_task_observation,source_binding,offer_expires_at_ms{columns}$1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11{values}"
    );
    let mut launch = sqlx::query(&insert)
        .bind(binding.attempt_id)
        .bind(built.decision.decision_id)
        .bind(observation_id)
        .bind(serde_json::to_value(binding).map_err(|_| AppError::Internal)?)
        .bind(serde_json::to_value(&built.state.offer.manifest).map_err(|_| AppError::Internal)?)
        .bind(binding.launch_manifest_digest.as_str())
        .bind(serde_json::to_value(&built.spec).map_err(|_| AppError::Internal)?)
        .bind(binding.execution_spec_digest.as_str())
        .bind(original)
        .bind(serde_json::to_value(&built.state.source).map_err(|_| AppError::Internal)?)
        .bind(built.deadline as i64);
    if let Some(input) = input {
        launch = launch.bind(input);
    }
    launch.execute(&mut *tx).await.map_err(db)?;
    let selection = built
        .decision
        .outcome
        .resolved
        .as_ref()
        .ok_or_else(|| refused("selection unresolved"))?;
    sqlx::query("INSERT INTO intelligence_attempt_selections(attempt_id,selection_digest,selection) VALUES($1,$2,$3)").bind(binding.attempt_id).bind(aq_selection::digest(selection).map_err(|_|AppError::Internal)?.as_str()).bind(serde_json::to_value(selection).map_err(|_|AppError::Internal)?).execute(&mut *tx).await.map_err(db)?;
    // Spec 0014 §7.1: what the attempt ran with is part of its record, and
    // its snapshot stays while the record does.
    if crate::role_settings::tables(state) {
        let ran_with = aq_role_settings::attempts::RanWith {
            role: built.decision.project.role.clone(),
            level: built.decision.project.intelligence_profile.clone(),
            provider: selection.choice.provider.clone(),
            model: selection.choice.model.clone(),
            reasoning: selection.choice.native_reasoning.clone(),
            harness: selection.choice.harness.clone(),
            execution_profile: built.decision.project.execution_profile.clone(),
            snapshot_digest: Some(built.decision.project.snapshot_digest.clone()),
        };
        aq_role_settings::attempts::record(&mut tx, binding.attempt_id, &ran_with)
            .await
            .map_err(crate::role_settings::error)?;
    }
    let hot = crate::execution::authority::hot::HotState::from_compat(&built.state)
        .map_err(|_| refused("hot authority projection"))?;
    sqlx::query("INSERT INTO profiled_authority_hot(attempt_id,state,record_revision,authority_revision,grant_revision) VALUES($1,$2,1,1,0)").bind(binding.attempt_id).bind(serde_json::to_value(hot).map_err(|_|AppError::Internal)?).execute(&mut *tx).await.map_err(db)?;
    let ids = built
        .retained
        .entries
        .iter()
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();
    let scope = artifacts::LinkScope::new(
        binding.attempt_id,
        built.source.admission.project_id,
        time..built.retained.until,
    );
    let linked = artifacts::link_locked(&mut tx, scope, &ids).await?;
    if canonical_descriptors(&linked)? != canonical_descriptors(&delivery.native.offered.artifacts)?
    {
        return Err(refused("linked artifact descriptors mismatch"));
    }
    on_heap(|| {
        source_exports::link_locked(
            state,
            &mut tx,
            &binding.session,
            source_exports::LinkEvidence::new(export, fact, inspection),
        )
    })
    .await?;
    let effective: Vec<_> = m
        .permissions
        .effective
        .iter()
        .map(|p| (p.operation.as_str(), p.resource.as_str()))
        .collect();
    let grants = crate::agent_access::grant_check::resolve_native(
        &mut tx,
        state,
        &effective,
        project,
        task,
        built.work_kind.as_deref(),
    );
    let grants = grants.await.map_err(db)?;
    on_heap(|| {
        crate::agent_access::native_binding::seal_locked(
            state,
            &mut tx,
            &binding.session,
            &built.graph_profile,
            &built.context,
            &grants,
        )
    })
    .await?;
    let end = now(state)?;
    super::load_original_offer_locked(&mut tx, binding.attempt_id).await?;
    super::super::closure::history::for_attempt_locked(&mut tx, binding).await?;
    aq_machine_control::slots::assign(&mut tx, binding.attempt_id, node, slot)
        .await
        .map_err(crate::machine_api::mapped)?;
    // H5: the successor of a released suspended predecessor is the only one
    // that can receive its continuation.
    if let Some(replacement) = &built.decision.inputs.replacement {
        crate::hibernation::bind_successor_locked(
            &mut tx,
            replacement.predecessor_attempt_id,
            binding.attempt_id,
            end,
        )
        .await?;
    }
    // At this point the task and compatible slot passed publication's gates.
    // Keep the episode local to the transaction so a rollback cannot qualify.
    let end = now(state)?;
    if !source::binding_current_at(&built.decision.project, end) {
        return Err(AppError::SourceObservation(SourceFailure::BindingExpired));
    }
    if end >= built.deadline
        || end >= inspection.expires_at_ms()
        || end >= built.source.admission.expires_at_ms
    {
        return Err(AppError::SourceObservation(
            SourceFailure::ObservationExpired,
        ));
    }
    let capture = state.store.scheduling_diagnostics.as_ref();
    let eligible = capture.map(|_| end as i64);
    tx.commit().await.map_err(db)?;
    if let Some((capture, eligible)) = capture.zip(eligible) {
        let claimed = (state.clock)().timestamp_millis();
        let expires = built
            .deadline
            .min(inspection.expires_at_ms())
            .min(built.source.admission.expires_at_ms)
            .min(built.decision.inputs.node.expires_at_ms)
            .min(built.read_provenance.ready_expires_at_ms)
            .min(built.read_provenance.context_expires_at_ms);
        if eligible >= time as i64 && (claimed as u64) < expires {
            capture.claim(
                binding.attempt_id,
                task,
                binding.assignment_generation,
                eligible,
                claimed,
            );
        }
    }
    Ok(Outcome::Published(Box::new(delivery)))
}

fn canonical_descriptors(
    descriptors: &[aq_admission::RetainedArtifact],
) -> Result<Vec<Vec<u8>>, AppError> {
    let mut bytes = descriptors
        .iter()
        .map(super::artifacts::canonical)
        .collect::<Result<Vec<_>, _>>()?;
    bytes.sort();
    Ok(bytes)
}
