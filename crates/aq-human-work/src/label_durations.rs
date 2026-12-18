//! Completed-task durations and remaining story points for the Work page's
//! time-remaining estimate. Each read covers one project's Graph workspace.
//!
//! Membership includes every non-deleted task (retired included), with an
//! exact label match for the label read. A task's start and completion come
//! only from the task's `created` and `transitioned` lifecycle entries.
//! Both reads are documented in
//! `protocol/human-graph/v1/README.md` ("Label durations" and "Project durations").
use super::task_list::{Error, Owner, ProjectBinding, projects};
use chrono::{DateTime, SecondsFormat, Utc};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet};
use std::{future::Future, pin::Pin};
use uuid::Uuid;

pub const CONTRACT: &str = "human-work-label-durations-1";
pub const PROJECT_CONTRACT: &str = "human-work-project-durations-1";
/// Tasks one read enumerates before the read becomes unavailable.
pub const MAX_TASKS: usize = 2000;
/// Graph node list page size (Graph's maximum).
const NODE_PAGE: usize = 200;
/// Completed tasks whose history one read measures.
pub const MAX_SAMPLES: usize = 100;
/// Graph history page size (Graph's maximum) and pages read per task.
const HISTORY_PAGE: usize = 200;
pub const MAX_HISTORY_PAGES: usize = 5;
/// History reads in flight at once.
const CONCURRENCY: usize = 4;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    project_id: Uuid,
    label: String,
}

