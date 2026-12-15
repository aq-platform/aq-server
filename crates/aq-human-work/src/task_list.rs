//! A lightweight Work page over the current AQ-to-Graph project bindings.
use crate::list_states::{self, Counts, Entry, Key};
use aq_human_cursor::{Binding, CursorCodec};
use aq_project_policy::ProjectRecord;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::collections::{BTreeSet, HashMap, HashSet};
use uuid::Uuid;

const MAX_PROJECTS: usize = 4096;
const CURSOR_TTL_MS: u64 = 15 * 60 * 1000;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid Work list parameters")]
    Invalid,
    #[error("Work list scope or cursor changed")]
    Changed,
    #[error("Work list is unavailable")]
    Unavailable,
}

pub struct Owner<'a> {
    pub id: Uuid,
    pub email: &'a str,
    pub issuer: Option<&'a str>,
    pub subject: Option<&'a str>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    limit: Option<u16>,
    cursor: Option<String>,
    q: Option<String>,
    state: Option<String>,
    /// `updated` (default: most recent update first) or `readiness` (open
    /// tasks ready, running, waiting, held, draft).
    sort: Option<String>,
    /// An exact label: only tasks carrying it.
    label: Option<String>,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProjectBinding {
    pub(crate) id: Uuid,
    workspace_id: Uuid,
    name: String,
    revision: i64,
    graph_adapter: Option<String>,
}

impl ProjectBinding {
    fn graph_configured(&self) -> bool {
        !self.workspace_id.is_nil() && self.graph_adapter.as_deref() == Some("aq.graph.configured")
    }
    /// The Graph workspaces of the configured projects: the only ones AQ asks Graph to read.
    pub(crate) fn workspaces(scope: &[Self]) -> BTreeSet<Uuid> {
        scope
            .iter()
            .filter(|p| p.graph_configured())
            .map(|p| p.workspace_id)
            .collect()
    }
    /// Projects without a configured Graph or whose workspace Graph did not authorize.
    pub(crate) fn unavailable(scope: &[Self], unavailable: &BTreeSet<Uuid>) -> usize {
        scope
            .iter()
            .filter(|p| !p.graph_configured() || unavailable.contains(&p.workspace_id))
            .count()
    }
}

#[derive(Serialize)]
struct Project {
    id: Uuid,
    workspace_id: Uuid,
    name: String,
}

/// A Graph task summary; open tasks also carry their work readiness state and
/// short reason.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub title: String,
    pub task_state: String,
    pub updated_at: DateTime<Utc>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    state: Option<&'static str>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    reason: Option<Value>,
}
impl Task {
    /// Shows the work `readiness` of this open task.
    fn show(&mut self, readiness: &Value) {
        self.state = list_states::state(readiness);
        self.reason = list_states::reason(readiness);
    }
}

/// One bounded request to Graph's `POST /v1/task-list`.
pub trait GraphRead: Sync {
    fn read(&self, body: Value) -> impl Future<Output = Result<Value, Error>> + Send;
}

/// The work read's readiness of each open task, by task ID.
pub trait Assess: Sync {
    fn assess(
        &self,
        tasks: Vec<OpenTask>,
    ) -> impl Future<Output = Result<HashMap<Uuid, Value>, Error>> + Send;
}

