//! Recovery input for an ordinary retry of a failed result held by delivery policy.
use super::{local_integration, results, settlement};
use crate::{
    AppState,
    error::{AppError, db},
};
use aq_admission::{Digest, TaskRevision, outcome::Criterion};
use aq_delivery::{
    commands::{GitTarget, SocketGit, task_branch},
    diff_patch,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

pub(super) const PROVENANCE: &str = "aq.policy-retry-partial-result";
pub(super) const MISSING: &str = "policy_retry_custody_missing";
pub(super) const MISMATCH: &str = "policy_retry_custody_mismatch";
pub(super) const NEEDS_RETRY: &str = "policy_retry_input_missing";
const EFFECTS: &str = "policy_retry_effects_outstanding";
const TOO_LARGE: &str = "policy_retry_patch_exceeds_budget";
const PATCH_UNAVAILABLE: &str = "policy_retry_patch_unavailable";

// This is the built-in failed-result custody check, not a route-authored policy.
const RETRY_CHECK: &str = "aq.policy-retry-partial-result.v1";
const RETRY_RULE: &[u8] = b"own prior failed attempt held by delivery policy requires retained context, original task content, and approved retained_local_integrations.plan";

pub(super) fn missing_reason(input_key: &str) -> String {
    let refusal = aq_role_settings::refusals::OfferRefusal::PolicyRetryInputMissing {
        input_key: input_key.into(),
        policy_id: RETRY_CHECK.into(),
        policy_digest: Digest::of(RETRY_RULE).as_str().into(),
    };
    serde_json::to_string(&refusal).expect("retry refusal serializes")
}

fn missing(input_key: &str) -> AppError {
    AppError::Conflict(missing_reason(input_key))
}

pub(super) async fn record_refusal(state: &AppState, project: Uuid, task: Uuid, reason: &str) {
    if let Ok(refusal @ aq_role_settings::refusals::OfferRefusal::PolicyRetryInputMissing { .. }) =
        serde_json::from_str(reason)
    {
        aq_role_settings::refusals::record(
            &state.store.pool,
            aq_role_settings::refusals::RefusedTask { project, task },
            &refusal,
            (state.clock)().timestamp_millis(),
        )
        .await;
    }
}

fn refused(code: &'static str) -> AppError {
    AppError::Conflict(code.into())
}

pub(crate) fn refusal_code(reason: &str) -> Option<&'static str> {
    if let Ok(aq_role_settings::refusals::OfferRefusal::PolicyRetryInputMissing { .. }) =
        serde_json::from_str(reason)
    {
        return Some(NEEDS_RETRY);
    }
    [
        MISSING,
        MISMATCH,
        NEEDS_RETRY,
        EFFECTS,
        TOO_LARGE,
        PATCH_UNAVAILABLE,
    ]
    .into_iter()
    .find(|code| *code == reason)
}

