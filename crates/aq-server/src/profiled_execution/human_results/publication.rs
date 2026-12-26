//! Owner/project-supervisor publication recovery: observations, redispatch
//! authorizations and fresh pull requests for retained results.
//! `redispatch` queues first publication or authorizes another push of the same
//! exact commit under its lease. `re_lease` leases a conflicted publication on
//! the forge branch's current head and publishes it as a fast-forward.
use super::*;
use crate::playbooks::host_adapters::{DeliveryOps, ServerDelivery};
use aq_delivery::retained_publication::{self as publication, Identity};
use axum::routing::post;
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inspection {
    repository_id: Uuid,
    after: Option<Uuid>,
    publication_operation_id: Option<Uuid>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recovery {
    repository_id: Uuid,
    operation_id: Uuid,
    publication_operation_id: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Redispatch {
    repository_id: Uuid,
    operation_id: Uuid,
}
type Key = (Uuid, Uuid, String);
pub(super) fn error(e: aq_delivery::DeliveryError) -> AppError {
    match e {
        aq_delivery::DeliveryError::InvalidInput(s) => AppError::BadRequest(s.into()),
        aq_delivery::DeliveryError::NotAPublicationOperation { operation_kind } => {
            AppError::ExternalSettlementRefused(
                "not_a_publication_operation",
                format!("operation kind: {operation_kind}"),
            )
        }
        aq_delivery::DeliveryError::LeaseRefused {
            reason,
            forge_head,
            result_head,
        } => AppError::ExternalSettlementRefused(
            reason,
            format!(
                "forge branch head {}, retained result head {result_head}",
                forge_head.as_deref().unwrap_or("absent")
            ),
        ),
        aq_delivery::DeliveryError::IdempotencyConflict => {
            AppError::Conflict("recovery request differs".into())
        }
        _ => AppError::Busy,
    }
}
pub(super) async fn authorize(s: &AppState, user: &User, key: &Key) -> Result<()> {
    let page = Page {
        profile: Some(ReadProfile::RecordedNativeV2),
        project_id: Some(key.0),
        task_id: None,
        after: None,
        limit: Some(1),
    };
    read_as(s, user, &page, Some((key.1, &key.2))).await?;
    Ok(())
}
pub(super) async fn identity(s: &AppState, user: &User, key: &Key, repo: Uuid) -> Result<Identity> {
    authorize(s, user, key).await?;
    let mut conn = s.store.pool.acquire().await.map_err(db)?;
    publication::identity(&mut conn, key.0, key.1, &key.2, repo)
        .await
        .map_err(error)
}
pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/publication/open-pull-request",
            post(open_pull_request),
        )
        .route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/publication",
            get(inspect),
        )
        .route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/publication/reconcile",
            post(reconcile),
        )
        .route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/publication/redispatch",
            post(redispatch),
        )
        .route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/publication/re-lease",
            post(re_lease),
        )
}
async fn inspect(
    State(s): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<Key>,
    Query(q): Query<Inspection>,
    Extension(budget): Extension<Arc<Semaphore>>,
) -> Result<Json<Value>> {
    let _permit = budget.try_acquire().map_err(|_| AppError::Busy)?;
    let id = identity(&s, &user, &key, q.repository_id).await?;
    let mut evidence = publication::inspect(&s.store.pool, &id, q.after)
        .await
        .map_err(error)?;
    let mut holds = crate::delivery_holds::inspect(&s, key.0, id.task_id).await?;
    // Task daa6cfd5: AQ's own merge-gate withdrawals from the merge queue.
    let mut conn = s.store.pool.acquire().await.map_err(db)?;
    holds.extend(
        aq_delivery::queue_withdrawals::open(&mut conn, id.task_id)
            .await
            .map_err(db)?
            .into_iter()
            .filter(|w| w["result_id"] == serde_json::json!(id.report_id))
            .map(|mut w| {
                // The same wording as the task's readiness reasons.
                aq_human_work::hold_labels::describe(&mut w);
                w
            }),
    );
    drop(conn);
    evidence["delivery_holds"] = serde_json::json!(holds);
    if let Some(original) = q.publication_operation_id {
        let operations = ServerDelivery::new(s.clone());
        let target = operations
            .target(key.0)
            .await
            .map_err(|_| AppError::Busy)?
            .ok_or(AppError::Busy)?;
        let delivery = operations.commands().await.ok_or(AppError::Busy)?;
        evidence["selected"] =
            publication::inspect_operation(&s.store.pool, &delivery, &target, &id, original)
                .await
                .map_err(error)?;
    }
    Ok(Json(evidence))
}
async fn reconcile(
    State(s): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<Key>,
    Extension(budget): Extension<Arc<Semaphore>>,
    Json(q): Json<Recovery>,
) -> Result<Json<Value>> {
    let _permit = budget.try_acquire().map_err(|_| AppError::Busy)?;
    let id = identity(&s, &user, &key, q.repository_id).await?;
    let operations = ServerDelivery::new(s.clone());
    let target = operations
        .target(key.0)
        .await
        .map_err(|_| AppError::Busy)?
        .ok_or(AppError::Busy)?;
    let delivery = operations.commands().await.ok_or(AppError::Busy)?;
    let receipt = publication::reconcile(
        &s.store.pool,
        &delivery,
        &target,
        &id,
        q.operation_id,
        q.publication_operation_id,
        user.id,
    )
    .await
    .map_err(error)?;
    Ok(Json(receipt))
}
async fn redispatch(
    State(s): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<Key>,
    Extension(budget): Extension<Arc<Semaphore>>,
    Json(q): Json<Redispatch>,
) -> Result<Json<Value>> {
    let _permit = budget.try_acquire().map_err(|_| AppError::Busy)?;
    if q.operation_id.is_nil() {
        return Err(error(aq_delivery::DeliveryError::InvalidInput(
            "redispatch needs its own operation ID",
        )));
    }
    authorize(&s, &user, &key).await?;
    let load = || async {
        let mut conn = s.store.pool.acquire().await?;
        publication::identity(&mut conn, key.0, key.1, &key.2, q.repository_id).await
    };
    let id = match load().await {
        Err(aq_delivery::DeliveryError::InvalidInput(publication::MISSING_RESULT)) => {
            super::super::results::repair(&s, (key.0, key.1, &key.2), q.repository_id).await?;
            load().await
        }
        result => result,
    }
    .map_err(error)?;
    let expected = crate::stall::followthrough::RECOVERY
        .try_with(|recovery| {
            (recovery.operation == q.operation_id)
                .then_some(recovery.publication)
                .flatten()
        })
        .ok()
        .flatten();
    let receipt = publication::authorize_redispatch_for(
        &s.store.pool,
        &id,
        q.operation_id,
        user.id,
        expected,
    )
    .await
    .map_err(error)?;
    Ok(Json(receipt))
}