/// An open task to assess, with the project whose binding owns its workspace.
pub struct OpenTask {
    pub project: Uuid,
    pub workspace: Uuid,
    pub id: Uuid,
    pub task_state: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GraphPage {
    items: Vec<Task>,
    unavailable_workspaces: BTreeSet<Uuid>,
    has_more: bool,
}

#[derive(Serialize)]
pub struct Reply {
    contract: &'static str,
    items: Vec<Task>,
    projects: Vec<Project>,
    unavailable_projects: usize,
    next_cursor: Option<String>,
    /// Per-state counts over the open tasks of the whole filtered set.
    state_counts: Value,
}

pub(crate) async fn projects(
    pool: &PgPool,
    owner: &Owner<'_>,
) -> Result<Vec<ProjectBinding>, Error> {
    // A single statement checks the current owner and reads only the metadata needed for Work.
    let raw: Option<Value> = sqlx::query_scalar(
        "SELECT COALESCE((SELECT jsonb_agg(p ORDER BY p.id) FROM (
            SELECT project_id AS id, binding->>'graph_workspace_id' AS workspace_id,
                   binding->>'name' AS name, revision, binding->>'graph_adapter_reference' AS graph_adapter
            FROM project_execution_bindings b WHERE to_jsonb(b)->>'deleted' IS NULL
            ORDER BY project_id LIMIT $5
         ) p), '[]') FROM users
         WHERE id=$1 AND role='owner' AND email=$2
           AND issuer IS NOT DISTINCT FROM $3 AND subject IS NOT DISTINCT FROM $4",
    )
    .bind(owner.id)
    .bind(owner.email)
    .bind(owner.issuer)
    .bind(owner.subject)
    .bind((MAX_PROJECTS + 1) as i64)
    .fetch_optional(pool)
    .await
    .map_err(|_| Error::Unavailable)?;
    let projects: Vec<ProjectBinding> =
        serde_json::from_value(raw.ok_or(Error::Changed)?).map_err(|_| Error::Unavailable)?;
    if projects.len() > MAX_PROJECTS {
        return Err(Error::Unavailable);
    }
    Ok(projects)
}

fn digest(value: &impl Serialize) -> Result<String, Error> {
    let bytes = serde_json::to_vec(value).map_err(|_| Error::Unavailable)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

pub struct ReadAt<'a> {
    pub pool: &'a PgPool,
    pub cursors: &'a CursorCodec,
    pub now_ms: i64,
}

type PageKey = (DateTime<Utc>, Uuid);
#[derive(Clone, Copy)]
struct PageWindow {
    limit: u16,
    before: Option<PageKey>,
}

impl Query {
    /// Validates the parameters without reading anything.
    pub fn check(&self) -> Result<(), Error> {
        self.limit().map(|_| ())
    }
    /// The exact label filter, if any.
    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }
    fn limit(&self) -> Result<u16, Error> {
        let limit = self.limit.unwrap_or(50);
        let valid_state = self
            .state
            .as_deref()
            .is_none_or(|s| super::STATES[..4].contains(&s) || list_states::is_readiness_filter(s));
        let valid_sort = match self.sort.as_deref() {
            None | Some("updated") => true,
            Some("readiness") => !matches!(self.state.as_deref(), Some("completed" | "canceled")),
            Some(_) => false,
        };
        let valid_query = self.q.as_deref().is_none_or(|q| {
            !q.trim().is_empty() && q.chars().count() <= 256 && !q.chars().any(char::is_control)
        });
        let valid_label = self.label.as_deref().is_none_or(super::valid_label);
        ((1..=64).contains(&limit) && valid_state && valid_sort && valid_query && valid_label)
            .then_some(limit)
            .ok_or(Error::Invalid)
    }

    fn by_state(&self) -> bool {
        self.sort.as_deref() == Some("readiness")
    }
    /// The readiness state this read filters on, when it is not a task state.
    fn readiness_filter(&self) -> Option<&str> {
        self.state
            .as_deref()
            .filter(|s| list_states::is_readiness_filter(s))
    }
    /// Pages come from the open tasks' readiness instead of Graph's order.
    fn by_readiness(&self) -> bool {
        self.by_state() || self.readiness_filter().is_some()
    }
    async fn fetch(
        &self,
        workspaces: &BTreeSet<Uuid>,
        window: PageWindow,
        graph_read: &impl GraphRead,
    ) -> Result<GraphPage, Error> {
        if workspaces.is_empty() {
            return Ok(GraphPage {
                items: vec![],
                unavailable_workspaces: BTreeSet::new(),
                has_more: false,
            });
        }
        let mut body = json!({
            "workspace_ids":workspaces,"limit":window.limit,"q":self.q,"state":self.state,"before":window.before,
        });
        // Sent only when set: an unfiltered read keeps working on a Graph without label filters.
        if let Some(label) = &self.label {
            body["label"] = json!(label);
        }
        let raw = graph_read.read(body).await?;
        serde_json::from_value(raw).map_err(|_| Error::Unavailable)
    }
}

