//! A blocked harness can push the unchanged checkout. Its report names no
//! transfer, and delivery correctly records no publishable work. The verified
//! input export covers the base. An inherited branch also needs its prior push receipts.
use super::*;
use aq_admission::{ArtifactRef, transport::StopReason};
use aq_delivery::commands::{GitTarget, SocketGit, task_branch};

// The docker-local driver emits this exact claim while staging the private
// Git pack, before it connects to the daemon or creates a sandbox. A generic
// runner failure, especially a copy-back refusal, cannot establish this.
const GIT_COPY_BOUND: &str =
    "Changes: none; Runner failure: Git source exceeds the sandbox copy bound";

/// Corroborate the specific launch failure with the server's frozen scope
/// and the worker's reports. These checks only narrow eligibility. Custody
/// still requires the verified export and both live Git checks below.
async fn failed_git_staging(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    node: Uuid,
) -> Result<bool> {
    sqlx::query_scalar(
        r#"SELECT EXISTS(
            SELECT FROM profiled_launches l
            JOIN task_workspace_offer_fences f USING(attempt_id)
            JOIN profiled_started_receipts started USING(attempt_id)
            JOIN profiled_stopped_receipts stopped USING(attempt_id)
            JOIN attempt_service_provisioning s USING(attempt_id)
            WHERE l.attempt_id=$1 AND started.node_id=$2 AND stopped.node_id=$2
              AND l.graph_task_observation#>'{native_offer,workspace_required}'='true'::jsonb
              AND (NOT (f.scope ? 'home_history') OR f.scope->'home_history' IN (
                  '{"allow_merge":true,"optional_history":false,"branches":{}}'::jsonb,
                  '{"allow_merge":false,"optional_history":false,"branches":{}}'::jsonb))
              AND f.scope-'home_history'='{"read_only_git":true,"sources":[],"services":[],
                "task_needs":[{"service":"postgres"}],"available_services":["postgres"]}'::jsonb
              AND s.report='started' AND (s.evidence #- '{services,0,detail}')=
                '{"workspace_required":true,"backend":"docker_local","services":[
                  {"service":"postgres","status":"unavailable","reason":"required_service_unavailable"}]}'::jsonb
              AND NOT EXISTS(SELECT FROM attempt_service_provisioning
                             WHERE attempt_id=$1 AND report='launch_closure'))"#,
    )
    .bind(attempt)
    .bind(node)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)
}

/// Called under the current report, settlement, attempt and authority locks.
pub(super) async fn receipt(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    view: &authority::AuthorityView,
) -> Result<Option<ArtifactRef>> {
    // For profiled attempts this projects release readiness (stop,
    // retention and effects), not deletion of the Git export. A retry
    // requires these facts already recorded and rechecks Git below.
    if view.retention_released {
        return Ok(None);
    }
    Ok(verify(state, tx, r, view, None)
        .await?
        .map(|(receipt, _)| receipt))
}

/// Recheck the receipt under the release locks. The base alone can authorize
/// only a proven staging refusal. An inherited checkout must carry its head
/// into the retry plan so any prior work remains part of the patch.
pub(crate) async fn retry_export(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    operation: Uuid,
) -> Result<Option<(ArtifactRef, Option<String>)>> {
    let attempt = r.report.binding.attempt_id;
    let task = r.spec.task.task_id;
    if !r.is_current_report_head
        || !aq_machine_control::owner_retry::authorized(tx, operation, task, attempt)
            .await
            .map_err(db)?
    {
        return Ok(None);
    }
    lock_settlement(tx, r.report.report_id).await.map_err(db)?;
    let view = locked_identity(state, tx, r).await?;
    let Some(Retention::Retained { receipt }) = &view.retention else {
        return Ok(None);
    };
    if !view.holds_task
        || !view.release_ready
        || !view.stopped
        || view.revoked
        || view.cancellation_id.is_some()
        || !matches!(view.effects, Some(Effects::Quiescent { .. }))
        || owner_settled(tx, attempt).await.map_err(db)?
        || graph_completion::lock_row(tx, r.report.report_id)
            .await
            .map_err(db)?
            .is_some()
    {
        return Ok(None);
    }
    Ok(verify(state, tx, r, &view, Some(operation))
        .await?
        .filter(|(verified, lease)| {
            verified == receipt
                && (lease.is_some() || r.report.conclusion.as_str() == GIT_COPY_BOUND)
        }))
}