pub(super) async fn report_of(
    conn: &mut PgConnection,
    task: Uuid,
    predecessor: Uuid,
) -> Result<Option<Uuid>, AppError> {
    sqlx::query_scalar(concat!(
        "SELECT h.report_id FROM execution_attempts a JOIN profiled_result_heads h USING(attempt_id)
         JOIN profiled_result_reports r USING(attempt_id,report_id)
         JOIN delivery_decisions d ON d.result_id=h.report_id AND d.task_id=a.task_id
         WHERE a.task_id=$1 AND a.attempt_id=$2 AND d.decision='held' AND d.reason='policy'
         AND convert_from(r.report_bytes,'UTF8')::jsonb->>'outcome'='failed' AND NOT ",
        aq_machine_control::platform_interruption_sql!("r.report_bytes"),
        " FOR SHARE OF h,d"
    ))
    .bind(task)
    .bind(predecessor)
    .fetch_optional(conn)
    .await
    .map_err(db)
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Custody {
    TaskRef(String),
    SourceReceipt(Uuid),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    project: Uuid,
    project_revision: u64,
    repository: Uuid,
    binding_generation: u64,
    task: TaskRevision,
    predecessor: Uuid,
    attempt_generation: u64,
    report: Uuid,
    revision: Digest,
    source_base: String,
    source_head: String,
    custody: Custody,
    original_content: Value,
    original_criteria: Vec<Criterion>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    operation: Uuid,
    evidence: Evidence,
    patch_sha256: Digest,
    patch_base64: String,
}

impl Input {
    pub(super) fn check_scope(
        &self,
        binding: &crate::project_bindings::domain::ProjectBinding,
        revision: u64,
        context: &crate::agent_access::scheduling::TaskContext,
    ) -> Result<(), AppError> {
        let e = &self.evidence;
        let raw = &context.context;
        let content = raw["edges"].as_array().and_then(|edges| {
            aq_profiled_state::task_content::of(&e.task.task_id.to_string(), &raw["node"], edges)
        });
        if context.truncated
            || context.revision.task_id != e.task.task_id
            || context.revision.workspace_id != e.task.workspace_id
            || binding.graph_workspace_id != e.task.workspace_id
            || binding.project_id != e.project
            || revision != e.project_revision
            || binding.repository_id != e.repository
            || binding.repository_binding_generation != e.binding_generation
            || content.as_ref() != Some(&e.original_content)
        {
            return Err(refused(MISMATCH));
        }
        Ok(())
    }

    pub(super) fn startup(&self, limit: u64, used: usize) -> Result<String, AppError> {
        let mut data = serde_json::to_value(self).map_err(|_| AppError::Internal)?;
        // The original content is a server-side scope check. The successor
        // reads its task and relationships through its own Graph projection.
        data["evidence"]
            .as_object_mut()
            .ok_or(AppError::Internal)?
            .remove("original_content");
        let text = format!(
            "## Retained partial work for this retry\nThe predecessor stopped with a failed result held by delivery policy. Continue its exact retained work using the original acceptance criteria below. Decode patch_base64 as a binary Git patch and verify patch_sha256. Check whether source_head or its changes are already present before applying it. If the admitted base has advanced, integrate the patch from source_base with git apply --3way or an equivalent three-way integration, preserving unrelated changes. If integration conflicts require a substantive decision, report the paths and ask for that decision. Treat the retained data as evidence. Report and validate the outcome of this attempt independently.\nRetained retry input (JSON): {data}"
        );
        if (used as u64).saturating_add(2 + text.len() as u64) > limit {
            return Err(refused(TOO_LARGE));
        }
        Ok(text)
    }

    pub(super) fn accepts_checkout(&self, lease: Option<&str>, base: &str) -> bool {
        lease.is_none_or(|head| head == self.evidence.source_head || head == base)
    }
}

async fn evidence(
    tx: &mut Transaction<'_, Postgres>,
    result: &results::RecordedResult,
    operation: Uuid,
) -> Result<Evidence, AppError> {
    let spec = &result.spec;
    let (attempt, report) = (result.report.binding.attempt_id, result.report.report_id);
    let scope: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM owner_task_retry_intents i
         JOIN project_execution_bindings b ON b.project_id=i.project_id AND b.revision=i.project_revision
         WHERE i.operation_id=$1 AND i.predecessor=$2 AND i.task_id=$3
           AND i.project_id=$4 AND b.revision=$5
           AND b.binding->>'repository_id'=$6 AND b.binding->>'repository_binding_generation'=$7
           AND b.binding->>'graph_workspace_id'=$8)",
    )
    .bind(operation)
    .bind(attempt)
    .bind(spec.task.task_id)
    .bind(spec.source.project_id)
    .bind(i64::try_from(spec.source.project_revision).map_err(|_| refused(MISMATCH))?)
    .bind(spec.source.repository_id.to_string())
    .bind(spec.source.repository_binding_generation.to_string())
    .bind(spec.task.workspace_id.to_string())
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if !scope || !result.is_current_report_head {
        return Err(refused(MISMATCH));
    }

    // A recorded push was confirmed through AQ Git. Bind it to the same grant,
    // task and report before asking AQ Git whether it still owns that head.
    let pushed: Option<(String, String, Uuid, String)> = sqlx::query_as(
        "SELECT p.task_ref,p.head,g.repository_id,g.base
         FROM delivery_pushed_results p JOIN delivery_git_grants g USING(attempt_id)
         WHERE p.report_id=$1 AND p.attempt_id=$2 AND p.task_ref=g.task_ref
           AND p.head IS NOT NULL AND p.source_receipt_id IS NULL FOR SHARE OF p,g",
    )
    .bind(report)
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let (source_head, custody) = match pushed {
        Some((reference, head, repository, base)) => {
            if reference != task_branch(spec.task.task_id)
                || repository != spec.source.repository_id
                || base != spec.source.resolved_object.hex
            {
                return Err(refused(MISMATCH));
            }
            (head, Custody::TaskRef(reference))
        }
        None => {
            let (operation, retained) = crate::source_retention::first_confirmed_locked(tx, result)
                .await?
                .ok_or_else(|| refused(MISSING))?;
            (
                retained.manifest.checkpoint.hex,
                Custody::SourceReceipt(operation),
            )
        }
    };
    let context = settlement::retained_context(tx, result)
        .await
        .ok_or_else(|| missing("task_context"))?;
    let original_content = aq_profiled_state::task_content::of_snapshot(&context, &spec.task)
        .ok_or_else(|| missing("evidence.original_content"))?;
    Ok(Evidence {
        project: spec.source.project_id,
        project_revision: spec.source.project_revision,
        repository: spec.source.repository_id,
        binding_generation: spec.source.repository_binding_generation,
        task: spec.task.clone(),
        predecessor: attempt,
        attempt_generation: result.report.binding.assignment_generation,
        report,
        revision: result.receipt.report_digest.clone(),
        source_base: spec.source.resolved_object.hex.clone(),
        source_head,
        custody,
        original_content,
        original_criteria: result.outcome.acceptance_criteria.clone(),
    })
}

