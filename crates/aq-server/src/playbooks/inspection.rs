//! Human-only bounded projections of the existing protected engine inspector.
//! No workflow input, variables, private host reasons or execution authority.
use super::{
    domain::{Error, Result},
    driver::Driver,
};
use crate::{AppState, authz::RequireOwner};
use aq_playbook_host::{
    Request,
    runner::{InspectionKind, InspectionQuery},
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query},
    routing::get,
};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

pub mod catalog;
pub mod definitions;
pub mod playbook_view;

const MAX_BYTES: usize = catalog::MAX_BYTES;
/// Engine pages examined by one ranged runs request; a sparse range returns a
/// short page whose `next_cursor` resumes the scan.
const RANGE_SCAN_PAGES: usize = 8;
pub use aq_playbook_domain::inspection::{
    AdmissionView, EffectView, NamespaceView, Page, PageQuery, ReceiptView, RunDetail, RunView,
    RunsQuery, VERSION,
};
use aq_playbook_domain::inspection::{effect, project_page, receipt, run};
fn bounded<T: Serialize>(v: T) -> Result<Json<T>> {
    bounded_to(v, MAX_BYTES)
}

fn bounded_to<T: Serialize>(v: T, limit: usize) -> Result<Json<T>> {
    if serde_json::to_vec(&v).map_err(|_| Error::Unknown)?.len() > limit {
        return Err(Error::Overloaded);
    }
    Ok(Json(v))
}
struct InspectionRead<T> {
    kind: InspectionKind,
    run: Option<String>,
    project: fn(Value) -> Result<T>,
    /// Keep only the runs of the query's project, whatever the build.
    project_runs: bool,
}
impl InspectionRead<RunView> {
    fn runs(run_id: Option<String>) -> Self {
        Self {
            kind: InspectionKind::Runs,
            run: run_id,
            project: run,
            project_runs: false,
        }
    }
    fn project_runs(mut self, only: bool) -> Self {
        self.project_runs = only;
        self
    }
}
impl InspectionRead<EffectView> {
    fn effects(run_id: String) -> Self {
        Self {
            kind: InspectionKind::Effects,
            run: Some(run_id),
            project: effect,
            project_runs: false,
        }
    }
}
impl InspectionRead<ReceiptView> {
    fn receipts(run_id: String) -> Self {
        Self {
            kind: InspectionKind::Receipts,
            run: Some(run_id),
            project: receipt,
            project_runs: false,
        }
    }
}
impl Driver {
    async fn public_page<T>(
        &self,
        actor: Uuid,
        read: InspectionRead<T>,
        query: PageQuery,
    ) -> Result<Page<T>> {
        let namespace = self.service.inspection_namespace(query.project_id).await?;
        let limit = query.validate(&namespace)?;
        self.service.authorize_inspection(actor).await?;
        let runs_read = matches!(read.kind, InspectionKind::Runs);
        let raw = self
            .owner
            .call(
                Request::Inspect {
                    query: InspectionQuery {
                        kind: read.kind,
                        run: read.run,
                        after: query.after,
                        limit,
                    },
                },
                Duration::from_secs(2),
            )
            .await
            .map_err(aq_playbook_domain::inspection::owner_read_error)?;
        let filter = cfg!(feature = "scoped_playbooks") || read.project_runs;
        let raw = if filter && runs_read && query.project_id.is_some() {
            let mut raw: aq_playbook_host::runner::InspectionPage =
                serde_json::from_value(raw).map_err(|_| Error::Unknown)?;
            if raw.items.len() > limit {
                return Err(Error::Unknown);
            }
            let mut items = Vec::new();
            for item in raw.items {
                let root = item["root"].as_str().ok_or(Error::Unknown)?;
                let project = if read.project_runs {
                    self.service.recorded_run_project(root).await?
                } else {
                    self.service.run_project(root).await?
                };
                if Some(project) == query.project_id {
                    items.push(item);
                }
            }
            raw.items = items;
            serde_json::to_value(raw).map_err(|_| Error::Unknown)?
        } else {
            raw
        };
        let page = project_page(
            &namespace,
            raw,
            limit,
            self.service.current_time(),
            read.project,
        )?;
        self.service.authorize_inspection(actor).await?;
        Ok(page)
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
        let mut page = if query.ranged() {
            self.ranged_runs(actor, &query, project_runs).await?
        } else {
            self.public_page(
                actor,
                InspectionRead::runs(None).project_runs(project_runs),
                query.page(query.after.clone(), query.limit),
            )
            .await?
        };
        self.enrich_runs(&mut page.items).await?;
        self.service.authorize_inspection(actor).await?;
        Ok(page)
    }
    /// Runs are ordered by id, not admission time, so a range is a bounded
    /// filtered scan over engine pages.
    async fn ranged_runs(
        &self,
        actor: Uuid,
        query: &RunsQuery,
        project_runs: bool,
    ) -> Result<Page<RunView>> {
        let namespace = self.service.inspection_namespace(query.project_id).await?;
        let limit = query
            .page(query.after.clone(), query.limit)
            .validate(&namespace)?;
        let mut after = query.after.clone();
        let mut items: Vec<RunView> = Vec::new();
        let mut header = None;
        for _ in 0..RANGE_SCAN_PAGES {
            let page = self
                .public_page(
                    actor,
                    InspectionRead::runs(None).project_runs(project_runs),
                    query.page(after, None),
                )
                .await?;
            after = page.next_cursor.clone();
            let mut matched = page
                .items
                .iter()
                .filter(|view| query.contains(view.admitted_at_ms))
                .cloned();
            let header = header.insert(Page {
                items: Vec::new(),
                next_cursor: None,
                ..page
            });
            for view in matched.by_ref() {
                if items.len() == limit {
                    // A further match exists: resume after the last returned run.
                    return Ok(Page {
                        next_cursor: items.last().map(|v| v.id.clone()),
                        items,
                        ..header.clone()
                    });
                }
                items.push(view);
            }
            if after.is_none() {
                break;
            }
        }
        // Either the scan ended or its budget is spent and `after` resumes it.
        Ok(Page {
            items,
            next_cursor: after,
            ..header.ok_or(Error::Unknown)?
        })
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
            .public_page(
                actor,
                InspectionRead::runs(Some(id.clone())),
                query.first(1),
            )
            .await?;
        let mut found = runs.items;
        self.enrich_runs(&mut found).await?;
        let run = found.into_iter().next().ok_or(Error::Forbidden)?;
        let steps = self.step_timeline(&run).await?;
        let mut effects = self
            .public_page(actor, InspectionRead::effects(id.clone()), query.first(25))
            .await?;
        self.effect_rejections(&mut effects.items).await?;
        let receipts = self
            .public_page(actor, InspectionRead::receipts(id), query)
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
    /// The host's classified cause of a refusal or recovery closure.
    async fn effect_rejections(&self, effects: &mut [EffectView]) -> Result<()> {
        let rejected: Vec<String> = (effects.iter())
            .filter(|effect| effect.status == "rejected")
            .map(|effect| effect.id.clone())
            .collect();
        if rejected.is_empty() {
            return Ok(());
        }
        let mut tx = self.service.tx().await?;
        let namespace = &self.service.namespace;
        let causes =
            aq_playbook_domain::host_rejection::closed_causes(&mut tx, namespace, &rejected);
        let causes = causes.await?;
        tx.commit().await?;
        for effect in effects {
            effect.rejection = causes.get(&effect.id).cloned();
        }
        Ok(())
    }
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
            "/api/playbooks/inspection/catalog/definitions",
            catalog::read(catalog::Kind::Definitions),
        )
        .route(
            "/api/playbooks/inspection/catalog/activations",
            catalog::read(catalog::Kind::Activations),
        )
        .route(
            "/api/playbooks/inspection/loaded-definitions",
            get(definitions::loaded_definitions),
        )
        .layer(Extension(driver))
        // 2 run (the bridge pool has 2 connections), 8 more wait briefly.
        .layer(axum::middleware::from_fn_with_state(
            Arc::new(crate::read_gate::ReadGate::new(2, 8)),
            read_gate,
        ))
}
async fn read_gate(
    axum::extract::State(gate): axum::extract::State<Arc<crate::read_gate::ReadGate>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(_permits) = gate.enter().await else {
        let mut response = Error::Overloaded.into_response();
        response.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
        return response;
    };
    let mut response = tokio::time::timeout(Duration::from_secs(3), next.run(request))
        .await
        // Busy, not broken: the reader retries (task c7a1e3f0).
        .unwrap_or_else(|_| Error::Overloaded.into_response());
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
