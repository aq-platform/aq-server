//! Self-repair R10: what a supervisor placed ends when the thing it waits for has happened,
//! with no command. A pause (`task.pause`) and a delivery hold (`task.delivery.hold`) may
//! name a merge, a deploy or a task (`until`); a pending owner question belongs to its task.
//! [`sweep`] runs on the minute tick beside the supervisor digest: it ends each pause and
//! withdraws each hold whose event has happened, and closes the questions of closed tasks.
//! A pause that waits for a merge delivery has not recorded reads the merge on the forge, and
//! a pause that ends on a merge of the task's own retained result settles the task from it
//! ([`merged`], task 20618c9d).
use crate::{
    AppState,
    error::{AppError, db},
};
use aq_delivery::admission_holds::Task;
use aq_machine_control::holds;
use aq_row_retention::TaskState;
use serde_json::Value;
use uuid::Uuid;

mod merged;

/// The most pending questions one sweep checks against Graph, oldest first.
const QUESTIONS: i64 = 256;

async fn workspace(state: &AppState, project: Uuid) -> Result<Option<Uuid>, AppError> {
    sqlx::query_scalar(
        "SELECT (binding->>'graph_workspace_id')::uuid FROM project_execution_bindings WHERE project_id=$1",
    )
    .bind(project)
    .fetch_optional(&state.store.pool)
    .await
    .map(Option::flatten)
    .map_err(db)
}

/// Whether `commit` runs in the deployed server: it is the deployed commit or one of its
/// ancestors in the `[host_control]` repository.
async fn deployed(state: &AppState, commit: &str) -> Result<bool, AppError> {
    let live = crate::server_control::deployed_commit(&state.store.pool)
        .await
        .map_err(db)?;
    let Some(live) = live else {
        return Ok(false);
    };
    if live == commit {
        return Ok(true);
    }
    let Some(host) = &state.config.host_control else {
        return Ok(false);
    };
    let Some(repository) = host.repository.as_deref() else {
        return Ok(false);
    };
    Ok(aq_host_control::ancestry::runs(repository, &host.main_ref, &live, commit).await)
}

/// What happened, in words, once the merge, deploy or task `until` names has happened. None
/// while it has not, or while AQ cannot tell (Graph does not answer, no merge is recorded).
async fn happened(state: &AppState, until: &Value) -> Result<Option<String>, AppError> {
    let id = |key: &str| until[key].as_str().and_then(|v| v.parse::<Uuid>().ok());
    let (project, task) = (id("project_id"), id("task_id"));
    let Some(project) = project else {
        return Ok(None);
    };
    let words = holds::until_words(until);
    let on = until["on"].as_str().unwrap_or_default();
    if on == "task" {
        let (Some(task), Some(workspace)) = (task, workspace(state, project).await?) else {
            return Ok(None);
        };
        let closed = state.agent_access.closed(workspace, task).await;
        return Ok(closed.unwrap_or(false).then_some(words));
    }
    let commit = match until["commit"].as_str() {
        Some(commit) => Some(commit.to_owned()),
        None => sqlx::query_scalar(
            "SELECT merge_sha FROM delivery_merge_evidence WHERE project_id=$1
               AND ($2::uuid IS NULL OR task_id=$2) AND ($3::bigint IS NULL OR pull_request=$3)
             ORDER BY observed_at_ms DESC LIMIT 1",
        )
        .bind(project)
        .bind(task)
        .bind(until["pull_request"].as_i64())
        .fetch_optional(&state.store.pool)
        .await
        .map_err(db)?,
    };
    Ok(match (on, commit) {
        ("merge", Some(_)) => Some(words),
        ("deploy", Some(commit)) => deployed(state, &commit).await?.then_some(words),
        _ => None,
    })
}

