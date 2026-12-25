//! `server.logs`: a bounded, redacted tail of one host log (a worker service,
//! the session host, aq-git, this server, PostgreSQL, host control). The host
//! file names the sources, sets the bounds and redacts; the server passes on a
//! name and a line count.
use super::*;
use aq_host_control::logs;
use axum::extract::Query;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Params {
    source: Option<String>,
    lines: Option<u32>,
}

pub(super) async fn read(
    AxumState(state): AxumState<AppState>,
    RequireOwner(_): RequireOwner,
    Query(params): Query<Params>,
) -> Response {
    let unavailable = |code: ErrorCode, message: &str| {
        let status = StatusCode::from_u16(code.status()).unwrap_or(StatusCode::CONFLICT);
        let body = json!({"error": code.as_str(), "message": message});
        (status, Json(body)).into_response()
    };
    let Some(host) = state.config.host_control.as_ref() else {
        let message = "this server has no [host_control] section";
        return unavailable(ErrorCode::NotConfigured, message);
    };
    match logs::read(&host.spool_dir, params.source, params.lines).await {
        Ok(answer) => Json(answer).into_response(),
        Err(error) => {
            tracing::warn!(%error, "cannot read a host log");
            let message = "host control did not answer; it may be stopped or an older build";
            unavailable(ErrorCode::HostUnavailable, message)
        }
    }
}
