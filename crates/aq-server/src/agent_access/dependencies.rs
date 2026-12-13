//! AQ-owned dependency edges between projects. Graph remains authoritative for
//! the endpoints and for relationships inside its workspaces.
use super::{Runtime, contract, scheduling::SchedulingReadError};
use crate::{AppState, error::AppError};
use futures_util::{StreamExt, TryStreamExt, stream};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Row, Transaction};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;

const FORMAT: u32 = 280;
/// The work and detail schemas' longest dependency list.
pub(super) const MAX_DEPENDENCIES: usize = 800;

pub(super) fn available(_state: &AppState) -> bool {
    #[cfg(feature = "test-support")]
    if _state.store.fixture_profile.is_some_and(|v| v < FORMAT) {
        return false;
    }
    crate::STATE_FORMAT_VERSION >= FORMAT
}

pub(crate) async fn lock(pool: &PgPool) -> sqlx::Result<Transaction<'static, Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('aq.task-dependencies', 0))")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

type Endpoint = (Uuid, Uuid); // Graph workspace and node
type Arc = (Endpoint, Endpoint);

pub(super) async fn closes_cycle(
    db: &mut PgConnection,
    state: &AppState,
    graph: &Runtime,
    (blocker, subject): Arc,
    cross_project: bool,
) -> Result<bool, AppError> {
    let rows: Vec<(Uuid, Uuid, Uuid, Uuid, Uuid)> = sqlx::query_as(
        "SELECT (b.binding->>'graph_workspace_id')::uuid, d.blocker_task,
                (s.binding->>'graph_workspace_id')::uuid, d.subject_task, d.subject_project
         FROM cross_project_task_dependencies d
         JOIN project_execution_bindings b ON b.project_id=d.blocker_project
         JOIN project_execution_bindings s ON s.project_id=d.subject_project
         WHERE d.removed_by_operation IS NULL",
    )
    .fetch_all(&mut *db)
    .await
    .map_err(crate::error::db)?;
    let mut edges = BTreeMap::<Endpoint, Vec<(Endpoint, Uuid, bool)>>::new();
    // Only visit workspaces that can reach the blocker by crossing projects.
    let mut reachable = BTreeSet::from([blocker.0]);
    loop {
        let before = reachable.len();
        for &(from, _, to, _, _) in &rows {
            if reachable.contains(&to) {
                reachable.insert(from);
            }
        }
        if reachable.len() == before {
            break;
        }
    }
    for (from_workspace, from, to_workspace, to, to_project) in rows {
        if reachable.contains(&to_workspace) {
            edges.entry((from_workspace, from)).or_default().push((
                (to_workspace, to),
                to_project,
                true,
            ));
        }
    }
    if !reachable.contains(&subject.0)
        || (!cross_project && !edges.keys().any(|(workspace, _)| *workspace == subject.0))
    {
        return Ok(false);
    }
    // A dispatched local write can still take effect or be replayed after its
    // response is lost. Include those edges while their outcome is unresolved.
    let workspaces: Vec<_> = reachable.into_iter().collect();
    let pending: Vec<(Uuid, Uuid, Uuid, Uuid)> = sqlx::query_as(
        "SELECT i.workspace_id, (e->>'source')::uuid, (e->>'target')::uuid, i.project_id
         FROM dashboard_graph_intents i JOIN dashboard_operations d USING (operation_id)
         CROSS JOIN LATERAL jsonb_array_elements(convert_from(i.body, 'UTF8')::jsonb->'operations') e
         WHERE i.workspace_id=ANY($1) AND d.kind='task.dependency.add'
           AND d.disposition IN ('pending','unknown')
           AND e->>'op'='add_edge' AND e->>'edge_type'='blocks'",
    )
    .bind(&workspaces)
    .fetch_all(db)
    .await
    .map_err(crate::error::db)?;
    for (workspace, from, to, project) in pending {
        edges
            .entry((workspace, from))
            .or_default()
            .push(((workspace, to), project, false));
    }
    let mut queue = VecDeque::from([(subject, cross_project)]);
    let mut seen = BTreeSet::new();
    let mut local = BTreeMap::new();
    let mut live = BTreeMap::new();
    while let Some((at, mixed)) = queue.pop_front() {
        if !seen.insert((at, mixed)) {
            continue;
        }
        if at == blocker && mixed {
            return Ok(true);
        }
        if let Some(next) = edges.get(&at) {
            for &(node, project, crosses_project) in next {
                let present = match live.entry((node, project)) {
                    std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        *entry.insert(task_node(graph, node.0, node.1, project).await?.is_some())
                    }
                };
                if present {
                    queue.push_back((node, mixed || crosses_project));
                }
            }
        }
        let neighbors = match local.entry(at) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let children = match graph
                    .block_relationships(at.0, at.1, true, state.clock.as_ref())
                    .await
                {
                    Ok(children) => children,
                    Err(SchedulingReadError::NotFound) => Vec::new(),
                    Err(error) => return Err(read_error(error)),
                };
                entry.insert(children)
            }
        };
        queue.extend(neighbors.iter().map(|&child| ((at.0, child), mixed)));
    }
    Ok(false)
}

