//! Advance a read share when the cross-project dependency it serves is
//! satisfied (task f8adbcb2).
//!
//! A task with an approved read share of project P and a cross-project
//! `blocks` dependency on a task in P is told to build on that task's change.
//! The share's pin was taken when it was approved, before the dependency was
//! delivered, so it does not contain that change. When the task is next
//! assembled into an offer and Graph reports the dependency satisfied, AQ
//! re-pins the share to P's current configured head (P's synced main): the
//! head that new requests and owner refreshes use, resolved, verified and
//! retained the same way. Repository, binding generation and access never
//! change here, so no owner decision is needed; a share whose repository or
//! generation moved keeps its existing path (generation re-pin or a new
//! request). Each satisfied dependency advances the share once, recorded in
//! `task_workspace_dependency_advances`; a share with no dependency on its
//! project keeps the explicit pin.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

struct Share {
    target: Uuid,
    revision: i64,
    repository: Uuid,
    generation: i64,
    commit: String,
}

/// Re-pin the task's read shares whose project delivered a satisfied
/// dependency of the task. Run before the offer seals its workspace scope.
pub(crate) async fn advance(
    s: &AppState,
    graph: &crate::agent_access::Runtime,
    home: Uuid,
    task: &aq_admission::TaskRevision,
) -> Result<()> {
    let pool = &s.store.pool;
    let present: bool =
        sqlx::query_scalar("SELECT to_regclass('task_workspace_dependency_advances') IS NOT NULL")
            .fetch_one(pool)
            .await
            .map_err(db)?;
    if !present || s.source_retention.is_none() {
        return Ok(());
    }
    let shares = shares(pool, home, task.task_id).await?;
    if shares.is_empty() {
        return Ok(());
    }
    let edges = Box::pin(
        graph.cross_project_blockers((task.workspace_id, home, task.task_id), s.clock.as_ref()),
    )
    .await
    .map_err(|_| AppError::Maintenance("Graph dependency read unavailable".into()))?;
    let applied: BTreeSet<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT target_project_id,blocker_task_id FROM task_workspace_dependency_advances
         WHERE home_project_id=$1 AND task_id=$2",
    )
    .bind(home)
    .bind(task.task_id)
    .fetch_all(pool)
    .await
    .map_err(db)?
    .into_iter()
    .collect();
    // Satisfied dependencies on each shared project that have not moved the share yet.
    let mut due: BTreeMap<Uuid, Vec<(Uuid, Uuid)>> = BTreeMap::new();
    for edge in edges.iter().filter(|e| e.satisfied) {
        let (Some(blocker), Some(project)) = (edge.blocker_id, edge.blocker_project_id) else {
            continue;
        };
        if shares.iter().any(|share| share.target == project)
            && !applied.contains(&(project, blocker))
        {
            due.entry(project)
                .or_default()
                .push((blocker, edge.edge_id));
        }
    }
    if due.is_empty() || held(pool, task.task_id).await? {
        return Ok(());
    }
    let home_record = super::super::current(s, home).await?;
    for share in shares {
        let Some(blockers) = due.get(&share.target) else {
            continue;
        };
        if let Err(error) = advance_share(s, &home_record, task.task_id, &share, blockers).await {
            tracing::warn!(task = %task.task_id, target = %share.target, ?error,
                "workspace read share dependency advance deferred");
        }
    }
    Ok(())
}

async fn shares(pool: &sqlx::PgPool, home: Uuid, task: Uuid) -> Result<Vec<Share>> {
    // A standing submodule source gets its commit from the parent gitlink.
    let rows = sqlx::query(
        "SELECT s.target_project_id,s.project_revision,s.repository_id,s.binding_generation,s.commit_oid
         FROM task_workspace_sources s
         WHERE s.home_project_id=$1 AND s.task_id=$2 AND s.access='read' AND s.state='approved'
           AND s.target_project_id<>s.home_project_id
           AND NOT EXISTS (SELECT 1 FROM task_workspace_submodule_sources d
               WHERE (d.home_project_id,d.task_id,d.target_project_id)
                   =(s.home_project_id,s.task_id,s.target_project_id))
         ORDER BY s.target_project_id",
    )
    .bind(home)
    .bind(task)
    .fetch_all(pool)
    .await
    .map_err(db)?;
    Ok(rows
        .into_iter()
        .map(|row| Share {
            target: row.get("target_project_id"),
            revision: row.get("project_revision"),
            repository: row.get("repository_id"),
            generation: row.get("binding_generation"),
            commit: row.get("commit_oid"),
        })
        .collect())
}