/// `result.publication.re_lease`: lease a `publish_conflict` hold on the forge
/// branch's current head, when central aq-git proves the retained head descends
/// from it, and publish the exact result as a fast-forward of it. Never forces.
async fn re_lease(
    State(s): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<Key>,
    Extension(budget): Extension<Arc<Semaphore>>,
    Json(q): Json<Redispatch>,
) -> Result<Json<Value>> {
    let _permit = budget.try_acquire().map_err(|_| AppError::Busy)?;
    let id = identity(&s, &user, &key, q.repository_id).await?;
    let operations = ServerDelivery::new(s.clone());
    let target = operations
        .target(key.0)
        .await
        .map_err(|_| AppError::Busy)?
        .ok_or(AppError::Busy)?;
    let delivery = operations.commands().await.ok_or(AppError::Busy)?;
    let receipt = publication::re_lease::re_lease(
        &s.store.pool,
        &delivery,
        &target,
        &id,
        q.operation_id,
        user.id,
    )
    .await
    .map_err(error)?;
    Ok(Json(receipt))
}

async fn open_pull_request(
    State(s): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<Key>,
    Extension(budget): Extension<Arc<Semaphore>>,
    Json(q): Json<Redispatch>,
) -> Result<Json<Value>> {
    let _permit = budget.try_acquire().map_err(|_| AppError::Busy)?;
    let id = identity(&s, &user, &key, q.repository_id).await?;
    let operations = ServerDelivery::new(s.clone());
    let target = operations
        .target(key.0)
        .await
        .map_err(|_| AppError::Busy)?
        .ok_or(AppError::Busy)?;
    let delivery = operations.commands().await.ok_or(AppError::Busy)?;
    let receipt = aq_delivery::commands::open_retained_pull_request(
        &s.store.pool,
        &delivery,
        &target,
        &id,
        q.operation_id,
        user.id,
        chrono::Utc::now().timestamp_millis(),
    )
    .await
    .map_err(error)?;
    Ok(Json(receipt))
}
