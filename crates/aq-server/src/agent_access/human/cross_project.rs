//! Explicit cross-workspace access is restricted to direct owner requests.
use super::*;
use aq_human_work::cross_project::{self as cross, Edit, Page, Query as Cursor, Receipt};
use axum::http::Extensions;

type Caller = (
    State<AppState>,
    Extension<Arc<ReadRuntime>>,
    RequireOwner,
    Extensions,
);

fn mapped(error: cross::Error) -> AppError {
    match error {
        cross::Error::Invalid => AppError::BadRequest(error.to_string()),
        cross::Error::Missing => AppError::NotFound(error.to_string()),
        cross::Error::Conflict
        | cross::Error::AttemptHoldsTask(_)
        | cross::Error::Busy
        | cross::Error::ProjectDisabled(_) => AppError::Conflict(error.to_string()),
        cross::Error::Unavailable => unavailable(),
    }
}

pub(super) async fn project(
    caller: Caller,
    Path(project): Path<Uuid>,
    Query(query): Query<Cursor>,
) -> Result<Json<Value>> {
    dispatch(caller, project, None, query.cursor, None).await
}
pub(super) async fn task(
    caller: Caller,
    Path((project, id)): Path<(Uuid, Uuid)>,
    Query(query): Query<Cursor>,
) -> Result<Json<Value>> {
    dispatch(caller, project, Some(id), query.cursor, None).await
}
pub(super) async fn edit(
    caller: Caller,
    Path((project, id)): Path<(Uuid, Uuid)>,
    Json(edit): Json<Edit>,
) -> Result<Json<Value>> {
    dispatch(caller, project, Some(id), None, Some(edit)).await
}

async fn dispatch(
    (State(state), Extension(r), RequireOwner(actor), extensions): Caller,
    project: Uuid,
    task: Option<Uuid>,
    cursor: Option<Uuid>,
    edit: Option<Edit>,
) -> Result<Json<Value>> {
    if aq_supervisor_control::read::delegated(&extensions).is_some()
        || aq_supervisor_control::read::delegated_supervisor(&extensions).is_some()
    {
        return Err(AppError::Forbidden("Direct owner access required".into()));
    }
    let graph = runtime(&state)?;
    let mut tx = r.pool.begin().await.map_err(|_| unavailable())?;
    let scope = cross::authorize(&mut tx, &work_owner(&actor), project)
        .await
        .map_err(mapped)?;
    let url = graph
        .url
        .join(&format!(
            "/v1/workspaces/{}/cross-project-dependencies",
            scope.workspace
        ))
        .map_err(|_| unavailable())?;
    let request = if let Some(change) = &edit {
        if graph.mutation_actor.is_none() {
            return Err(unavailable());
        }
        let body = change
            .body(&mut tx, &scope, project, task.ok_or_else(invalid)?)
            .await
            .map_err(mapped)?;
        graph.client.post(url).json(&body)
    } else {
        graph.client.get(url).query(&[
            ("project_id", Some(project)),
            ("task_id", task),
            ("cursor", cursor),
        ])
    };
    let raw = aq_human_http::graph::read(request.bearer_auth(&graph.token), 524_288)
        .await
        .map_err(graph_error)?;
    let response = if edit.is_some() {
        serde_json::from_slice::<Receipt>(&raw)
            .map_err(|_| unavailable())?
            .response()
    } else {
        serde_json::from_slice::<Page>(&raw)
            .map_err(|_| unavailable())?
            .response(&mut tx, &scope, project, task)
            .await
    }
    .map_err(mapped)?;
    if let Some(why) = edit.as_ref().and_then(Edit::why) {
        let edge =
            serde_json::from_value(response["edge_id"].clone()).map_err(|_| unavailable())?;
        Edit::retain_why(&mut tx, edge, why).await.map_err(mapped)?;
    }
    tx.commit().await.map_err(|_| unavailable())?;
    Ok(Json(response))
}

fn graph_error(error: aq_human_http::Error) -> AppError {
    match error {
        aq_human_http::Error::Status(400 | 409 | 422) => AppError::Conflict(
            "Dependency refused. Check for a cycle, duplicate link, closed blocker or stale task version.".into(),
        ),
        aq_human_http::Error::Status(403 | 404) => {
            AppError::NotFound("Dependency, project or task unavailable".into())
        }
        _ => unavailable(),
    }
}
