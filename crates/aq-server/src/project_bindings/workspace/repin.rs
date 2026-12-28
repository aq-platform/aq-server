//! Reevaluate read shares after a binding edit. A revision-only change keeps
//! the commit. A generation change needs a configured head verified and
//! retained for the new generation before the pin can move.
use super::*;
use std::collections::BTreeMap;

pub(crate) async fn revision(tx: &mut sqlx::PgConnection, target: &ProjectRecord) -> Result<()> {
    // Absent on a schema older than workspace sources: no share to keep.
    let present: bool =
        sqlx::query_scalar("SELECT to_regclass('task_workspace_sources') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
    if !present {
        return Ok(());
    }
    let sources = eligible_sources(
        &mut *tx,
        target,
        "AND s.binding_generation=$4",
        "FOR UPDATE OF s",
    )
    .await?;
    for source in sources {
        sqlx::query(
            "UPDATE task_workspace_sources SET project_revision=$4,state=$5
             WHERE home_project_id=$1 AND task_id=$2 AND target_project_id=$3",
        )
        .bind(source.home)
        .bind(source.task)
        .bind(target.binding.project_id)
        .bind(target.revision as i64)
        .bind(source.state)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    }
    Ok(())
}

struct ReadSource {
    home: Uuid,
    task: Uuid,
    generation: i64,
    commit: String,
    state: &'static str,
}

async fn eligible_sources<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    target: &ProjectRecord,
    filter: &str,
    lock: &str,
) -> Result<Vec<ReadSource>> {
    let binding = &target.binding;
    let rows = sqlx::query(&format!(
        "SELECT s.home_project_id,s.task_id,s.binding_generation,s.commit_oid,s.state,s.approved_by,
                h.revision,h.binding,h.validated_at_ms,h.binding_observation
         FROM task_workspace_sources s
         JOIN project_execution_bindings h ON h.project_id=s.home_project_id
         WHERE s.target_project_id=$1 AND s.repository_id=$2 AND s.access='read'
           AND (s.project_revision<>$3 OR s.binding_generation<>$4)
           AND s.state IN ('approved','pending') AND to_jsonb(h)->>'deleted' IS NULL {filter}
         ORDER BY s.home_project_id,s.task_id {lock}",
    ))
    .bind(binding.project_id)
    .bind(binding.repository_id)
    .bind(target.revision as i64)
    .bind(binding.repository_binding_generation as i64)
    .fetch_all(executor)
    .await
    .map_err(db)?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let pending = row.get::<String, _>("state") == "pending";
            let owner_approved = !pending && row.get::<Option<Uuid>, _>("approved_by").is_some();
            let mut source = ReadSource {
                home: row.get("home_project_id"),
                task: row.get("task_id"),
                generation: row.get("binding_generation"),
                commit: row.get("commit_oid"),
                state: "approved",
            };
            let home = super::super::record(row).ok()?;
            match aq_project_policy::workspace::request_disposition(&home, target, Access::Read) {
                Ok(Disposition::Preauthorized) => {}
                Ok(Disposition::NeedsApproval) if owner_approved => {}
                Ok(Disposition::NeedsApproval) if pending => source.state = "pending",
                _ => return None,
            }
            Some(source)
        })
        .collect())
}

/// Called after a binding write and on each main sync pass, including startup.
pub(crate) async fn recheck(s: &AppState, target: Option<Uuid>) {
    if s.source_retention.is_some()
        && let Err(error) = recheck_on(s, target).await
    {
        tracing::warn!(?target, ?error, "workspace generation re-pin deferred");
    }
}

