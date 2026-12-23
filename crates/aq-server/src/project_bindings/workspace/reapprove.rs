//! Apply an explicit owner answer without widening a retained workspace pin.
use super::*;

/// The owner answers with this JSON object. Free prose is deliberately not an
/// authorization format: every approved dimension must be unambiguous.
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
    decision_id: Uuid,
    decision_revision: i64,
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
    let mut tx = s.store.pool.begin().await.map_err(db)?;
    store::owner(&mut tx, actor.id).await?;
    #[cfg(feature = "supervisor_full_access")]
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
    let answer: Option<String> = sqlx::query_scalar(
        "SELECT answer FROM question_decisions WHERE decision_id=$1 AND decision_revision=$2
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
    let approved = answer
        .as_deref()
        .and_then(|a| serde_json::from_str::<Approval>(a).ok());
    if approved.as_ref() != Some(&expected) {
        return Err(AppError::Forbidden(
            "matching answered owner decision required; answer must be the exact approval JSON"
                .into(),
        ));
    }
    // Only the binding revision changes. A new repository, generation, commit,
    // or access needs a separately reviewed source request.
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
    if previous["state"] != "approved"
        || previous["access"] != json!(body.access)
        || previous["repository_id"] != json!(target.binding.repository_id)
        || previous["binding_generation"] != json!(target.binding.repository_binding_generation)
        || previous["project_revision"] == json!(target.revision)
    {
        return Err(conflict(
            "workspace source is not a stale approval for this exact scope",
        ));
    }
    let pin = SourcePin {
        project_id: body.target_project_id,
        project_revision: target.revision,
        repository_id: target.binding.repository_id,
        binding_generation: target.binding.repository_binding_generation,
        commit: previous["commit_oid"]
            .as_str()
            .ok_or(AppError::Internal)?
            .into(),
        access: body.access,
    };
    pin.validate(&target).map_err(conflict)?;
    sqlx::query(
        "UPDATE task_workspace_sources SET project_revision=$4,approved_by=$5
        WHERE home_project_id=$1 AND task_id=$2 AND target_project_id=$3",
    )
    .bind(body.home_project_id)
    .bind(body.task_id)
    .bind(body.target_project_id)
    .bind(target.revision as i64)
    .bind(actor.id)
    .execute(&mut *tx)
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
            "previous":previous,"project_revision":target.revision,"answered_by":actor.id}))
        .execute(&mut *tx).await.map_err(db)?;
    let response = store::view_on(&mut tx, body.home_project_id, body.task_id).await?;
    tx.commit().await.map_err(db)?;
    aq_machine_control::skip_memo::forget(body.task_id);
    Ok(Json(response))
}