impl Owner<'_> {
    fn binding(
        &self,
        scope: &[ProjectBinding],
        query: &Query,
        limit: u16,
    ) -> Result<Binding, Error> {
        let mut filters = json!({"q":query.q,"state":query.state});
        // A cursor binds its label; unlabelled cursors keep their earlier binding.
        if let Some(label) = &query.label {
            filters["label"] = json!(label);
        }
        Ok(Binding {
            principal: self.id,
            authorization_partition: digest(&(&self.email, &self.issuer, &self.subject, scope))?,
            scope: json!({"kind":"all_authorized"}),
            filters,
            sort: if query.by_state() {
                "readiness,updated_at desc,id desc".into()
            } else {
                "updated_at desc,id desc".into()
            },
            page_size: limit,
            resource: "work-task-list".into(),
        })
    }
}

/// Graph task states that are open within a `state` filter.
fn open_states(state: Option<&str>) -> &'static [&'static str] {
    match state {
        None => &["active", "draft"],
        Some("draft") => &["draft"],
        Some(s) if s == "active" || list_states::is_readiness_filter(s) => &["active"],
        Some(_) => &[],
    }
}

/// Every open task of a filtered set.
pub struct Open {
    pub tasks: Vec<Task>,
    pub unavailable_workspaces: BTreeSet<Uuid>,
    /// False when Graph could not read every requested workspace.
    pub complete: bool,
}

/// Reads the open (active and draft) tasks matching `q`, `label` and `state` in
/// `workspaces` from Graph's task list, 64 a request, for a list's counts,
/// state filter and state order.
pub async fn open_tasks(
    workspaces: &BTreeSet<Uuid>,
    q: Option<&str>,
    label: Option<&str>,
    state: Option<&str>,
    graph_read: &impl GraphRead,
) -> Result<Open, Error> {
    let mut open = Open {
        tasks: Vec::new(),
        unavailable_workspaces: BTreeSet::new(),
        complete: true,
    };
    if workspaces.is_empty() {
        return Ok(open);
    }
    let mut first = true;
    for task_state in open_states(state) {
        let mut before = None;
        loop {
            let window = PageWindow { limit: 64, before };
            let mut body = json!({
                "workspace_ids":workspaces,"limit":window.limit,"q":q,"state":task_state,"before":before,
            });
            if let Some(label) = label {
                body["label"] = json!(label);
            }
            let raw = graph_read.read(body).await?;
            let page: GraphPage = serde_json::from_value(raw).map_err(|_| Error::Unavailable)?;
            page.validate(workspaces, window, Some(task_state))?;
            if first {
                open.unavailable_workspaces = page.unavailable_workspaces.clone();
                first = false;
            } else if open.unavailable_workspaces != page.unavailable_workspaces {
                return Err(Error::Changed);
            }
            before = page.items.last().map(|t| (t.updated_at, t.id));
            open.tasks.extend(page.items);
            open.complete &= page.unavailable_workspaces.is_empty();
            if !page.has_more {
                break;
            }
        }
    }
    Ok(open)
}

/// Counts `tasks` by the state of their `readiness`.
pub fn count(
    tasks: &[Task],
    readiness: &HashMap<Uuid, Value>,
    complete: bool,
    filter: Option<&str>,
) -> Counts {
    let mut counts = Counts::new(complete);
    for t in tasks {
        if let Some(state) = readiness.get(&t.id).and_then(list_states::state)
            && filter.is_none_or(|f| state == f)
        {
            counts.add(state);
        }
    }
    counts
}

