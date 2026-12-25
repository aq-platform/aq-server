//! Owner-authorized metadata over exact retained native result claims.
//! No claim, stop receipt or process outcome establishes acceptance/settlement.
use crate::{AppState, authz::RequireOwner, error::AppError, results_feedback::detail as v1};
use crate::{profiled_execution::settlement::actor::ActorPin, store::User};
use axum::{
    Extension, Json, Router,
    extract::{
        Path, Query, State,
        rejection::{PathRejection, QueryRejection},
    },
    routing::get,
};
use std::sync::Arc;
use tokio::sync::Semaphore;
use uuid::Uuid;
mod ancestry;
mod correction;
mod independent;
pub(crate) use correction::alternate_review;
mod integration;
mod merged;
pub(crate) use merged::workspace::{Basis as WorkspaceBasis, verify_workspace_resend};
mod publication;
type Result<T> = std::result::Result<T, AppError>;
pub use aq_dashboard_contract::result_metadata::{
    COVERAGE, Collector, NATIVE_V2_COVERAGE, Page, ReadProfile, ResultMetadata, ResultOrigin,
    ResultPage,
};
/// A stable, non-sensitive reason for a report that could not be read.
pub fn unavailable_reason(error: &AppError) -> &'static str {
    use AppError::{Busy, Conflict, ExecutionCancelled, Forbidden, NotFound};
    use AppError::{IdentityUnavailable as Unavailable, Maintenance};
    match error {
        NotFound(_) => "outside_coverage",
        Forbidden(_) | Conflict(_) | ExecutionCancelled => "refused",
        Busy | Unavailable(_) | Maintenance(_) => "temporarily_unavailable",
        _ => "validation_failed",
    }
}
use crate::error::db;
/// How long a listing visits reports before it returns a shorter page. With
/// one more report's lock wait (1 s) and the final fence it stays well inside
/// the 4 s read bound of [`bounded`].
const LIST_BUDGET: std::time::Duration = std::time::Duration::from_millis(1500);
/// When a listing stops waiting for the report it is loading. One report's
/// load waits on several rows, each wait bounded only by the 1 s lock
/// timeout, so it alone can outlast the 4 s bound of [`bounded`], which
/// would drop the whole page as `identity_unavailable` (task 6a2d9e41). The
/// report is named unavailable instead and the page ends there; the final
/// fence (1 s lock wait) still fits in the bound.
const LOAD_DEADLINE: std::time::Duration = std::time::Duration::from_millis(2500);
/// Validated keyset discovery. UUID order is stable; it is not chronological Latest.
pub async fn read(
    state: &AppState,
    actor: Uuid,
    page: &Page,
    exact: Option<(Uuid, &str)>,
) -> Result<ResultPage> {
    if ReadProfile::includes_native_v2(page.profile) {
        return Err(AppError::Forbidden(
            "native v2 result reads require the authenticated full principal".into(),
        ));
    }
    read_inner(state, Some(actor), page, exact, None).await
}
/// Project-scoped read for an attempt that holds `result.read` at project
/// scope. The caller has authorized `project`; the filter is forced to it, so
/// a report of another project is never loaded or revealed.
pub async fn read_project(
    state: &AppState,
    project: Uuid,
    after: Option<Uuid>,
    limit: Option<u32>,
    exact: Option<(Uuid, &str)>,
) -> Result<ResultPage> {
    let page = Page {
        profile: Some(ReadProfile::RecordedNativeV2),
        project_id: Some(project),
        task_id: None,
        after,
        limit,
    };
    read_inner(state, None, &page, exact, None).await
}
/// The new profile retains the exact HTTP principal across common B1 lock waits.
/// The old UUID-only wrapper remains legacy-only for existing internal callers.
pub async fn read_as(
    state: &AppState,
    actor: &User,
    page: &Page,
    exact: Option<(Uuid, &str)>,
) -> Result<ResultPage> {
    if !ReadProfile::includes_native_v2(page.profile) {
        return read(state, actor.id, page, exact).await;
    }
    let pin = ActorPin::observe(state, actor).await?;
    read_inner(state, None, page, exact, Some(pin)).await
}
async fn read_inner(
    state: &AppState,
    owner_check: Option<Uuid>,
    page: &Page,
    exact: Option<(Uuid, &str)>,
    pin: Option<ActorPin>,
) -> Result<ResultPage> {
    use aq_profiled_state::result_reads as sql;
    let limit = page.limit.unwrap_or(sql::DEFAULT_LIMIT);
    if let Some(reason) = sql::query_error(limit, page.project_id, page.after, exact) {
        return Err(AppError::BadRequest(reason.into()));
    }
    if page.task_id.is_some_and(|task| task.is_nil()) {
        return Err(AppError::BadRequest(
            "task_id must be a non-nil UUID".into(),
        ));
    }
    let started = tokio::time::Instant::now();
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    sql::bound_waits(&mut tx).await.map_err(db)?;
    if let Some(actor) = owner_check
        && !sql::is_owner(&mut tx, actor).await.map_err(db)?
    {
        return Err(AppError::Forbidden("result metadata requires Owner".into()));
    }
    let ids: Vec<Uuid> = if let Some((id, _)) = exact {
        vec![id]
    } else {
        let query = sql::ReportPage {
            with_v2: ReadProfile::includes_native_v2(page.profile),
            project: page.project_id,
            task: page.task_id,
            after: page.after,
            limit: i64::from(limit) + 1,
        };
        sql::page_ids(&mut tx, query).await.map_err(db)?
    };
    let mut more = ids.len() > limit as usize;
    let mut abandoned = false;
    let mut found = Collector::new(page.profile, page.project_id, exact.map(|(_, r)| r));
    for (index, id) in ids.into_iter().take(limit as usize).enumerate() {
        // A listing that has spent its budget (reports waiting on common
        // locks) ends here and continues after the last report visited, so
        // the caller gets a shorter page instead of the read's timeout.
        if index > 0 && exact.is_none() && started.elapsed() >= LIST_BUDGET {
            more = true;
            break;
        }
        if let (Some(project), Some(_)) = (page.project_id, exact)
            && !sql::in_project(&mut tx, id, project).await.map_err(db)?
        {
            // A report of another project is not found before any owner read.
            return Err(AppError::NotFound("result revision not found".into()));
        }
        // A listed report is read in a savepoint so one refused validation
        // is reported in its place; an exact read still fails as a whole.
        let isolate = exact.is_none();
        sql::savepoint(&mut tx, isolate).await.map_err(db)?;
        let load = super::results::load_locked(state, &mut tx, id);
        let loaded = if isolate {
            let Ok(loaded) = tokio::time::timeout_at(started + LOAD_DEADLINE, load).await else {
                // The load was dropped mid-statement: the transaction is
                // not used again, and the page continues after this report.
                found.unavailable(id, unavailable_reason(&AppError::Busy));
                more = true;
                abandoned = true;
                break;
            };
            loaded
        } else {
            load.await
        };
        sql::settle(&mut tx, isolate, loaded.is_ok())
            .await
            .map_err(db)?;
        let outside =
            || AppError::NotFound("result origin is outside current metadata coverage".into());
        let retained = match loaded.and_then(|v| {
            v.origin
                .is_covered_by(page.profile)
                .then_some(v)
                .ok_or_else(outside)
        }) {
            Ok(v) => v,
            Err(e) if isolate => {
                found.unavailable(id, unavailable_reason(&e));
                continue;
            }
            Err(e) => return Err(e),
        };
        let head = (retained.head_report_id, retained.is_current_report_head);
        let recorded = (
            retained.origin,
            retained.report,
            &retained.receipt,
            retained.spec,
        );
        if !found.record(id, recorded, head) {
            return Err(AppError::NotFound("result revision not found".into()));
        }
    }
    let server_time_ms =
        u64::try_from((state.clock)().timestamp_millis()).map_err(|_| AppError::Internal)?;
    // B1 takes common Node/attempt locks. Acquire human identity only afterward,
    // and retain the user SHARE lock through commit; never user -> common owner.
    if abandoned {
        // Dropping rolls back the abandoned transaction; the reports read in
        // it were validated under its locks. The identity is fenced anew.
        drop(tx);
        tx = state.store.pool.begin().await.map_err(db)?;
        sql::bound_waits(&mut tx).await.map_err(db)?;
        if let Some(actor) = owner_check
            && !sql::is_owner(&mut tx, actor).await.map_err(db)?
        {
            return Err(AppError::Forbidden("result metadata requires Owner".into()));
        }
    }
    if let Some(pin) = pin {
        pin.fence(&mut tx).await?;
    }
    let mut found = found.finish(server_time_ms, more);
    // Enrich only validated, authorized revisions. Historical prefix stores
    // predate automatic settlement and have no fallback records to expose.
    if !found.items.is_empty()
        && sqlx::query_scalar::<_, bool>(
            "SELECT to_regclass('profiled_auto_settlements') IS NOT NULL",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?
    {
        let ids: Vec<_> = found.items.iter().map(|item| item.report_id).collect();
        let fallbacks: std::collections::BTreeMap<Uuid, serde_json::Value> = sqlx::query_as(
            "SELECT report_id,evidence->'return_fallback' FROM profiled_auto_settlements WHERE report_id=ANY($1) AND reason='return_harness_ineligible'",
        ).bind(ids).fetch_all(&mut *tx).await.map_err(db)?.into_iter().collect();
        for item in &mut found.items {
            item.return_fallback = fallbacks.get(&item.report_id).cloned();
        }
    }
    if exact.is_some()
        && let Some(item) = found.items.first_mut()
        && sqlx::query_scalar::<_, bool>(
            "SELECT to_regclass('task_dependency_finding_attempts') IS NOT NULL",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?
    {
        item.dependency_findings = sqlx::query_scalar(
            "SELECT jsonb_build_object('finding_id', f.finding_id, 'finding', f.finding)
             FROM task_dependency_finding_attempts a
             JOIN task_dependency_findings f USING(finding_id)
             WHERE a.attempt_id=$1 AND f.project_id=$2 AND f.task_id=$3
             ORDER BY f.reported_at_ms,f.finding_id",
        )
        .bind(item.attempt_id)
        .bind(item.project_id)
        .bind(item.task_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
    }
    tx.commit().await.map_err(db)?;
    Ok(found)
}
pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(publication::routes())
        .merge(integration::routes())
        .merge(ancestry::routes())
        .merge(merged::routes())
        .merge(correction::routes())
        .merge(independent::routes())
        .route("/api/human/results", get(list))
        .route("/api/human/results/{id}/revisions/{revision}", get(detail))
        .route("/api/v1/results/{id}/revisions/{revision}", get(v1))
        .layer(Extension(Arc::new(Semaphore::new(2))))
}
async fn bounded(
    state: &AppState,
    actor: User,
    page: Page,
    exact: Option<(Uuid, &str)>,
    budget: Arc<Semaphore>,
) -> Result<axum::response::Response> {
    use axum::response::IntoResponse;
    let _permit = budget
        .try_acquire()
        .map_err(|_| AppError::IdentityUnavailable("result reads busy".into()))?;
    let value = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        read_as(state, &actor, &page, exact),
    )
    .await
    .map_err(|_| AppError::IdentityUnavailable("result read unavailable".into()))??;
    Ok(([("cache-control", "no-store")], Json(value)).into_response())
}
/// A malformed query is a typed `bad_request` that names the accepted forms,
/// not axum's plain-text rejection.
fn page(query: std::result::Result<Query<Page>, QueryRejection>) -> Result<Page> {
    query.map(|Query(page)| page).map_err(|_| {
        AppError::BadRequest(
            "invalid result query: profile is recorded_legacy_native_only or recorded_native_v2, project_id is a project UUID, task_id is a task UUID, after is a report UUID (the next_after of the previous page), limit is an integer from 1 to 25".into(),
        )
    })
}
async fn list(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    query: std::result::Result<Query<Page>, QueryRejection>,
    Extension(budget): Extension<Arc<Semaphore>>,
) -> Result<axum::response::Response> {
    bounded(&state, user, page(query)?, None, budget).await
}
async fn detail(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    path: std::result::Result<Path<(Uuid, String)>, PathRejection>,
    query: std::result::Result<Query<Page>, QueryRejection>,
    Extension(budget): Extension<Arc<Semaphore>>,
) -> Result<axum::response::Response> {
    let Path((id, revision)) = path.map_err(|_| {
        AppError::BadRequest(format!(
            "result_id must be a report UUID; {}",
            aq_profiled_state::result_reads::REVISION_FORM
        ))
    })?;
    bounded(&state, user, page(query)?, Some((id, &revision)), budget).await
}