async fn verify(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    view: &authority::AuthorityView,
    retry: Option<Uuid>,
) -> Result<Option<(ArtifactRef, Option<String>)>> {
    let report = &r.report;
    let attempt = view.attempt.attempt_id;
    let task = view.task_id;
    let Some(runtime) = &state.source_retention else {
        return Ok(None);
    };
    let conclusion = report.conclusion.as_str();
    if !matches!(report.outcome, ProcessOutcome::Failed)
        || !matches!(report.stop.reason, StopReason::Reconciliation)
        || !(conclusion.starts_with("Outcome: blocked; Changes: none; Copied: none; ")
            || conclusion == GIT_COPY_BOUND)
        || !report.source_receipt_ids.is_empty()
        || !report.pending_effect_ids.is_empty()
        || report.supersedes.is_some()
        || crate::task_workspace_resume::checkpoint_required(tx, attempt).await?
    {
        return Ok(None);
    }
    // Release sees its own uncommitted override. No other operation
    // may have removed the policy hold.
    let overridden = match aq_delivery::git_grant::held_gate(tx, task)
        .await
        .map_err(db)?
    {
        Some("delivery_policy_held") => false,
        None if retry.is_some() => true,
        _ => return Ok(None),
    };
    if conclusion == GIT_COPY_BOUND
        && !failed_git_staging(tx, attempt, view.identity.node_id).await?
    {
        return Ok(None);
    }
    let linked =
        match crate::profiled_execution::source_exports::load_linked_locked(tx, attempt).await {
            Ok(linked) => linked,
            Err(AppError::Conflict(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
    let m = linked.manifest();
    let req = linked.token().request();
    if !req.matches_admission_scope(&r.spec.source)
        || !req.matches_resolved_object(&r.spec.source)
        || !req.matches_source(view.project_id, &m.source)
        || view.source.as_ref() != Some(&m.source)
        || m.attempt != view.attempt
        || m.resolved_spec_digest != view.execution_spec_digest
        || !matches!(m.role, aq_worker_protocol::SourceRole::Base)
        || m.checkpoint != req.base
        || m.transfer_id != req.operation_id
    {
        return Ok(None);
    }

    // A lease identifies the actual input only when preparation did not
    // merge main. Multiple returns can preserve the same commit. Bind every
    // matching receipt without recording a new push for this attempt.
    let task_ref = task_branch(task);
    let checkout: Option<(Option<String>, Vec<Uuid>)> = sqlx::query_as(
        "SELECT g.lease, ARRAY(
            SELECT p.report_id FROM delivery_pushed_results p
            JOIN execution_attempts a USING(attempt_id)
            JOIN delivery_git_grants prior USING(attempt_id)
            JOIN profiled_launches l USING(attempt_id)
            WHERE p.head=g.lease AND p.task_ref=g.task_ref AND p.source_receipt_id IS NULL
              AND a.task_id=$3 AND NOT a.holds_task AND a.attempt_id<>g.attempt_id
              AND prior.repository_id=g.repository_id AND prior.task_ref=g.task_ref
              AND l.execution_spec#>>'{source,project_id}'=e.project_id::text
              AND l.execution_spec#>>'{source,repository_binding_generation}'=$13
            ORDER BY p.report_id FOR SHARE OF p,prior)
          FROM delivery_git_grants g
          JOIN source_bases b USING(attempt_id)
          JOIN profiled_source_exports e ON e.operation_id=b.profiled_export_operation_id
          JOIN delivery_decisions d ON d.result_id=$2 AND d.task_id=$3
          WHERE g.attempt_id=$1 AND d.decision='held' AND d.reason='policy'
            AND g.repository_id=$4 AND g.task_ref=$5 AND g.base=$6
            AND NOT g.update_from_main
            AND b.operation_id=$7 AND e.operation_id=$7 AND b.retention_handle=$8 AND b.node_id=$9
            AND e.state='verified' AND e.released_at_ms IS NULL
            AND NOT EXISTS(SELECT FROM execution_attempts WHERE task_id=$3 AND attempt_id<>$1
                    AND (g.lease IS NULL OR holds_task))
            AND NOT EXISTS(SELECT FROM delivery_pushed_results WHERE attempt_id=$1)
            AND NOT EXISTS(SELECT FROM source_transfers WHERE attempt_id=$1)
            AND NOT EXISTS(SELECT FROM task_workspace_git_grants WHERE attempt_id=$1
                    AND (g.lease IS NULL OR access<>'read'))
            AND NOT EXISTS(SELECT FROM environment_try_refs WHERE attempt_id=$1)
            AND (NOT $11 OR EXISTS(SELECT FROM task_limit_overrides WHERE task_id=$3
                 AND attempt_id=$1 AND operation_id=$10))
            -- Periodic settlement still rejects every unreleased intent.
            -- A new approval can follow an inert terminal refusal for this
            -- exact predecessor. It never reopens that operation.
            AND NOT EXISTS(
              SELECT FROM owner_task_retry_intents i LEFT JOIN dashboard_operations o USING(operation_id)
              WHERE i.task_id=$3 AND CASE
                WHEN $10::uuid IS NULL THEN i.released_at IS NULL
                WHEN i.released_at IS NOT NULL OR i.predecessor IS DISTINCT FROM $1
                  OR i.project_id<>e.project_id OR i.project_revision<$12
                  OR o.kind IS DISTINCT FROM 'task.retry'
                  OR coalesce(i.request#>'{payload,fresh}', 'false')<>'false'
                  OR coalesce(i.request#>'{payload,enqueue}', 'false')<>'false' THEN true
                WHEN i.operation_id=$10 THEN false
                ELSE o.disposition IS DISTINCT FROM 'rejected'
                  OR o.response->>'reason' IS DISTINCT FROM 'policy_retry_custody_missing'
                  OR EXISTS(SELECT FROM task_limit_overrides WHERE operation_id=i.operation_id)
                  OR EXISTS(SELECT FROM task_startup_overrides WHERE operation_id=i.operation_id)
                  OR EXISTS(SELECT FROM retained_local_integrations WHERE operation_id=i.operation_id)
              END)
            AND NOT EXISTS(SELECT FROM delivery_pull_requests WHERE task_id=$3)
            AND NOT EXISTS(SELECT FROM playbook_host_operations WHERE subject_id=$3::uuid::text
                  AND (command_name='branch.publish' OR command_name LIKE 'pull_request.%'))
          FOR SHARE OF g,d",
    )
    .bind(attempt)
    .bind(report.report_id)
    .bind(task)
    .bind(req.repository_id)
    .bind(&task_ref)
    .bind(&req.base.hex)
    .bind(req.operation_id)
    .bind(req.source_retention_handle)
    .bind(view.identity.node_id)
    .bind(retry)
    .bind(overridden)
    .bind(i64::try_from(req.project_revision).map_err(|_| AppError::Internal)?)
    .bind(req.binding_generation.to_string())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let Some((lease, prior)) = checkout else {
        return Ok(None);
    };
    if lease.is_some() && (prior.is_empty() || conclusion == GIT_COPY_BOUND) {
        return Ok(None);
    }
    let target = GitTarget {
        repository_id: req.repository_id,
        binding_generation: req.binding_generation,
    };
    // Bound both local metadata reads while the attempt is locked. The
    // database proves historical custody. Git must still retain the transfer
    // and independently show the exact checkout at this attempt's task ref.
    let git = SocketGit::new(&runtime.config.git_socket);
    let verify = async {
        let head = git.show_ref(&target, &task_ref).await;
        matches!(head, Ok(Some(head)) if head == lease.as_ref().unwrap_or(&req.base.hex).as_str())
            && crate::source_retention::profiled_base::inspect_retained_for_execution(
                state,
                linked.token(),
                linked.fact(),
            )
            .await
            .is_ok()
    };
    if !matches!(
        tokio::time::timeout(std::time::Duration::from_secs(1), verify).await,
        Ok(true)
    ) {
        return Ok(None);
    }
    let base = linked.retention_reference()?;
    let receipt = match &lease {
        Some(head) => reference(
            format!("aq.inherited-checkout/{attempt}"),
            &json!({
                "base":base, "task_ref":task_ref, "head":head, "reports":prior,
            }),
        )?,
        None => base,
    };
    Ok(Some((receipt, lease)))
}