fn read_error(error: SchedulingReadError) -> AppError {
    tracing::debug!(?error, "dependency Graph read unavailable");
    AppError::IdentityUnavailable("dependency Graph read unavailable".into())
}

struct Related {
    edge_id: Uuid,
    version: i64,
    subject_task: Uuid,
    incoming: bool,
    project: Uuid,
    label: String,
    workspace: Uuid,
    task: Uuid,
}

async fn related(
    state: &AppState,
    pool: &PgPool,
    project: Uuid,
    tasks: &[Uuid],
    outgoing: bool,
) -> Result<Vec<Related>, AppError> {
    if !available(state) || tasks.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query(
        "SELECT d.edge_id, d.version, d.subject_task, e.incoming, e.project, e.task,
                b.binding->>'name' AS label, (b.binding->>'graph_workspace_id')::uuid AS workspace
         FROM (
             SELECT edge_id, true AS incoming, blocker_project AS project, blocker_task AS task
             FROM cross_project_task_dependencies
             WHERE subject_project=$1 AND subject_task=ANY($2) AND removed_by_operation IS NULL
             UNION ALL
             SELECT edge_id, false, subject_project, subject_task
             FROM cross_project_task_dependencies
             WHERE $3 AND blocker_project=$1 AND blocker_task=ANY($2) AND removed_by_operation IS NULL
         ) e
         JOIN cross_project_task_dependencies d USING(edge_id)
         JOIN project_execution_bindings b ON b.project_id=e.project
         ORDER BY d.edge_id",
    )
    .bind(project)
    .bind(tasks)
    .bind(outgoing)
    .try_map(|row| {
        Ok(Related {
            edge_id: row.try_get("edge_id")?,
            version: row.try_get("version")?,
            subject_task: row.try_get("subject_task")?,
            incoming: row.try_get("incoming")?,
            project: row.try_get("project")?,
            label: row.try_get("label")?,
            workspace: row.try_get("workspace")?,
            task: row.try_get("task")?,
        })
    })
    .fetch_all(pool)
    .await
    .map_err(crate::error::db)
}

