//! Owner and global supervisor interventions on a forge pull request:
//! `pull_request.close` and `pull_request.dequeue`. The server makes the forge
//! call with the GitHub App's installation token; this module only reads and
//! writes the rows around it.
//!
//! A pull request backs an AQ publication when a delivery `pull_request.*`
//! command of the project names it. After the forge accepted the action,
//! [`settle`] records a close in the task's pull request fact (what
//! `work.read` shows the delivery playbook) and makes the publication's
//! running pull request waits due at once. The driver's next pass then reads
//! the closed or dequeued pull request and completes them (`closed`,
//! `no_pull_request` or `not_mergeable`), so the playbook holds the result and
//! no `publication_in_flight` remains. Nothing is completed here: each
//! operation still completes exactly once, through its own driver.
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

/// The commands whose operations name the pull request (`request.pull_request`).
const PULL_REQUEST_COMMANDS: &[&str] = &[
    "pull_request.open",
    "pull_request.await_checks",
    "pull_request.merge",
    "pull_request.close",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Close,
    Dequeue,
}
impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Close => "close",
            Self::Dequeue => "dequeue",
        }
    }
    /// The running waits the forge's answer ends: a close ends both the
    /// check wait and the merge, a dequeue only the merge (queue) wait.
    fn waits(self) -> &'static [&'static str] {
        match self {
            Self::Close => &["pull_request.await_checks", "pull_request.merge"],
            Self::Dequeue => &["pull_request.merge"],
        }
    }
}

/// The AQ publications a pull request backs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Backing {
    /// Tasks whose delivery ran a pull request command on it, sorted.
    pub tasks: Vec<Uuid>,
    /// Their pull request waits still running when the action was recorded.
    pub operations: Vec<Uuid>,
}
impl Backing {
    pub fn to_json(&self) -> Value {
        json!({"tasks": self.tasks, "operations": self.operations})
    }
}

fn commands(list: &[&str]) -> Vec<String> {
    list.iter().map(|c| (*c).to_owned()).collect()
}

/// The tasks of `project` whose delivery named pull request `number`.
pub async fn backing_tasks(
    db: &mut PgConnection,
    project: Uuid,
    number: u64,
) -> sqlx::Result<Vec<Uuid>> {
    let rows: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT DISTINCT request->>'task' FROM playbook_host_operations
         WHERE command_name=ANY($3) AND request->>'project'=$1 AND request->>'pull_request'=$2",
    )
    .bind(project.to_string())
    .bind(number.to_string())
    .bind(commands(PULL_REQUEST_COMMANDS))
    .fetch_all(db)
    .await?;
    let mut tasks: Vec<Uuid> = rows
        .into_iter()
        .flatten()
        .filter_map(|t| Uuid::parse_str(&t).ok())
        .collect();
    tasks.sort();
    tasks.dedup();
    Ok(tasks)
}

/// After the forge accepted `action` on pull request `number` of `project`:
/// a close is recorded in each backing task's pull request fact, and the
/// running waits it ends are made due for the driver's next pass.
pub async fn settle(
    db: &mut PgConnection,
    (project, number): (Uuid, u64),
    action: Action,
    now_ms: i64,
) -> sqlx::Result<Backing> {
    let tasks = backing_tasks(&mut *db, project, number).await?;
    let pr = i64::try_from(number).unwrap_or(i64::MAX);
    if action == Action::Close && !tasks.is_empty() {
        sqlx::query("UPDATE delivery_pull_requests SET state='closed',updated_at_ms=$3 WHERE task_id=ANY($1) AND number=$2 AND state='open'")
            .bind(&tasks)
            .bind(pr)
            .bind(now_ms)
            .execute(&mut *db)
            .await?;
    }
    let mut operations: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE playbook_host_operations SET observed_at_ms=NULL
         WHERE status='running' AND command_name=ANY($3)
           AND request->>'project'=$1 AND request->>'pull_request'=$2
         RETURNING operation_id",
    )
    .bind(project.to_string())
    .bind(number.to_string())
    .bind(commands(action.waits()))
    .fetch_all(&mut *db)
    .await?;
    operations.sort();
    Ok(Backing { tasks, operations })
}

/// One intervention as it is recorded.
pub struct Receipt<'a> {
    pub operation_id: Uuid,
    pub action: Action,
    pub project_id: Uuid,
    /// `owner/name`.
    pub repository: &'a str,
    pub number: u64,
    pub reason: &'a str,
    /// `owner` or `supervisor`.
    pub caller_kind: &'static str,
    pub caller_id: Uuid,
    /// Hex SHA-256 of the request that the operation ID names.
    pub payload_digest: &'a str,
    pub tasks: &'a [Uuid],
    pub response: &'a Value,
    pub recorded_at_ms: i64,
}

/// The recorded `(payload_digest, response)` of `operation`, if any.
pub async fn recorded(
    db: &mut PgConnection,
    operation: Uuid,
) -> sqlx::Result<Option<(String, Value)>> {
    sqlx::query_as(
        "SELECT payload_digest,response FROM pull_request_interventions WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_optional(db)
    .await
}

/// Record `r` once. A concurrent first record of the same operation wins;
/// the caller answers with what [`recorded`] then reads.
pub async fn record(db: &mut PgConnection, r: &Receipt<'_>) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO pull_request_interventions(operation_id,action,project_id,repository,number,reason,caller_kind,caller_id,payload_digest,task_ids,response,recorded_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) ON CONFLICT(operation_id) DO NOTHING")
        .bind(r.operation_id)
        .bind(r.action.as_str())
        .bind(r.project_id)
        .bind(r.repository)
        .bind(i64::try_from(r.number).unwrap_or(i64::MAX))
        .bind(r.reason)
        .bind(r.caller_kind)
        .bind(r.caller_id)
        .bind(r.payload_digest)
        .bind(r.tasks)
        .bind(r.response)
        .bind(r.recorded_at_ms)
        .execute(db)
        .await?;
    Ok(())
}

/// The latest `limit` interventions on pull requests that backed `task`'s
/// delivery, newest first: its delivery history beside the pull request fact.
pub async fn task_history(pool: &PgPool, task: Uuid, limit: i64) -> sqlx::Result<Vec<Value>> {
    let rows = sqlx::query(
        "SELECT operation_id,action,repository,number,reason,caller_kind,recorded_at_ms,response
         FROM pull_request_interventions WHERE task_ids @> ARRAY[$1]::uuid[]
         ORDER BY recorded_at_ms DESC,operation_id LIMIT $2",
    )
    .bind(task)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let response: Value = r.get("response");
            json!({
                "operation_id": r.get::<Uuid, _>("operation_id"),
                "action": r.get::<String, _>("action"),
                "repository": r.get::<String, _>("repository"),
                "number": r.get::<i64, _>("number"),
                "reason": r.get::<String, _>("reason"),
                "actor": r.get::<String, _>("caller_kind"),
                "recorded_at_ms": r.get::<i64, _>("recorded_at_ms"),
                "forge": response["forge"].clone(),
            })
        })
        .collect())
}
