//! `result.delivery.independent.show` and `.accept` (task 98fd1031): an owner
//! or the project's supervisor decides, from independent acceptance evidence
//! on protected main, that the task a stopped attempt still holds is
//! fulfilled, without the attempt certifying anything and without a
//! replacement dispatch window ([`settlement::independent`]).
use super::*;
use crate::profiled_execution::settlement::{
    self,
    independent::{Decision, Subject},
};
use axum::extract::DefaultBodyLimit;
use serde_json::{Value, json};

type Key = (Uuid, Uuid, String);

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/independent",
            get(inspect).post(accept),
        )
        .layer(DefaultBodyLimit::max(96 * 1024))
}

/// The acting supervisor, if any, after its project scope check.
fn supervisor(key: &Key) -> Result<Option<aq_supervisor_control::read::DelegatedSupervisor>> {
    let acting = aq_supervisor_control::read::acting_supervisor();
    if acting
        .and_then(|s| s.project_id)
        .is_some_and(|project| project != key.0)
    {
        return Err(AppError::Forbidden(
            "supervisor is outside the project scope".into(),
        ));
    }
    Ok(acting)
}

async fn inspect(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<Key>,
    Extension(budget): Extension<Arc<Semaphore>>,
) -> Result<Json<Value>> {
    let _permit = budget.try_acquire().map_err(|_| AppError::Busy)?;
    let acting = supervisor(&key)?;
    let actor = ActorPin::observe(&state, &user).await?;
    super::publication::authorize(&state, &user, &key).await?;
    let subject = Subject {
        project: key.0,
        report: key.1,
        revision: &key.2,
    };
    let shown = settlement::independent::show(&state, &subject, acting.is_some()).await?;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    actor.fence(&mut tx).await?;
    tx.commit().await.map_err(db)?;
    Ok(Json(shown))
}

async fn accept(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<Key>,
    Extension(budget): Extension<Arc<Semaphore>>,
    Json(decision): Json<Decision>,
) -> Result<Json<Value>> {
    let _permit = budget.try_acquire().map_err(|_| AppError::Busy)?;
    let acting = supervisor(&key)?;
    super::publication::authorize(&state, &user, &key).await?;
    let actor = ActorPin::observe(&state, &user).await?;
    let reviewer = match acting {
        Some(supervisor) => {
            json!({"kind":"supervisor","id":supervisor.actor_id,"authorized_by":actor.id()})
        }
        None => json!({"kind":"owner","id":actor.id()}),
    };
    let subject = Subject {
        project: key.0,
        report: key.1,
        revision: &key.2,
    };
    let answer = settlement::independent::accept(
        &state,
        &actor,
        &subject,
        &decision,
        &reviewer,
        acting.is_some(),
    )
    .await?;
    Ok(Json(answer))
}