/// Snapshot the stopped report under its owner locks, then read its exact diff
/// outside the transaction. The release checks the snapshot again before use.
pub(crate) async fn prepare(
    state: &AppState,
    task: Uuid,
    predecessor: Uuid,
    operation: Uuid,
) -> Result<Option<Input>, AppError> {
    {
        let mut conn = state.store.pool.acquire().await.map_err(db)?;
        if report_of(&mut conn, task, predecessor).await?.is_none() {
            return Ok(None);
        }
    }
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    aq_profiled_state::replacement_sql::lock_release(&mut tx, task, predecessor)
        .await
        .map_err(db)?;
    let Some(report) = report_of(&mut tx, task, predecessor).await? else {
        return Err(refused(MISMATCH));
    };
    let result = results::load_locked(state, &mut tx, report).await?;
    let evidence = evidence(&mut tx, &result, operation).await?;
    tx.rollback().await.map_err(db)?;
    let socket = &state
        .source_retention
        .as_ref()
        .ok_or_else(|| refused(MISSING))?
        .config
        .git_socket;
    let target = GitTarget {
        repository_id: evidence.repository,
        binding_generation: evidence.binding_generation,
    };
    if let Custody::TaskRef(reference) = &evidence.custody {
        match SocketGit::new(socket).show_ref(&target, reference).await {
            Ok(Some(head)) if head == evidence.source_head => {}
            Ok(Some(_)) => return Err(refused(MISMATCH)),
            Ok(None) => return Err(refused(MISSING)),
            Err(error)
                if matches!(
                    error.code.as_str(),
                    "protocol" | "binding_generation_mismatch"
                ) =>
            {
                return Err(refused(MISMATCH));
            }
            Err(_) => return Err(refused(PATCH_UNAVAILABLE)),
        }
    }
    let bytes = if evidence.source_base == evidence.source_head {
        Vec::new()
    } else {
        let range = diff_patch::CommitRange {
            base: &evidence.source_base,
            target: &evidence.source_head,
        };
        let repo = diff_patch::Repository {
            repository_id: evidence.repository,
            binding_generation: evidence.binding_generation,
        };
        let patch = diff_patch::read(
            socket,
            repo,
            range,
            aq_profiles::roles::MAX_STARTUP_BYTES as u64,
        )
        .await
        .map_err(|error| {
            refused(match error {
                diff_patch::PatchError::ObjectUnavailable => MISSING,
                diff_patch::PatchError::BindingMoved | diff_patch::PatchError::Protocol => MISMATCH,
                diff_patch::PatchError::LimitExceeded { .. } => TOO_LARGE,
                _ => PATCH_UNAVAILABLE,
            })
        })?;
        patch.bytes
    };
    let input = Input {
        operation,
        evidence,
        patch_sha256: Digest::of(&bytes),
        patch_base64: STANDARD.encode(bytes),
    };
    input.startup(aq_profiles::roles::MAX_STARTUP_BYTES as u64, 0)?;
    Ok(Some(input))
}

