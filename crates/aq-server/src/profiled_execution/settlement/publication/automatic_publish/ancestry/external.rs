//! Explicit claim release on verified external delivery. Git observation is
//! outside the transaction. The attempt, report, publication and main pins
//! are checked again before recording the receipt and releasing the claim.
use super::*;
use crate::{admin_api::ApiJson, authz::RequireOwner};
use axum::{
    Json,
    extract::{Path, State},
};
use sqlx::{PgConnection, Row};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    operation_id: Uuid,
    published_head: String,
    reason: String,
}

#[derive(PartialEq)]
struct Frozen {
    report: Uuid,
    revision: String,
    task: Uuid,
    stop_digest: String,
    original_head: String,
    base: String,
    git: GitTarget,
    sync: MainSync,
    publication: Publication,
}

#[derive(PartialEq)]
enum Publication {
    Profiled {
        operation: Uuid,
        state: String,
        evidence: Value,
    },
    Granted(&'static str),
}

enum Admission {
    Replay(Value),
    Observe(Box<Frozen>),
}

fn refused(code: &'static str) -> AppError {
    AppError::ExternalSettlementRefused(code, code.replace('_', " "))
}

pub(crate) async fn settle_external(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(attempt): Path<Uuid>,
    ApiJson(q): ApiJson<Request>,
) -> Result<Json<Value>> {
    if attempt.is_nil()
        || q.operation_id.is_nil()
        || !hex40(&q.published_head)
        || q.reason.trim().is_empty()
        || q.reason.len() > 4096
    {
        return Err(AppError::BadRequest(
            "An attempt ID, operation ID, full published head SHA and reason are required".into(),
        ));
    }

    let actor = ActorPin::observe(&state, &user).await?;
    let supervisor = aq_supervisor_control::read::acting_supervisor();
    let actor_id = supervisor.map_or(actor.id(), |s| s.actor_id);
    if let Some(receipt) = settle_verified_merge(&state, attempt, &q, &actor, actor_id).await? {
        return Ok(Json(receipt));
    }
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let admission = admit(&state, &mut tx, attempt, &q, actor_id, &actor).await?;
    tx.rollback().await.map_err(db)?;
    let frozen = match admission {
        Admission::Replay(receipt) => return Ok(Json(receipt)),
        Admission::Observe(frozen) => frozen,
    };
    // Shares the D1 publication and ancestry exclusion, including while
    // checking the patches. Git-granted dispatch is fenced in admit().
    let Some(_flight) = Flight::take(frozen.report) else {
        return Err(refused("publication_in_flight"));
    };
    let patches = match verify_history(
        &state,
        Some(&frozen.base),
        &frozen.git,
        &frozen.original_head,
        &q.published_head,
        None,
    )
    .await?
    {
        Verdict::Delivered { patches } => patches,
        Verdict::Held(code, detail) if detail.is_null() => return Err(refused(code)),
        Verdict::Held(code, detail) => {
            return Err(AppError::ExternalSettlementRefused(
                code,
                detail.to_string(),
            ));
        }
    };

    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let admission = admit(&state, &mut tx, attempt, &q, actor_id, &actor).await?;
    match admission {
        Admission::Replay(receipt) => return Ok(Json(receipt)),
        Admission::Observe(current) if current != frozen => {
            return Err(refused("external_settlement_evidence_changed"));
        }
        Admission::Observe(_) => {}
    }
    let f = frozen;
    let previous_state = match &f.publication {
        Publication::Profiled { state, .. } if state == "indeterminate" => "delivery_indeterminate",
        Publication::Profiled { .. } => "not_published",
        Publication::Granted(state) => state,
    };
    let recorded_at_ms = now(&state)?;
    let receipt = json!({
        "disposition":"delivered_externally","operation_id":q.operation_id,
        "actor_id":actor_id,"owner_id":actor.id(),"reason":q.reason,
        "attempt_id":attempt,"task_id":f.task,"report_id":f.report,"revision":f.revision,
        "project_id":f.sync.project_id,"repository_id":f.git.repository_id,
        "stop_receipt_digest":f.stop_digest,"original_head":f.original_head,
        "published_head":f.sync.head,"source_base":f.base,
        "main_sync":f.sync,"patches":patches,"previous_publication":previous_state,
        "recorded_at_ms":recorded_at_ms,
    });
    sqlx::query("INSERT INTO profiled_external_settlements(attempt_id,report_id,operation_id,owner_id,receipt) VALUES($1,$2,$3,$4,$5)")
        .bind(attempt).bind(f.report).bind(q.operation_id).bind(actor.id()).bind(&receipt)
        .execute(&mut *tx).await.map_err(db)?;
    // The previous publication evidence describes AQ's own dispatch. The
    // external receipt is independent of that dispatch and of policy decisions.
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(Json(receipt))
}

async fn admit(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    attempt: Uuid,
    q: &Request,
    actor_id: Uuid,
    owner: &ActorPin,
) -> Result<Admission> {
    let node: Uuid = sqlx::query_scalar(
        "SELECT node_id FROM execution_attempts WHERE attempt_id=$1 AND kind='profiled_v1'",
    )
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    .ok_or_else(|| AppError::NotFound("profiled attempt not found".into()))?;
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR KEY SHARE")
        .bind(node)
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?;
    let row = sqlx::query(
        "SELECT a.holds_task,h.state,encode(sha256(s.receipt_bytes),'hex') AS stop_digest
         FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         LEFT JOIN profiled_stopped_receipts s USING(attempt_id)
         WHERE a.attempt_id=$1 FOR UPDATE OF a,h",
    )
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    .ok_or_else(|| refused("attempt_not_finished"))?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("aq.external-settlement:{}", q.operation_id))
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    if let Some(receipt) = sqlx::query_scalar::<_, Value>(
        "SELECT receipt FROM profiled_external_settlements WHERE operation_id=$1",
    )
    .bind(q.operation_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    {
        owner.fence(tx).await?;
        if receipt["attempt_id"] != json!(attempt)
            || receipt["actor_id"] != json!(actor_id)
            || receipt["published_head"] != q.published_head
            || receipt["reason"] != q.reason
        {
            return Err(refused("operation_id_conflict"));
        }
        return Ok(Admission::Replay(receipt));
    }
    if !row.get::<bool, _>("holds_task") {
        return Err(refused("attempt_not_held"));
    }
    let hot: Value = row.get("state");
    if hot["status"] != "finished" {
        return Err(refused("attempt_not_finished"));
    }
    let stop: Option<String> = row.get("stop_digest");
    let stop_digest = stop
        .filter(|digest| {
            hot["stop"]["kind"] == "stopped" && hot["stop"]["receipt"]["digest"] == *digest
        })
        .ok_or_else(|| refused("attempt_stop_proof_missing"))?;
    if hot["revoked"] != false || !hot["cancellation_id"].is_null() {
        return Err(refused("attempt_cancelled"));
    }
    let report =
        sqlx::query_scalar("SELECT report_id FROM profiled_result_heads WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db)?
            .ok_or_else(|| refused("retained_result_missing"))?;
    let r = results::load_locked(state, tx, report).await?;
    aq_profiled_state::result_reads::lock_settlement(tx, report)
        .await
        .map_err(db)?;
    let task = r.spec.task.task_id;
    let project = r.spec.lifecycle.project_id;
    if requires_human_review(tx, &r).await? {
        return Err(refused("human_review_required"));
    }
    let checkpoint: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM result_revision_pins p
                       JOIN question_checkpoints c USING(report_id,report_revision)
                       JOIN question_decisions d USING(decision_id)
                       WHERE p.task_id=$1 AND p.project_id=$2 AND d.state='pending')",
    )
    .bind(task)
    .bind(project)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if checkpoint || crate::task_workspace_resume::checkpoint_required(tx, attempt).await? {
        return Err(refused("owner_checkpoint_pending"));
    }
    let settling: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_settlement_evaluations WHERE attempt_id=$1 AND disposition='accepted')
          OR EXISTS(SELECT 1 FROM profiled_task_completions WHERE attempt_id=$1)
          OR EXISTS(SELECT 1 FROM profiled_auto_settlements WHERE attempt_id=$1 AND disposition IN ('prepared','possible','confirmed'))
          OR EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$2 AND decision IN ('completed','returned'))",
    )
    .bind(attempt).bind(report).fetch_one(&mut **tx).await.map_err(db)?;
    if settling {
        return Err(refused("result_already_settling"));
    }

    let admitted = &r.spec.source;
    let git = GitTarget {
        repository_id: admitted.repository_id,
        binding_generation: aq_delivery::binding_refs::current(
            &mut **tx,
            admitted.repository_id,
            admitted.repository_binding_generation,
        )
        .await
        .map_err(db)?,
    };
    let (original_head, publication) =
        if crate::profiled_execution::has_delivery_grant(&mut **tx, attempt).await? {
            if crate::task_workspace_delivery::has_scope(state, tx, attempt, project, task).await? {
                return Err(AppError::ExternalSettlementRefused(
                    "workspace_target_acceptance_required",
                    crate::task_workspace_delivery::TARGET_ACCEPTANCE_REQUIRED.into(),
                ));
            }
            let identity = aq_delivery::retained_publication::identity(
                tx,
                project,
                report,
                r.receipt.report_digest.as_str(),
                git.repository_id,
            )
            .await
            .map_err(|error| match error {
                aq_delivery::DeliveryError::InvalidInput(_) => refused("retained_source_missing"),
                _ => unavailable(),
            })?;
            let status = granted_publication(tx, report).await?;
            (identity.head, Publication::Granted(status))
        } else {
            let (operation, source) = crate::source_retention::first_confirmed_locked(tx, &r)
                .await?
                .ok_or_else(|| refused("retained_source_missing"))?;
            let (state, evidence) = retained::publication_row(tx, attempt, operation)
                .await?
                .filter(|(state, _)| matches!(state.as_str(), "indeterminate" | "unpublished"))
                .ok_or_else(|| refused("publication_state_ineligible"))?;
            (
                source.manifest.checkpoint.hex,
                Publication::Profiled {
                    operation,
                    state,
                    evidence,
                },
            )
        };

    let binding = project_binding(tx, project).await?;
    if (binding.repository_id, binding.repository_binding_generation)
        != (git.repository_id, git.binding_generation)
    {
        return Err(refused("repository_binding_changed"));
    }
    let target = match binding.publication {
        Some(p) => Some(p.target),
        None if matches!(publication, Publication::Granted(_)) => {
            aq_delivery::commands::onboarded_target(&mut **tx, project, git.clone())
                .await
                .map_err(db)?
                .map(|t| format!("refs/heads/{}", t.default_branch))
        }
        None => None,
    }
    .ok_or_else(|| refused("publication_target_missing"))?;
    let scope = Scope::new(project, git.repository_id, git.binding_generation, &target);
    main_sync::lock_scope(tx, &scope)
        .await
        .map_err(|_| unavailable())?;
    let sync = main_sync::latest(&mut **tx, &scope)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(|| refused("published_main_not_synced"))?;
    if sync.head != q.published_head {
        return Err(refused("published_head_not_latest_main"));
    }
    let base = aq_machine_control::lineage_base(tx, task, &admitted.resolved_object.hex)
        .await?
        .ok_or_else(|| refused("source_lineage_unknown"))?;
    owner.fence(tx).await?;
    Ok(Admission::Observe(Box::new(Frozen {
        report,
        revision: r.receipt.report_digest.as_str().into(),
        task,
        stop_digest,
        original_head,
        base,
        git,
        sync,
        publication,
    })))
}

