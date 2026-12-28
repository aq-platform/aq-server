//! Apply a scoped owner choice or explicit answer without widening a workspace pin:
//! refresh an approved read share, or approve the exact pending expansion
//! request the answered scope names.
//!
//! Self-repair R10: read-only access between the owner's projects is not asked
//! of the owner. With Setting `global.supervisor_limits.read_grants_enabled`
//! the global supervisor (or the owner) sends no decision and approves or
//! refreshes the read request itself; the target's sharing policy still
//! decides whether the home project may ask at all.
//!
//! Refresh (option a, task c6ad6b3c): reapproving an approved share re-resolves
//! the target's current configured head through the same configured_head /
//! named_head path a new `task.workspace.request` uses, retains it in
//! `task_workspace_retained_bases` before the pin commits, and moves both
//! `project_revision` and `commit_oid`. This also applies when the share already
//! sits at the current target revision but its commit is older than the head,
//! so an approved share no longer stays pinned to its first request's commit.
//! Repository, binding generation and access never change here; those still
//! need a separately reviewed source request. The audit records the previous
//! and new `commit_oid`. A pending request keeps its reviewed commit.
use super::*;

/// Legacy explicit structured-answer format. Scoped choices carry their
/// authorization on the stored option, independently of the display label.
#[derive(Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Approval {
    action: String,
    home_project_id: Uuid,
    task_id: Uuid,
    workspace_id: Uuid,
    target_project_id: Uuid,
    access: Access,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reapprove {
    /// The answered owner decision; absent for a read grant the caller makes itself.
    #[serde(default)]
    decision_id: Option<Uuid>,
    #[serde(default)]
    decision_revision: Option<i64>,
    home_project_id: Uuid,
    task_id: Uuid,
    workspace_id: Uuid,
    target_project_id: Uuid,
    access: Access,
}

