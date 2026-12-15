//! The optional `service_provisioning` member of a Started or launch-closure
//! request (task bd9a1c5e): split off before the frozen decoder, recorded once
//! the frozen request was accepted for its attempt. See
//! `aq_admission::service_provisioning`.
use crate::{AppState, error::AppError};
use aq_admission::service_provisioning::{self as wire, ServiceProvisioning};
use std::borrow::Cow;

/// Which request carried the evidence.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Report {
    Started,
    LaunchClosure,
}

/// The frozen request bytes and the evidence; a bad member is a 400 naming it.
pub(crate) fn split(
    bytes: &[u8],
) -> Result<(Cow<'_, [u8]>, Option<ServiceProvisioning>), AppError> {
    wire::split(bytes).map_err(AppError::BadRequest)
}

/// Keep the first accepted evidence of this kind for the attempt. Called only
/// after the owner accepted (or replayed) the request, so the authenticated
/// node owns the attempt. A replay does not change what was recorded.
pub(crate) async fn record(
    state: &AppState,
    attempt: uuid::Uuid,
    report: Option<Report>,
    evidence: Option<&ServiceProvisioning>,
) -> Result<(), AppError> {
    let (Some(report), Some(evidence)) = (report, evidence) else {
        return Ok(());
    };
    let report = match report {
        Report::Started => "started",
        Report::LaunchClosure => "launch_closure",
    };
    let evidence = serde_json::to_value(evidence).map_err(|_| AppError::Internal)?;
    let now = (state.clock)().timestamp_millis().max(1);
    sqlx::query(
        "INSERT INTO attempt_service_provisioning(attempt_id,report,evidence,recorded_at_ms) \
         VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
    )
    .bind(attempt)
    .bind(report)
    .bind(evidence)
    .bind(now)
    .execute(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    Ok(())
}
