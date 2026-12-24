//! Binding-aware dependency requests for authorized callers. Graph owns edges and readiness.
//! Untrusted Graph output never supplies names, enabled state or project grants.
use crate::task_list::Owner;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid cross-project dependency")]
    Invalid,
    #[error("project or task unavailable")]
    Missing,
    #[error("project or task cannot be edited now")]
    Conflict,
    /// The running attempt that holds the task; stopping it settles the refusal.
    #[error("a running attempt holds the task")]
    AttemptHoldsTask(Uuid),
    /// Another dependency edit or offer holds the task's lock; nothing changed.
    #[error("another dependency edit holds the task")]
    Busy,
    /// The project (subject or blocker) whose binding is disabled.
    #[error("project execution is disabled")]
    ProjectDisabled(Uuid),
    #[error("dependency service unavailable")]
    Unavailable,
}

impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}
type Result<T> = std::result::Result<T, Error>;

/// Keep the offer publisher and dependency edits from crossing between the
/// no-live-attempt check and the Graph commit. A later prebuilt offer is still
/// subject to the normal authoritative pre-grant ready and revision checks.
pub async fn lock_task(
    conn: &mut PgConnection,
    task: Uuid,
) -> std::result::Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended('aq-cross-dependency:' || $1::uuid::text,0))")
        .bind(task).fetch_one(conn).await
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Edit {
    Add {
        operation_id: Uuid,
        expected_version: String,
        blocker_project_id: Uuid,
        blocker_id: Uuid,
    },
    Remove {
        operation_id: Uuid,
        expected_version: String,
        edge_id: Uuid,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub cursor: Option<Uuid>,
}

pub struct Binding {
    pub workspace: Uuid,
    pub enabled: bool,
    name: String,
}

pub async fn authorize(
    conn: &mut PgConnection,
    owner: &Owner<'_>,
    project: Uuid,
) -> Result<Binding> {
    let found: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM users WHERE id=$1 AND role='owner' AND email=$2
        AND issuer IS NOT DISTINCT FROM $3 AND subject IS NOT DISTINCT FROM $4 FOR SHARE",
    )
    .bind(owner.id)
    .bind(owner.email)
    .bind(owner.issuer)
    .bind(owner.subject)
    .fetch_optional(&mut *conn)
    .await?;
    if found.is_none() {
        return Err(Error::Conflict);
    }
    bindings(conn, &[project])
        .await?
        .remove(&project)
        .ok_or(Error::Missing)
}

/// Look up bound projects after the caller has authorized the subject project.
pub async fn bindings(conn: &mut PgConnection, ids: &[Uuid]) -> Result<HashMap<Uuid, Binding>> {
    let rows = sqlx::query(
        "SELECT project_id,(binding->>'graph_workspace_id')::uuid AS workspace,
        binding->>'name' AS name, (binding->>'enabled')::boolean AS enabled
        FROM project_execution_bindings b WHERE project_id=ANY($1)
        AND binding->>'graph_adapter_reference'='aq.graph.configured'
        AND to_jsonb(b)->>'deleted' IS NULL ORDER BY project_id FOR SHARE",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    let mut result = HashMap::new();
    for row in rows {
        let workspace: Uuid = row.try_get("workspace")?;
        if !workspace.is_nil() {
            result.insert(
                row.try_get("project_id")?,
                Binding {
                    workspace,
                    name: row.try_get("name")?,
                    enabled: row.try_get("enabled")?,
                },
            );
        }
    }
    Ok(result)
}

/// A stopped or finished holder can accept blockers for its next admission.
/// Unknown execution state remains busy. Keep removals fenced by every claim.
/// Returns the holding attempt that still refuses an add.
async fn busy_for_add(conn: &mut PgConnection, task: Uuid) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT e.attempt_id FROM execution_attempts e
         LEFT JOIN profiled_authority_hot h USING(attempt_id)
         WHERE e.task_id=$1 AND e.holds_task
         AND COALESCE(h.state->>'status',e.state->>'status','unknown')
             NOT IN ('finished','declined','never_granted')
         AND COALESCE(h.state#>>'{stop,kind}',e.state#>>'{stop,kind}','unknown')
             NOT IN ('stopped','not_started')
         ORDER BY e.attempt_id LIMIT 1",
    )
    .bind(task)
    .fetch_optional(conn)
    .await?)
}

async fn busy(conn: &mut PgConnection, task: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM execution_attempts WHERE task_id=$1 AND holds_task)",
    )
    .bind(task)
    .fetch_one(conn)
    .await?)
}

fn version(text: &str) -> Option<i64> {
    if text.starts_with('0') || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<i64>().ok().filter(|n| *n > 0)
}

impl Edit {
    pub async fn body(
        &self,
        conn: &mut PgConnection,
        scope: &Binding,
        project: Uuid,
        task: Uuid,
    ) -> Result<Value> {
        self.body_for_resume(conn, scope, project, task, false)
            .await
    }

