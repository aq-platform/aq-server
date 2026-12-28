//! Human-only bounded projections of the existing protected engine inspector.
//! No workflow input, variables, private host reasons or execution authority.
use super::{
    domain::{Error, Result},
    driver::Driver,
};
use crate::{AppState, authz::RequireOwner};
use aq_playbook_host::runner::{InspectionKind, InspectionPage, InspectionQuery};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query},
    routing::get,
};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;
use sqlx::PgConnection;
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

pub mod catalog;
pub mod definitions;
pub mod playbook_view;

const MAX_BYTES: usize = catalog::MAX_BYTES;
/// Pages of runs examined by one ranged runs request.
const RANGE_SCAN_PAGES: usize = 8;
pub use aq_playbook_domain::inspection::{
    AdmissionView, EffectView, NamespaceView, Page, PageQuery, ReceiptView, RunCause, RunDetail,
    RunView, RunsQuery, VERSION,
};
use aq_playbook_domain::inspection::{
    effect, newest_runs, project_page, receipt, refusal_reason, run, run_cause, run_items,
};
fn bounded<T: Serialize>(v: T) -> Result<Json<T>> {
    bounded_to(v, MAX_BYTES)
}

fn bounded_to<T: Serialize>(v: T, limit: usize) -> Result<Json<T>> {
    if serde_json::to_vec(&v).map_err(|_| Error::Unknown)?.len() > limit {
        return Err(Error::Overloaded);
    }
    Ok(Json(v))
}
impl Driver {
    /// Read stored engine rows between two checks that `actor` may.
    async fn public_page<T>(
        &self,
        actor: Uuid,
        project: Option<Uuid>,
        raw: impl AsyncFnOnce(&mut PgConnection) -> Result<InspectionPage>,
        view: fn(Value) -> Result<T>,
    ) -> Result<Page<T>> {
        let namespace = self.service.inspection_namespace(project).await?;
        self.service.authorize_inspection(actor).await?;
        let mut tx = self.service.tx().await?;
        let raw = raw(&mut tx).await?;
        tx.commit().await?;
        let page = project_page(&namespace, raw, self.service.current_time(), view)?;
        self.service.authorize_inspection(actor).await?;
        Ok(page)
    }
    async fn run_page<T>(
        &self,
        actor: Uuid,
        (kind, run): (InspectionKind, &str),
        query: PageQuery,
        view: fn(Value) -> Result<T>,
    ) -> Result<Page<T>> {
        let namespace = self.service.inspection_namespace(query.project_id).await?;
        let stored = InspectionQuery {
            kind,
            run: Some(run.into()),
            limit: query.validate(&namespace)?,
            after: query.after,
        };
        let namespace = &self.service.namespace;
        let read = async |db: &mut PgConnection| run_items(db, namespace, &stored).await;
        self.public_page(actor, query.project_id, read, view).await
    }
    /// One page of runs, newest first. `project_runs`: keep only the runs of
    /// the query's project, whatever the build.
    async fn runs_page(
        &self,
        actor: Uuid,
        query: &RunsQuery,
        page: PageQuery,
        project_runs: bool,
    ) -> Result<Page<RunView>> {
        let namespace = self.service.inspection_namespace(query.project_id).await?;
        let limit = page.validate(&namespace)?;
        let namespace = &self.service.namespace;
        let read = async |db: &mut PgConnection| {
            newest_runs(db, namespace, query, page.after.as_deref(), limit).await
        };
        let mut found = self.public_page(actor, query.project_id, read, run).await?;
        self.keep_project(&mut found.items, query.project_id, project_runs)
            .await?;
        Ok(found)
    }
    /// Drop the runs of other projects than the one asked for.
    async fn keep_project(
        &self,
        runs: &mut Vec<RunView>,
        project: Option<Uuid>,
        project_runs: bool,
    ) -> Result<()> {
        let filter = cfg!(feature = "scoped_playbooks") || project_runs;
        let Some(wanted) = project.filter(|_| filter) else {
            return Ok(());
        };
        for run in std::mem::take(runs) {
            let project = if project_runs {
                self.service.recorded_run_project(&run.root).await?
            } else {
                self.service.run_project(&run.root).await?
            };
            if project == wanted {
                runs.push(run);
            }
        }
        Ok(())
    }
    pub async fn inspect_runs(&self, actor: Uuid, query: RunsQuery) -> Result<Page<RunView>> {
        self.inspect_runs_in(actor, query, false).await
    }
    /// `project_runs`: keep only the runs of `query.project_id` in any build.
    pub async fn inspect_runs_in(
        &self,
        actor: Uuid,
        query: RunsQuery,
        project_runs: bool,
    ) -> Result<Page<RunView>> {
        query.validate()?;
        let first = query.page(query.after.clone(), query.limit);
        let limit = first.limit.unwrap_or(25);
        let mut page = self.runs_page(actor, &query, first, project_runs).await?;
        // A project's runs may be sparse in a range: look a few pages further.
        // A short page's `next_cursor` resumes the scan.
        for _ in 1..RANGE_SCAN_PAGES {
            if !query.ranged() || page.next_cursor.is_none() || page.items.len() >= limit {
                break;
            }
            let rest = query.page(page.next_cursor, Some(limit - page.items.len()));
            let more = self.runs_page(actor, &query, rest, project_runs).await?;
            page.items.extend(more.items);
            page.next_cursor = more.next_cursor;
        }
        self.enrich_runs(&mut page.items).await?;
        self.service.authorize_inspection(actor).await?;
        Ok(page)
    }
    pub async fn inspect_run_timeline(
        &self,
        actor: Uuid,
        id: String,
        query: PageQuery,
    ) -> Result<RunDetail> {
        query.validate(&self.service.inspection_namespace(query.project_id).await?)?;
        if !(1..=256).contains(&id.len()) || id.chars().any(char::is_control) {
            return Err(Error::Invalid);
        }
        let runs = self
            .run_page(actor, (InspectionKind::Runs, &id), query.first(1), run)
            .await?;
        let mut found = runs.items;
        self.keep_project(&mut found, query.project_id, false)
            .await?;
        self.enrich_runs(&mut found).await?;
        let run = found.into_iter().next().ok_or(Error::Forbidden)?;
        let steps = self.step_timeline(&run).await?;
        let mut effects = self
            .run_page(
                actor,
                (InspectionKind::Effects, &id),
                query.first(25),
                effect,
            )
            .await?;
        self.effect_rejections(&mut effects.items).await?;
        // Task 76596966: a run that ended on a command the host refused
        // names that refusal, not `reason: null`.
        let mut run = run;
        if run.reason.is_none() && unanswered(&run) {
            run.reason = refusal_reason(&effects.items);
        }
        let receipts = self
            .run_page(actor, (InspectionKind::Receipts, &id), query, receipt)
            .await?;
        self.service.authorize_inspection(actor).await?;
        Ok(RunDetail {
            api_version: VERSION,
            namespace: runs.namespace,
            server_time_ms: self.service.current_time(),
            run,
            steps,
            effects,
            receipts,
            observation_is_atomic: false,
        })
    }
}
impl Driver {
    /// The typed cause of run `run`'s last command that it could not
    /// complete, or `None` when every command completed (task 8b2822d4).
    /// Read from the stored engine rows like the runs page, so a busy owner
    /// does not delay it. Only the classified cause is given, never the host's
    /// reason text.
    pub async fn run_cause(&self, run: &str) -> Result<Option<RunCause>> {
        const PAGE: usize = 256;
        let namespace = &self.service.namespace;
        let query = |kind, after| InspectionQuery {
            kind,
            run: Some(run.into()),
            after,
            limit: PAGE,
        };
        let mut tx = self.service.tx().await?;
        let page = run_items(&mut tx, namespace, &query(InspectionKind::Effects, None)).await?;
        let mut effects = (page.items.into_iter().map(effect)).collect::<Result<Vec<_>>>()?;
        // A command refused with a recorded cause completed with its catalog
        // refusal (task 76596966); only the host's row tells it apart.
        recorded_causes(&mut tx, namespace, &mut effects).await?;
        let failed: Vec<_> = (effects.into_iter())
            .filter(|e| {
                matches!(e.status.as_str(), "rejected" | "unknown") || e.rejection.is_some()
            })
            .collect();
        if failed.is_empty() {
            tx.commit().await?;
            return Ok(None);
        }
        // A run has few receipts; four pages bound a pathological one.
        let (mut receipts, mut after) = (Vec::new(), None);
        for _ in 0..4 {
            let page =
                run_items(&mut tx, namespace, &query(InspectionKind::Receipts, after)).await?;
            receipts.extend(
                page.items
                    .into_iter()
                    .map(receipt)
                    .collect::<Result<Vec<_>>>()?,
            );
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        tx.commit().await?;
        Ok(run_cause(&failed, &receipts))
    }

    /// The host's classified cause of a refusal or recovery closure, and of
    /// a delivery command it refused before starting anything (task
    /// 76596966), which the engine records as completed.
    async fn effect_rejections(&self, effects: &mut [EffectView]) -> Result<()> {
        let mut tx = self.service.tx().await?;
        recorded_causes(&mut tx, &self.service.namespace, effects).await?;
        tx.commit().await?;
        Ok(())
    }
}
/// [`Driver::effect_rejections`] on the caller's connection.
async fn recorded_causes(
    db: &mut PgConnection,
    namespace: &aq_playbook_domain::Namespace,
    effects: &mut [EffectView],
) -> Result<()> {
    let rejected: Vec<String> = (effects.iter())
        .filter(|effect| matches!(effect.status.as_str(), "rejected" | "completed"))
        .map(|effect| effect.id.clone())
        .collect();
    if rejected.is_empty() {
        return Ok(());
    }
    let causes = aq_playbook_domain::host_rejection::closed_causes(db, namespace, &rejected);
    let causes = causes.await?;
    for effect in effects {
        effect.rejection = causes.get(&effect.id).cloned();
    }
    Ok(())
}
/// A finished run without a successful verdict: one whose last refused
/// command explains its end.
fn unanswered(run: &RunView) -> bool {
    matches!(run.status.as_str(), "completed" | "failed" | "cancelled")
        && run
            .outcome
            .as_deref()
            .is_none_or(|outcome| matches!(outcome, "refused" | "closed" | "failed"))
}
fn catalog_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/playbooks/inspection/catalog/definitions",
            catalog::read(catalog::Kind::Definitions),
        )
        .route(
            "/api/playbooks/inspection/catalog/activations",
            catalog::read(catalog::Kind::Activations),
        )
}
pub fn routes(driver: Arc<Driver>) -> Router<AppState> {
    Router::new()
        .route("/api/playbooks/inspection/runs", get(runs))
        .route("/api/playbooks/inspection/runs/{id}", get(detail))
        .route("/api/playbooks/inspection/admissions", get(admissions))
        .route(
            "/api/playbooks/inspection/definitions/{artifact}/graph",
            get(playbook_view::definition_graph),
        )
        .route(
            "/api/playbooks/inspection/loaded-definitions",
            get(definitions::loaded_definitions),
        )
        .layer(axum::middleware::from_fn_with_state(gate(), read_gate))
        // Catalog reads wait for the engine's operation in progress, so they
        // have their own gate and cannot use up the others' places.
        .merge(catalog_routes().layer(axum::middleware::from_fn_with_state(gate(), read_gate)))
        .layer(Extension(driver))
}
/// 2 run (the bridge pool has 2 connections), 8 more wait briefly.
fn gate() -> Arc<crate::read_gate::ReadGate> {
    Arc::new(crate::read_gate::ReadGate::new(2, 8))
}
async fn read_gate(
    axum::extract::State(gate): axum::extract::State<Arc<crate::read_gate::ReadGate>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let Some(_permits) = gate.enter().await else {
        // A read refusal, told apart from a refused run start (task 30bce1b4).
        let mut response = super::api::capacity_refused(super::api::Lane::Read);
        response.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
        return response;
    };
    let mut response = tokio::time::timeout(Duration::from_secs(3), next.run(request))
        .await
        // Busy, not broken: the reader retries (task c7a1e3f0).
        .unwrap_or_else(|_| super::api::capacity_refused(super::api::Lane::Read));
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}
async fn runs(
    RequireOwner(actor): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    supervisor: Option<Extension<aq_supervisor_control::read::DelegatedSupervisor>>,
    Query(mut q): Query<RunsQuery>,
) -> Result<Json<Page<RunView>>> {
    // A project supervisor reads only the runs of its own project (task 95309e37).
    let scoped = super::api::supervisor_project(supervisor);
    if let Some(project) = scoped {
        if q.project_id.is_some_and(|requested| requested != project) {
            return Err(Error::Forbidden);
        }
        q.project_id = Some(project);
    }
    bounded(d.inspect_runs_in(actor.id, q, scoped.is_some()).await?)
}
async fn detail(
    RequireOwner(actor): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    Path(id): Path<String>,
    Query(q): Query<PageQuery>,
) -> Result<Json<RunDetail>> {
    bounded(d.inspect_run_timeline(actor.id, id, q).await?)
}
async fn admissions(
    RequireOwner(actor): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    supervisor: Option<Extension<aq_supervisor_control::read::DelegatedSupervisor>>,
    Query(mut q): Query<PageQuery>,
) -> Result<Json<Page<AdmissionView>>> {
    let delegated = supervisor.is_some();
    if let Some(project) = supervisor.and_then(|Extension(s)| s.project_id) {
        if q.project_id.is_some_and(|requested| requested != project) {
            return Err(Error::Forbidden);
        }
        q.project_id = Some(project);
    }
    let service = &d.service;
    let scope = service
        .project_namespace(
            q.project_id,
            delegated || cfg!(feature = "scoped_playbooks") || service.installation_routing,
        )
        .await?;
    let limit = q.validate(&scope)?;
    let project = q
        .project_id
        .or_else(|| cfg!(feature = "scoped_playbooks").then_some(scope.project_id));
    bounded(
        service
            .inspect_admissions_in(actor.id, scope, project, q.after, limit)
            .await?,
    )
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct Contract {
    query: PageQuery,
    runs_query: RunsQuery,
    runs: Page<RunView>,
    detail: RunDetail,
    admissions: Page<AdmissionView>,
}
/// Public inspection DTO schema; independent of the frozen engine artifact.
pub fn schema_bytes() -> Vec<u8> {
    serde_json::to_vec_pretty(&schemars::schema_for!(Contract))
        .expect("inspection schema serialization")
}
