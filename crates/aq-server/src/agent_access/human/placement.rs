//! A rolling, read-only Graph scan for projects without polling workers.
//! The only persisted effect is a change to the existing offer observation.
use super::*;
use aq_playbook_domain::placement_preflight::{Check, Observation};
use aq_project_policy::ProjectRecord;
use std::collections::BTreeMap;

fn check<'a>(state: &'a AppState, record: &'a ProjectRecord) -> Check<'a> {
    Check {
        record,
        projects: &state.config.projects,
        offline_after_secs: state.config.workers.offline_after_secs,
        hosted_git_enabled: state.source_retention.is_some()
            && state
                .config
                .delivery
                .as_ref()
                .is_some_and(|d| d.git_http_socket.is_some()),
        now: (state.clock)().timestamp_millis(),
    }
}

pub(super) async fn inspect(
    state: &AppState,
    record: &ProjectRecord,
    task: Uuid,
    metadata: &Value,
) -> Result<Option<Observation>> {
    let pool = &state.store.pool;
    let catalog = crate::profiled_execution::definitions::catalog(state, pool).await?;
    check(state, record)
        .inspect(pool, &catalog, task, metadata)
        .await
        .map_err(crate::error::db)
}

#[derive(Default)]
pub struct Sweep {
    after: Option<Uuid>,
    cursors: BTreeMap<Uuid, String>,
}

impl Sweep {
    pub async fn tick(&mut self, state: &AppState) -> Result<()> {
        let Some(graph) = state.agent_access.as_ref() else {
            return Ok(());
        };
        if !crate::role_settings::tables(state) {
            return Ok(());
        }
        let pool = &state.store.pool;
        let next: Option<(Uuid,bool)> = sqlx::query_as(
            "SELECT p.project_id, NOT EXISTS(SELECT FROM project_execution_bindings b
                WHERE b.project_id<>p.project_id AND b.binding->>'graph_workspace_id'=p.binding->>'graph_workspace_id')
             FROM project_execution_bindings p WHERE p.deleted IS NULL AND p.binding->>'enabled'='true'
             ORDER BY (p.project_id>$1) DESC, p.project_id LIMIT 1"
        ).bind(self.after).fetch_optional(pool).await.map_err(crate::error::db)?;
        let Some((project, unique)) = next else {
            return Ok(());
        };
        self.after = Some(project);
        let record = crate::project_bindings::current(state, project).await?;
        let workspace = record.binding.graph_workspace_id;
        let cursor = self.cursors.remove(&project);
        let page = graph
            .scheduling_ready_current(workspace, 8, cursor.as_deref(), state.clock.as_ref())
            .await
            .map_err(|_| unavailable())?;
        if let Some(cursor) = page.next_cursor {
            self.cursors.insert(project, cursor);
        }
        if page.items.is_empty() {
            return Ok(());
        }
        let catalog = crate::profiled_execution::definitions::catalog(state, pool).await?;
        for item in page.items {
            let task = item.revision.task_id;
            let metadata = &item.node["metadata"];
            match metadata.get("aq:project_id") {
                Some(id) if *id != json!(project) => continue,
                None if !unique => continue,
                _ => {}
            }
            let inspect = check(state, &record);
            let result = async {
                let Some(observation) = inspect
                    .inspect(pool, &catalog, task, metadata)
                    .await
                    .map_err(crate::error::db)?
                else {
                    return Ok(());
                };
                if observation.changed().map_err(crate::error::db)? {
                    let fresh = graph
                        .scheduling_task_ready_current(&item.revision, state.clock.as_ref())
                        .await
                        .map_err(|_| unavailable())?;
                    if fresh.items.iter().any(|now| now.revision == item.revision) {
                        inspect
                            .reconcile(pool, observation)
                            .await
                            .map_err(crate::error::db)?;
                    }
                }
                Ok::<_, AppError>(())
            }
            .await;
            if let Err(error) = result {
                tracing::warn!(%project,%task,?error,"placement check deferred");
            }
        }
        Ok(())
    }
}
