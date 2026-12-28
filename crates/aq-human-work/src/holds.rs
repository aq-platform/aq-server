use crate::delivery;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;
/// Holding attempt (the agent session attached to each task) for a page of
/// tasks in this project. At most one attempt holds a task.
pub async fn holding_executions(
    pool: &PgPool,
    project: Uuid,
    tasks: &[Uuid],
) -> Result<Vec<Value>, sqlx::Error> {
    if tasks.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT e.task_id,e.attempt_id,e.session_id,e.node_id,e.worker_build,COALESCE(h.state->>'status',e.state->>'status','unknown') AS status, \
         COALESCE((e.state#>>'{offer,binding,assignment_generation}')::BIGINT,(e.state#>>'{offer,attempt,generation}')::BIGINT) AS assignment_generation, \
         (SELECT max(o.recorded_at_ms) FROM observation_events o WHERE o.attempt_id=e.attempt_id) AS last_event_at_ms, \
         CASE WHEN q.reason='harness_silence' THEN q.held || jsonb_build_object( \
            'reason',q.reason,'detected_at_ms',q.created_at_ms,'stop',h.state->'stop', \
            'retention',h.state->'retention','retained_commit',COALESCE( \
                (SELECT p.head FROM delivery_pushed_results p WHERE p.attempt_id=e.attempt_id \
                 AND 'aq.git-task-ref/'||p.report_id::text=h.state#>>'{retention,receipt,id}'), \
                (SELECT t.receipt#>>'{source,hex}' FROM source_transfers t WHERE t.attempt_id=e.attempt_id \
                 AND t.state='retained' AND 'aq.git-import-receipt/'||t.import_operation_id::text=h.state#>>'{retention,receipt,id}') \
            )) END AS stall \
         FROM execution_attempts e LEFT JOIN profiled_authority_hot h USING(attempt_id) \
         LEFT JOIN stall_quarantines q USING(attempt_id) \
         WHERE e.task_id=ANY($1) AND e.kind='profiled_v1' AND e.holds_task \
         AND e.state->'offer'->'manifest'->'bindings'->>'project_id'=$2 \
         ORDER BY e.task_id,e.attempt_id LIMIT 65",
    )
    .bind(tasks)
    .bind(project.to_string())
    .fetch_all(pool)
    .await?;
    // Spec 0014 §7.1: what each attempt ran with, from its own record.
    let ran_with = aq_role_settings::attempts::ran_with_rows(pool, &rows).await;
    let ids = rows.iter().map(|row| row.try_get("attempt_id"));
    let services =
        crate::service_provisioning::by_attempt(pool, &ids.collect::<Result<Vec<Uuid>, _>>()?)
            .await?;
    rows.iter()
        .map(|row| {
            let attempt: Uuid = row.try_get("attempt_id")?;
            let mut execution = json!({
                "task_id": row.try_get::<Uuid, _>("task_id")?,
                "attempt_id": attempt,
                "worker_build": row.try_get::<Option<Value>, _>("worker_build")?,
                "session_id": row.try_get::<Uuid, _>("session_id")?,
                "status": row.try_get::<String, _>("status")?,
                // Where the attempt runs and when the server last recorded any event of it (null:
                // none yet), so a hung launch can be told from a quiet run.
                "node_id": row.try_get::<Uuid, _>("node_id")?,
                "last_event_at_ms": row.try_get::<Option<i64>, _>("last_event_at_ms")?,
                // The launch binding's generation: what `result.delivery.ancestry` and
                // `result.delivery.merged` name for this attempt's result.
                "assignment_generation": row.try_get::<Option<i64>, _>("assignment_generation")?,
            });
            if let Some(stall) = row.try_get::<Option<Value>, _>("stall")? {
                execution["stall"] = stall;
            }
            if let Some(summary) = ran_with.get(&attempt) {
                execution["ran_with"] = json!(summary);
            }
            if let Some(reports) = services.get(&attempt) {
                execution["service_provisioning"] = reports.clone();
            }
            Ok(execution)
        })
        .collect()
}

/// The hold of the attempt named by an execution projection's `attempt_id`
/// (the agent session attached to a task), read from its authority state;
/// None when there is no such attempt.
pub async fn attempt_hold(
    pool: &sqlx::PgPool,
    attempt_id: &Value,
) -> Result<Option<Hold>, sqlx::Error> {
    let Some(attempt) = attempt_id.as_str().and_then(|a| a.parse().ok()) else {
        return Ok(None);
    };
    let state = sqlx::query_scalar::<_, Value>("SELECT COALESCE(h.state,e.state) FROM execution_attempts e LEFT JOIN profiled_authority_hot h USING(attempt_id) WHERE e.attempt_id=$1")
        .bind(attempt).fetch_optional(pool).await?;
    Ok(state.map(|state| Hold::from_authority(attempt, &state)))
}

/// Whether the latest confirmed default-policy settlement of `task` found no
/// file change (owner ruling 4b).
pub async fn completed_without_changes(pool: &sqlx::PgPool, task: Uuid) -> bool {
    let quiet = sqlx::query_scalar::<_, Option<String>>(
        "SELECT s.evidence#>>'{delivery,state}' FROM profiled_auto_settlements s JOIN execution_attempts e USING(attempt_id) WHERE e.task_id=$1 AND s.disposition='confirmed' ORDER BY s.updated_at_ms DESC LIMIT 1",
    );
    matches!(quiet.bind(task).fetch_optional(pool).await, Ok(Some(Some(s))) if s == "no_change")
}

/// Add the settled delivery outcome to a completed task's work view.
pub async fn show_no_change_settlement(data: &mut Value, pool: &PgPool, task: Uuid) {
    if data["task_state"] == "completed" && completed_without_changes(pool, task).await {
        data["completed_without_changes"] = json!(true);
    }
}

/// The attempt holding a task, from AQ's execution authority state (the hot
/// authority for adopted native attempts, else the attempt's own state).
pub struct Hold {
    pub attempt_id: Uuid,
    /// `offered`, `preparing`, `granted`, `cancelling`, `finished`, `declined`,
    /// `unknown` or `never_granted`.
    pub status: String,
    /// A B3 cancellation is recorded for the attempt.
    pub cancelled: bool,
    /// The stop proof is a Stopped or NotStarted receipt.
    pub stopped: bool,
}
impl Hold {
    pub fn from_authority(attempt_id: Uuid, state: &Value) -> Self {
        Self {
            attempt_id,
            status: state["status"].as_str().unwrap_or("unknown").to_owned(),
            cancelled: !state["cancellation_id"].is_null(),
            stopped: matches!(
                state["stop"]["kind"].as_str(),
                Some("stopped" | "not_started")
            ),
        }
    }
    /// Still executing, or not provably stopped, while it holds the task.
    pub fn running(&self) -> bool {
        !self.stopped
            && !matches!(
                self.status.as_str(),
                "finished" | "declined" | "never_granted"
            )
    }
    /// Why a task whose attempt no longer runs is still held; None while running.
    pub fn reason(&self) -> Option<Value> {
        if self.running() {
            return None;
        }
        let (code, message) = if !self.stopped {
            (
                "attempt_finished_stop_unconfirmed",
                "The attempt has finished but its stop is not proven yet, so it still holds the task.",
            )
        } else if self.cancelled {
            (
                "cancelled_attempt_holds_task",
                "The attempt was cancelled and has stopped, but it still holds the task: a cancelled attempt keeps its retained source for a replacement (B4). The claim is released when the task is retried or the owner abandons the attempt.",
            )
        } else {
            (
                "attempt_stopped_not_released",
                "The attempt has finished and stopped, but it still holds the task until its result is settled, a replacement starts, the task is retried or the owner abandons the attempt.",
            )
        };
        Some(
            json!({"code":code,"attempt_id":self.attempt_id,"status":self.status,"message":message}),
        )
    }
}

/// Format the current scheduling hold and any recorded result for that same attempt.
pub async fn recorded_hold(
    pool: &PgPool,
    project: Uuid,
    task: Uuid,
    current: Option<&aq_machine_control::holds::Current>,
    execution: &Value,
) -> Option<Value> {
    let h = current?;
    let phrase = aq_machine_control::holds::phrase(&h.reason);
    let mut shown = task_hold(
        h.attempt_id.unwrap_or_default(),
        &h.status,
        &h.reason,
        &phrase,
    );
    if h.reason == aq_machine_control::holds::PAUSED {
        shown["message"] = json!(h.comment_body);
    }
    shown["attempt_id"] = json!(h.attempt_id);
    shown["ends_on"] = json!(aq_machine_control::holds::ends_on_words(&h.ends_on));
    if h.reason == "stall_quarantined"
        && execution["stall"]["reason"] == "harness_silence"
        && execution["stall"]["task_claim"] == json!(h.attempt_id)
    {
        shown["code"] = json!("harness_silence");
        shown["message"] = json!(
            "AQ requested a stop after the harness went silent. The attempt still holds the task. An explicit retry can proceed once AQ verifies the stop, retained source and quiescent effects."
        );
    }
    if aq_machine_control::holds::is_budget_hold(&h.reason)
        && let Some(attempt) = h.attempt_id
        && let Some(evidence) = delivery::budget_evidence(pool, project, task, attempt).await
    {
        let mut shown = shown;
        if let Some(Value::String(message)) = shown.get_mut("message") {
            message.push(' ');
            message.push_str(&evidence);
        }
        return Some(shown);
    }
    Some(shown)
}

/// A server-side hold of the task itself (R6): AQ does not offer it, for `code` (a server reason
/// code, `phrase` its fixed description), about `attempt_id` (with its authority `status`).
pub fn task_hold(attempt_id: Uuid, status: &str, code: &str, phrase: &str) -> Value {
    let message = format!("AQ does not offer this task: {phrase} (hold reason: {code}).");
    let mut reason = json!({"code":"task_held","attempt_id":attempt_id,"status":status,"message":message,"hold_reason":code});
    if aq_machine_control::holds::is_budget_hold(code) {
        reason["blocker_owner"] = json!("project_owner");
        reason["wake_condition"] = json!("owner_retry_authorized");
        reason["message"] = json!(format!(
            "{message} The project owner can authorize a retry."
        ));
    } else if code == aq_machine_control::fresh::HANDOFF_HOLD
        || code == aq_machine_control::fresh::SOURCE_HOLD
    {
        reason["blocker_owner"] = json!("project_owner");
        reason["wake_condition"] = json!("owner_retry_authorized");
        reason["message"] = json!(format!(
            "{message} The project owner can retry it with fresh=true; its next attempt then starts from the project's current source."
        ));
    }
    reason
}

/// A delivery hold has a result and reason even after the playbook has ended.
pub fn delivery_hold(hold: &Hold, result: Uuid, reason: &str, evidence: Option<&str>) -> Value {
    use aq_playbook_domain::delivery_decisions::{
        ACTORLESS_LINEAGE, OWNER_DRAFT, PR_IN_MERGE_QUEUE,
    };
    use aq_playbook_domain::delivery_runs::READ_FAILED_HOLD;
    let why = match reason {
        OWNER_DRAFT => "the task branch has an owner draft pull request",
        PR_IN_MERGE_QUEUE => {
            "the task's pull request is in the merge queue at an older head, and GitHub refuses pushes to a queued pull request's branch"
        }
        ACTORLESS_LINEAGE => "the attempt is a retry without an owner or supervisor action",
        "returns_exhausted" => "the delivery playbook reached its repair-return limit",
        "publish_conflict" => "the forge branch could not be published under the recorded lease",
        "publication_stuck" => "the host stopped retrying a publication it could not prove or send",
        "publication_refused" => {
            "the host stopped a publication refused before dispatch the Settings-bounded number of times"
        }
        READ_FAILED_HOLD => {
            "consecutive delivery runs ended at their work.read step without an answer"
        }
        _ => "the delivery playbook held the recorded result",
    };
    let mut shown = task_hold(
        hold.attempt_id,
        &hold.status,
        reason,
        &format!("{why} for result {result}"),
    );
    shown["result_id"] = json!(result);
    if reason == OWNER_DRAFT {
        shown["blocker_owner"] = json!("project_owner");
        shown["wake_condition"] = json!("pull_request_ready_for_review");
        shown["message"] = json!(format!(
            "Delivery is holding result {result} because {why}. AQ asks GitHub again on its delivery interval and goes on by itself when the pull request is marked ready for review or closed. The project owner or a supervisor can also request publication of this result."
        ));
    } else if reason == PR_IN_MERGE_QUEUE {
        shown["blocker_owner"] = json!("project_supervisor");
        shown["wake_condition"] = json!("pull_request_left_merge_queue");
        shown["message"] = json!(format!(
            "Delivery sent no push for result {result} because {why}. AQ asks GitHub again on its delivery interval and publishes by itself once the pull request leaves the queue. A supervisor can run pull_request.dequeue for the pull request, or result.publication.redispatch for this result to let delivery dequeue the stale head and publish; the normal checks and merge then enqueue the new head."
        ));
    } else if reason == ACTORLESS_LINEAGE {
        shown["blocker_owner"] = json!("project_owner");
        shown["wake_condition"] = json!("owner_retry_authorized");
        shown["message"] = json!(format!(
            "Delivery is holding result {result} because {why}. The project owner or a supervisor can authorize a retry or request publication of this result."
        ));
    } else if reason == "returns_exhausted" {
        shown["blocker_owner"] = json!("project_owner");
        shown["wake_condition"] = json!("owner_retry_authorized");
        shown["message"] = json!(format!(
            "Delivery reached its repair-return limit for result {result}. The project owner can authorize a retry."
        ));
    } else if reason == "publication_stuck" {
        shown["blocker_owner"] = json!("project_owner");
        shown["wake_condition"] = json!("owner_publication_redispatch");
        shown["message"] = json!(format!(
            "Delivery stopped retrying the publication of result {result}: its dispatch was refused as reconciliation_required the Settings-bounded number of times (delivery-limits.publication_refusal_limit) and AQ could not prove the push never landed. Inspect it with result.publication.show. The owner, global supervisor or project supervisor can run result.publication.redispatch for this result to publish the same commit once more under the recorded lease."
        ));
    } else if reason == "publication_refused" {
        shown["blocker_owner"] = json!("project_owner");
        shown["wake_condition"] = json!("owner_publication_redispatch");
        shown["message"] = json!(format!(
            "Delivery stopped the publication of result {result}: it was refused before dispatch with the same reason the Settings-bounded number of times (delivery-limits.publication_refusal_limit), and the result is no longer announced. Inspect it with result.publication.show. The owner, global supervisor or project supervisor can run result.publication.redispatch for this result to lift the hold and publish it again."
        ));
    } else if reason == READ_FAILED_HOLD {
        shown["blocker_owner"] = json!("aq_delivery");
        shown["wake_condition"] = json!("delivery_read_answers");
        shown["message"] = json!(format!(
            "Delivery is holding result {result} because {why}. AQ announces the result again on its delivery interval and the delivery playbook decides as soon as a read answers. The supervisor finding for this task names the run and the step; result.publication.show gives the latest run and cause."
        ));
    } else if reason == "publish_conflict" {
        shown["blocker_owner"] = json!("repository_maintainer");
        shown["wake_condition"] = json!("forge_branch_matches_result_or_publish_lease");
        shown["message"] = json!(format!(
            "Delivery is holding result {result} after a branch publication conflict. AQ rechecks the forge branch on its delivery interval and resumes when the result is present or the lease is usable. When the forge branch moved to a head the retained result descends from, the owner, global supervisor or project supervisor can run result.publication.re_lease for this result to lease on that head and publish the result as a fast-forward; it refuses, naming both commits, when the result does not descend from it."
        ));
    }
    if let Some(evidence) = evidence {
        shown["message"] = json!(format!(
            "{} {evidence}",
            shown["message"].as_str().unwrap_or_default()
        ));
    }
    shown
}

/// Epic 0 (spec 0016 section 7): the task read's word on a stopped attempt
/// that still holds its task with a recorded result no playbook decided:
/// while no delivery playbook is active, the result waits and nothing else
/// completes, publishes or reworks it. `delivery_policy` says whether a
/// delivery playbook is active for the task's project.
pub fn result_waiting(attempt: Uuid, result: Uuid, delivery_policy: bool) -> Value {
    let (code, owner, wake, message) = match delivery_policy {
        false => (
            "result_ready_no_delivery_policy",
            "delivery_policy_owner",
            "delivery_policy_activated",
            "Result ready, no delivery policy is active. AQ will recheck the result after the owner activates the project's delivery playbook.",
        ),
        true => (
            "result_ready",
            "aq_delivery",
            "delivery_reconciliation",
            "Result ready: the attempt has stopped with a result, which waits for the delivery playbook's decision.",
        ),
    };
    json!({"code": code, "attempt_id": attempt, "result_id": result, "message": message,
        "blocker_owner": owner, "wake_condition": wake})
}

/// Recovery evidence for the exact attempt that still holds the task.
pub async fn attempt_recovery_wait(pool: &PgPool, h: &Hold) -> Option<Value> {
    if !h.stopped && h.status != "cancelling" {
        return None;
    }
    type Row = (Option<String>, Option<Vec<u8>>, bool, bool, bool);
    let (stop, closure, has_result, source_not_found, settled): Row = sqlx::query_as(
        "SELECT a.state#>>'{stop,kind}', c.request_bytes,
            EXISTS(SELECT 1 FROM profiled_result_reports r WHERE r.attempt_id=e.attempt_id),
            EXISTS(SELECT 1 FROM stopped_attempt_settlements s WHERE s.attempt_id=e.attempt_id
                     AND s.source_disposition='source_not_found'),
            COALESCE(a.state#>>'{effects,kind}'='quiescent' AND a.state#>>'{retention,kind}'='retained',false)
         FROM execution_attempts e JOIN profiled_authority_hot a USING(attempt_id)
         LEFT JOIN profiled_launch_closures c USING(attempt_id)
         WHERE e.attempt_id=$1 AND e.holds_task",
    )
    .bind(h.attempt_id)
    .fetch_optional(pool)
    .await
    .ok()??;
    if source_not_found && !has_result && stop.as_deref() == Some("stopped") {
        return Some(source_not_found_reason(h.attempt_id));
    }
    if settled && !has_result && stop.as_deref() == Some("stopped") {
        return Some(settled_reason(h.attempt_id));
    }
    let proof = closure.and_then(|bytes| {
        serde_json::from_slice::<aq_admission::granted_closure::Request>(&bytes)
            .ok()
            .filter(|request| request.binding.attempt_id == h.attempt_id)
            .map(|request| request.evidence.proves_never_started())
    });
    recovery_reason(h.attempt_id, stop.as_deref(), proof, has_result)
}

/// A stopped attempt without a recorded result whose task branch aq-git did not
/// show within the server's verification bound (`source_not_found`): the
/// server no longer waits for the slot, and the lineage is the project
/// supervisor's decision.
pub(crate) fn source_not_found_reason(attempt: Uuid) -> Value {
    json!({"code": "stopped_source_not_found", "attempt_id": attempt,
        "blocker_owner": "project_supervisor", "wake_condition": "owner_lineage_decision",
        "message": "The attempt stopped without a recorded result and AQ did not find its task branch in aq-git within the verification bound. AQ refuses a late result whose pushed head aq-git cannot confirm, so the worker frees the slot. Read attempt.show, then restore the branch in aq-git (AQ still reads it on each pass), or use task.retry with fresh=true or attempt.abandon."})
}

/// A stopped attempt without a recorded result whose effects and source the
/// server has settled: only a worker poll's replacement releases the claim.
pub(crate) fn settled_reason(attempt: Uuid) -> Value {
    json!({"code": "stopped_result_recovery_pending", "attempt_id": attempt,
        "blocker_owner": "aq_scheduler", "wake_condition": "worker_poll",
        "message": "The attempt stopped without a recorded result and AQ has settled it: its effects are final and its source is kept. AQ can now start a replacement; it checks retry limits and placement on each worker poll."})
}

pub(crate) fn recovery_reason(
    attempt: Uuid,
    stop: Option<&str>,
    proof: Option<bool>,
    has_result: bool,
) -> Option<Value> {
    let (code, owner, wake, message) = match (stop, proof, has_result) {
        (Some("unknown"), Some(false), _) => (
            "closure_does_not_prove_nonstart",
            "aq_operator",
            "original_launch_evidence_reconciled",
            "The host stopped and the harness may have run. The AQ operator needs to reconcile the original attempt's result and effects before its claim can be released.",
        ),
        (Some("unknown" | "not_started"), Some(true), _) | (Some("not_started"), None, _) => (
            "closed_launch_settlement_pending",
            "aq_scheduler",
            "closed_launch_settlement",
            "AQ will check the original launch closure, retained source, and effects before freeing the claim.",
        ),
        // Task 7d3c1e52: the server settles a stopped attempt's effects and
        // source custody (`stopped_settlement`); no worker receipt is awaited.
        (Some("stopped"), _, false) => (
            "stopped_result_recovery_pending",
            "aq_scheduler",
            "stopped_result_reconciled",
            "The attempt stopped without a recorded result. AQ settles its effects from the operation ledger and its source custody from aq-git once the worker frees the slot.",
        ),
        _ => return None,
    };
    Some(
        json!({"code":code,"attempt_id":attempt,"blocker_owner":owner,"wake_condition":wake,"message":message}),
    )
}

/// The original Graph operation stays visible while AQ verifies its receipt.
pub async fn graph_completion_wait(pool: &PgPool, hold: &Hold) -> Option<Value> {
    let (result, operation, reason, next): (Uuid, Uuid, Option<String>, Option<i64>) = sqlx::query_as(
        "SELECT report_id,operation_id,reason,next_graph_check_at_ms FROM profiled_auto_settlements \
         WHERE attempt_id=$1 AND (disposition IN ('prepared','possible') \
           OR (disposition='held' AND reason IN ('graph_version_conflict','graph_completion_receipt_conflict'))) \
         ORDER BY created_at_ms DESC,report_id LIMIT 1",
    )
    .bind(hold.attempt_id)
    .fetch_optional(pool)
    .await
    .ok()??;
    let (code, owner, wake, message) = match reason.as_deref() {
        Some("graph_completion_identity_required") => (
            "graph_completion_identity_required",
            "aq_operator",
            "original_graph_service_restored",
            "Restore the Graph origin and actor pinned to this completion. AQ will recheck the original operation.",
        ),
        Some("graph_completion_permission_required") => (
            "graph_completion_permission_required",
            "graph_workspace_admin",
            "graph_mutation_permission_restored",
            "Restore mutation permission for the configured Graph service actor. AQ will recheck the original completion operation.",
        ),
        Some("graph_version_conflict") => (
            "graph_version_conflict",
            "project_owner",
            "current_task_version_reconciled",
            "Graph refused this completion at the task version AQ originally admitted. Review the current task and result.",
        ),
        Some("graph_completion_receipt_conflict") => (
            "graph_completion_receipt_conflict",
            "graph_operator",
            "original_graph_receipt_reconciled",
            "Graph recorded a different request for this operation key. Reconcile the original Graph receipt.",
        ),
        _ => (
            "graph_completion_receipt_pending",
            "aq_graph_settlement",
            "scheduled_graph_receipt_check",
            "AQ will check Graph for the original completion receipt before resending the same request.",
        ),
    };
    Some(
        json!({"code":code,"attempt_id":hold.attempt_id,"result_id":result,"operation_id":operation,
        "message":message,"blocker_owner":owner,"wake_condition":wake,"next_check_at_ms":next}),
    )
}

/// Pending approvals retain their check date. Expired evidence waits remain an
/// operator escalation while the same predecessor holds the task; selecting the
/// latest intent before filtering prevents an old lapse resurfacing after success.
pub async fn owner_retry_wait(pool: &PgPool, project: Uuid, task: Uuid) -> Option<Value> {
    let row = sqlx::query(
        "SELECT i.operation_id,floor(extract(epoch FROM i.next_check_at)*1000)::bigint AS next_check_ms,
          COALESCE(u.role='owner',false) AS owner_available,i.predecessor,
          CASE WHEN i.released_at IS NULL THEN to_jsonb(i)->>'wait_reason' END AS wait_reason,
          d.disposition,d.response->>'reason' AS refusal,
          EXISTS(SELECT 1 FROM execution_attempts a
            WHERE a.attempt_id=i.predecessor AND a.task_id=i.task_id AND a.holds_task) AS holding
         FROM owner_task_retry_intents i JOIN dashboard_operations d USING(operation_id)
         LEFT JOIN users u ON u.id=d.principal_id
         WHERE i.project_id=$1 AND i.task_id=$2
         ORDER BY d.created_at DESC,i.operation_id DESC LIMIT 1",
    )
    .bind(project)
    .bind(task)
    .fetch_optional(pool)
    .await
    .ok()??;
    let operation: Uuid = row.get("operation_id");
    let next: i64 = row.get("next_check_ms");
    let owner_available: bool = row.get("owner_available");
    let predecessor: Option<Uuid> = row.get("predecessor");
    let reason: Option<String> = row.get("wait_reason");
    let disposition: String = row.get("disposition");
    let refusal: Option<String> = row.get("refusal");
    let holding: bool = row.get("holding");
    if !matches!(disposition.as_str(), "pending" | "unknown") {
        if !holding {
            return None;
        }
        return retry_escalation(
            operation,
            predecessor,
            reason,
            &disposition,
            refusal.as_deref(),
        );
    }
    let gap = reason
        .as_deref()
        .and_then(aq_machine_control::failed_checkpoint::Gap::from_code)
        .filter(|_| owner_available);
    let waiting = match (owner_available, reason.as_deref()) {
        (false, _) => (
            "project_owner",
            "original_retry_authority_restored",
            "Restore owner permission for the principal who approved this retry. AQ will recheck the original approval.",
        ),
        (true, Some("replacement_prior_execution_uncertain")) => (
            "aq_worker",
            "prior_execution_verified",
            "AQ will recheck the approved retry once the original attempt's execution and stop evidence is verified.",
        ),
        (true, Some("replacement_effects_unreconciled")) => (
            "aq_effects",
            "original_effects_reconciled",
            "AQ will recheck the approved retry once the original attempt's effects have settled.",
        ),
        (true, Some("replacement_source_retention_unknown")) => (
            "aq_git",
            "original_source_retained",
            "AQ will recheck the approved retry once it can verify retention of the original attempt's source.",
        ),
        (true, Some("replacement_lineage_history_unknown")) => (
            "aq_operator",
            "original_lineage_history_restored",
            "Restore the original attempt history. AQ will recheck the approved retry.",
        ),
        _ => (
            "aq_scheduler",
            "scheduled_owner_retry_check",
            "AQ will resume the original retry approval at its scheduled check.",
        ),
    };
    let (owner, wake, message) =
        gap.map_or(waiting, aq_machine_control::failed_checkpoint::Gap::explain);
    Some(
        json!({"code":"owner_retry_pending","operation_id":operation,"attempt_id":predecessor,
        "hold_reason":reason,"message":message,"blocker_owner":owner,
        "wake_condition":wake,"next_check_at_ms":next}),
    )
}

/// The refusal and original blocker are durable owner records, not a new retry.
pub(crate) fn retry_escalation(
    operation: Uuid,
    predecessor: Option<Uuid>,
    reason: Option<String>,
    disposition: &str,
    refusal: Option<&str>,
) -> Option<Value> {
    (disposition == "rejected" && refusal == Some("owner_retry_evidence_wait_expired")).then(|| {
        // A failed checkpoint's missing proof stays named, with who acts on it, within the
        // 512-character message bound.
        let message = match reason
            .as_deref()
            .and_then(aq_machine_control::failed_checkpoint::Gap::from_code)
        {
            Some(gap) => {
                let (owner, _, next) = gap.explain();
                format!("The owner retry expired; the original attempt still holds the task and another approval alone cannot resolve it. Missing proof ({owner}): {next}")
            }
            None => "The owner retry expired before the original attempt's evidence could be reconciled. The AQ operator must review its stopped result, effects and source retention, including any Graph completion conflict. The original attempt still holds the task; another retry approval alone cannot resolve missing evidence.".to_owned(),
        };
        json!({"code":"owner_retry_evidence_wait_expired","operation_id":operation,
            "attempt_id":predecessor,"hold_reason":reason,"blocker_owner":"aq_operator",
            "wake_condition":"original_retry_evidence_reviewed","message":message})
    })
}

/// A granted attempt whose agent has not started within its launch deadline (Settings ›
/// Selection defaults `launch_deadline_ms`), or whose grant expired first: "launch overdue on
/// <node>" until the server ends it as not started and offers the task again.
pub async fn launch_overdue_wait(pool: &PgPool, hold: &Hold, now_ms: i64) -> Option<Value> {
    if !matches!(hold.status.as_str(), "granted" | "cancelling") || hold.stopped {
        return None;
    }
    let mut conn = pool.acquire().await.ok()?;
    let settings = aq_role_settings::selection_defaults(&mut conn).await.ok()?;
    let deadline = settings.launch_deadline_ms;
    let overdue =
        aq_machine_control::lapse::overdue_attempt(&mut conn, hold.attempt_id, now_ms, deadline);
    let overdue = overdue.await.ok()??;
    Some(launch_overdue_reason(&overdue))
}

pub(crate) fn launch_overdue_reason(o: &aq_machine_control::lapse::Overdue) -> Value {
    let node: String = o.node_name.chars().take(128).collect();
    let message = format!(
        "Launch overdue on {node}: the agent has not started within its launch deadline. AQ ends the attempt as not started, so it can never start later, and offers the task to another node."
    );
    json!({"code":"launch_overdue","attempt_id":o.attempt_id,"node_id":o.node_id,
        "blocker_owner":"aq_scheduler","wake_condition":"launch_overdue_settlement",
        "message":message})
}