/// Open tasks as list entries; a task without a readiness is left out.
pub fn entries(tasks: &[Task], readiness: &HashMap<Uuid, Value>) -> Vec<Entry> {
    tasks
        .iter()
        .filter_map(|t| {
            Some(Entry {
                id: t.id,
                updated_at: t.updated_at,
                state: list_states::state(readiness.get(&t.id)?)?,
            })
        })
        .collect()
}

/// A page and the position to continue from.
struct Paged {
    items: Vec<Task>,
    unavailable_workspaces: BTreeSet<Uuid>,
    visible: HashSet<Uuid>,
    next: Option<String>,
}

/// Each listed open task is assessed by `assess` with the work read's
/// readiness computation; the reply carries its state and short reason and the
/// per-state counts of every open task in the filtered set.
pub async fn read(
    at: ReadAt<'_>,
    owner: Owner<'_>,
    query: Query,
    graph_read: &impl GraphRead,
    assess: &impl Assess,
) -> Result<Reply, Error> {
    let limit = query.limit()?;
    let now = u64::try_from(at.now_ms).map_err(|_| Error::Unavailable)?;
    let scope = projects(at.pool, &owner).await?;
    let binding = owner.binding(&scope, &query, limit)?;
    let position = query
        .cursor
        .as_deref()
        .map(|token| {
            at.cursors
                .decode(token, &binding, now)
                .map_err(|_| Error::Changed)
        })
        .transpose()?;
    let workspaces = ProjectBinding::workspaces(&scope);
    let open = open_tasks(
        &workspaces,
        query.q.as_deref(),
        query.label(),
        query.state.as_deref(),
        graph_read,
    )
    .await?;
    let to_assess = |tasks: &[Task]| -> Vec<OpenTask> {
        tasks
            .iter()
            .filter(|t| matches!(t.task_state.as_str(), "active" | "draft"))
            .filter_map(|t| {
                let project = scope
                    .iter()
                    .find(|p| p.graph_configured() && p.workspace_id == t.workspace_id)?;
                Some(OpenTask {
                    project: project.id,
                    workspace: t.workspace_id,
                    id: t.id,
                    task_state: t.task_state.clone(),
                })
            })
            .collect()
    };
    let mut readiness = assess.assess(to_assess(&open.tasks)).await?;
    let counts = count(
        &open.tasks,
        &readiness,
        open.complete,
        query.readiness_filter(),
    );
    let paged = if query.by_readiness() {
        // A state filter or order needs every open task.
        if !open.complete {
            return Err(Error::Unavailable);
        }
        let after: Option<Key> = position
            .as_ref()
            .map(|p| serde_json::from_str(&p.position).map_err(|_| Error::Changed))
            .transpose()?;
        let all = entries(&open.tasks, &readiness);
        let filter = query.readiness_filter();
        let (rows, next) = list_states::page(&all, filter, query.by_state(), after, limit.into());
        let items: Vec<Task> = rows
            .iter()
            .filter_map(|e| open.tasks.iter().find(|t| t.id == e.id).cloned())
            .collect();
        Paged {
            visible: items.iter().map(|t| t.workspace_id).collect(),
            items,
            unavailable_workspaces: open.unavailable_workspaces,
            next: next
                .map(|k| serde_json::to_string(&k).map_err(|_| Error::Unavailable))
                .transpose()?,
        }
    } else {
        let before: Option<(DateTime<Utc>, Uuid)> = position
            .as_ref()
            .map(|p| serde_json::from_str(&p.position).map_err(|_| Error::Changed))
            .transpose()?;
        let window = PageWindow { limit, before };
        let page = query.fetch(&workspaces, window, graph_read).await?;
        let visible = page.validate(&workspaces, window, query.state.as_deref())?;
        // A task that opened after the enumeration still shows its state.
        let missing: Vec<Task> = page
            .items
            .iter()
            .filter(|t| !readiness.contains_key(&t.id))
            .cloned()
            .collect();
        let missing = to_assess(&missing);
        if !missing.is_empty() {
            readiness.extend(assess.assess(missing).await?);
        }
        Paged {
            next: page.last_key()?,
            visible,
            items: page.items,
            unavailable_workspaces: page.unavailable_workspaces,
        }
    };
    let graph_scope = digest(&paged.unavailable_workspaces)?;
    if position.is_some_and(|p| p.snapshot != graph_scope)
        || projects(at.pool, &owner).await? != scope
    {
        return Err(Error::Changed);
    }
    let next_cursor = paged
        .next
        .map(|key| {
            at.cursors
                .encode(binding.position(&graph_scope, &key, now..now + CURSOR_TTL_MS))
                .map_err(|_| Error::Unavailable)
        })
        .transpose()?;
    let mut items = paged.items;
    for item in &mut items {
        if let Some(r) = readiness.get(&item.id) {
            item.show(r);
        }
    }
    Ok(Reply::new(
        scope,
        (paged.unavailable_workspaces, paged.visible),
        items,
        next_cursor,
        counts.to_json(|n| json!(n)),
    ))
}