impl Query {
    /// Validates the parameters without reading anything.
    pub fn check(&self) -> Result<(), Error> {
        (!self.project_id.is_nil() && super::valid_label(&self.label))
            .then_some(())
            .ok_or(Error::Invalid)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectQuery {
    project_id: Uuid,
}

impl ProjectQuery {
    pub fn check(&self) -> Result<(), Error> {
        (!self.project_id.is_nil())
            .then_some(())
            .ok_or(Error::Invalid)
    }
}

/// A Graph GET's query parameters.
pub type Params = Vec<(String, String)>;
pub type GraphFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, Error>> + Send + 'a>>;
/// AQ's Graph client for this read.
pub trait Graph: Sync {
    /// One GET of `path` with `query`, its body checked against the named
    /// upstream Graph schema. Any failure is `Error::Unavailable`.
    fn get(&self, path: String, query: Params, schema: &'static str) -> GraphFuture<'_>;
}

/// Why a completed task has no sample.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Unmeasured {
    /// No recorded entry into `active` before the completion (for example a
    /// task created completed, or moved from draft straight to completed).
    NoRecordedStart,
    /// The newest state change is not a recorded transition into
    /// `completed` (for example a restore, or no lifecycle entries at all).
    NoRecordedCompletion,
    /// The history is longer than the pages one read follows.
    HistoryTruncated,
    /// A lifecycle entry AQ cannot interpret, or timestamps that go back.
    UnusableHistory,
}
const REASONS: [Unmeasured; 4] = [
    Unmeasured::NoRecordedStart,
    Unmeasured::NoRecordedCompletion,
    Unmeasured::HistoryTruncated,
    Unmeasured::UnusableHistory,
];

/// One measured completed task.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Sample {
    pub task_id: Uuid,
    pub story_points: Option<u16>,
    pub started_at: String,
    pub completed_at: String,
    /// Whole seconds from `started_at` to `completed_at`.
    pub duration_seconds: u64,
    /// Whole seconds spent in `active` between them.
    pub active_seconds: u64,
    /// Entered `completed` more than once.
    pub reopened: bool,
}

#[derive(Serialize, Debug)]
pub struct Reply {
    contract: &'static str,
    project_id: Uuid,
    label: String,
    #[serde(flatten)]
    durations: Durations,
}

#[derive(Serialize, Debug)]
pub struct ProjectReply {
    contract: &'static str,
    project_id: Uuid,
    #[serde(flatten)]
    durations: Durations,
}

/// Remaining and completed work for the selected tasks.
#[derive(Serialize, Debug, PartialEq)]
pub struct Durations {
    pub remaining: Remaining,
    pub completed: Completed,
    pub aggregate: Aggregate,
    /// Ordered by `completed_at`, then task ID.
    pub samples: Vec<Sample>,
}

/// Draft and active tasks: the work left.
#[derive(Serialize, Debug, Default, PartialEq)]
pub struct Remaining {
    pub tasks: u64,
    pub story_points: u64,
    pub unestimated_tasks: u64,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Completed {
    /// Completed tasks in the read's scope.
    pub tasks: u64,
    /// Completed tasks with a sample (`samples.len()`).
    pub measured: u64,
    /// Completed tasks read but not measured, by reason (all reasons listed).
    pub unmeasured: BTreeMap<Unmeasured, u64>,
    /// Completed tasks beyond [`MAX_SAMPLES`], not read.
    pub not_read: u64,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Aggregate {
    pub sample_count: u64,
    pub started_from: Option<String>,
    pub completed_from: Option<String>,
    pub completed_to: Option<String>,
    pub mean_duration_seconds: Option<f64>,
    pub median_duration_seconds: Option<f64>,
    pub estimated_sample_count: u64,
    pub estimated_story_points: u64,
    pub estimated_duration_seconds: u64,
    pub estimated_active_seconds: u64,
    pub seconds_per_point: Option<f64>,
    pub active_seconds_per_point: Option<f64>,
}

/// The story-point precedence label progress uses (computed there by Graph):
/// exactly one distinct `sp:N` label (`^sp:[1-9][0-9]*$`) with N in 1..=1000,
/// otherwise the native `aq:story_points` in 1..=1000, otherwise unestimated.
pub fn estimate(node: &Value) -> Option<u16> {
    let distinct: BTreeSet<&str> = node["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|l| {
            l.strip_prefix("sp:").is_some_and(|n| {
                n.starts_with(|c: char| ('1'..='9').contains(&c))
                    && n.bytes().all(|b| b.is_ascii_digit())
            })
        })
        .collect();
    let valid = |n: u64| {
        u16::try_from(n)
            .ok()
            .filter(|n| (1..=super::MAX_STORY_POINTS).contains(n))
    };
    let label = match distinct.into_iter().collect::<Vec<_>>()[..] {
        [one] => one[3..].parse::<u64>().ok().and_then(valid),
        _ => None,
    };
    label.or_else(|| {
        node["metadata"][super::STORY_POINTS_KEY]
            .as_u64()
            .and_then(valid)
    })
}

/// A task from Graph's node list.
#[derive(Debug, Clone)]
struct Task {
    id: Uuid,
    state: &'static str,
    points: Option<u16>,
    updated_at: DateTime<Utc>,
}

fn timestamp(v: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(v.as_str()?)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}
/// RFC 3339 UTC with microseconds: fixed width, so it sorts as text.
fn shown(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Micros, true)
}
fn task_state(v: &Value) -> Option<&'static str> {
    ["draft", "active", "completed", "canceled"]
        .into_iter()
        .find(|s| v == *s)
}

/// A node list row that answers the request, or None.
fn task(row: &Value, workspace: Uuid, label: Option<&str>) -> Option<Task> {
    let labels = row["labels"].as_array()?;
    let fits = row["workspace_id"].as_str()?.parse::<Uuid>().ok()? == workspace
        && row["kind"] == "task"
        && row["deleted"] == false
        && label.is_none_or(|label| labels.iter().any(|l| l.as_str() == Some(label)));
    fits.then_some(())?;
    Some(Task {
        id: row["id"].as_str()?.parse().ok()?,
        state: task_state(&row["task_state"])?,
        points: estimate(row),
        updated_at: timestamp(&row["updated_at"])?,
    })
}

