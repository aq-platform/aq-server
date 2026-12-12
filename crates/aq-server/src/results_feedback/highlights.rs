//! Results feed highlights. Graph owns tasks; this module keeps a local
//! projection of each bound project's tasks (title, labels, state, story
//! points) current from a background sync, writes one stored card when a
//! milestone task or a whole spec label completes, and serves both reads from
//! single indexed queries. A project's first complete scan is a baseline that
//! writes no cards, so the feed starts empty.
use super::contract::{DeliveredTask, HighlightItem, HighlightKind, HighlightMedia, ProgressEntry};
use super::feed_settings::FeedSettings;
use crate::{AppState, error::AppError};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::collections::{BTreeMap, BTreeSet};
use tokio::sync::watch;
use uuid::Uuid;

type Result<T> = std::result::Result<T, AppError>;
fn db(e: sqlx::Error) -> AppError {
    crate::error::db(e)
}

/// One Graph task as the projection keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedTask {
    pub task_id: Uuid,
    pub title: String,
    pub labels: Vec<String>,
    pub task_state: String,
    pub story_points: Option<i32>,
    pub version: i64,
    pub updated_at_ms: i64,
}
impl ObservedTask {
    /// A live task node of `workspace`; `None` for anything else.
    pub fn from_node(node: &Value, workspace: Uuid) -> Option<Self> {
        if node["kind"] != "task"
            || node["workspace_id"].as_str()?.parse::<Uuid>().ok()? != workspace
            || node["deleted"] != false
            || node["retired"] != false
        {
            return None;
        }
        let task_state = node["task_state"].as_str()?;
        if !matches!(task_state, "draft" | "active" | "completed" | "canceled") {
            return None;
        }
        let mut labels: Vec<String> = node["labels"]
            .as_array()?
            .iter()
            .map(|l| l.as_str().map(str::to_owned))
            .collect::<Option<_>>()?;
        labels.sort();
        labels.dedup();
        Some(Self {
            task_id: node["id"]
                .as_str()?
                .parse()
                .ok()
                .filter(|id: &Uuid| !id.is_nil())?,
            title: node["title"].as_str()?.into(),
            labels,
            task_state: task_state.into(),
            story_points: aq_human_work::story_points(node).map(i32::from),
            version: node["version"].as_i64().filter(|v| *v > 0)?,
            updated_at_ms: chrono::DateTime::parse_from_rfc3339(node["updated_at"].as_str()?)
                .ok()?
                .timestamp_millis(),
        })
    }
}

async fn lock_project(tx: &mut Transaction<'_, Postgres>, project: Uuid) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("results.projection:{project}"))
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// Records one page of a project's tasks and writes the cards its newly
/// completed tasks earn. Returns the number of cards written.
pub async fn observe(
    pool: &PgPool,
    project: Uuid,
    tasks: &[ObservedTask],
    now_ms: i64,
) -> Result<usize> {
    observe_tasks(pool, project, tasks, now_ms, false).await
}

/// Applies a whole Graph scan atomically, including removals and the baseline.
/// No completion decision may see only the first page of a scan.
pub async fn observe_scan(
    pool: &PgPool,
    project: Uuid,
    tasks: &[ObservedTask],
    now_ms: i64,
) -> Result<usize> {
    observe_tasks(pool, project, tasks, now_ms, true).await
}

async fn observe_tasks(
    pool: &PgPool,
    project: Uuid,
    tasks: &[ObservedTask],
    now_ms: i64,
    complete_scan: bool,
) -> Result<usize> {
    let mut tx = pool.begin().await.map_err(db)?;
    lock_project(&mut tx, project).await?;
    let baseline: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM result_projection_syncs WHERE project_id=$1)",
    )
    .bind(project)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let ids: Vec<Uuid> = tasks.iter().map(|t| t.task_id).collect();
    let previous: BTreeMap<Uuid, (String, i64, bool)> = sqlx::query(
        "SELECT task_id,task_state,graph_version,live FROM result_task_projection
         WHERE project_id=$1 AND task_id=ANY($2) FOR UPDATE",
    )
    .bind(project)
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?
    .into_iter()
    .map(|r| {
        (
            r.get("task_id"),
            (r.get("task_state"), r.get("graph_version"), r.get("live")),
        )
    })
    .collect();
    let mut delivered = Vec::new();
    for task in tasks {
        let before = previous.get(&task.task_id);
        if before.is_some_and(|(_, version, live)| *live && *version >= task.version) {
            continue;
        }
        sqlx::query(
            "INSERT INTO result_task_projection AS t(project_id,task_id,title,labels,task_state,story_points,live,graph_version,completed_at_ms,observed_at_ms)
             VALUES($1,$2,$3,$4,$5,$6,true,$7,CASE WHEN $5='completed' THEN $8::bigint END,$9)
             ON CONFLICT(project_id,task_id) DO UPDATE SET title=excluded.title,labels=excluded.labels,
              task_state=excluded.task_state,story_points=excluded.story_points,live=true,
              graph_version=excluded.graph_version,observed_at_ms=excluded.observed_at_ms,
              completed_at_ms=CASE WHEN excluded.task_state<>'completed' THEN NULL
               WHEN t.task_state='completed' AND t.completed_at_ms IS NOT NULL THEN t.completed_at_ms
               ELSE excluded.completed_at_ms END",
        )
        .bind(project)
        .bind(task.task_id)
        .bind(&task.title)
        .bind(&task.labels)
        .bind(&task.task_state)
        .bind(task.story_points)
        .bind(task.version)
        .bind(task.updated_at_ms)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        let was_completed = before.is_some_and(|(state, _, _)| state == "completed");
        if baseline && task.task_state == "completed" && !was_completed {
            delivered.push(task);
        }
    }
    if complete_scan {
        finish_scan_tx(&mut tx, project, &ids, now_ms).await?;
    }
    let mut written = 0;
    let mut labels = BTreeSet::new();
    for task in delivered {
        written += milestone_card(&mut tx, project, task, now_ms).await?;
        labels.extend(task.labels.iter().cloned());
    }
    for label in &labels {
        written += spec_card(&mut tx, project, label, now_ms).await?;
    }
    tx.commit().await.map_err(db)?;
    Ok(written)
}

