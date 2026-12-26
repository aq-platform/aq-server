//! Bounded owner observations. None of these projections grants control or
//! promotes process results / settlement evaluations into Graph completion.
use super::{
    contract::*,
    service::{auth, envelope, fence, stamp, timestamp, tx},
    *,
};
use crate::{
    execution::{
        authority::{self, Policy},
        profiled::{Retention, Status},
    },
    profiled_execution::settlement,
};
use aq_dashboard_contract::overview::{
    AttentionDescription, Contribution, OverviewSources, attention, complete, total, unavailable,
};
use serde_json::Value;
use sqlx::Row;
use std::{collections::BTreeMap, future::Future};

const PROJECTS: usize = 8;
const MEMBERS: usize = 100;
/// The deadline every request has. An Overview read has no shorter one of its
/// own: each source is bounded by the Setting `overview_source_budget_ms`.
pub(super) const READ_SECS: u64 = 15;

#[derive(Clone)]
struct Project {
    label: ProjectRef,
    revision: i64,
    binding: Value,
}
struct SourceSample {
    at: u64,
    count: usize,
    truncated: bool,
}
fn source(
    name: &str,
    project: Option<ProjectRef>,
    sample: SourceSample,
    reason: Option<&str>,
) -> Result<SourceObservation> {
    let SourceSample {
        at,
        count,
        truncated,
    } = sample;
    let partial = truncated || reason.is_some();
    Ok(SourceObservation {
        source: name.into(),
        project,
        observation: Some(Observation {
            observed_at: timestamp(at)?,
            fresh_until: timestamp(at.saturating_add(5000))?,
            source: name.into(),
            quality: Quality::Reported,
            coverage: if partial {
                Completeness::Partial
            } else {
                Completeness::Complete
            },
        }),
        coverage: Coverage {
            state: if partial {
                Completeness::Partial
            } else {
                Completeness::Complete
            },
            reason: reason
                .map(str::to_owned)
                .or_else(|| truncated.then(|| "bounded_sample".into())),
        },
        total: total(count, truncated),
    })
}
async fn bounded_source(
    budget: Option<Duration>,
    name: &str,
    future: impl Future<Output = Result<Contribution>>,
) -> Contribution {
    let future = Box::pin(future);
    let read = match budget {
        Some(budget) => tokio::time::timeout(budget, future).await,
        None => Ok(future.await),
    };
    match read {
        Ok(Ok(c)) => c,
        _ => Contribution {
            sources: vec![unavailable(name, "owner_unavailable")],
            ..Default::default()
        },
    }
}
fn reference(kind: &str, id: Uuid, revision: ReferenceRevision) -> EntityRef {
    EntityRef {
        kind: kind.into(),
        id,
        revision: Some(revision),
    }
}
fn digest(value: &str) -> Result<ReferenceRevision> {
    let lowercase_hex = value
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if value.len() != 64 || !lowercase_hex {
        return Err(Error::Unavailable);
    }
    Ok(ReferenceRevision::Digest(Digest(format!("sha256:{value}"))))
}
pub(super) async fn overview(
    request: &DashboardRequest,
    scope: Scope,
    mounted: MountedOwners,
) -> Result<Envelope<Overview>> {
    let (state, runtime, user) = request.parts();
    let a = auth(state, runtime, user).await?;
    if !a.owner {
        fence(state, runtime, user, &a).await?;
        return envelope(
            state,
            scope,
            Overview::hidden(),
            Some("owner_visibility_required"),
        );
    }
    let read = OverviewRead::load(request, &scope).await?;
    let (mut data, pending) = read.collect(&mounted).await?;
    read.fence_projects().await?;
    fence(state, runtime, user, &a).await?;
    let now = stamp(state)?;
    for s in &data.sources {
        if let Some(o) = &s.observation {
            let at = chrono::DateTime::parse_from_rfc3339(&o.observed_at.0)
                .map_err(|_| Error::Unavailable)?
                .timestamp_millis();
            // One late source is shown as stale by its `fresh_until`; it does
            // not take the whole page down.
            if now < at as u64 {
                return Err(Error::Unavailable);
            }
        }
    }
    data.recent_outcomes.sort_by(|a, b| {
        b.at.0
            .cmp(&a.at.0)
            .then_with(|| a.subject.id.cmp(&b.subject.id))
    });
    let partial = !data.sources.iter().all(complete);
    let mut reply = envelope(
        state,
        scope,
        data,
        partial.then_some("See per-source coverage; unavailable owners do not contribute zero"),
    )?;
    reply.pending_operations = pending;
    Ok(reply)
}

