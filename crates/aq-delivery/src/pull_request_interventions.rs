//! Owner and global supervisor interventions on a forge pull request:
//! `pull_request.close` and `pull_request.dequeue`. The server makes the forge
//! call with the GitHub App's installation token; this module only reads and
//! writes the rows around it.
//!
//! After the forge accepts the action, [`settle`] records a close in the
//! task's pull request fact and marks the running waits for completion on
//! the driver's next pass. A recorded intervention keeps the driver from
//! queuing the same merge again while GitHub's timeline catches up.
use crate::commands::{Completion, MERGE_QUEUE_MANUAL_REMOVAL};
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
const WAITS: &[&str] = &["pull_request.await_checks", "pull_request.merge"];
pub const DEQUEUE_DETAIL: &str = "dequeued by an owner or global supervisor command";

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

/// Order interventions against delivery steps that can continue the same PR.
/// Hold the lock in the transaction until the forge decision is recorded.
pub async fn lock(db: &mut PgConnection, project: Uuid, number: u64) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("pull-request-delivery:{project}:{number}"))
        .execute(db)
        .await?;
    Ok(())
}

/// Re-read the wait under the pull request lock. The driver's original read
/// may predate the intervention. Let an already recorded merge finish cleanup.
pub async fn complete_wait(
    db: &mut PgConnection,
    project: Uuid,
    number: u64,
    operation: Uuid,
    command: &str,
) -> sqlx::Result<Option<Completion>> {
    if !WAITS.contains(&command) {
        return Ok(None);
    }
    lock(db, project, number).await?;
    let action: Option<String> = sqlx::query_scalar(
        "SELECT request->>'pull_request_intervention' FROM playbook_host_operations o
         WHERE o.operation_id=$1 AND o.request?'pull_request_intervention'
         AND NOT EXISTS (SELECT 1 FROM delivery_merge_evidence m WHERE m.operation_id=o.operation_id)",
    )
    .bind(operation)
    .fetch_optional(db)
    .await?;
    Ok(match (action.as_deref(), command) {
        (Some("close" | "dequeue"), "pull_request.await_checks") => Some(Completion::closed()),
        (Some("close"), _) => Some(Completion::refused("no_pull_request")),
        (Some("dequeue"), _) => Some(Completion {
            diagnostic: Some(MERGE_QUEUE_MANUAL_REMOVAL),
            detail: Some(DEQUEUE_DETAIL.into()),
            ..Completion::new("not_mergeable", json!({}))
        }),
        _ => None,
    })
}

/// The tasks of `project` whose delivery named pull request `number`.
pub async fn backing_tasks(
    db: &mut PgConnection,
    project: Uuid,
    number: u64,
) -> sqlx::Result<Vec<Uuid>> {
    let rows: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT DISTINCT request->>'task' FROM playbook_host_operations
         WHERE command_name=ANY($3) AND request->>'project'=$1
         AND (request->>'pull_request'=$2 OR (command_name='pull_request.open'
              AND status='opened' AND output->>'number'=$2))",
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
/// running waits are marked for completion on the driver's next pass.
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
        "UPDATE playbook_host_operations SET observed_at_ms=NULL,
             request=request || jsonb_build_object('pull_request_intervention',$4::text)
         WHERE status='running' AND command_name=ANY($3)
           AND request->>'project'=$1 AND request->>'pull_request'=$2
         RETURNING operation_id",
    )
    .bind(project.to_string())
    .bind(number.to_string())
    .bind(commands(WAITS))
    .bind(action.as_str())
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

<<<<<<< HEAD
/// A dequeue fences future results too. Only a later confirmed retry that
/// explicitly requests enqueueing lifts it; ordinary retries are insufficient.
=======
/// A dequeue fences the head it removed from the queue: a later result with
/// that same head is not queued again automatically. Only a later confirmed
/// retry that explicitly requests enqueueing lifts it; ordinary retries are
/// insufficient. A result with a different head is not fenced (task e720).
///
/// The dequeued head is the head of the latest merge or check wait on the
/// pull request created at or before the dequeue. When none is known, or
/// `head` is `None`, the dequeue fences every head, as before.
>>>>>>> refs/remotes/central/main
/// Call under the pull request lock, shared with intervention recording.
pub async fn enqueue_blocked(
    db: &mut PgConnection,
    project: Uuid,
    number: u64,
    task: Uuid,
<<<<<<< HEAD
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(
         SELECT 1 FROM (
           SELECT action,recorded_at_ms FROM pull_request_interventions
           WHERE project_id=$1 AND number=$2
           ORDER BY recorded_at_ms DESC,operation_id DESC LIMIT 1
         ) i WHERE i.action='dequeue' AND NOT EXISTS (
           SELECT 1 FROM owner_task_retry_intents r
=======
    head: Option<&str>,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "WITH last AS (
           SELECT action,recorded_at_ms FROM pull_request_interventions
           WHERE project_id=$1 AND number=$2
           ORDER BY recorded_at_ms DESC,operation_id DESC LIMIT 1
         ), approved AS (
           SELECT max(d.created_at) AS at FROM owner_task_retry_intents r
>>>>>>> refs/remotes/central/main
           JOIN dashboard_operations d USING(operation_id)
           WHERE r.project_id=$1 AND r.task_id=$3 AND d.kind='task.retry'
             AND d.disposition='confirmed'
             AND r.request#>'{payload,enqueue}'='true'::jsonb
<<<<<<< HEAD
             AND d.created_at>to_timestamp(i.recorded_at_ms::double precision/1000)
         ))",
=======
         ), closed AS (
           SELECT max(recorded_at_ms) AS at FROM pull_request_interventions
           WHERE project_id=$1 AND number=$2 AND action='close'
         )
         SELECT EXISTS(
           SELECT 1 FROM last,approved,closed WHERE last.action='dequeue'
           AND (approved.at IS NULL
                OR approved.at<=to_timestamp(last.recorded_at_ms::double precision/1000))
           AND ($4::text IS NULL OR EXISTS(
             SELECT 1 FROM pull_request_interventions i
             WHERE i.project_id=$1 AND i.number=$2 AND i.action='dequeue'
               AND i.recorded_at_ms>COALESCE(closed.at,0)
               AND (approved.at IS NULL
                    OR approved.at<=to_timestamp(i.recorded_at_ms::double precision/1000))
               AND COALESCE((
                 SELECT COALESCE(o.request->>'expected_head_sha',o.request->>'result_head')
                 FROM playbook_host_operations o
                 WHERE o.command_name=ANY($5) AND o.request->>'project'=$1::text
                   AND o.request->>'pull_request'=$2::text
                   AND o.created_at_ms<=i.recorded_at_ms
                 ORDER BY o.created_at_ms DESC,o.operation_id DESC LIMIT 1
               ),$4)=$4
           )))",
>>>>>>> refs/remotes/central/main
    )
    .bind(project)
    .bind(i64::try_from(number).unwrap_or(i64::MAX))
    .bind(task)
<<<<<<< HEAD
=======
    .bind(head)
    .bind(commands(WAITS))
>>>>>>> refs/remotes/central/main
    .fetch_one(db)
    .await
}
