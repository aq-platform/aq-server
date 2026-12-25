//! A launch failure: an attempt that stopped before its agent's first turn and
//! left nothing behind, or one a provider limit ended (with or without turns).
//! It is closed like a non-start: not charged to the retry budget, never
//! announced to delivery, and its task is ready again. What a provider-limited
//! attempt pushed stays on its task branch for the next attempt.

/// The reason on the result's `rework_required` settlement.
pub const REASON: &str = "launch_failed";
/// The same settlement when a provider limit ended the attempt.
pub const PROVIDER_LIMITED: &str = "provider_limited";

/// SQL predicate over a `profiled_result_reports` row aliased `$r`: the worker
/// typed the stop as a provider limit (`provider_limit` on the report).
#[macro_export]
macro_rules! provider_limited_sql {
    ($r:literal) => {
        concat!(
            "COALESCE(jsonb_typeof(convert_from(",
            $r,
            ".report_bytes,'UTF8')::jsonb->'provider_limit')='object',FALSE)"
        )
    };
}

/// SQL predicate over a `profiled_result_reports` row aliased `$r`: a provider
/// limit ended the attempt ([`provider_limited_sql`]), or the worker counted
/// zero agent turns, the report names no source receipt, and no push moved the
/// task ref from where the agent started: the report's `started_head` (the
/// head after the worker's own start-up merge of main), else the grant's lease
/// or base. A report without `agent_turns` (unknown) is never a launch failure
/// of the second kind; the predicate is never NULL.
#[macro_export]
macro_rules! launch_failure_sql {
    ($r:literal) => {
        concat!(
            "(",
            $crate::provider_limited_sql!($r),
            " OR (COALESCE(convert_from(",
            $r,
            ".report_bytes,'UTF8')::jsonb->'agent_turns'='0'::jsonb,FALSE) AND convert_from(",
            $r,
            ".report_bytes,'UTF8')::jsonb->'source_receipt_ids'='[]'::jsonb ",
            "AND NOT EXISTS(SELECT 1 FROM delivery_pushed_results lf_p ",
            "LEFT JOIN delivery_git_grants lf_g ON lf_g.attempt_id=lf_p.attempt_id WHERE lf_p.report_id=",
            $r,
            ".report_id AND lf_p.head IS DISTINCT FROM COALESCE(convert_from(",
            $r,
            ".report_bytes,'UTF8')::jsonb->>'started_head',lf_g.lease,lf_g.base))))"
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
