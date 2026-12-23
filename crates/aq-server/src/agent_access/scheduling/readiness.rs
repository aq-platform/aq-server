//! Graph's blocker aggregate for one task. A bounded Context cannot say that
//! every blocker is complete; this read covers all of them.
use super::{Result, Runtime, SchedulingReadError, contract, now, observed_now};
use aq_admission::TaskRevision;
use aq_human_work::BlockerSummary;

/// The longest list of unsatisfied blocker ids Graph returns.
const NAMED_LIMIT: u16 = 200;
/// Graph's largest relationship page.
const PAGE_LIMIT: u16 = 200;
/// The most blockers one task's offer pages through.
const MAX_BLOCKERS: u64 = 10_000;

impl Runtime {
    /// The task's blockers, aggregated by Graph regardless of Context bounds.
    pub async fn scheduling_readiness(&self, task: &TaskRevision) -> Result<BlockerSummary> {
        self.scheduling_readiness_clock(task, &now, false).await
    }
    /// As [`Self::scheduling_readiness`], timed by the daemon's clock.
    pub(crate) async fn scheduling_readiness_current(
        &self,
        task: &TaskRevision,
        clock: &(dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync),
    ) -> Result<BlockerSummary> {
        let observed_now = || observed_now(clock);
        self.scheduling_readiness_clock(task, &observed_now, false)
            .await
    }
    async fn scheduling_readiness_clock(
        &self,
        task: &TaskRevision,
        clock: &(dyn Fn() -> Result<u64> + Sync),
        local_counts: bool,
    ) -> Result<BlockerSummary> {
        let mut query = vec![("limit".into(), NAMED_LIMIT.to_string())];
        if local_counts {
            query.push(("local_counts".into(), "true".into()));
        }
        let (value, ..) = self
            .scheduling_get_clock(
                &format!(
                    "/v1/workspaces/{}/nodes/{}/readiness",
                    task.workspace_id, task.task_id
                ),
                &query,
                65_536,
                clock,
                false,
            )
            .await?;
        if !contract::upstream_valid("ReadinessSummary", &value) {
            return Err(SchedulingReadError::InvalidResponse);
        }
        BlockerSummary::parse(&value).ok_or(SchedulingReadError::InvalidResponse)
    }
    /// Every live `blocks` edge into the task, paged from Graph's relationship
    /// reads, as the ids of their sources. A bounded Context cannot list them.
    /// The list must match Graph's aggregate, which must say every one is
    /// complete; otherwise the read fails.
    pub(crate) async fn scheduling_completed_blockers(
        &self,
        task: &TaskRevision,
        clock: &(dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync),
    ) -> Result<Vec<uuid::Uuid>> {
        let blockers = self
            .block_relationships(task.workspace_id, task.task_id, false, clock)
            .await?;
        let mut summary = self.scheduling_readiness_current(task, clock).await?;
        let listed = blockers.len() as u64;
        // A remote completion gates execution, but its commits belong to a
        // different repository. Require an exact local count for ancestry.
        if summary.ready && summary.total > listed {
            summary = self
                .scheduling_readiness_clock(task, &|| observed_now(clock), true)
                .await?;
        }
        if !summary.ready || summary.total != listed {
            return Err(SchedulingReadError::InvalidResponse);
        }
        Ok(blockers)
    }

    /// Task IDs at the opposite end of every live blocks edge for this node.
    /// Endpoints can belong to different AQ projects in the Graph workspace.
    pub(crate) async fn block_relationships(
        &self,
        workspace: uuid::Uuid,
        task: uuid::Uuid,
        outgoing: bool,
        clock: &(dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync),
    ) -> Result<Vec<uuid::Uuid>> {
        let other = if outgoing { "target" } else { "source" };
        self.block_edges(workspace, task, outgoing, clock)
            .await?
            .iter()
            .map(|edge| {
                edge[other]
                    .as_str()
                    .and_then(|id| id.parse().ok())
                    .ok_or(SchedulingReadError::InvalidResponse)
            })
            .collect()
    }

    pub(crate) async fn block_edges(
        &self,
        workspace: uuid::Uuid,
        task: uuid::Uuid,
        outgoing: bool,
        clock: &(dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync),
    ) -> Result<Vec<serde_json::Value>> {
        let observed_now = || observed_now(clock);
        let path = format!("/v1/workspaces/{workspace}/nodes/{task}/relationships");
        let (workspace, task) = (workspace.to_string(), task.to_string());
        let (direction, this, other) = if outgoing {
            ("outgoing", "source", "target")
        } else {
            ("incoming", "target", "source")
        };
        let mut blockers = std::collections::BTreeMap::<uuid::Uuid, serde_json::Value>::new();
        let mut cursor: Option<String> = None;
        let total = loop {
            let mut query = vec![
                ("edge_type".to_owned(), "blocks".to_owned()),
                ("direction".to_owned(), direction.to_owned()),
                ("limit".to_owned(), PAGE_LIMIT.to_string()),
            ];
            query.extend(cursor.take().map(|c| ("cursor".to_owned(), c)));
            let (page, ..) = self
                .scheduling_get_clock(&path, &query, 1_048_576, &observed_now, false)
                .await?;
            if !contract::upstream_valid("RelationshipPage", &page) {
                return Err(SchedulingReadError::InvalidResponse);
            }
            let total = page["total"].as_u64().filter(|n| *n <= MAX_BLOCKERS);
            let total = total.ok_or(SchedulingReadError::InvalidResponse)?;
            let before = blockers.len();
            for edge in page["items"].as_array().into_iter().flatten() {
                let source = edge[other].as_str().and_then(|s| s.parse().ok());
                let live = edge["edge_type"] == "blocks"
                    && edge["deleted"] == false
                    && edge[this] == task.as_str()
                    && edge["workspace_id"] == workspace.as_str();
                match source {
                    Some(source) if live && !blockers.contains_key(&source) => {
                        blockers.insert(source, edge.clone());
                    }
                    _ => return Err(SchedulingReadError::InvalidResponse),
                }
            }
            if blockers.len() as u64 > total {
                return Err(SchedulingReadError::InvalidResponse);
            }
            match page["next_cursor"].as_str() {
                // Each further page must make progress, so paging ends.
                Some(next) if !next.is_empty() && blockers.len() > before => {
                    cursor = Some(next.to_owned())
                }
                Some(_) => return Err(SchedulingReadError::InvalidResponse),
                _ => break total,
            }
        };
        if blockers.len() as u64 != total {
            return Err(SchedulingReadError::InvalidResponse);
        }
        Ok(blockers.into_values().collect())
    }
}