/// A live attempt holds the task: its read grant names the current pin, so
/// the share moves before the next admission instead. A stopped or finished
/// holder does not count.
async fn held(pool: &sqlx::PgPool, task: Uuid) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM execution_attempts e
         LEFT JOIN profiled_authority_hot h USING(attempt_id)
         WHERE e.task_id=$1 AND e.holds_task
         AND COALESCE(h.state->>'status',e.state->>'status','unknown')
             NOT IN ('finished','declined','never_granted')
         AND COALESCE(h.state#>>'{stop,kind}',e.state#>>'{stop,kind}','unknown')
             NOT IN ('stopped','not_started'))",
    )
    .bind(task)
    .fetch_one(pool)
    .await
    .map_err(db)
}

async fn advance_share(
    s: &AppState,
    home: &ProjectRecord,
    task: Uuid,
    share: &Share,
    blockers: &[(Uuid, Uuid)],
) -> Result<()> {
    let target = super::super::current(s, share.target).await?;
    // A changed repository or generation keeps its own reviewed path.
    if target.binding.repository_id != share.repository
        || target.binding.repository_binding_generation as i64 != share.generation
    {
        return Ok(());
    }
    // The current sharing policy must still let the home project read it.
    aq_project_policy::workspace::request_disposition(home, &target, Access::Read).map_err(
        |_| AppError::Forbidden("workspace sharing policy no longer shares the source".into()),
    )?;
    let commit = source::configured_head(s, &target, task, source::Purpose::Request).await?;
    let pin = SourcePin {
        project_id: share.target,
        project_revision: target.revision,
        repository_id: share.repository,
        binding_generation: target.binding.repository_binding_generation,
        commit,
        access: Access::Read,
    };
    pin.validate(&target).map_err(conflict)?;
    let home_id = home.binding.project_id;
    let ids: Vec<Uuid> = blockers.iter().map(|(blocker, _)| *blocker).collect();
    let mut tx = s.store.pool.begin().await.map_err(db)?;
    store::lock_task(&mut tx, home_id, task).await?;
    store::fence(&mut tx, share.target, target.revision).await?;
    // Move only the pin read above; a concurrent request or edit wins.
    let moved = sqlx::query(
        "UPDATE task_workspace_sources SET project_revision=$4,commit_oid=$5
         WHERE home_project_id=$1 AND task_id=$2 AND target_project_id=$3
           AND state='approved' AND access='read' AND repository_id=$6
           AND binding_generation=$7 AND project_revision=$8 AND commit_oid=$9",
    )
    .bind(home_id)
    .bind(task)
    .bind(share.target)
    .bind(target.revision as i64)
    .bind(&pin.commit)
    .bind(share.repository)
    .bind(share.generation)
    .bind(share.revision)
    .bind(&share.commit)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    if moved.rows_affected() != 1 {
        return Ok(());
    }
    // The delivering merge, where AQ delivered the dependency itself.
    let delivered: BTreeMap<Uuid, String> = sqlx::query_as(
        "SELECT DISTINCT ON (task_id) task_id,merge_sha FROM delivery_merge_evidence
         WHERE project_id=$1 AND task_id=ANY($2) ORDER BY task_id,observed_at_ms DESC",
    )
    .bind(share.target)
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?
    .into_iter()
    .collect();
    let at = (s.clock)().timestamp_millis().max(1);
    for (blocker, edge) in blockers {
        sqlx::query(
            "INSERT INTO task_workspace_dependency_advances
             (home_project_id,task_id,target_project_id,blocker_task_id,edge_id,recorded_at_ms,
              repository_id,binding_generation,previous_project_revision,project_revision,
              previous_commit_oid,commit_oid,delivered_commit_oid)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) ON CONFLICT DO NOTHING",
        )
        .bind(home_id)
        .bind(task)
        .bind(share.target)
        .bind(blocker)
        .bind(edge)
        .bind(at)
        .bind(share.repository)
        .bind(share.generation)
        .bind(share.revision)
        .bind(target.revision as i64)
        .bind(&share.commit)
        .bind(&pin.commit)
        .bind(delivered.get(blocker))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    }
    tx.commit().await.map_err(db)?;
    aq_machine_control::skip_memo::forget(task);
    Ok(())
}
