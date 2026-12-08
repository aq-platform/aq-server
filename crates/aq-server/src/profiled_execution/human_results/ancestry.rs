//! An owner or project supervisor attests CI on the exact published main SHA.
//! The server verifies that the retained result landed and records delivery
//! evidence for the result's settlement owner.
use super::*;
use crate::profiled_execution::settlement::publication::ancestry::{self, Observation, Subject};
use serde_json::Value;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/ancestry",
        axum::routing::post(record),
    )
}
async fn record(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path((project, report, revision)): Path<(Uuid, Uuid, String)>,
    Json(observation): Json<Observation>,
) -> Result<Json<Value>> {
    let actor = ActorPin::observe(&state, &user).await?;
    let subject = Subject {
        project,
        report,
        revision: &revision,
    };
    ancestry::observe(&state, &actor, &subject, &observation)
        .await
        .map(Json)
}
