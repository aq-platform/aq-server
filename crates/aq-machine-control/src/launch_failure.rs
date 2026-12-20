//! A launch failure: an attempt that stopped before its agent's first turn and
//! left nothing behind. It is closed like a non-start: not charged to the
//! retry budget, never announced to delivery, and its task is ready again.

/// The reason on the result's `rework_required` settlement.
pub const REASON: &str = "launch_failed";

/// SQL predicate over a `profiled_result_reports` row aliased `$r`: the worker
/// counted zero agent turns, the report names no source receipt, and no push
/// moved the task ref from where the attempt started. A report without
/// `agent_turns` (unknown) is never a launch failure; the predicate is never NULL.
#[macro_export]
macro_rules! launch_failure_sql {
    ($r:literal) => {
        concat!(
            "(COALESCE(convert_from(",
            $r,
            ".report_bytes,'UTF8')::jsonb->'agent_turns'='0'::jsonb,FALSE) AND convert_from(",
            $r,
            ".report_bytes,'UTF8')::jsonb->'source_receipt_ids'='[]'::jsonb ",
            "AND NOT EXISTS(SELECT 1 FROM delivery_pushed_results lf_p ",
            "LEFT JOIN delivery_git_grants lf_g ON lf_g.attempt_id=lf_p.attempt_id WHERE lf_p.report_id=",
            $r,
            ".report_id AND lf_p.head IS DISTINCT FROM COALESCE(lf_g.lease,lf_g.base)))"
        )
    };
}

/// Whether the recorded result `report` is a launch failure ([`launch_failure_sql`]).
pub async fn report_failed(
    conn: &mut sqlx::PgConnection,
    report: uuid::Uuid,
) -> sqlx::Result<bool> {
    let failed: Option<bool> = sqlx::query_scalar(concat!(
        "SELECT ",
        crate::launch_failure_sql!("r"),
        " FROM profiled_result_reports r WHERE r.report_id=$1"
    ))
    .bind(report)
    .fetch_optional(conn)
    .await?;
    Ok(failed == Some(true))
}
