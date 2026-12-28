//! Durably admit a batch and drive its ordered Graph mutations.
use crate::{
    plan::{BatchSpec, PlanError, PlannedTask, plan, render},
    summary::Direction,
};
use anyhow::{Context, Result, bail, ensure};
use aq_human_work::task_graph::{Dependency, Task};
use chrono::{DateTime, Utc};
use futures_util::future::try_join_all;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, QueryBuilder, Row, types::Json};
use uuid::Uuid;

pub type Timestamp = DateTime<Utc>;

const GRAPH_MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// Graph commits each MutationRequest atomically.
#[async_trait::async_trait]
pub trait Graph: Send + Sync {
    fn valid_request(&self, body: &Value) -> bool;
    async fn node(&self, workspace: Uuid, task: Uuid) -> Result<Option<Value>>;
    async fn mutate(&self, workspace: Uuid, body: Value) -> Result<(u16, Value)>;
}

#[derive(Debug, Clone)]
pub struct StartBatch {
    pub loop_id: Uuid,
    pub batch_id: Uuid,
    pub spec: BatchSpec,
    pub deadline_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StartRefusal {
    #[error("the loop is stopped")]
    LoopStopped,
    #[error("a batch or loop is already open")]
    BatchOpen,
    #[error(transparent)]
    InvalidSpec(#[from] PlanError),
}

fn unavailable(error: impl std::fmt::Display) -> StartRefusal {
    // Keep a distinct retryable reason in the API’s error-carrying variant.
    tracing::warn!(%error, "research start store unavailable");
    StartRefusal::InvalidSpec(PlanError::Unavailable)
}

pub async fn start_loop(
    pool: &PgPool,
    project: Uuid,
    source_id: String,
    direction: Direction,
    now: Timestamp,
) -> Result<Uuid, StartRefusal> {
    let id = Uuid::new_v4();
    let inserted = sqlx::query(
        "INSERT INTO research_loops(id,project_id,source_id,direction,state,created_at)
         VALUES($1,$2,$3,$4,'running',$5)
         ON CONFLICT(project_id) WHERE state='running' DO NOTHING",
    )
    .bind(id)
    .bind(project)
    .bind(source_id)
    .bind(direction.as_str())
    .bind(now)
    .execute(pool)
    .await
    .map_err(unavailable)?;
    if inserted.rows_affected() == 0 {
        return Err(StartRefusal::BatchOpen);
    }
    Ok(id)
}

pub async fn stop_loop(
    pool: &PgPool,
    id: Uuid,
    reason: &str,
    now: Timestamp,
) -> Result<(), StartRefusal> {
    let updated = sqlx::query(
        "UPDATE research_loops SET state='stopped',stopped_at=$2 WHERE id=$1 AND state='running'",
    )
    .bind(id)
    .bind(now)
    .execute(pool)
    .await
    .map_err(unavailable)?;
    if updated.rows_affected() != 0 {
        tracing::info!(loop_id = %id, reason, "research loop stopped");
    } else if !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM research_loops WHERE id=$1)",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .map_err(unavailable)?
    {
        return Err(StartRefusal::LoopStopped);
    }
    Ok(())
}

/// A returned handle means the batch and all its intended tasks were committed.
/// A lost Graph receipt leaves the batch creating for the next drive.
pub async fn start_batch(
    pool: &PgPool,
    graph: &impl Graph,
    request: StartBatch,
    clock: &(dyn Fn() -> Timestamp + Send + Sync),
) -> Result<Uuid, StartRefusal> {
    let id = request.batch_id;
    if retain(pool, graph, request, clock()).await?
        && let Err(error) = drive_batch(pool, graph, id, clock).await
    {
        tracing::warn!(batch_id = %id, %error, "research batch creation awaiting reconciliation");
    }
    Ok(id)
}

async fn retain(
    pool: &PgPool,
    graph: &impl Graph,
    request: StartBatch,
    now: Timestamp,
) -> Result<bool, StartRefusal> {
    let mut tx = pool.begin().await.map_err(unavailable)?;
    // Serializes admission for the loop, including a race with stop_loop.
    let loop_row: Option<(Uuid, String, i64)> =
        sqlx::query_as("SELECT project_id,state,round FROM research_loops WHERE id=$1 FOR UPDATE")
            .bind(request.loop_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?;
    let id = request.batch_id;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM research_batches WHERE id=$1)")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(unavailable)?;
    if exists {
        return Ok(false);
    }
    let Some((project, _, round)) = loop_row.filter(|(_, state, _)| state == "running") else {
        return Err(StartRefusal::LoopStopped);
    };
    let open: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM research_batches WHERE loop_id=$1 AND state<>'finished')",
    )
    .bind(request.loop_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(unavailable)?;
    if open {
        return Err(StartRefusal::BatchOpen);
    }

    let workspace: Uuid = sqlx::query_scalar(
        "SELECT (binding->>'graph_workspace_id')::uuid
         FROM project_execution_bindings WHERE project_id=$1",
    )
    .bind(project)
    .fetch_one(&mut *tx)
    .await
    .map_err(unavailable)?;
    let limits = aq_role_settings::driver_limits(&mut *tx)
        .await
        .map_err(unavailable)?;
    let spec = request.spec;
    if !(1..=256).contains(&spec.stage.len()) || spec.stage.contains('\0') {
        return Err(PlanError::InvalidStage.into());
    }
    let plan = plan(
        id,
        &spec,
        limits.research_chunk_operations as usize,
        GRAPH_MAX_REQUEST_BYTES,
    )?;
    let chunks_total =
        i32::try_from(plan.len()).map_err(|_| PlanError::TooManyItems(spec.items.len()))?;
    let chunks = plan
        .iter()
        .enumerate()
        .map(|(index, chunk)| {
            let body = payload(id, project, &spec, chunk, index);
            if !graph.valid_request(&body) {
                return Err(PlanError::InvalidGraphChunk { chunk_index: index });
            }
            Ok(body)
        })
        .collect::<Result<Vec<_>, _>>()?;

    let inserted = sqlx::query(
        "INSERT INTO research_batches
           (id,loop_id,round,stage,state,deadline_at,spec,chunks_total,created_at,graph_plan)
         VALUES($1,$2,$3,$4,'creating',$5,$6,$7,$8,$9)
         ON CONFLICT(id) DO NOTHING",
    )
    .bind(id)
    .bind(request.loop_id)
    .bind(round)
    .bind(&spec.stage)
    .bind(request.deadline_at)
    .bind(Json(&spec))
    .bind(chunks_total)
    .bind(now)
    .bind(Json(json!({"workspace": workspace, "chunks": chunks})))
    .execute(&mut *tx)
    .await
    .map_err(unavailable)?;
    if inserted.rows_affected() == 0 {
        return Ok(false);
    }
    for chunk in &plan {
        QueryBuilder::<Postgres>::new(
            "INSERT INTO research_tasks(task_id,batch_id,item_index,kind,pair_run,base_task,state) ",
        )
        .push_values(chunk, |mut values, task| {
            values
                .push_bind(task.id)
                .push_bind(id)
                .push_bind(i64::from(task.item_index))
                .push_bind(task.kind.as_str())
                .push_bind(task.pair_run)
                .push_bind(task.base_task)
                .push_bind("pending");
        })
        .build()
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
    }
    tx.commit().await.map_err(unavailable)?;
    Ok(true)
}