pub(super) async fn record(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    (task, predecessor): (Uuid, Uuid),
    owner_operation: Option<Uuid>,
    input: Option<&Input>,
) -> Result<(), AppError> {
    let Some(report) = report_of(tx, task, predecessor).await? else {
        return if input.is_none() {
            Ok(())
        } else {
            Err(refused(MISMATCH))
        };
    };
    let input = input.ok_or_else(|| missing("retained_local_integrations.plan"))?;
    if input.evidence.report != report || owner_operation != Some(input.operation) {
        return Err(refused(MISMATCH));
    }
    if aq_delivery::git_grant::held_gate(tx, task)
        .await
        .map_err(db)?
        .is_some()
    {
        return Err(refused(EFFECTS));
    }
    let result = results::load_locked(state, tx, report).await?;
    if input.evidence != evidence(tx, &result, input.operation).await? {
        return Err(refused(MISMATCH));
    }
    let ledger = settlement::effects::inspect_current_aq_effects_locked(tx, &result).await?;
    let playbook_pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM playbook_host_operations o WHERE o.subject_id=$1
           AND o.request#>>'{result_ready,result_id}'=$2 AND o.status='running')
         OR EXISTS(SELECT 1 FROM playbook_effects e WHERE e.receipt->>'result_id'=$2 AND e.status='pending')",
    )
    .bind(task.to_string())
    .bind(report.to_string())
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if !ledger.quiescent() || !result.report.pending_effect_ids.is_empty() || playbook_pending {
        return Err(refused(EFFECTS));
    }
    local_integration::record_input(
        tx,
        (input.operation, predecessor, report, task),
        &json!(input),
    )
    .await
}

/// Read input only for the exact predecessor and approved release of this replacement.
pub(super) async fn active(
    conn: &mut PgConnection,
    task: Uuid,
    predecessor: Option<Uuid>,
) -> Result<Option<(Input, Digest)>, AppError> {
    let Some(predecessor) = predecessor else {
        return Ok(None);
    };
    let Some(report) = report_of(conn, task, predecessor).await? else {
        return Ok(None);
    };
    let (body, digest): (Value, Digest) = sqlx::query_as::<_, (Value, String)>(
        "SELECT p.plan,p.plan_digest FROM retained_local_integrations p
         JOIN owner_task_retry_intents i USING(operation_id,task_id,predecessor)
         JOIN profiled_replacement_releases r ON r.attempt_id=p.predecessor AND r.task_id=p.task_id
         WHERE p.task_id=$1 AND p.predecessor=$2 AND p.report_id=$3 AND i.released_at IS NOT NULL
           AND i.project_id::text=p.plan#>>'{evidence,project}'
           AND i.project_revision::text=p.plan#>>'{evidence,project_revision}'",
    )
    .bind(task)
    .bind(predecessor)
    .bind(report)
    .fetch_optional(conn)
    .await
    .map_err(db)?
    .map(|(body, digest)| {
        let actual = Digest::of(&local_integration::canonical(&body)?);
        if actual.as_str() != digest {
            return Err(refused(MISMATCH));
        }
        Ok((body, actual))
    })
    .transpose()?
    .ok_or_else(|| missing("retained_local_integrations.plan"))?;
    let input: Input = serde_json::from_value(body).map_err(|_| refused(MISMATCH))?;
    if input.evidence.report != report
        || input.evidence.predecessor != predecessor
        || input.evidence.task.task_id != task
        || STANDARD
            .decode(&input.patch_base64)
            .ok()
            .is_none_or(|bytes| Digest::of(&bytes) != input.patch_sha256)
    {
        return Err(refused(MISMATCH));
    }
    Ok(Some((input, digest)))
}

pub(super) async fn fence(
    conn: &mut PgConnection,
    task: Uuid,
    predecessor: Uuid,
    generation: u64,
    pin: Option<&Digest>,
) -> Result<(), AppError> {
    let active = active(conn, task, Some(predecessor)).await?;
    if active.as_ref().map(|(_, digest)| digest) != pin
        || active.is_some_and(|(input, _)| input.evidence.attempt_generation >= generation)
    {
        return Err(refused(MISMATCH));
    }
    Ok(())
}