/// One recorded change of task state.
struct Change {
    to: &'static str,
    at: DateTime<Utc>,
    /// A `created` or `transitioned` entry; false for a `restored` one.
    transition: bool,
}

/// Measures one completed task from all of its history entries (any order).
/// Malformed entries are `Err` (the read is unavailable); a lifecycle AQ cannot
/// measure is `Ok(Err(reason))`.
pub fn measure(
    task_id: Uuid,
    points: Option<u16>,
    entries: &[Value],
) -> Result<Result<Sample, Unmeasured>, Error> {
    let mut lifecycle = Vec::new();
    let mut sequences = BTreeSet::new();
    for e in entries {
        let sequence = e["sequence"].as_u64().filter(|n| *n > 0);
        let sequence = sequence.ok_or(Error::Unavailable)?;
        if !sequences.insert(sequence) {
            return Err(Error::Unavailable);
        }
        if e["category"] == "lifecycle" {
            lifecycle.push((sequence, e));
        }
    }
    lifecycle.sort_by_key(|(sequence, _)| *sequence);
    let mut changes = Vec::new();
    for (_, e) in lifecycle {
        let at = timestamp(&e["created_at"]).ok_or(Error::Unavailable)?;
        let d = &e["data"];
        let (to, transition) = match e["operation"].as_str() {
            Some("created" | "transitioned") => (task_state(&d["to"]), true),
            Some("restored") => (task_state(&d["task_state"]), false),
            Some("deleted") => continue,
            _ => (None, false),
        };
        let Some(to) = to else {
            return Ok(Err(Unmeasured::UnusableHistory));
        };
        if changes.last().is_some_and(|c: &Change| c.at > at) {
            return Ok(Err(Unmeasured::UnusableHistory));
        }
        changes.push(Change { to, at, transition });
    }
    let Some(done) = changes
        .last()
        .filter(|c| c.transition && c.to == "completed")
    else {
        return Ok(Err(Unmeasured::NoRecordedCompletion));
    };
    let Some(start) = changes
        .iter()
        .position(|c| c.transition && c.to == "active")
    else {
        return Ok(Err(Unmeasured::NoRecordedStart));
    };
    let started = changes[start].at;
    let active = changes[start..]
        .windows(2)
        .filter(|w| w[0].to == "active")
        .map(|w| (w[1].at - w[0].at).num_seconds())
        .sum::<i64>();
    let seconds = |n: i64| u64::try_from(n).map_err(|_| Error::Unavailable);
    Ok(Ok(Sample {
        task_id,
        story_points: points,
        started_at: shown(started),
        completed_at: shown(done.at),
        duration_seconds: seconds((done.at - started).num_seconds())?,
        active_seconds: seconds(active)?,
        reopened: changes.iter().filter(|c| c.to == "completed").count() > 1,
    }))
}

/// The work left: draft and active tasks, their points and unestimated count.
fn remaining(tasks: &[Task]) -> Remaining {
    let mut r = Remaining::default();
    for t in tasks
        .iter()
        .filter(|t| matches!(t.state, "draft" | "active"))
    {
        r.tasks += 1;
        match t.points {
            Some(p) => r.story_points += u64::from(p),
            None => r.unestimated_tasks += 1,
        }
    }
    r
}