fn payload(
    batch: Uuid,
    project: Uuid,
    spec: &BatchSpec,
    chunk: &[PlannedTask],
    index: usize,
) -> Value {
    let operation_id = Uuid::new_v5(&batch, format!("chunk:{index}").as_bytes());
    let tasks = chunk.iter().map(|task| {
        let text = render(spec, task).expect("planned task has a template");
        Task {
            body: text.body,
            acceptance_criteria: text.acceptance_criteria,
            labels: text.labels,
            role: text.role,
            ..Task::active(task.id, text.title)
        }
        .operation(project, None)
    });
    let edges = chunk.iter().filter_map(|task| {
        task.pair_run.map(|run| {
            Dependency {
                id: Uuid::new_v5(&task.id, b"blocks"),
                source: run,
                target: task.id,
                why: Some("Research results for the source pair".into()),
            }
            .operation()
        })
    });
    json!({
        "idempotency_key": operation_id,
        "reason": "Create research batch tasks",
        "operations": tasks.chain(edges).collect::<Vec<_>>(),
    })
}

/// Batches whose tasks are still being posted, for [`drive_batch`] to resume.
pub async fn creating(pool: &PgPool) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT id FROM research_batches WHERE state='creating' ORDER BY deadline_at,id",
    )
    .fetch_all(pool)
    .await
}