/// Ends every pause and withdraws every delivery hold whose named event has happened, and
/// closes the pending questions of closed tasks. Returns how many of each it ended. One
/// failure is logged and leaves the rest to be checked.
pub async fn sweep(state: &AppState) -> (u64, u64, u64) {
    let (pool, now) = (&state.store.pool, (state.clock)());
    let (mut pauses, mut delivery_holds, mut questions) = (0, 0, 0);
    for (project, task, until) in holds::waiting_pauses(pool)
        .await
        .inspect_err(|error| tracing::warn!(?error, "waiting pauses not read"))
        .unwrap_or_default()
    {
        let ended = async {
            let happened = match happened(state, &until).await? {
                Some(happened) => happened,
                None => match merged::observed(state, (project, task), &until).await? {
                    Some(happened) => happened,
                    None => return Ok::<_, AppError>(false),
                },
            };
            let ended = holds::pause_ended(pool, (project, task), &until, &happened, now).await;
            let ended = ended.map_err(|_| AppError::Internal)?;
            if ended && let Some(decision) = merged::settle(state, project, task).await {
                tracing::info!(%task, decision, "the merge a pause waited for settled its result");
            }
            Ok(ended)
        };
        match ended.await {
            Ok(ended) => pauses += u64::from(ended),
            Err(error) => tracing::warn!(%task, ?error, "waiting pause not checked"),
        }
    }
    for (hold, project, task, until) in crate::delivery_holds::waiting(pool)
        .await
        .inspect_err(|error| tracing::warn!(?error, "waiting delivery holds not read"))
        .unwrap_or_default()
    {
        let ended = async {
            let Some(happened) = happened(state, &until).await? else {
                return Ok::<_, AppError>(false);
            };
            crate::delivery_holds::ended(state, hold, Task { project, task }, &happened).await
        };
        match ended.await {
            Ok(ended) => {
                if ended {
                    tracing::info!(%task, %hold, "delivery hold ended by itself");
                }
                delivery_holds += u64::from(ended)
            }
            Err(error) => tracing::warn!(%task, %hold, ?error, "waiting delivery hold not checked"),
        }
    }
    match close_questions(state).await {
        Ok(closed) => questions = closed,
        Err(error) => tracing::warn!(?error, "questions of closed tasks not closed"),
    }
    (pauses, delivery_holds, questions)
}

/// Task 20618c9d: before `task.resume` ends `task`'s pause, the merge of its retained result.
/// When the forge shows the task branch's pull request merged at exactly the retained head, the
/// merge is recorded for the result (which then never gets a replacement attempt). Returns the
/// merged pull request; a forge that cannot be read is logged and leaves the resume as it was.
pub(crate) async fn merged_before_resume(
    state: &AppState,
    project: Uuid,
    task: Uuid,
) -> Option<u64> {
    merged::record(state, project, task, None)
        .await
        .inspect_err(|error| tracing::warn!(%task, ?error, "merge of the resumed task not read"))
        .ok()
        .flatten()
}

/// Settles `task`'s retained result from its recorded merge once nothing holds it: the
/// decision on the result afterwards (`completed` when the task is complete).
pub(crate) async fn settle_merged(state: &AppState, project: Uuid, task: Uuid) -> Option<String> {
    merged::settle(state, project, task).await
}

/// A pending question whose task is closed, retired or deleted in Graph is closed: nobody is
/// left to act on its answer, so it leaves the owner's list.
async fn close_questions(state: &AppState) -> Result<u64, AppError> {
    let pool = &state.store.pool;
    let tasks: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT task_id,workspace_id FROM question_decisions
         WHERE state='pending' AND task_id IS NOT NULL
         GROUP BY task_id,workspace_id ORDER BY min(created_at_ms) LIMIT $1",
    )
    .bind(QUESTIONS)
    .fetch_all(pool)
    .await
    .map_err(db)?;
    let mut closed = 0;
    for (task, workspace) in tasks {
        // A Graph that does not answer keeps the question.
        if !state
            .agent_access
            .closed(workspace, task)
            .await
            .unwrap_or(false)
        {
            continue;
        }
        let done = sqlx::query(
            "UPDATE question_decisions SET state='closed',closed_at_ms=$2
             WHERE task_id=$1 AND state='pending'",
        )
        .bind(task)
        .bind((state.clock)().timestamp_millis())
        .execute(pool)
        .await
        .map_err(db)?;
        tracing::info!(%task, questions = done.rows_affected(), "questions closed with their task");
        closed += done.rows_affected();
    }
    Ok(closed)
}
