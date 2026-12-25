//! Exact result reviews used for the next route and for composition scoring.
use aq_selection::ResultQuality;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub(crate) const PARTIAL: &str = "partial_result";
pub(crate) const NOT_MET: &str = "criteria_not_met";
pub(crate) const MET: &str = "criteria_met";

pub(crate) fn supported(_state: &crate::AppState) -> bool {
    #[cfg(feature = "test-support")]
    if let Some(profile) = _state.store.fixture_profile {
        return profile >= crate::test_support::migration("routing_result_reviews");
    }
    true
}

pub(crate) async fn record(
    db: &mut PgConnection,
    result: Uuid,
    verdict: &str,
    evidence: Uuid,
    now: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO routing_result_reviews AS old (report_id,verdict,evidence_id,recorded_at_ms)
         SELECT h.report_id,$2,$3,$4 FROM profiled_result_heads h
         JOIN execution_attempts a USING (attempt_id)
         WHERE h.report_id=$1 AND a.holds_task
         ON CONFLICT(report_id) DO UPDATE SET
             verdict=EXCLUDED.verdict,evidence_id=EXCLUDED.evidence_id,recorded_at_ms=EXCLUDED.recorded_at_ms
         WHERE old.verdict='criteria_met' AND EXCLUDED.verdict<>'criteria_met'",
    )
    .bind(result)
    .bind(verdict)
    .bind(evidence)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// Only the immediately preceding selection can raise the next route.
pub(super) async fn prior(
    pool: &PgPool,
    tasks: &[Uuid],
) -> sqlx::Result<Vec<(Uuid, String, Uuid)>> {
    sqlx::query_as(
        "SELECT p.task_id,p.class,h.report_id
         FROM (
             SELECT DISTINCT ON(a.task_id) a.task_id,a.attempt_id,a.holds_task,
                    d.decision#>>'{inputs,project,intelligence_profile}' AS class
             FROM execution_attempts a
             JOIN profiled_launches l USING(attempt_id)
             JOIN intelligence_decisions d USING(decision_id)
             WHERE a.task_id=ANY($1)
             ORDER BY a.task_id,(l.launch_binding->>'assignment_generation')::bigint DESC NULLS LAST,
                      (d.decision#>>'{inputs,now_ms}')::bigint DESC, a.attempt_id DESC
         ) p
         JOIN profiled_result_heads h USING(attempt_id)
         JOIN routing_result_reviews r USING(report_id)
         WHERE NOT p.holds_task AND r.verdict IN ('partial_result','criteria_not_met')
           AND p.class IS NOT NULL",
    )
    .bind(tasks)
    .fetch_all(pool)
    .await
}

pub(crate) async fn scores(
    state: &crate::AppState,
    profile: &str,
    now_ms: u64,
) -> Result<Vec<ResultQuality>, crate::error::AppError> {
    use crate::error::{AppError, db};
    if !supported(state) {
        return Ok(Vec::new());
    }
    let pool = &state.store.pool;
    let limits = aq_swarm_settings::limits(pool)
        .await
        .map_err(|error| match error {
            aq_swarm_settings::Error::Database(error) => db(error),
            _ => AppError::Internal,
        })?;
    let window = limits.result_review_window_ms();
    if window == 0 {
        return Ok(Vec::new());
    }
    let rows: Vec<(String, String, String, String, i64, i64)> = sqlx::query_as(
        "WITH assessed AS (
             SELECT report_id, verdict<>'criteria_met' AS partial
             FROM routing_result_reviews WHERE recorded_at_ms BETWEEN $2 AND $3
             UNION ALL
             SELECT d.result_id,FALSE FROM delivery_decisions d
             WHERE d.decision='completed' AND d.decided_at_ms BETWEEN $2 AND $3
               AND NOT EXISTS (SELECT FROM routing_result_reviews v WHERE v.report_id=d.result_id)
         )
         SELECT s.selection#>>'{choice,provider}',s.selection#>>'{choice,harness}',
                s.selection#>>'{choice,model}',s.selection#>>'{choice,native_reasoning}',
                count(*),count(*) FILTER (WHERE v.partial)
         FROM assessed v
         JOIN profiled_result_heads h USING(report_id)
         JOIN profiled_result_reports r ON r.report_id=h.report_id
         JOIN profiled_launches l ON l.attempt_id=h.attempt_id
         JOIN intelligence_decisions d USING(decision_id)
         JOIN intelligence_attempt_selections s ON s.attempt_id=h.attempt_id
         WHERE d.decision#>>'{inputs,project,intelligence_profile}'=$1
           AND convert_from(r.report_bytes,'UTF8')::jsonb->>'outcome'='success'
         GROUP BY 1,2,3,4 ORDER BY 1,2,3,4",
    )
    .bind(profile)
    .bind(now_ms.saturating_sub(window) as i64)
    .bind(now_ms as i64)
    .fetch_all(pool)
    .await
    .map_err(db)?;
    Ok(rows
        .into_iter()
        .map(
            |(provider, harness, model, native_reasoning, reviewed, partial)| ResultQuality {
                provider,
                harness,
                model,
                native_reasoning,
                reviewed: reviewed as u64,
                partial: partial as u64,
            },
        )
        .collect())
}