/// Resume the retained plan in order. A row lock is held for one chunk so
/// concurrent drivers and the batch finisher see a single posting cursor.
pub async fn drive_batch(
    pool: &PgPool,
    graph: &impl Graph,
    batch: Uuid,
    clock: &(dyn Fn() -> Timestamp + Send + Sync),
) -> Result<()> {
    loop {
        let mut tx = pool.begin().await?;
        let Some(row) = sqlx::query(
            "SELECT l.project_id, b.deadline_at,
                    (b.graph_plan->>'workspace')::uuid AS workspace,
                    (b.graph_plan->'chunks')->b.chunks_posted AS body
             FROM research_batches b JOIN research_loops l ON l.id=b.loop_id
             WHERE b.id=$1 AND b.state='creating' AND b.deadline_at>$2 AND l.state='running'
             FOR UPDATE OF b",
        )
        .bind(batch)
        .bind(clock())
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(());
        };
        let project: Uuid = row.try_get("project_id")?;
        let workspace: Uuid = row.try_get("workspace")?;
        let deadline: Timestamp = row.try_get("deadline_at")?;
        let body: Value = row.try_get("body")?;
        let operations = body["operations"]
            .as_array()
            .context("retained operations")?;
        let ids = operations
            .iter()
            .filter(|op| op["op"] == "create_node")
            .map(|op| serde_json::from_value::<Uuid>(op["id"].clone()))
            .collect::<Result<Vec<_>, _>>()?;
        ensure!(!ids.is_empty(), "retained chunk contains no tasks");

        // A crash can leave any unconfirmed chunk already committed in Graph.
        // The deterministic node ids witness the entire atomic mutation.
        let present = try_join_all(ids.into_iter().map(|id| async move {
            let Some(node) = graph.node(workspace, id).await? else {
                return Ok(false);
            };
            ensure!(
                node["kind"] == "task"
                    && node["workspace_id"] == json!(workspace)
                    && node["metadata"]["aq:project_id"] == json!(project),
                "retained research task id is occupied"
            );
            Ok(true)
        }))
        .await?;
        if present.iter().all(|present| !present) {
            if clock() >= deadline {
                return Ok(());
            }
            let (status, receipt) = graph.mutate(workspace, body.clone()).await?;
            ensure!(
                confirmed(status, &receipt, operations),
                "Graph chunk unconfirmed"
            );
        } else if !present.iter().all(|present| *present) {
            bail!("Graph contains only some of the chunk's tasks");
        }

        let running: bool = sqlx::query_scalar(
            "UPDATE research_batches
             SET chunks_posted=chunks_posted+1,
                 state=CASE WHEN chunks_posted+1=chunks_total THEN 'running' ELSE state END
             WHERE id=$1 RETURNING state='running'",
        )
        .bind(batch)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if running {
            return Ok(());
        }
    }
}

fn confirmed(status: u16, receipt: &Value, operations: &[Value]) -> bool {
    (200..300).contains(&status)
        && receipt["results"].as_array().is_some_and(|results| {
            results.len() == operations.len()
                && results
                    .iter()
                    .zip(operations)
                    .all(|(row, op)| row["id"] == op["id"])
        })
}