impl Reply {
    fn new(
        scope: Vec<ProjectBinding>,
        (unavailable_workspaces, visible): (BTreeSet<Uuid>, HashSet<Uuid>),
        items: Vec<Task>,
        next_cursor: Option<String>,
        state_counts: Value,
    ) -> Reply {
        let unavailable_projects = ProjectBinding::unavailable(&scope, &unavailable_workspaces);
        let projects = scope
            .into_iter()
            .filter(|p| p.graph_configured() && visible.contains(&p.workspace_id))
            .map(|p| Project {
                id: p.id,
                workspace_id: p.workspace_id,
                name: p.name,
            })
            .collect();
        Reply {
            contract: "human-work-task-list-1",
            items,
            projects,
            unavailable_projects,
            next_cursor,
            state_counts,
        }
    }
}

impl GraphPage {
    fn last_key(&self) -> Result<Option<String>, Error> {
        if !self.has_more {
            return Ok(None);
        }
        let last = self.items.last().ok_or(Error::Unavailable)?;
        serde_json::to_string(&(last.updated_at, last.id))
            .map(Some)
            .map_err(|_| Error::Unavailable)
    }
    fn visible_workspace(&self, workspaces: &BTreeSet<Uuid>, id: Uuid) -> bool {
        workspaces.contains(&id) && !self.unavailable_workspaces.contains(&id)
    }

    fn within_limit(&self, limit: u16) -> bool {
        let len = self.items.len();
        len <= usize::from(limit) && (!self.has_more || len == usize::from(limit))
    }
    fn validate(
        &self,
        workspaces: &BTreeSet<Uuid>,
        window: PageWindow,
        state: Option<&str>,
    ) -> Result<HashSet<Uuid>, Error> {
        if !self.within_limit(window.limit) || !self.unavailable_workspaces.is_subset(workspaces) {
            return Err(Error::Unavailable);
        }
        let mut last = window.before;
        let mut ids = HashSet::new();
        let mut visible = HashSet::new();
        for item in &self.items {
            let key = (item.updated_at, item.id);
            let sorted = last.is_none_or(|previous| key < previous);
            let visible_workspace = self.visible_workspace(workspaces, item.workspace_id);
            let new_item = sorted && ids.insert(item.id);
            let valid_item = visible_workspace && new_item && item.matches(state);
            if !valid_item {
                return Err(Error::Unavailable);
            }
            visible.insert(item.workspace_id);
            last = Some(key);
        }
        Ok(visible)
    }
}

impl Task {
    fn matches(&self, state: Option<&str>) -> bool {
        let title = !self.title.trim().is_empty() && self.title.len() <= 512;
        let valid_state = super::STATES[..4].contains(&self.task_state.as_str())
            && state.is_none_or(|s| self.task_state == s);
        !self.id.is_nil() && title && valid_state
    }
}