struct OverviewRead<'a> {
    request: &'a DashboardRequest,
    scope: &'a Scope,
    projects: Vec<Project>,
    ids: Vec<Uuid>,
    labels: BTreeMap<Uuid, ProjectRef>,
    truncated: bool,
    source_budget: Option<Duration>,
}
impl<'a> OverviewRead<'a> {
    async fn load(request: &'a DashboardRequest, scope: &'a Scope) -> Result<Self> {
        let mut transaction = tx(&request.runtime).await?;
        let rows = sqlx::query(&format!("SELECT project_id,revision,binding FROM project_execution_bindings b WHERE ($1::uuid IS NULL OR project_id=$1) AND {} ORDER BY project_id LIMIT 9",crate::project_bindings::delete::NOT_DELETED))
        .bind(scope.project()).fetch_all(&mut *transaction).await?;
        let truncated = rows.len() > PROJECTS;
        let projects: Vec<Project> = rows
            .into_iter()
            .take(PROJECTS)
            .map(|row| {
                let id = row.get("project_id");
                let binding: Value = row.get("binding");
                Project {
                    label: ProjectRef {
                        id,
                        label: binding["name"]
                            .as_str()
                            .filter(|s| s.len() <= 512)
                            .unwrap_or("Project")
                            .into(),
                    },
                    revision: row.get("revision"),
                    binding,
                }
            })
            .collect();
        let limits = aq_role_settings::dashboard_limits(&mut *transaction).await;
        let source_budget = limits
            .map_err(|_| Error::Unavailable)?
            .overview_source_budget();
        transaction.commit().await?;
        let ids: Vec<Uuid> = projects.iter().map(|p| p.label.id).collect();
        let labels: BTreeMap<Uuid, ProjectRef> = projects
            .iter()
            .map(|p| (p.label.id, p.label.clone()))
            .collect();
        Ok(Self {
            request,
            scope,
            projects,
            ids,
            labels,
            truncated,
            source_budget,
        })
    }
    async fn fence_projects(&self) -> Result<()> {
        // Re-read bindings after all owner awaits. A different workspace/name/revision
        // must never be attached to observations made against the original binding.
        let mut transaction = tx(&self.request.runtime).await?;
        let latest = sqlx::query("SELECT project_id,revision,binding FROM project_execution_bindings WHERE project_id=ANY($1) ORDER BY project_id").bind(&self.ids).fetch_all(&mut *transaction).await?;
        if latest.len() != self.projects.len()
            || latest.iter().any(|r| {
                self.projects
                    .iter()
                    .find(|p| p.label.id == r.get::<Uuid, _>("project_id"))
                    .is_none_or(|p| {
                        p.revision != r.get::<i64, _>("revision")
                            || p.binding != r.get::<Value, _>("binding")
                    })
            })
        {
            return Err(Error::AuthorizationChanged);
        }
        transaction.commit().await?;
        Ok(())
    }
    fn empty_source(
        &self,
        contribution: &mut Contribution,
        name: &str,
        reason: Option<&str>,
    ) -> Result<()> {
        if self.projects.is_empty() {
            let sample = SourceSample {
                at: stamp(&self.request.state)?,
                count: 0,
                truncated: self.truncated,
            };
            contribution
                .sources
                .push(source(name, None, sample, reason)?);
        }
        Ok(())
    }
    /// The overview and the uncertain operations of this principal. Those are
    /// not attention entries; the envelope names them as pending operations.
    async fn collect(&self, mounted: &MountedOwners) -> Result<(Overview, Vec<Uuid>)> {
        let budget = self.source_budget;
        // These two take several connections of the dashboard's small pool, so
        // they run in turn; the running counts go first.
        let ((attempts, results), ready, reviews, questions, settlements, operations) = tokio::join!(
            Box::pin(async {
                let all = self.scope.project().is_none();
                let attempts = bounded_source(budget, "attempts_and_workers", async {
                    match self.attempts(all).await {
                        Err(_) => self.attempts(all).await,
                        done => done,
                    }
                })
                .await;
                let results = bounded_source(budget, "results", self.results(mounted.results));
                (attempts, results.await)
            }),
            Box::pin(bounded_source(
                budget,
                "graph_ready",
                self.ready(mounted.graph)
            )),
            Box::pin(bounded_source(budget, "reviews", self.reviews())),
            Box::pin(bounded_source(
                budget,
                "questions",
                self.questions(mounted.questions)
            )),
            Box::pin(bounded_source(budget, "settlement", self.settlements())),
            Box::pin(bounded_source(budget, "operations", self.operations())),
        );
        let pending = operations.attention.iter().map(|a| a.subject.id).collect();
        let sources = OverviewSources {
            attempts,
            ready,
            reviews,
            questions,
            results,
            settlements,
            operations,
        };
        let mut data = sources.overview(
            self.projects.iter().map(|p| p.label.clone()),
            self.truncated,
        );
        super::attention::filter(&self.request.runtime, self.request.user.id, &mut data).await?;
        Ok((data, pending))
    }
}

mod activity;
mod graph;
mod owners;
mod questions;
