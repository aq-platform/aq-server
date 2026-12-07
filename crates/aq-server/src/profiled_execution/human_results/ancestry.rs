//! An owner's or project supervisor's receipt that a retained result with an
//! indeterminate publication is already on the published main, with CI on that
//! exact main SHA. The server verifies ancestry and records delivery once; D3's
//! policy decides. No push, and no human phase approval.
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