/// Statistics over the samples.
pub fn aggregate(samples: &[Sample]) -> Aggregate {
    let n = samples.len() as u64;
    let mut durations: Vec<u64> = samples.iter().map(|s| s.duration_seconds).collect();
    durations.sort_unstable();
    let median = match durations.len() {
        0 => None,
        len if len % 2 == 1 => Some(durations[len / 2] as f64),
        len => Some((durations[len / 2 - 1] as f64 + durations[len / 2] as f64) / 2.0),
    };
    let total: u64 = durations.iter().sum();
    let estimated: Vec<(&Sample, u64)> = samples
        .iter()
        .filter_map(|s| s.story_points.map(|p| (s, u64::from(p))))
        .collect();
    let points: u64 = estimated.iter().map(|(_, p)| p).sum();
    let duration: u64 = estimated.iter().map(|(s, _)| s.duration_seconds).sum();
    let active: u64 = estimated.iter().map(|(s, _)| s.active_seconds).sum();
    let per_point = |secs: u64| (points > 0).then(|| secs as f64 / points as f64);
    // Timestamps are fixed-width RFC 3339 UTC, so they sort as text.
    let earliest = |f: fn(&Sample) -> &String| samples.iter().map(f).min().cloned();
    Aggregate {
        sample_count: n,
        started_from: earliest(|s| &s.started_at),
        completed_from: earliest(|s| &s.completed_at),
        completed_to: samples.iter().map(|s| &s.completed_at).max().cloned(),
        mean_duration_seconds: (n > 0).then(|| total as f64 / n as f64),
        median_duration_seconds: median,
        estimated_sample_count: estimated.len() as u64,
        estimated_story_points: points,
        estimated_duration_seconds: duration,
        estimated_active_seconds: active,
        seconds_per_point: per_point(duration),
        active_seconds_per_point: per_point(active),
    }
}

/// Tasks in the workspace, optionally filtered by an exact label at Graph.
async fn tasks(
    graph: &impl Graph,
    workspace: Uuid,
    label: Option<&str>,
) -> Result<Vec<Task>, Error> {
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut query: Params = vec![("kind".into(), "task".into())];
        query.extend(label.map(|label| ("label".into(), label.into())));
        query.extend([
            ("include_retired".into(), "true".into()),
            ("limit".into(), NODE_PAGE.to_string()),
        ]);
        query.extend(cursor.take().map(|c| ("cursor".into(), c)));
        let page = graph
            .get(
                format!("/v1/workspaces/{workspace}/nodes"),
                query,
                "NodePage",
            )
            .await?;
        let rows = page["items"].as_array().ok_or(Error::Unavailable)?;
        if rows.len() > NODE_PAGE {
            return Err(Error::Unavailable);
        }
        for row in rows {
            let t = task(row, workspace, label).ok_or(Error::Unavailable)?;
            if !seen.insert(t.id) || seen.len() > MAX_TASKS {
                return Err(Error::Unavailable);
            }
            found.push(t);
        }
        match &page["next_cursor"] {
            Value::Null => return Ok(found),
            Value::String(c) if !rows.is_empty() => cursor = Some(c.clone()),
            _ => return Err(Error::Unavailable),
        }
    }
}

/// A completed task's history entries, all pages, or None past the bound.
async fn history(
    graph: &impl Graph,
    workspace: Uuid,
    task: Uuid,
) -> Result<Option<Vec<Value>>, Error> {
    let mut entries = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_HISTORY_PAGES {
        let mut query: Params = vec![("limit".into(), HISTORY_PAGE.to_string())];
        query.extend(cursor.take().map(|c| ("cursor".into(), c)));
        let page = graph
            .get(
                format!("/v1/workspaces/{workspace}/nodes/{task}/history"),
                query,
                "HistoryPage",
            )
            .await?;
        let rows = page["items"].as_array().ok_or(Error::Unavailable)?;
        if rows.len() > HISTORY_PAGE {
            return Err(Error::Unavailable);
        }
        entries.extend(rows.iter().cloned());
        match &page["next_cursor"] {
            Value::Null => return Ok(Some(entries)),
            Value::String(c) if !rows.is_empty() => cursor = Some(c.clone()),
            _ => return Err(Error::Unavailable),
        }
    }
    Ok(None)
}

type Measured = Result<Result<Sample, Unmeasured>, Error>;
async fn measure_task(graph: &impl Graph, workspace: Uuid, t: &Task) -> Measured {
    match history(graph, workspace, t.id).await? {
        Some(entries) => measure(t.id, t.points, &entries),
        None => Ok(Err(Unmeasured::HistoryTruncated)),
    }
}

