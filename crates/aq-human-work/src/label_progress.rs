//! Task progress and labelled documents by label across the owner's
//! Graph-bound projects (`human-work-label-progress-1`).
//!
//! AQ supplies the authorized workspaces exactly as the all-project Work list
//! does, proxies one Graph `POST /v1/label-progress` read, checks that every
//! group answers the request, and adds `percent_complete`. Labels are opaque.
use super::task_list::{Error, Owner, ProjectBinding, projects};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::{BTreeSet, HashSet};
use uuid::Uuid;

pub const CONTRACT: &str = "human-work-label-progress-1";
/// Groups per read: Graph's bound.
pub const MAX_GROUPS: u16 = 100;
const DEFAULT_GROUPS: u16 = 50;
/// Documents Graph lists per group; `document_count` stays exact.
const MAX_DOCUMENTS: usize = 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    project_id: Option<Uuid>,
    label: Option<String>,
    label_prefix: Option<String>,
    open_only: Option<bool>,
    limit: Option<u16>,
}

/// The one selector a read names.
enum Selector<'a> {
    Exact(&'a str),
    Prefix(&'a str),
}
impl Selector<'_> {
    /// Whether a group label answers this selector (a literal byte prefix).
    fn admits(&self, label: &str) -> bool {
        match self {
            Self::Exact(exact) => label == *exact,
            Self::Prefix(prefix) => label.starts_with(prefix),
        }
    }
}

impl Query {
    /// Validates the parameters without reading anything.
    pub fn check(&self) -> Result<(), Error> {
        self.selector().and(self.limit()).map(|_| ())
    }
    fn selector(&self) -> Result<Selector<'_>, Error> {
        let selector = match (self.label.as_deref(), self.label_prefix.as_deref()) {
            (Some(label), None) => Selector::Exact(label),
            (None, Some(prefix)) => Selector::Prefix(prefix),
            _ => return Err(Error::Invalid),
        };
        let (Selector::Exact(text) | Selector::Prefix(text)) = selector;
        super::valid_label(text)
            .then_some(selector)
            .ok_or(Error::Invalid)
    }
    fn limit(&self) -> Result<u16, Error> {
        Some(self.limit.unwrap_or(DEFAULT_GROUPS))
            .filter(|n| (1..=MAX_GROUPS).contains(n))
            .ok_or(Error::Invalid)
    }
    fn open_only(&self) -> bool {
        self.open_only.unwrap_or(false)
    }
    /// The Graph request for these workspaces.
    fn body(&self, workspaces: &BTreeSet<Uuid>) -> Result<Value, Error> {
        let mut body = json!({
            "workspace_ids": workspaces,
            "open_only": self.open_only(),
            "limit": self.limit()?,
        });
        match self.selector()? {
            Selector::Exact(label) => body["label"] = json!(label),
            Selector::Prefix(prefix) => body["label_prefix"] = json!(prefix),
        }
        Ok(body)
    }
}

/// Graph's `POST /v1/label-progress` response.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GraphProgress {
    groups: Vec<Group>,
    unavailable_workspaces: BTreeSet<Uuid>,
    has_more: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    label: String,
    task_counts: Totals,
    story_points: Totals,
    unestimated_tasks: u64,
    document_count: u64,
    documents: Vec<Document>,
    documents_truncated: bool,
}

/// Counts or story points by task state.
#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(deny_unknown_fields)]
pub struct Totals {
    pub draft: u64,
    pub active: u64,
    pub completed: u64,
    pub canceled: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    id: Uuid,
    workspace_id: Uuid,
    title: String,
    content_type: Option<String>,
}

#[derive(Serialize)]
pub struct Reply {
    contract: &'static str,
    groups: Vec<ProgressGroup>,
    has_more: bool,
    unavailable_projects: usize,
}

#[derive(Serialize)]
struct ProgressGroup {
    #[serde(flatten)]
    group: Group,
    percent_complete: PercentComplete,
}

#[derive(Serialize)]
struct PercentComplete {
    by_count: Option<f64>,
    by_points: Option<f64>,
}

/// `100 * completed / (draft + active + completed)` as a JSON number from 0
/// through 100, unrounded; canceled is excluded. None for a zero denominator.
pub fn percent_complete(totals: &Totals) -> Option<f64> {
    let open = totals
        .draft
        .checked_add(totals.active)?
        .checked_add(totals.completed)?;
    (open > 0).then(|| totals.completed as f64 * 100.0 / open as f64)
}

