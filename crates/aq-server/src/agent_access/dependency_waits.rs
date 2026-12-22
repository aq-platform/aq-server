//! Bounded observation of live Graph blockers for the supervisor digest.
use super::*;
use aq_playbook_domain::supervisor_digest::DependencyWait;
use chrono::DateTime;
use sqlx::PgPool;
use std::collections::BTreeMap;

#[derive(Default)]
pub(crate) struct Scan {
    cursors: BTreeMap<Uuid, String>,
}

impl Scan {
    pub(crate) async fn observe(
        &mut self,
        state: &AppState,
        pool: &PgPool,
        now: i64,
        threshold: u64,
    ) -> std::result::Result<Vec<DependencyWait>, crate::error::AppError> {
        let Some(graph) = &state.agent_access else {
            return Ok(Vec::new());
        };
        let projects: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT project_id, (binding->>'graph_workspace_id')::uuid
             FROM project_execution_bindings b
             WHERE binding->>'enabled'='true' AND to_jsonb(b)->>'deleted' IS NULL
               AND binding->>'graph_adapter_reference'='aq.graph.configured'",
        )
        .fetch_all(pool)
        .await
        .map_err(crate::error::db)?;
        let projects: BTreeMap<_, _> = projects.into_iter().collect();
        let workspaces: std::collections::BTreeSet<_> = projects.values().copied().collect();
        self.cursors.retain(|id, _| workspaces.contains(id));
        let cutoff = now.saturating_sub(threshold as i64);
        let mut waits = Vec::new();
        for workspace in workspaces {
            let after = self.cursors.get(&workspace).map(String::as_str);
            let page = match task_page(graph, workspace, 24, after).await {
                Ok(page) => page,
                Err(error) => {
                    self.cursors.remove(&workspace);
                    tracing::debug!(%workspace, ?error, "dependency wait scan deferred");
                    continue;
                }
            };
            for node in page["items"].as_array().into_iter().flatten() {
                let project = parse_id(&node["metadata"]["aq:project_id"]);
                let task = parse_id(&node["id"]);
                let since = timestamp(&node["updated_at"]);
                let (Some(project), Some(task), Some(since)) = (project, task, since) else {
                    continue;
                };
                if node["task_state"] != "active"
                    || node["retired"] != false
                    || since > cutoff
                    || projects.get(&project) != Some(&workspace)
                {
                    continue;
                }
                let Ok(context) = dependency_context(graph, workspace, task).await else {
                    continue;
                };
                waits.extend(waits_in_context(&context, (project, task), since, cutoff));
            }
            match page["next_cursor"].as_str() {
                Some(next) => {
                    self.cursors.insert(workspace, next.to_owned());
                }
                None => {
                    self.cursors.remove(&workspace);
                }
            }
        }
        Ok(waits)
    }
}

fn waits_in_context(
    context: &Value,
    (project, task): (Uuid, Uuid),
    since: i64,
    cutoff: i64,
) -> impl Iterator<Item = DependencyWait> + '_ {
    let blockers = aq_human_work::blockers(context, task).unwrap_or_default();
    blockers.into_iter().filter_map(move |b| {
        let edge = parse_id(&b["edge_id"])?;
        let blocker = parse_id(&b["id"])?;
        let nodes = context["nodes"].as_array()?;
        let edges = context["edges"].as_array()?;
        let edge_time = edges
            .iter()
            .find(|e| e["id"] == b["edge_id"])
            .and_then(|e| timestamp(&e["created_at"]))?;
        let blocker_time = nodes
            .iter()
            .find(|n| n["id"] == b["id"])
            .and_then(|n| timestamp(&n["updated_at"]))?;
        let since_ms = since.max(edge_time).max(blocker_time);
        (b["satisfied"] == false && since_ms <= cutoff).then(|| DependencyWait {
            project,
            task,
            blocker,
            edge,
            why: b["why"]
                .as_str()
                .unwrap_or(aq_human_work::dependency::UNSPECIFIED)
                .to_owned(),
            since_ms,
        })
    })
}

fn parse_id(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
}

fn timestamp(value: &Value) -> Option<i64> {
    Some(
        DateTime::parse_from_rfc3339(value.as_str()?)
            .ok()?
            .timestamp_millis(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_open_edges_show_their_reason_and_recent_or_completed_edges_do_not() {
        let (project, task, open, completed, recent) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let date = "2026-01-01T00:00:00Z";
        let later = "2026-01-01T01:00:00Z";
        let node = |id, state, updated| json!({"id":id,"deleted":false,"task_state":state,"updated_at":updated});
        let edge = |source| {
            json!({"id":Uuid::new_v4(),"edge_type":"blocks","source":source,"target":task,
                "deleted":false,"description":"Public events API","created_at":date})
        };
        let context = json!({
            "nodes":[node(open,"active",date),node(completed,"completed",date),node(recent,"active",later)],
            "edges":[edge(open),edge(completed),edge(recent)]
        });
        let since = timestamp(&json!(date)).unwrap();
        let waits: Vec<_> = waits_in_context(&context, (project, task), since, since + 1).collect();
        assert_eq!(waits.len(), 1);
        assert_eq!(waits[0].blocker, open);
        assert_eq!(waits[0].why, "Public events API");
    }
}
