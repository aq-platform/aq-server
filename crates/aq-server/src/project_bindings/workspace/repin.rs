//! A binding edit that keeps the repository keeps the target's read shares.
//!
//! The binding write calls this in the transaction that raises the target's
//! revision. Read sources pinned at an older revision of the same repository
//! and binding generation are decided again by the rule a new request uses:
//! a source the target preauthorizes is approved at the new revision, a
//! source an owner approved stays approved while the policy still lets the
//! home project ask, and a pending request that still needs its owner moves
//! to the new revision, where the owner can decide it. No task then waits on
//! `workspace_expansion_binding_stale` or on a request nobody can approve.
//! The commit stays; `workspace.binding.reapprove` moves it.
//!
//! A source the policy now refuses, or a preauthorized one whose grant became
//! a request, is left alone: its hold stands until a later edit shares the
//! repository again or its owner reapproves. A changed repository or
//! generation, and every write source, still need a reviewed request.
use super::*;

pub(crate) async fn repin(tx: &mut sqlx::PgConnection, target: &ProjectRecord) -> Result<()> {
    // Absent on a schema older than workspace sources: no share to keep.
    let present: bool =
        sqlx::query_scalar("SELECT to_regclass('task_workspace_sources') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
    if !present {
        return Ok(());
    }
    let binding = &target.binding;
    let rows = sqlx::query(
        "SELECT s.home_project_id,s.task_id,s.state,s.approved_by,h.revision,h.binding,h.validated_at_ms,h.binding_observation
         FROM task_workspace_sources s
         JOIN project_execution_bindings h ON h.project_id=s.home_project_id
         WHERE s.target_project_id=$1 AND s.project_revision<>$2 AND s.repository_id=$3
           AND s.binding_generation=$4 AND s.access='read' AND s.state IN ('approved','pending')
         ORDER BY s.home_project_id,s.task_id FOR UPDATE OF s",
    )
    .bind(binding.project_id)
    .bind(target.revision as i64)
    .bind(binding.repository_id)
    .bind(binding.repository_binding_generation as i64)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    for row in rows {
        let (home_id, task): (Uuid, Uuid) = (row.get("home_project_id"), row.get("task_id"));
        let pending = row.get::<String, _>("state") == "pending";
        let owner_approved = !pending && row.get::<Option<Uuid>, _>("approved_by").is_some();
        // An unreadable home binding never fails the target's edit: its
        // source keeps the old pin.
        let Ok(home) = super::super::record(row) else {
            continue;
        };
        let state =
            match aq_project_policy::workspace::request_disposition(&home, target, Access::Read) {
                Ok(Disposition::Preauthorized) => "approved",
                Ok(Disposition::NeedsApproval) if owner_approved => "approved",
                Ok(Disposition::NeedsApproval) if pending => "pending",
                _ => continue,
            };
        sqlx::query(
            "UPDATE task_workspace_sources SET project_revision=$4,state=$5
             WHERE home_project_id=$1 AND task_id=$2 AND target_project_id=$3",
        )
        .bind(home_id)
        .bind(task)
        .bind(binding.project_id)
        .bind(target.revision as i64)
        .bind(state)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    }
    Ok(())
}