/// Graph deletes incident local edges with a task. Treat missing or deleted
/// endpoints the same way, while keeping the AQ edge ID available for removal.
pub(super) async fn task_node(
    graph: &Runtime,
    workspace: Uuid,
    task: Uuid,
    project: Uuid,
) -> Result<Option<Value>, AppError> {
    let raw = match graph
        .human_get(
            &format!("/v1/workspaces/{workspace}/nodes/{task}"),
            &[],
            1_000_000,
        )
        .await
    {
        Ok(raw) => raw,
        Err(AppError::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    if !contract::upstream_valid("Node", &raw)
        || raw["id"] != json!(task)
        || raw["workspace_id"] != json!(workspace)
    {
        return Err(read_error(SchedulingReadError::InvalidResponse));
    }
    Ok((raw["kind"] == "task"
        && raw["deleted"] == false
        && raw["metadata"]
            .get("aq:project_id")
            .is_none_or(|id| id == &json!(project)))
    .then_some(raw))
}

pub(crate) async fn waiting(
    state: &AppState,
    project: Uuid,
    tasks: &[Uuid],
) -> Result<BTreeSet<Uuid>, AppError> {
    let rows = related(state, &state.store.pool, project, tasks, false).await?;
    if rows.is_empty() {
        return Ok(BTreeSet::new());
    }
    let graph = state
        .agent_access
        .as_deref()
        .ok_or_else(|| read_error(SchedulingReadError::Unavailable))?;
    stream::iter(rows.into_iter().map(|row| async move {
        let node = task_node(graph, row.workspace, row.task, row.project).await?;
        Ok(node
            .filter(|node| node["task_state"] != "completed")
            .map(|_| row.subject_task))
    }))
    .buffered(8)
    .try_filter_map(|task| async move { Ok(task) })
    .try_collect()
    .await
}

#[derive(Default)]
pub(crate) struct View {
    pub blockers: Vec<Value>,
    pub blocks: Vec<Value>,
}

impl View {
    pub fn append(self, data: &mut Value) {
        if !self.blockers.is_empty() {
            data["blockers"] = json!(
                self.blockers
                    .into_iter()
                    .take(MAX_DEPENDENCIES)
                    .collect::<Vec<_>>()
            );
        }
        if !self.blocks.is_empty() {
            data["blocks"] = json!(
                self.blocks
                    .into_iter()
                    .take(MAX_DEPENDENCIES)
                    .collect::<Vec<_>>()
            );
        }
    }

    pub fn append_graph(self, data: &mut Value, root: Uuid) {
        let count = self.blockers.len() + self.blocks.len();
        if count == 0 {
            return;
        }
        let Some(edges) = data["edges"].as_array_mut() else {
            return;
        };
        let capacity = 256_usize.saturating_sub(edges.len());
        let more = self
            .blockers
            .into_iter()
            .map(|edge| (edge, true))
            .chain(self.blocks.into_iter().map(|edge| (edge, false)));
        for (edge, incoming) in more.take(capacity) {
            let (source, target) = if incoming {
                (edge["id"].clone(), json!(root))
            } else {
                (json!(root), edge["id"].clone())
            };
            edges.push(json!({"id":edge["edge_id"],"source":source,"target":target,
                "edge_type":"blocks","description":null,"version":edge["edge_version"],
                "source_revision":null,"target_revision":null,
                "project_id":edge["project_id"],"project_label":edge["project_label"],
                "title":edge["title"],"task_state":edge["task_state"]}));
        }
        let omitted = count.saturating_sub(capacity);
        if omitted > 0 {
            data["truncated"] = json!(true);
        }
        for (field, extra) in [("edges_total", count), ("edges", omitted)] {
            let value = &mut data["omitted"][field];
            let prior: usize = value
                .as_str()
                .and_then(|n| n.parse().ok())
                .unwrap_or_default();
            *value = json!(prior.saturating_add(extra).to_string());
        }
    }
}

pub(crate) async fn view(
    state: &AppState,
    pool: &PgPool,
    (project, task): (Uuid, Uuid),
    visible: impl Fn(Uuid) -> bool,
    work: bool,
) -> Result<View, AppError> {
    let rows = related(state, pool, project, &[task], true).await?;
    let mut view = View::default();
    if rows.is_empty() {
        return Ok(view);
    }
    let graph = state
        .agent_access
        .as_deref()
        .ok_or_else(|| read_error(SchedulingReadError::Unavailable))?;
    let mut reads = stream::iter(rows.into_iter().filter_map(|row| {
        let show = visible(row.project);
        (show || (work && row.incoming)).then_some(async move {
            let node = task_node(graph, row.workspace, row.task, row.project).await?;
            Ok::<_, AppError>((row, node, show))
        })
    }))
    .buffered(8);
    while let Some((row, node, show)) = reads.try_next().await? {
        let Some(node) = node else { continue };
        let satisfied = node["task_state"] == "completed";
        let mut item = if show {
            json!({"edge_id":row.edge_id,"edge_version":row.version.to_string(),
                "id":row.task,"project_id":row.project,"project_label":row.label,
                "title":node["title"],"task_state":node["task_state"]})
        } else {
            json!({"edge_id":null,"id":null,"title":null,"task_state":null})
        };
        if row.incoming {
            item["satisfied"] = json!(satisfied);
            view.blockers.push(item);
        } else {
            view.blocks.push(item);
        }
    }
    Ok(view)
}
