//! Project-scoped explanations of the admission artifact gate.
use aq_dashboard_contract::{AdmissionCandidate, AdmissionCapacity};
use sqlx::{PgConnection, types::Json};
use uuid::Uuid;

/// One numeric snapshot per requested project, including when pressure has cleared.
/// Candidates are populated only while the admission artifact cap is under pressure.
pub async fn read(
    conn: &mut PgConnection,
    projects: &[Uuid],
    now_ms: i64,
    include_candidates: bool,
) -> Result<Vec<AdmissionCapacity>, sqlx::Error> {
    if projects.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_scalar::<_, Json<AdmissionCapacity>>(include_str!("admission.sql"))
        .bind(projects)
        .bind(now_ms)
        .bind(if include_candidates { 64_i64 } else { 0 })
        .fetch_all(conn)
        .await?;
    Ok(rows.into_iter().map(|Json(row)| row).collect())
}

pub fn helps(cap: &AdmissionCapacity, candidate: &AdmissionCandidate) -> bool {
    (candidate.releasable_artifacts > 0
        && (cap.project.artifacts_needed > 0 || cap.server.artifacts_needed > 0))
        || (candidate.releasable_bytes > 0
            && (cap.project.bytes_needed > 0 || cap.server.bytes_needed > 0))
}