    /// Supervisor hold conversion checks resumability before posting the edge.
    /// It may retain the stopped attempt's task claim until replacement.
    pub async fn body_for_resume(
        &self,
        conn: &mut PgConnection,
        scope: &Binding,
        project: Uuid,
        task: Uuid,
        resume_held: bool,
    ) -> Result<Value> {
        let (id, v, change) = match self {
            Self::Add {
                operation_id,
                expected_version,
                blocker_project_id,
                blocker_id,
            } => {
                if blocker_project_id == &project || blocker_id.is_nil() || *blocker_id == task {
                    return Err(Error::Invalid);
                }
                let other = bindings(conn, &[*blocker_project_id])
                    .await?
                    .remove(blocker_project_id)
                    .ok_or(Error::Missing)?;
                if !scope.enabled {
                    return Err(Error::ProjectDisabled(project));
                }
                if !other.enabled {
                    return Err(Error::ProjectDisabled(*blocker_project_id));
                }
                (
                    *operation_id,
                    expected_version,
                    json!({"action":"add","blocker_workspace_id":other.workspace,
                    "blocker_project_id":blocker_project_id,"blocker_id":blocker_id}),
                )
            }
            Self::Remove {
                operation_id,
                expected_version,
                edge_id,
            } if !edge_id.is_nil() => (
                *operation_id,
                expected_version,
                json!({"action":"remove","edge_id":edge_id}),
            ),
            _ => return Err(Error::Invalid),
        };
        let expected_version = version(v).ok_or(Error::Invalid)?;
        if id.is_nil() || task.is_nil() {
            return Err(Error::Invalid);
        }
        if !lock_task(conn, task).await? {
            return Err(if matches!(self, Self::Add { .. }) {
                Error::Busy
            } else {
                Error::Conflict
            });
        }
        if !resume_held {
            if matches!(self, Self::Add { .. }) {
                if let Some(attempt) = busy_for_add(conn, task).await? {
                    return Err(Error::AttemptHoldsTask(attempt));
                }
            } else if busy(conn, task).await? {
                return Err(Error::Conflict);
            }
        }
        Ok(
            json!({"operation_id":id,"project_id":project,"task_id":task,"expected_version":expected_version,"change":change}),
        )
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    edge_id: Uuid,
    version: String,
}

impl Receipt {
    pub fn response(&self) -> Result<Value> {
        if self.edge_id.is_nil() || version(&self.version).is_none() {
            return Err(Error::Unavailable);
        }
        Ok(json!({"edge_id":self.edge_id,"version":self.version}))
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    project_id: Option<Uuid>,
    task_id: Option<Uuid>,
    can_add: Option<bool>,
    version: Option<String>,
    items: Vec<Edge>,
    next_cursor: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edge {
    task_id: Option<Uuid>,
    edge_id: Uuid,
    direction: String,
    satisfied: bool,
    other: Option<Endpoint>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    project_id: Uuid,
    workspace_id: Uuid,
    task_id: Uuid,
    title: String,
    task_state: String,
}

impl Page {
    pub async fn response(
        self,
        conn: &mut PgConnection,
        scope: &Binding,
        project: Uuid,
        task: Option<Uuid>,
    ) -> Result<Value> {
        if self.task_id != task
            || self.items.len() > 64
            || self
                .next_cursor
                .is_some_and(|id| self.items.last().is_none_or(|e| e.edge_id != id))
        {
            return Err(Error::Unavailable);
        }
        let mut reply = if let Some(task) = task {
            let v = self.version.ok_or(Error::Unavailable)?;
            if version(&v).is_none() {
                return Err(Error::Unavailable);
            }
            let can_add = self.can_add.ok_or(Error::Unavailable)?
                && scope.enabled
                && busy_for_add(conn, task).await?.is_none();
            json!({"task_id":task,"version":v,"can_add":can_add})
        } else {
            if self.project_id != Some(project) {
                return Err(Error::Unavailable);
            }
            json!({"project_id":project})
        };
        let ids: Vec<_> = self
            .items
            .iter()
            .filter_map(|e| e.other.as_ref().map(|o| o.project_id))
            .collect();
        let grants = bindings(conn, &ids).await?;
        let mut items = Vec::with_capacity(self.items.len());
        for edge in self.items {
            if !matches!(edge.direction.as_str(), "incoming" | "outgoing") || edge.edge_id.is_nil()
            {
                return Err(Error::Unavailable);
            }
            let other = edge.other.and_then(|o| {
                let b = grants.get(&o.project_id)?;
                (b.workspace == o.workspace_id && o.project_id != project).then(|| {
                    json!({"task_id":o.task_id,"title":o.title,"task_state":o.task_state,
                        "project_id":o.project_id,"project_name":b.name,"enabled":b.enabled})
                })
            });
            let mut item = json!({"edge_id":edge.edge_id,"direction":edge.direction,"satisfied":edge.satisfied,"other":other});
            if task.is_none() {
                item["task_id"] = json!(edge.task_id.ok_or(Error::Unavailable)?);
            }
            items.push(item);
        }
        reply["items"] = Value::Array(items);
        reply["next_cursor"] = json!(self.next_cursor);
        Ok(reply)
    }
}