async fn project_binding(
    tx: &mut PgConnection,
    project: Uuid,
) -> Result<crate::project_bindings::domain::ProjectBinding> {
    let binding: Option<sqlx::types::Json<_>> = sqlx::query_scalar(
        "SELECT binding FROM project_execution_bindings WHERE project_id=$1 FOR SHARE",
    )
    .bind(project)
    .fetch_optional(tx)
    .await
    .map_err(db)?;
    binding
        .map(|v| v.0)
        .ok_or_else(|| refused("project_binding_missing"))
}

async fn granted_publication(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    report: Uuid,
) -> Result<&'static str> {
    use aq_delivery::retained_publication::{
        dispatched, in_flight_operation, in_flight_reason, lock_publication,
    };

    lock_publication(tx, report).await.map_err(db)?;
    if let Some(operation) = in_flight_operation(tx, report, None).await.map_err(db)? {
        let detail = in_flight_reason(tx, operation).await.map_err(db)?;
        let code = if detail.starts_with(MERGE_IN_FLIGHT) {
            MERGE_IN_FLIGHT
        } else {
            PUBLICATION_IN_FLIGHT
        };
        return Err(AppError::ExternalSettlementRefused(code, detail));
    }
    // A grant can retain a task ref without any outbound publication. Respect
    // all known success receipts and treat dispatch with an unknown effect as
    // indeterminate, even when the driver has stopped issuing commands.
    let published: bool = sqlx::query_scalar(
        "SELECT
            EXISTS(SELECT 1 FROM playbook_host_operations WHERE command_name='branch.publish'
                    AND request#>>'{result_ready,result_id}'=$1::uuid::text AND status='published')
         OR EXISTS(SELECT 1 FROM retained_publication_recoveries WHERE report_id=$1
                    AND evidence#>>'{observation,state}'='published')
         OR EXISTS(SELECT 1 FROM delivery_ancestry_receipts WHERE report_id=$1)
         OR EXISTS(SELECT 1 FROM delivery_external_merges WHERE report_id=$1)",
    )
    .bind(report)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if published {
        return Err(refused("publication_state_ineligible"));
    }
    let was_dispatched = dispatched(&mut **tx, Uuid::nil(), report)
        .await
        .map_err(db)?;
    Ok(if was_dispatched {
        "delivery_indeterminate"
    } else {
        "not_published"
    })
}

/// A published result with an exact verified PR merge settles through the same
/// completion and audit path as the periodic reconciler, including on replay.
async fn settle_verified_merge(
    state: &AppState,
    attempt: Uuid,
    q: &Request,
    actor: &ActorPin,
    actor_id: Uuid,
) -> Result<Option<Value>> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    actor.fence(&mut tx).await?;
    // Retain the API's operation identity even after completion released the claim.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("aq.external-settlement:{}", q.operation_id))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    if let Some(receipt) = sqlx::query_scalar::<_, Value>(
        "SELECT receipt FROM delivery_verified_settlements WHERE operation_id=$1",
    )
    .bind(q.operation_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    {
        if receipt["attempt_id"] != json!(attempt)
            || receipt["owner_id"] != json!(actor.id())
            || receipt["actor_id"] != json!(actor_id)
            || receipt["published_head"] != q.published_head
            || receipt["reason"] != q.reason
        {
            return Err(refused("operation_id_conflict"));
        }
        return Ok(Some(receipt));
    }
    let merged: Option<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT m.task_id,m.result_id FROM delivery_merge_evidence m
         JOIN profiled_result_heads h ON h.report_id=m.result_id AND h.attempt_id=m.attempt_id
         WHERE m.attempt_id=$1 ORDER BY m.observed_at_ms LIMIT 1",
    )
    .bind(attempt)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let Some((task, report)) = merged else {
        return Ok(None);
    };
    let Some(verified) =
        aq_playbook_domain::delivery_decisions::verified_merge(&mut tx, task, report)
            .await
            .map_err(|_| unavailable())?
    else {
        return Ok(None);
    };
    // The verified evidence binds the exact published head the pull request
    // merged at and the merge commit it produced (task a931e165, PR #839:
    // the owner settled with the merged head and was refused). Any other head
    // must be the current synced main.
    let exact = ["expected_head_sha", "merge_sha"]
        .iter()
        .any(|key| verified[*key] == q.published_head);
    if !exact {
        let same_binding = aq_delivery::binding_refs::refs_only_sql(
            "s.repository_id",
            "(m.target#>>'{git,binding_generation}')::bigint",
            "s.binding_generation",
        );
        let current_main: bool = sqlx::query_scalar(&format!(
            "SELECT COALESCE($2=(SELECT s.head FROM profiled_main_syncs s
             JOIN delivery_merge_evidence m ON m.project_id=s.project_id AND m.target_ref=s.reference
               AND m.target#>>'{{git,repository_id}}'=s.repository_id::text
               AND {same_binding}
             WHERE m.result_id=$1 ORDER BY s.synced_at_ms DESC,s.recorded_at_ms DESC LIMIT 1),false)",
        )).bind(report).bind(&q.published_head).fetch_one(&mut *tx).await.map_err(db)?;
        if !current_main {
            return Err(refused("published_head_not_verified_merge"));
        }
    }
    tx.commit().await.map_err(db)?;
    let port = crate::playbooks::host_adapters::ServerSettlement(state.clone());
    let now = (state.clock)().timestamp_millis();
    let settled = aq_playbook_domain::delivery_decisions::settle_recorded_merge(
        &port,
        &state.store.pool,
        now,
        (task, report),
    )
    .await
    .map_err(|_| unavailable())?;
    let recovery = if settled.as_deref() == Some("completed") {
        recorded_recovery(state, report, q.operation_id).await?
    } else {
        // Task 353e5757: Graph refused the admitted version after an operator
        // edit. Complete at the current version when the edit left the work's
        // dependencies, workspace and role as admitted; otherwise name the conflict.
        use crate::profiled_execution::settlement::version_recovery::{
            Outcome, Recovery, reconcile,
        };
        let request = Recovery {
            operation_id: q.operation_id,
            reason: &q.reason,
            actor_id,
            owner_id: actor.id(),
        };
        match Box::pin(reconcile(state, report, &request)).await? {
            Outcome::NotApplicable | Outcome::Pending => {
                return Err(refused("verified_merge_settlement_pending"));
            }
            Outcome::Refused(detail) => {
                return Err(AppError::ExternalSettlementRefused(
                    aq_profiled_state::graph_completion::VERSION_CONFLICT,
                    detail,
                ));
            }
            Outcome::Completed(recovery) => {
                let settled = aq_playbook_domain::delivery_decisions::settle_recorded_merge(
                    &port,
                    &state.store.pool,
                    now,
                    (task, report),
                )
                .await
                .map_err(|_| unavailable())?;
                if settled.as_deref() != Some("completed") {
                    return Err(refused("verified_merge_settlement_pending"));
                }
                Some(recovery)
            }
        }
    };
    let mut receipt = json!({"disposition":"delivered_externally", "operation_id":q.operation_id,
        "attempt_id":attempt,"task_id":task,"report_id":report,"owner_id":actor.id(),"actor_id":actor_id,
        "published_head":q.published_head,"reason":q.reason,"previous_publication":"published",
        "delivery_decision":"completed","recorded_at_ms":now});
    if let Some(recovery) = recovery {
        receipt["admitted_task_version"] = recovery["admitted_task"]["version"].clone();
        receipt["completed_task_version"] = recovery["completed_task"]["version"].clone();
        receipt["merge_sha"] = recovery["merge_sha"].clone();
        receipt["version_recovery"] = recovery;
    }
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    actor.fence(&mut tx).await?;
    let inserted: Option<Value> = sqlx::query_scalar("INSERT INTO delivery_verified_settlements(attempt_id,report_id,operation_id,owner_id,receipt)
        VALUES($1,$2,$3,$4,$5) ON CONFLICT(operation_id) DO NOTHING RETURNING receipt")
        .bind(attempt).bind(report).bind(q.operation_id).bind(actor.id()).bind(&receipt)
        .fetch_optional(&mut *tx).await.map_err(db)?;
    let receipt = match inserted {
        Some(receipt) => receipt,
        None => sqlx::query_scalar::<_, Value>(
            "SELECT receipt FROM delivery_verified_settlements WHERE operation_id=$1",
        )
        .bind(q.operation_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?,
    };
    if receipt["attempt_id"] != json!(attempt)
        || receipt["owner_id"] != json!(actor.id())
        || receipt["actor_id"] != json!(actor_id)
        || receipt["published_head"] != q.published_head
        || receipt["reason"] != q.reason
    {
        return Err(refused("operation_id_conflict"));
    }
    tx.commit().await.map_err(db)?;
    Ok(Some(receipt))
}

/// The version recovery `operation` prepared for `report`, when a replay finds
/// the task already completed by it before its receipt was recorded.
async fn recorded_recovery(
    state: &AppState,
    report: Uuid,
    operation: Uuid,
) -> Result<Option<Value>> {
    sqlx::query_scalar(
        "SELECT evidence->'version_recovery' FROM profiled_auto_settlements
         WHERE report_id=$1 AND disposition='confirmed'
           AND evidence#>>'{version_recovery,operation_id}'=$2::text",
    )
    .bind(report)
    .bind(operation)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(db)
}