async fn recheck_on(s: &AppState, target: Option<Uuid>) -> Result<()> {
    let pool = &s.store.pool;
    let present: bool =
        sqlx::query_scalar("SELECT to_regclass('task_workspace_generation_repins') IS NOT NULL")
            .fetch_one(pool)
            .await
            .map_err(db)?;
    if !present {
        return Ok(());
    }
    let targets: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT b.project_id FROM project_execution_bindings b
         JOIN task_workspace_sources s ON s.target_project_id=b.project_id
         WHERE ($1::uuid IS NULL OR b.project_id=$1) AND to_jsonb(b)->>'deleted' IS NULL
           AND b.binding->>'enabled'='true' AND b.binding->>'repository_id'=s.repository_id::text
           AND b.binding->>'repository_binding_generation'<>s.binding_generation::text
           AND s.access='read' AND s.state IN ('approved','pending') ORDER BY b.project_id",
    )
    .bind(target)
    .fetch_all(pool)
    .await
    .map_err(db)?;
    for target in targets {
        if let Err(error) = refresh_generation(s, target).await {
            tracing::warn!(%target, ?error, "workspace generation re-pin deferred");
        }
    }
    Ok(())
}

async fn refresh_generation(s: &AppState, id: Uuid) -> Result<()> {
    // A standing submodule source gets its commit from the parent gitlink.
    const FILTER: &str = "AND s.binding_generation<>$4 AND NOT EXISTS (
        SELECT 1 FROM task_workspace_submodule_sources d
        WHERE (d.home_project_id,d.task_id,d.target_project_id)=(s.home_project_id,s.task_id,s.target_project_id))";

    let pool = &s.store.pool;
    let target = super::super::current(s, id).await?;
    let generation = target.binding.repository_binding_generation;
    let mut heads = BTreeMap::new();
    for source in eligible_sources(pool, &target, FILTER, "").await? {
        let commit = match source::configured_head(
            s,
            &target,
            source.task,
            source::Purpose::Request,
        )
        .await
        {
            Ok(commit) => commit,
            Err(error) => {
                tracing::warn!(%id, task = %source.task, ?error, "workspace configured head unavailable for re-pin");
                continue;
            }
        };
        let pin = SourcePin {
            project_id: id,
            project_revision: target.revision,
            repository_id: target.binding.repository_id,
            binding_generation: generation,
            commit,
            access: Access::Read,
        };
        pin.validate(&target).map_err(conflict)?;
        heads.insert((source.home, source.task), pin.commit);
    }
    if heads.is_empty() {
        return Ok(());
    }

    // Git resolution runs outside the binding lock. Recheck sharing and lock
    // the sources against concurrent requests before using the resolved heads.
    let mut tx = pool.begin().await.map_err(db)?;
    super::super::lock_binding(&mut tx).await?;
    store::fence(&mut tx, id, target.revision).await?;
    let mut changed = Vec::new();
    for source in eligible_sources(&mut *tx, &target, FILTER, "FOR UPDATE OF s").await? {
        let Some(commit) = heads.get(&(source.home, source.task)) else {
            continue;
        };
        sqlx::query(
            "UPDATE task_workspace_sources SET project_revision=$4,state=$5,binding_generation=$6,commit_oid=$7
             WHERE home_project_id=$1 AND task_id=$2 AND target_project_id=$3",
        )
        .bind(source.home)
        .bind(source.task)
        .bind(id)
        .bind(target.revision as i64)
        .bind(source.state)
        .bind(generation as i64)
        .bind(commit)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query(
            "INSERT INTO task_workspace_generation_repins
             (repin_id, recorded_at_ms, home_project_id, task_id, target_project_id, repository_id,
              project_revision, previous_binding_generation, binding_generation, previous_commit_oid, commit_oid)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
        )
        .bind(Uuid::new_v4())
        .bind((s.clock)().timestamp_millis().max(0))
        .bind(source.home)
        .bind(source.task)
        .bind(id)
        .bind(target.binding.repository_id)
        .bind(target.revision as i64)
        .bind(source.generation)
        .bind(generation as i64)
        .bind(source.commit)
        .bind(commit)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        changed.push(source.task);
    }
    tx.commit().await.map_err(db)?;
    for task in changed {
        aq_machine_control::skip_memo::forget(task);
    }
    Ok(())
}
