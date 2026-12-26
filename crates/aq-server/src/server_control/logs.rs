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
    // `logs::read` waits less than this route's request deadline, so a host
    // that does not answer gets this error, which names the stage and the
    // source, and not the deadline's generic refusal.
    match logs::read(&host.spool_dir, params.source, params.lines).await {
        Ok(answer) => Json(answer).into_response(),
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            tracing::warn!(%error, "a host log read timed out");
            let message = format!("timed out: {error}; nothing changed, retry the read");
            unavailable(ErrorCode::HostTimeout, &message)
        }
        Err(error) => {
            tracing::warn!(%error, "cannot read a host log");
            let message = format!("cannot hand the log request to host control: {error}");
            unavailable(ErrorCode::HostUnavailable, &message)
        }
    }
}