impl Totals {
    fn all(&self) -> [u64; 4] {
        [self.draft, self.active, self.completed, self.canceled]
    }
}

impl Group {
    /// A group that answers `selector`, with consistent counts and documents
    /// only from `visible` workspaces.
    fn valid(&self, selector: &Selector<'_>, open_only: bool, visible: &BTreeSet<Uuid>) -> bool {
        let tasks: u64 = self.task_counts.all().iter().sum();
        // A state without tasks has no points; an estimate is 1..=1000 points.
        let points = self
            .task_counts
            .all()
            .iter()
            .zip(self.story_points.all())
            .all(|(count, points)| points <= count.saturating_mul(1000));
        let open = self.task_counts.draft + self.task_counts.active > 0;
        let listed = self.documents.len();
        let documents = listed <= MAX_DOCUMENTS
            && (listed as u64) <= self.document_count
            && self.documents_truncated == (self.document_count > listed as u64);
        let mut ids = HashSet::new();
        let each_document = self.documents.iter().all(|d| {
            let title = !d.title.trim().is_empty() && d.title.len() <= 512;
            let content_type = d.content_type.as_ref().is_none_or(|c| c.len() <= 128);
            !d.id.is_nil()
                && ids.insert(d.id)
                && visible.contains(&d.workspace_id)
                && title
                && content_type
        });
        super::valid_label(&self.label)
            && selector.admits(&self.label)
            && (open || !open_only)
            && points
            && self.unestimated_tasks <= tasks
            && documents
            && each_document
    }
}

impl GraphProgress {
    fn validate(&self, query: &Query, workspaces: &BTreeSet<Uuid>) -> Result<(), Error> {
        let (selector, limit) = (query.selector()?, usize::from(query.limit()?));
        let count = self.groups.len();
        let bounded = count <= limit && (!self.has_more || count == limit);
        if !bounded || !self.unavailable_workspaces.is_subset(workspaces) {
            return Err(Error::Unavailable);
        }
        let visible = workspaces
            .difference(&self.unavailable_workspaces)
            .copied()
            .collect();
        // Graph orders groups by label in byte order, each label once.
        let ordered = self.groups.windows(2).all(|w| w[0].label < w[1].label);
        let groups = self
            .groups
            .iter()
            .all(|g| g.valid(&selector, query.open_only(), &visible));
        (ordered && groups).then_some(()).ok_or(Error::Unavailable)
    }

    fn reply(self, scope: &[ProjectBinding]) -> Reply {
        let groups = self
            .groups
            .into_iter()
            .map(|group| ProgressGroup {
                percent_complete: PercentComplete {
                    by_count: percent_complete(&group.task_counts),
                    by_points: percent_complete(&group.story_points),
                },
                group,
            })
            .collect();
        Reply {
            contract: CONTRACT,
            groups,
            has_more: self.has_more,
            unavailable_projects: ProjectBinding::unavailable(scope, &self.unavailable_workspaces),
        }
    }
}

/// One label progress read over the owner's configured projects. A Graph
/// that lacks the read, or any response that does not answer the request,
/// is `Unavailable`; nothing is returned unfiltered.
pub async fn read(
    pool: &PgPool,
    owner: Owner<'_>,
    query: Query,
    graph_read: impl AsyncFnOnce(Value) -> Result<Value, Error>,
) -> Result<Reply, Error> {
    query.check()?;
    let scoped = || async {
        let all = projects(pool, &owner).await?;
        match query.project_id {
            None => Ok(all),
            Some(id) => all
                .into_iter()
                .find(|p| p.id == id)
                .map(|p| vec![p])
                .ok_or(Error::Changed),
        }
    };
    let scope = scoped().await?;
    let workspaces = ProjectBinding::workspaces(&scope);
    let progress = if workspaces.is_empty() {
        GraphProgress {
            groups: vec![],
            unavailable_workspaces: BTreeSet::new(),
            has_more: false,
        }
    } else {
        let raw = graph_read(query.body(&workspaces)?).await?;
        serde_json::from_value(raw).map_err(|_| Error::Unavailable)?
    };
    progress.validate(&query, &workspaces)?;
    if scoped().await? != scope {
        return Err(Error::Changed);
    }
    Ok(progress.reply(&scope))
}

#[cfg(test)]
#[path = "label_progress_tests.rs"]
mod tests;