pub(super) async fn reapprove(
    State(s): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Json(body): Json<Reapprove>,
) -> Result<Json<Value>> {
    if aq_supervisor_control::read::acting_supervisor().is_some_and(|s| s.project_id.is_some()) {
        return Err(AppError::Forbidden(
            "binding reapproval requires a global supervisor or owner".into(),
        ));
    }
    let home = home_task(&s, body.home_project_id, body.task_id).await?;
    if home.binding.graph_workspace_id != body.workspace_id {
        return Err(conflict("workspace does not match task binding"));
    }
    let target = super::super::current(&s, body.target_project_id).await?;
    // Keep current sharing policy effective; an answer approves one request,
    // never a project-wide grant or a replacement repository.
    aq_project_policy::workspace::request_disposition(&home, &target, body.access).map_err(
        |_| AppError::Forbidden("workspace sharing policy refuses approved scope".into()),
    )?;
    let own_grant = body.decision_id.is_none() && body.decision_revision.is_none();
    if own_grant {
        let (limits, _) = aq_role_settings::supervisor_limits(&s.store.pool)
            .await
            .map_err(|_| AppError::Internal)?;
        if body.access != Access::Read || limits.read_grants_enabled != 1 {
            return Err(AppError::Forbidden(
                "a grant without an answered owner decision needs read access and Setting global.supervisor_limits.read_grants_enabled set to 1"
                    .into(),
            ));
        }
    }
    let mut tx = s.store.pool.begin().await.map_err(db)?;
    store::owner(&mut tx, actor.id).await?;
    if aq_supervisor_control::owner::fence(&mut tx, (s.clock)().timestamp_millis().max(0) as u64)
        .await
        .map_err(|e| AppError::Forbidden(e.1.into()))?
        .is_some_and(|owner| owner.id != actor.id)
    {
        return Err(AppError::Forbidden(
            "supervisor owner authorization changed".into(),
        ));
    }
    store::lock_task(&mut tx, body.home_project_id, body.task_id).await?;
    store::fence(&mut tx, body.home_project_id, home.revision).await?;
    store::fence(&mut tx, body.target_project_id, target.revision).await?;
    let decision = sqlx::query(
        "SELECT * FROM question_decisions WHERE decision_id=$1 AND decision_revision=$2
         AND state='answered' AND answered_by=$3 AND project_id=$4 AND task_id=$5 AND workspace_id=$6 FOR SHARE",
    ).bind(body.decision_id).bind(body.decision_revision).bind(actor.id)
        .bind(body.home_project_id).bind(body.task_id).bind(body.workspace_id)
        .fetch_optional(&mut *tx).await.map_err(db)?;
    let expected = Approval {
        action: "workspace.binding.reapprove".into(),
        home_project_id: body.home_project_id,
        task_id: body.task_id,
        workspace_id: body.workspace_id,
        target_project_id: body.target_project_id,
        access: body.access,
    };
    let approved = decision.as_ref().is_some_and(|row| {
        let answer = row.get::<Option<String>, _>("answer");
        if row.get::<Option<String>, _>("selected_option_id").is_some() {
            let options = row.get::<Option<Value>, _>("options").and_then(|v| {
                serde_json::from_value::<Vec<aq_wait_engine::question::ChoiceOption>>(v).ok()
            });
            let selected = row.get::<Option<String>, _>("selected_option_id");
            let scope = options
                .as_deref()
                .filter(|options| aq_wait_engine::question::valid_options(options))
                .and_then(|options| {
                    options
                        .iter()
                        .find(|o| Some(&o.option_id) == selected.as_ref())
                })
                .filter(|o| Some(&o.label) == answer.as_ref())
                .and_then(|o| o.workspace_approval.as_ref());
            return row.get::<Option<String>, _>("asked_by").is_some()
                && scope.is_some_and(|scope| {
                    scope.home_project_id == body.home_project_id
                        && scope.task_id == body.task_id
                        && scope.workspace_id == body.workspace_id
                        && scope.target_project_id == body.target_project_id
                        && scope.target_project_revision == target.revision
                        && scope.access == "read"
                        && body.access == Access::Read
                });
        }
        // Keep the explicit structured-answer format for existing callers.
        // A displayed choice label never falls back to prose/JSON parsing.
        answer
            .as_deref()
            .and_then(|a| serde_json::from_str::<Approval>(a).ok())
            .as_ref()
            == Some(&expected)
    });
    if !approved && !own_grant {
        return Err(AppError::Forbidden(
            "matching answered owner decision required; answer must be the exact approval JSON or a scoped owner choice"
                .into(),
        ));
    }
    // Repository, generation and access stay fixed. A new repository,
    // generation or access needs a separately reviewed source request.
    let previous: Option<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(w) FROM task_workspace_sources w WHERE home_project_id=$1 AND task_id=$2
         AND target_project_id=$3 FOR UPDATE",
    )
    .bind(body.home_project_id)
    .bind(body.task_id)
    .bind(body.target_project_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let previous = previous.ok_or_else(|| conflict("workspace source request not found"))?;
    if previous["project_revision"] == json!(target.revision) {
        // Only an audit that recorded the applied commit makes a retry a no-op.
        // A reapproval recorded before commit refresh existed kept the old
        // commit, so the same answered decision may still refresh it once.
        let applied: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM command_audit WHERE command='workspace.binding.reapprove'
             AND decision='allow' AND task_id=$1 AND project_id=$2 AND target @> $3
             AND target ? 'commit_oid')",
        )
        .bind(body.task_id)
        .bind(body.home_project_id)
        .bind(json!({"scope":expected,"decision_id":body.decision_id,
                "decision_revision":body.decision_revision,"project_revision":target.revision,
                "answered_by":actor.id}))
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if applied
            && previous["state"] == "approved"
            && previous["access"] == json!(body.access)
            && previous["repository_id"] == json!(target.binding.repository_id)
            && previous["binding_generation"] == json!(target.binding.repository_binding_generation)
        {
            let mut response = store::view_on(&mut tx, body.home_project_id, body.task_id).await?;
            response["approval"] = json!({"decision_id":body.decision_id,
                "decision_revision":body.decision_revision,"scope":expected,
                "target_project_revision":target.revision,"answered_by":actor.id});
            tx.commit().await.map_err(db)?;
            return Ok(Json(response));
        }
    }
    let same_pin = |p: &Value| {
        p["access"] == json!(body.access)
            && p["repository_id"] == json!(target.binding.repository_id)
            && p["binding_generation"] == json!(target.binding.repository_binding_generation)
    };
    if previous["state"] == "pending" {
        // The answer approves this exact pending expansion request: its pinned
        // revision, repository, generation, commit and access stay unchanged.
        if !same_pin(&previous) || previous["project_revision"] != json!(target.revision) {
            return Err(conflict(
                "pending workspace request does not match the approved scope",
            ));
        }
        let approved = sqlx::query(
            "UPDATE task_workspace_sources SET state='approved',approved_by=$5
             WHERE home_project_id=$1 AND task_id=$2 AND target_project_id=$3
             AND project_revision=$4 AND state='pending'",
        )
        .bind(body.home_project_id)
        .bind(body.task_id)
        .bind(body.target_project_id)
        .bind(target.revision as i64)
        .bind(actor.id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if approved.rows_affected() != 1 {
            return Err(conflict("workspace request changed or was already decided"));
        }
    } else {
        if previous["state"] != "approved" || !same_pin(&previous) {
            return Err(conflict(
                "workspace source is not an approved share or pending request for this exact scope; \
                 a repository, binding generation or access change needs a new task.workspace.request",
            ));
        }
        // Re-pin to the current configured head. Request purpose retains the
        // base before this transaction commits the new pin.
        let commit =
            source::configured_head(&s, &target, body.task_id, source::Purpose::Request).await?;
        let pin = SourcePin {
            project_id: body.target_project_id,
            project_revision: target.revision,
            repository_id: target.binding.repository_id,
            binding_generation: target.binding.repository_binding_generation,
            commit,
            access: body.access,
        };
        pin.validate(&target).map_err(conflict)?;
        sqlx::query(
            "UPDATE task_workspace_sources SET project_revision=$4,commit_oid=$5,approved_by=$6
            WHERE home_project_id=$1 AND task_id=$2 AND target_project_id=$3",
        )
        .bind(body.home_project_id)
        .bind(body.task_id)
        .bind(body.target_project_id)
        .bind(target.revision as i64)
        .bind(&pin.commit)
        .bind(actor.id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    }
    let commit_oid: Option<String> = sqlx::query_scalar(
        "SELECT commit_oid FROM task_workspace_sources WHERE home_project_id=$1 AND task_id=$2
         AND target_project_id=$3",
    )
    .bind(body.home_project_id)
    .bind(body.task_id)
    .bind(body.target_project_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let id = Uuid::new_v4();
    let supervisor = aq_supervisor_control::read::acting_supervisor();
    sqlx::query("INSERT INTO command_audit(audit_id,recorded_at_ms,caller_kind,caller_id,task_id,project_id,
        command,grant_operation,target,decision,request_id)
        VALUES($1,$2,$3,$4,$5,$6,'workspace.binding.reapprove','project.admin',$7,'allow',$1)")
        .bind(id).bind((s.clock)().timestamp_millis().max(0))
        .bind(if supervisor.is_some() { "supervisor" } else { "owner" })
        .bind(supervisor.map_or(actor.id, |s| s.actor_id)).bind(body.task_id).bind(body.home_project_id)
        .bind(json!({"scope":expected,"decision_id":body.decision_id,"decision_revision":body.decision_revision,
            "previous":previous,"previous_commit_oid":previous["commit_oid"],"commit_oid":commit_oid,
            "project_revision":target.revision,"answered_by":actor.id}))
        .execute(&mut *tx).await.map_err(db)?;
    let mut response = store::view_on(&mut tx, body.home_project_id, body.task_id).await?;
    response["approval"] = json!({"decision_id":body.decision_id,
        "decision_revision":body.decision_revision,"scope":expected,
        "target_project_revision":target.revision,"answered_by":actor.id});
    tx.commit().await.map_err(db)?;
    aq_machine_control::skip_memo::forget(body.task_id);
    Ok(Json(response))
}