/// Final current-role and binding fence, with one bounded project batch query.
pub async fn fence_records(
    pool: &PgPool,
    actor: &Owner<'_>,
    records: &[ProjectRecord],
) -> Result<(), Error> {
    if records.len() > 8 {
        return Err(Error::Invalid);
    }
    let mut tx = pool.begin().await.map_err(|_| Error::Unavailable)?;
    sqlx::query("SET LOCAL statement_timeout='1500ms'")
        .execute(&mut *tx)
        .await
        .map_err(|_| Error::Unavailable)?;
    sqlx::query("SET LOCAL lock_timeout='500ms'")
        .execute(&mut *tx)
        .await
        .map_err(|_| Error::Unavailable)?;
    let user = sqlx::query("SELECT role,email,issuer,subject FROM users WHERE id=$1 FOR SHARE")
        .bind(actor.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Unavailable)?
        .ok_or(Error::Changed)?;
    if !actor.matches(&user) {
        return Err(Error::Changed);
    }
    let ids: Vec<Uuid> = records
        .iter()
        .map(|record| record.binding.project_id)
        .collect();
    let rows=sqlx::query("SELECT project_id,revision,binding FROM project_execution_bindings WHERE project_id=ANY($1) ORDER BY project_id FOR SHARE").bind(&ids).fetch_all(&mut *tx).await.map_err(|_|Error::Unavailable)?;
    if rows.len() != records.len() {
        return Err(Error::Changed);
    }
    for latest in rows {
        let expected = records
            .iter()
            .find(|record| record.binding.project_id == latest.get::<Uuid, _>("project_id"))
            .ok_or(Error::Changed)?;
        if latest.get::<i64, _>("revision") as u64 != expected.revision
            || latest.get::<Value, _>("binding")
                != serde_json::to_value(&expected.binding).map_err(|_| Error::Unavailable)?
        {
            return Err(Error::Changed);
        }
    }
    tx.commit().await.map_err(|_| Error::Unavailable)?;
    Ok(())
}