/// Ends one complete scan: tasks Graph no longer lists (retired or deleted)
/// leave the projection's numbers, and the project's baseline is recorded.
pub async fn finish_scan(pool: &PgPool, project: Uuid, seen: &[Uuid], now_ms: i64) -> Result<()> {
    let mut tx = pool.begin().await.map_err(db)?;
    lock_project(&mut tx, project).await?;
    finish_scan_tx(&mut tx, project, seen, now_ms).await?;
    tx.commit().await.map_err(db)?;
    Ok(())
}

async fn finish_scan_tx(
    tx: &mut Transaction<'_, Postgres>,
    project: Uuid,
    seen: &[Uuid],
    now_ms: i64,
) -> Result<()> {
    sqlx::query(
        "UPDATE result_task_projection SET live=false,observed_at_ms=$3
         WHERE project_id=$1 AND live AND NOT (task_id=ANY($2))",
    )
    .bind(project)
    .bind(seen)
    .bind(now_ms)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    sqlx::query(
        "INSERT INTO result_projection_syncs VALUES($1,$2,$2)
         ON CONFLICT(project_id) DO UPDATE SET synced_at_ms=excluded.synced_at_ms",
    )
    .bind(project)
    .bind(now_ms)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// The newest result of the task that pinned a milestone policy and has a
/// complete hand-in becomes the task's one card.
async fn milestone_card(
    tx: &mut Transaction<'_, Postgres>,
    project: Uuid,
    task: &ObservedTask,
    now_ms: i64,
) -> Result<usize> {
    let written = sqlx::query(
        "INSERT INTO result_highlights(id,kind,project_id,task_id,label,labels,report_id,headline,summary,media,demo_url,pull_request_url,delivered_at_ms,created_at_ms)
         SELECT $1,'milestone',p.project_id,p.task_id,($4::text[])[1],$4,p.report_id,h.headline,h.summary,
          COALESCE((SELECT jsonb_agg(jsonb_build_object('artifact_id',m.operation_id,'digest',m.input_digest,
            'kind',CASE m.rendering_policy WHEN 'aq.mp4.passthrough-v1' THEN 'video' ELSE 'image' END)
            ORDER BY m.created_at_ms,m.operation_id)
           FROM result_media_intents m WHERE m.report_id=p.report_id AND m.report_revision=p.report_revision
            AND m.state='retained' AND m.cleanup_state='none' AND m.withheld_at_ms IS NULL AND m.retain_until_ms>$6),'[]'::jsonb),
          h.demo_url,
          COALESCE((SELECT o.pr_url FROM work_delivery_observations o WHERE o.result_id=p.report_id),
           (SELECT w.pull_request_url FROM task_workspace_publications w WHERE w.home_project_id=p.project_id
             AND w.task_id=p.task_id AND w.pull_request_url IS NOT NULL ORDER BY w.opened_at_ms DESC LIMIT 1)),
          $5,$6
         FROM result_revision_pins p JOIN result_presentations h ON h.report_id=p.report_id
         WHERE p.project_id=$2 AND p.task_id=$3 AND p.capture_policy->>'revision'<>'0'
          AND milestone_handin_complete(p.report_id,$6)
         ORDER BY p.submitted_at_ms DESC,p.report_id DESC LIMIT 1
         ON CONFLICT DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(project)
    .bind(task.task_id)
    .bind(&task.labels)
    .bind(task.updated_at_ms)
    .bind(now_ms)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(written.rows_affected() as usize)
}

/// A label whose every live, non-canceled task is completed gets one card per
/// distinct delivered set.
async fn spec_card(
    tx: &mut Transaction<'_, Postgres>,
    project: Uuid,
    label: &str,
    now_ms: i64,
) -> Result<usize> {
    let written = sqlx::query(
        "WITH t AS (SELECT task_id,title,task_state,COALESCE(completed_at_ms,$4) AS done
          FROM result_task_projection
          WHERE project_id=$2 AND live AND labels @> ARRAY[$3::text] AND task_state<>'canceled')
         INSERT INTO result_highlights(id,kind,project_id,label,labels,headline,summary,delivered_tasks,delivered_key,delivered_at_ms,created_at_ms)
         SELECT $1,'spec_completed',$2,$3,ARRAY[$3::text],$3||' is delivered',
          'Everything planned under '||$3||' is now complete: '||count(*)||CASE WHEN count(*)=1 THEN ' piece of work' ELSE ' pieces of work' END||' delivered.',
          jsonb_agg(jsonb_build_object('task_id',task_id,'title',title,'completed_at_ms',done) ORDER BY done,task_id),
          md5(string_agg(task_id::text,',' ORDER BY task_id)),max(done),$4
         FROM t HAVING count(*)>0 AND bool_and(task_state='completed')
         ON CONFLICT DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(project)
    .bind(label)
    .bind(now_ms)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(written.rows_affected() as usize)
}

/// Scans every Graph-bound project once. A project whose scan fails keeps its
/// earlier projection and is retried on the next pass.
pub async fn sync(state: &AppState, settings: &FeedSettings) -> Result<usize> {
    let Some(graph) = state.agent_access.as_deref() else {
        return Ok(0);
    };
    let pool = &state.store.pool;
    let projects: Vec<(Uuid, Option<String>, Option<String>)> = sqlx::query_as(&format!(
        "SELECT project_id,binding->>'graph_workspace_id',binding->>'graph_adapter_reference'
         FROM project_execution_bindings b WHERE {} ORDER BY project_id",
        crate::project_bindings::delete::NOT_DELETED
    ))
    .fetch_all(pool)
    .await
    .map_err(db)?;
    let mut written = 0;
    for (project, workspace, adapter) in projects {
        let Some(workspace) = workspace
            .and_then(|w| w.parse::<Uuid>().ok())
            .filter(|w| !w.is_nil())
        else {
            continue;
        };
        if adapter.as_deref() != Some("aq.graph.configured") {
            continue;
        }
        match scan(state, graph, project, workspace, settings).await {
            Ok(n) => written += n,
            Err(error) => {
                tracing::warn!(%project, ?error, "results task projection scan deferred")
            }
        }
    }
    Ok(written)
}

async fn scan(
    state: &AppState,
    graph: &crate::agent_access::Runtime,
    project: Uuid,
    workspace: Uuid,
    settings: &FeedSettings,
) -> Result<usize> {
    let pool = &state.store.pool;
    let mut cursor: Option<String> = None;
    let mut observed = Vec::new();
    loop {
        let raw = crate::agent_access::task_page(
            graph,
            workspace,
            settings.sync_page_size,
            cursor.as_deref(),
        )
        .await?;
        let tasks: Vec<ObservedTask> = raw["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|node| ObservedTask::from_node(node, workspace))
            .collect();
        observed.extend(tasks);
        cursor = raw["next_cursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    observe_scan(pool, project, &observed, (state.clock)().timestamp_millis()).await
}

/// Keeps the task projection current on the interval set in Settings.
pub async fn run(state: AppState, mut stop: watch::Receiver<bool>) {
    loop {
        let settings = FeedSettings::load(&state.store.pool).await;
        tokio::select! {
            biased;
            _ = stop.wait_for(|value| *value) => return,
            result = sync(&state, &settings) => {
                if let Err(error) = result {
                    tracing::warn!(?error, "results task projection sync deferred");
                }
            }
        }
        tokio::select! {
            biased;
            _ = stop.wait_for(|value| *value) => return,
            _ = tokio::time::sleep(std::time::Duration::from_millis(settings.sync_interval_ms)) => {}
        }
    }
}

/// One newest-first page of stored cards after `after` (delivered time, id).
pub async fn highlights(
    pool: &PgPool,
    project: Option<Uuid>,
    after: Option<(i64, Uuid)>,
    limit: u16,
) -> Result<Vec<HighlightItem>> {
    // Separate statements keep each variant on its own index.
    let filter = match (project.is_some(), after.is_some()) {
        (false, false) => "",
        (true, false) => "WHERE project_id=$1",
        (false, true) => "WHERE (delivered_at_ms,id)<($2,$3)",
        (true, true) => "WHERE project_id=$1 AND (delivered_at_ms,id)<($2,$3)",
    };
    let sql = format!(
        "SELECT id,kind,project_id,task_id,label,labels,headline,summary,media,demo_url,pull_request_url,delivered_tasks,delivered_at_ms
         FROM result_highlights {filter} ORDER BY delivered_at_ms DESC,id DESC LIMIT $4"
    );
    // Unused parameters are still typed so every variant binds the same list.
    let rows = sqlx::query(&format!(
        "WITH p AS (SELECT $1::uuid AS a,$2::bigint AS b,$3::uuid AS c,$4::bigint AS d) {sql}"
    ))
    .bind(project)
    .bind(after.map(|a| a.0))
    .bind(after.map(|a| a.1))
    .bind(i64::from(limit))
    .fetch_all(pool)
    .await
    .map_err(db)?;
    rows.into_iter()
        .map(|r| {
            let kind = match r.get::<String, _>("kind").as_str() {
                "milestone" => HighlightKind::Milestone,
                _ => HighlightKind::SpecCompleted,
            };
            let media: Vec<HighlightMedia> =
                serde_json::from_value(r.get("media")).map_err(|_| AppError::Internal)?;
            let delivered_tasks: Vec<DeliveredTask> =
                serde_json::from_value(r.get("delivered_tasks")).map_err(|_| AppError::Internal)?;
            Ok(HighlightItem {
                kind,
                id: r.get("id"),
                project_id: r.get("project_id"),
                task_id: r.get("task_id"),
                label: r.get("label"),
                labels: r.get("labels"),
                headline: r.get("headline"),
                summary: r.get("summary"),
                media,
                demo_url: r.get("demo_url"),
                pull_request_url: r.get("pull_request_url"),
                delivered_at_ms: r.get("delivered_at_ms"),
                delivered_tasks,
            })
        })
        .collect()
}

/// Spec progress per project + label from one aggregate over the projection:
/// labels with open work, or with a completion inside the Settings window.
pub async fn progress(
    pool: &PgPool,
    project: Option<Uuid>,
    now_ms: i64,
    window_ms: i64,
) -> Result<Vec<ProgressEntry>> {
    let rows = sqlx::query(
        "WITH l AS (
          SELECT t.project_id,label,t.task_id,t.title,t.task_state,t.story_points,t.completed_at_ms
          FROM result_task_projection t CROSS JOIN LATERAL unnest(t.labels) AS label
          WHERE t.live AND t.task_state<>'canceled' AND ($1::uuid IS NULL OR t.project_id=$1)
         ), g AS (
          SELECT project_id,label,
           count(*) FILTER (WHERE task_state='completed') AS tasks_completed,
           count(*) AS tasks_total,
           COALESCE(sum(story_points) FILTER (WHERE task_state='completed'),0) AS points_completed,
           COALESCE(sum(story_points),0) AS points_total,
           bool_or(task_state<>'completed') AS open,
           max(completed_at_ms) FILTER (WHERE task_state='completed') AS last_completed,
           COALESCE(to_jsonb((array_agg(jsonb_build_object('task_id',task_id,'title',title,'completed_at_ms',COALESCE(completed_at_ms,0)) ORDER BY completed_at_ms DESC NULLS LAST,task_id DESC) FILTER (WHERE task_state='completed'))[1:5]),'[]'::jsonb) AS recent
          FROM l GROUP BY project_id,label
         )
         SELECT project_id,label,tasks_completed,tasks_total,points_completed::bigint AS points_completed,points_total::bigint AS points_total,recent
         FROM g WHERE open OR last_completed>=$2 ORDER BY project_id,label",
    )
    .bind(project)
    .bind(now_ms.saturating_sub(window_ms))
    .fetch_all(pool)
    .await
    .map_err(db)?;
    rows.into_iter()
        .map(|r| {
            let n = |key: &str| u64::try_from(r.get::<i64, _>(key)).unwrap_or(0);
            Ok(ProgressEntry {
                project_id: r.get("project_id"),
                label: r.get("label"),
                tasks_completed: n("tasks_completed"),
                tasks_total: n("tasks_total"),
                points_completed: n("points_completed"),
                points_total: n("points_total"),
                recent: serde_json::from_value(r.get("recent")).map_err(|_| AppError::Internal)?,
            })
        })
        .collect()
}
