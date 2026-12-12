use super::*;
use crate::agent_access::dependencies;
use sqlx::{Postgres, Transaction};

#[derive(Clone, Copy)]
pub(crate) enum Change {
    Add { project: Uuid, blocker: Uuid },
    Remove { id: Uuid, version: i64 },
}

fn missing(local: bool) -> ApiError {
    if local {
        return ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "blocker_not_in_project",
            "Blocker task was not found in the subject's project",
        );
    }
    ApiError::new(
        StatusCode::NOT_FOUND,
        "blocker_not_found",
        "Blocker task was not found in the specified project",
    )
}

impl<P: GraphPayload> GraphAction<P> {
    /// The agent route checks its read grant before dispatching this adapter.
    pub(super) fn blocker_scope(&self, project: Uuid) -> ApiResult<()> {
        let delegated = aq_supervisor_control::read::acting_supervisor();
        let allowed = self.supervisor.as_ref().is_none_or(|p| {
            p.project_id.is_none_or(|id| id == project)
                && p.scopes.iter().any(|s| s == "graph.read")
        }) && delegated
            .and_then(|s| s.project_id)
            .is_none_or(|id| id == project);
        if allowed {
            Ok(())
        } else {
            Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "blocker_project_forbidden",
                "The caller cannot read the blocker's project",
            ))
        }
    }

    pub(super) async fn blocker(
        &self,
        state: &AppState,
        project: Uuid,
        task: Uuid,
        local: bool,
    ) -> ApiResult<Uuid> {
        let record =
            project_bindings::current(state, project)
                .await
                .map_err(|error| match error {
                    AppError::NotFound(_) => missing(local),
                    _ => ApiError::from(error),
                })?;
        let workspace = record.binding.graph_workspace_id;
        if workspace.is_nil() || record.binding.graph_adapter_reference != "aq.graph.configured" {
            return Err(ApiError::unavailable());
        }
        let node = dependencies::task_node(runtime(state)?, workspace, task, project).await?;
        let node = node.ok_or_else(|| missing(local))?;
        // Preserve the explicit metadata fence on local machine references.
        if local && self.machine() && node["metadata"]["aq:project_id"] != json!(project) {
            return Err(missing(local));
        }
        Ok(workspace)
    }
}

pub(super) struct Write {
    pub subject: (Uuid, Uuid),
    pub operation: Uuid,
}

impl Write {
    pub async fn add(
        &self,
        mut tx: Transaction<'_, Postgres>,
        (project, task): (Uuid, Uuid),
        actor: Uuid,
        resume: bool,
    ) -> Result<Outcome> {
        let (subject_project, subject_task) = self.subject;
        let added: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO cross_project_task_dependencies
             (edge_id,subject_project,subject_task,blocker_project,blocker_task,added_by,resume_held)
             VALUES($1,$2,$3,$4,$5,$6,$7)
             ON CONFLICT (subject_project,subject_task,blocker_project,blocker_task)
                 WHERE removed_by_operation IS NULL DO NOTHING
             RETURNING edge_id",
        )
        .bind(self.operation)
        .bind(subject_project)
        .bind(subject_task)
        .bind(project)
        .bind(task)
        .bind(actor)
        .bind(resume)
        .fetch_optional(&mut *tx)
        .await
        .map_err(crate::error::db)?;
        let id = match added {
            Some(id) => id,
            None => sqlx::query_scalar(
                "SELECT edge_id FROM cross_project_task_dependencies
                 WHERE subject_project=$1 AND subject_task=$2 AND blocker_project=$3
                   AND blocker_task=$4 AND removed_by_operation IS NULL",
            )
            .bind(subject_project)
            .bind(subject_task)
            .bind(project)
            .bind(task)
            .fetch_one(&mut *tx)
            .await
            .map_err(crate::error::db)?,
        };
        tx.commit().await.map_err(crate::error::db)?;
        Ok(confirmed_edge(id, 1))
    }

    /// A missing AQ edge can still be an ordinary Graph edge.
    pub async fn remove(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        id: Uuid,
        expected: i64,
    ) -> Result<Option<Outcome>> {
        let (project, task) = self.subject;
        let row: Option<(Uuid, Uuid, i64)> = sqlx::query_as(
            "SELECT subject_project,subject_task,version FROM cross_project_task_dependencies
             WHERE edge_id=$1",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(crate::error::db)?;
        let Some((owner_project, owner_task, version)) = row else {
            return Ok(None);
        };
        if (owner_project, owner_task) != (project, task) || version != 1 {
            return Ok(Some(Outcome::refused("dependency_not_found")));
        }
        if version != expected {
            return Ok(Some(stale("graph_edge", version as u64)));
        }
        sqlx::query(
            "UPDATE cross_project_task_dependencies SET version=2,removed_by_operation=$2
             WHERE edge_id=$1",
        )
        .bind(id)
        .bind(self.operation)
        .execute(&mut **tx)
        .await
        .map_err(crate::error::db)?;
        Ok(Some(confirmed_edge(id, 2)))
    }
}

fn confirmed_edge(id: Uuid, version: i64) -> Outcome {
    let edge = existing::entity("graph_edge", id, Some(version.to_string()));
    Outcome::confirmed(vec![edge.clone()], vec![edge])
}

pub(super) async fn receipt(
    state: &AppState,
    kind: &str,
    op: &actions::Operation,
) -> ApiResult<Option<Outcome>> {
    let Scope::Project { project_id } = op.scope else {
        return Ok(None);
    };
    if !dependencies::available(state) {
        return Ok(None);
    }
    let found: Option<(Uuid, i64)> = match kind {
        "task.dependency.add" => {
            sqlx::query_as(
                "SELECT edge_id,1::bigint FROM cross_project_task_dependencies
                 WHERE edge_id=$1 AND subject_project=$2 AND
                       (NOT resume_held OR EXISTS
                        (SELECT 1 FROM task_limit_overrides WHERE operation_id=$1))",
            )
            .bind(op.operation_id)
            .bind(project_id)
            .fetch_optional(&state.store.pool)
            .await?
        }
        "task.dependency.remove" => {
            sqlx::query_as(
                "SELECT edge_id,version FROM cross_project_task_dependencies
                 WHERE removed_by_operation=$1 AND subject_project=$2",
            )
            .bind(op.operation_id)
            .bind(project_id)
            .fetch_optional(&state.store.pool)
            .await?
        }
        _ => None,
    };
    Ok(found.map(|(id, version)| confirmed_edge(id, version)))
}