/// Remaining work and completed-task durations in the selected scope.
async fn durations(
    graph: &impl Graph,
    workspace: Uuid,
    label: Option<&str>,
) -> Result<Durations, Error> {
    let mut tasks = tasks(graph, workspace, label).await?;
    let remaining = remaining(&tasks);
    // Completed tasks, most recently updated first: `updated_at` only chooses
    // which tasks are read when there are more than MAX_SAMPLES, never a time.
    tasks.retain(|t| t.state == "completed");
    tasks.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.id.cmp(&b.id)));
    let completed = tasks.len();
    tasks.truncate(MAX_SAMPLES);
    // Boxed: a closure's future here is not `Send` for every lifetime (rustc #102211).
    let reads: Vec<Pin<Box<dyn Future<Output = Measured> + Send + '_>>> = tasks
        .iter()
        .map(|t| Box::pin(measure_task(graph, workspace, t)) as _)
        .collect();
    let measured: Vec<Measured> = stream::iter(reads)
        .buffer_unordered(CONCURRENCY)
        .collect()
        .await;
    let mut samples = Vec::new();
    let mut unmeasured: BTreeMap<Unmeasured, u64> = REASONS.iter().map(|r| (*r, 0)).collect();
    for outcome in measured {
        match outcome? {
            Ok(sample) => samples.push(sample),
            Err(reason) => *unmeasured.entry(reason).or_default() += 1,
        }
    }
    samples.sort_by(|a, b| (&a.completed_at, a.task_id).cmp(&(&b.completed_at, b.task_id)));
    Ok(Durations {
        remaining,
        completed: Completed {
            tasks: completed as u64,
            measured: samples.len() as u64,
            unmeasured,
            not_read: (completed - tasks.len()) as u64,
        },
        aggregate: aggregate(&samples),
        samples,
    })
}

/// Duration history for one exact label in an owner's project.
pub async fn read(
    pool: &PgPool,
    owner: Owner<'_>,
    query: Query,
    graph: &impl Graph,
) -> Result<Reply, Error> {
    query.check()?;
    let durations =
        read_durations(pool, owner, query.project_id, Some(&query.label), graph).await?;
    Ok(Reply {
        contract: CONTRACT,
        project_id: query.project_id,
        label: query.label,
        durations,
    })
}

/// Duration history for one owner's project across all labels.
pub async fn read_project(
    pool: &PgPool,
    owner: Owner<'_>,
    query: ProjectQuery,
    graph: &impl Graph,
) -> Result<ProjectReply, Error> {
    query.check()?;
    let durations = read_durations(pool, owner, query.project_id, None, graph).await?;
    Ok(ProjectReply {
        contract: PROJECT_CONTRACT,
        project_id: query.project_id,
        durations,
    })
}

/// A project the owner no longer has (before or after the Graph reads) is
/// `Changed`. A missing Graph binding or an inconsistent response is `Unavailable`.
async fn read_durations(
    pool: &PgPool,
    owner: Owner<'_>,
    project_id: Uuid,
    label: Option<&str>,
    graph: &impl Graph,
) -> Result<Durations, Error> {
    let scoped = || async {
        projects(pool, &owner)
            .await?
            .into_iter()
            .find(|p| p.id == project_id)
            .ok_or(Error::Changed)
    };
    let project = scoped().await?;
    // Only a configured Graph binding names a workspace.
    let workspace = ProjectBinding::workspaces(std::slice::from_ref(&project))
        .pop_first()
        .ok_or(Error::Unavailable)?;
    let durations = durations(graph, workspace, label).await?;
    if scoped().await? != project {
        return Err(Error::Changed);
    }
    Ok(durations)
}

#[cfg(test)]
#[path = "label_durations_tests.rs"]
mod tests;