impl Owner<'_> {
    fn matches(&self, user: &sqlx::postgres::PgRow) -> bool {
        let identity = user.get::<Option<&str>, _>("issuer") == self.issuer
            && user.get::<Option<&str>, _>("subject") == self.subject;
        identity
            && user.get::<String, _>("role") == "owner"
            && user.get::<String, _>("email") == self.email
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Graph {
        workspace: Uuid,
    }
    impl GraphRead for Graph {
        async fn read(&self, body: Value) -> Result<Value, Error> {
            let limit = body["limit"].as_u64().unwrap() as usize;
            let before: Option<PageKey> = serde_json::from_value(body["before"].clone()).unwrap();
            let mut items: Vec<Task> = (1..=600)
                .map(|i| Task {
                    id: Uuid::from_u128(i),
                    workspace_id: self.workspace,
                    title: format!("Task {i}"),
                    task_state: if i % 5 == 0 { "draft" } else { "active" }.to_owned(),
                    updated_at: DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
                    state: None,
                    reason: None,
                })
                .filter(|t| body["state"].as_str().is_none_or(|s| t.task_state == s))
                .filter(|t| body["q"].as_str().is_none_or(|q| t.title.contains(q)))
                .filter(|t| before.is_none_or(|b| (t.updated_at, t.id) < b))
                .collect();
            items.sort_by_key(|t| std::cmp::Reverse((t.updated_at, t.id)));
            let has_more = items.len() > limit;
            items.truncate(limit);
            Ok(json!({"items":items,"has_more":has_more,"unavailable_workspaces":[]}))
        }
    }

    #[tokio::test]
    async fn counts_include_all_pages_and_respect_readiness_filters() {
        let graph = Graph {
            workspace: Uuid::from_u128(1000),
        };
        let open = open_tasks(&BTreeSet::from([graph.workspace]), None, None, None, &graph)
            .await
            .unwrap();
        assert!(open.complete);
        assert_eq!(open.tasks.len(), 600);
        let readiness: HashMap<_, _> = open
            .tasks
            .iter()
            .map(|t| {
                let state = list_states::ORDER[((t.id.as_u128() - 1) % 5) as usize];
                assert_eq!(t.task_state == "draft", state == "draft");
                (t.id, json!({"state":state}))
            })
            .collect();
        let all = count(&open.tasks, &readiness, open.complete, None).to_json(|n| json!(n));
        assert_eq!(all["open"], 600);
        for state in list_states::ORDER {
            assert_eq!(all[state], 120, "{state}");
        }
        let unique: HashSet<_> = open.tasks.iter().map(|t| t.id).collect();
        assert_eq!(unique.len(), 600);
        for state in list_states::ORDER {
            let counts =
                count(&open.tasks, &readiness, open.complete, Some(state)).to_json(|n| json!(n));
            assert_eq!(counts["open"], all[state]);
            for bucket in list_states::ORDER {
                assert_eq!(
                    counts[bucket],
                    if bucket == state {
                        all[state].clone()
                    } else {
                        json!(0)
                    }
                );
            }
        }
        // Search applies to the entire enumeration before counting, including
        // matches beyond Graph's first page and both active and draft tasks.
        let searched = open_tasks(
            &BTreeSet::from([graph.workspace]),
            Some("Task 1"),
            None,
            None,
            &graph,
        )
        .await
        .unwrap();
        assert_eq!(searched.tasks.len(), 111); // 1, 10..19, 100..199
        let counts =
            count(&searched.tasks, &readiness, searched.complete, None).to_json(|n| json!(n));
        assert_eq!(counts["open"], 111);
        for (state, expected) in list_states::ORDER.into_iter().zip([23, 22, 22, 22, 22]) {
            assert_eq!(counts[state], expected, "{state}");
        }
    }
}

#[cfg(test)]
mod label_tests {
    use super::*;

    fn query(value: Value) -> Query {
        serde_json::from_value(value).unwrap()
    }
    async fn sent(query: &Query) -> Value {
        let workspaces = BTreeSet::from([Uuid::from_u128(2)]);
        let window = PageWindow {
            limit: 1,
            before: None,
        };
        struct Capture(std::sync::Mutex<Value>);
        impl GraphRead for Capture {
            async fn read(&self, body: Value) -> Result<Value, Error> {
                *self.0.lock().unwrap() = body;
                Err(Error::Unavailable)
            }
        }
        let graph = Capture(std::sync::Mutex::new(Value::Null));
        let _ = query.fetch(&workspaces, window, &graph).await;
        graph.0.into_inner().unwrap()
    }

    #[tokio::test]
    async fn the_label_is_sent_and_bound_only_when_given() {
        let owner = Owner {
            id: Uuid::from_u128(1),
            email: "owner@localhost",
            issuer: None,
            subject: None,
        };
        let plain = query(json!({"state":"draft"}));
        let labelled = query(json!({"state":"draft","label":"group:alpha"}));
        assert!(sent(&plain).await.get("label").is_none());
        assert_eq!(sent(&labelled).await["label"], "group:alpha");
        let filters = |q: &Query| owner.binding(&[], q, 1).unwrap().filters;
        assert_eq!(filters(&plain), json!({"q":null,"state":"draft"}));
        assert_eq!(
            filters(&labelled),
            json!({"q":null,"state":"draft","label":"group:alpha"})
        );
        assert_eq!(labelled.label(), Some("group:alpha"));
    }

    #[test]
    fn an_invalid_label_is_refused_before_any_read() {
        for label in ["", "a\tb", "\u{7f}", &"x".repeat(129)] {
            let q = query(json!({ "label": label }));
            assert!(matches!(q.check(), Err(Error::Invalid)), "{label:?}");
        }
        assert!(query(json!({"label":"é".repeat(64)})).check().is_ok());
    }
}
