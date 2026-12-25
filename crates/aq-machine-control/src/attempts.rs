//! A task's attempt counts (moved out of the aq-server lib): what the retry and never-granted
//! bounds are decided from.
use crate::Error;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

#[derive(Debug, Clone, Copy)]
pub struct AttemptCounts {
    pub started: u32,
    pub history: u32,
    /// Offers that expired without ever being granted, since the owner's latest override.
    /// Admission races ([`ADMISSION_RACE_DETAIL`]) are not among them.
    pub never_granted: u32,
    /// Offers a worker declined because the server's admission fence refused them (an
    /// admission race, not a failure of the node or task), counted from the same instant.
    pub admission_races: u32,
    /// Launches that failed after their grant, counted from the same instant: a stop
    /// before the agent's first turn, a launch the worker closed, a launch deadline
    /// that passed. A provider limit is not among them.
    pub launch_failures: u32,
    /// Settings › Selection defaults `max_never_granted_offers`.
    pub max_never_granted: u32,
}
/// The prefix of a `worker_declined` closure's detail that marks an admission race
/// (aq-server `no_grant::decline`).
pub const ADMISSION_RACE_DETAIL: &str = "admission_race: ";
/// Admission races only end a task's offers at this multiple of `max_never_granted_offers`:
/// a backstop against a task whose admission can never succeed, well above what a loaded
/// runner's expired selections produce.
pub const ADMISSION_RACE_FACTOR: u32 = 8;
impl AttemptCounts {
    pub fn never_granted_bound_exhausted(&self) -> bool {
        self.never_granted.saturating_add(self.launch_failures) >= self.max_never_granted
            || self.admission_races >= self.max_never_granted.saturating_mul(ADMISSION_RACE_FACTOR)
    }
    pub fn budget_revision(self) -> u64 {
        u64::from(self.history) + 1
    }
}
/// `$since` is the instant never-granted offers count from; `$fresh` further narrows the
/// started attempts; `$race` is true for a closure that was an admission race.
macro_rules! counts {
    ($since:literal) => {
        counts!($since, "")
    };
    ($since:literal, $fresh:expr) => {
        counts!($since, $fresh, "FALSE")
    };
    ($since:literal, $fresh:expr, $race:expr) => {
        counts!($since, $fresh, $race, "0::BIGINT")
    };
    ($since:literal, $fresh:expr, $race:expr, $launch:expr) => {
        concat!("SELECT ", $launch, " AS launch_failures,count(*)::BIGINT AS history,count(*) FILTER(WHERE NOT (NOT a.holds_task AND profiled_never_granted_valid(a.attempt_id))", $fresh, ")::BIGINT AS started,count(c.attempt_id) FILTER(WHERE c.closed_at_ms>", $since, " AND NOT ", $race, ")::BIGINT AS never_granted,count(c.attempt_id) FILTER(WHERE c.closed_at_ms>", $since, " AND ", $race, ")::BIGINT AS admission_races FROM execution_attempts a LEFT JOIN profiled_never_granted_closures c ON c.attempt_id=a.attempt_id WHERE a.task_id=$1")
    };
}
const COUNTS: &str = counts!("0");
/// From migration 151: an owner override starts the never-granted count again.
const COUNTS_151: &str = counts!(
    "COALESCE((SELECT max(o.recorded_at_ms) FROM task_limit_overrides o WHERE o.task_id=$1),0)"
);
/// From migration 157: an owner's fresh start (`crate::fresh`) leaves the attempts it released
/// out of the started count and starts the never-granted count again, as an override does. An
/// owner's disposition leaves its ended lineage out too (`crate::current_lineage_sql`).
const COUNTS_157: &str = counts!(
    "GREATEST(COALESCE((SELECT max(o.recorded_at_ms) FROM task_limit_overrides o WHERE o.task_id=$1),0),COALESCE((SELECT max(f.recorded_at_ms) FROM task_fresh_starts f WHERE f.task_id=$1),0))",
    crate::current_lineage_sql!()
);
/// From migration 322: a worker's decline keeps its detail, and one the server classified
/// as an admission race (detail prefix [`ADMISSION_RACE_DETAIL`]) does not count toward
/// `max_never_granted_offers` (two-worker recovery flake, task cf4810ab).
const COUNTS_322: &str = counts!(
    "GREATEST(COALESCE((SELECT max(o.recorded_at_ms) FROM task_limit_overrides o WHERE o.task_id=$1),0),COALESCE((SELECT max(f.recorded_at_ms) FROM task_fresh_starts f WHERE f.task_id=$1),0))",
    crate::current_lineage_sql!(),
    "COALESCE(c.reason='worker_declined' AND starts_with(c.detail,'admission_race: '),FALSE)"
);
/// From migration 368: a launch that failed after its grant counts toward the same bound
/// as a never-granted offer, from the same instant (by its offer's time). It is a settled
/// nonstart (`not_started`), or a result that is a launch failure and not a provider limit.
/// Like a never-granted offer it counts once its task claim is released: the bound stops
/// the next offer, never the release that frees the failed launch's node.
const COUNTS_368: &str = counts!(
    "GREATEST(COALESCE((SELECT max(o.recorded_at_ms) FROM task_limit_overrides o WHERE o.task_id=$1),0),COALESCE((SELECT max(f.recorded_at_ms) FROM task_fresh_starts f WHERE f.task_id=$1),0))",
    crate::current_lineage_sql!(),
    "COALESCE(c.reason='worker_declined' AND starts_with(c.detail,'admission_race: '),FALSE)",
    concat!(
        "count(*) FILTER(WHERE NOT a.holds_task AND COALESCE((SELECT (l.graph_task_observation#>>'{native_offer,offered,clock,server_time_ms}')::BIGINT FROM profiled_launches l WHERE l.attempt_id=a.attempt_id),0)>",
        "GREATEST(COALESCE((SELECT max(o.recorded_at_ms) FROM task_limit_overrides o WHERE o.task_id=$1),0),COALESCE((SELECT max(f.recorded_at_ms) FROM task_fresh_starts f WHERE f.task_id=$1),0))",
        " AND (EXISTS(SELECT 1 FROM profiled_authority_hot ah WHERE ah.attempt_id=a.attempt_id AND ah.state#>>'{stop,kind}'='not_started')",
        " OR EXISTS(SELECT 1 FROM profiled_result_heads rh JOIN profiled_result_reports rr ON (rr.attempt_id,rr.report_id)=(rh.attempt_id,rh.report_id) WHERE rh.attempt_id=a.attempt_id AND ",
        crate::launch_failure_sql!("rr"),
        " AND NOT ",
        crate::provider_limited_sql!("rr"),
        ")))::BIGINT"
    )
);
/// The first state format whose never-granted closures carry a decline detail.
pub const DECLINE_DETAIL_FORMAT: u32 = 322;
/// The counts of `task`, with the bound from Settings `max_never_granted_offers`.
pub async fn counts(
    conn: &mut PgConnection,
    task: Uuid,
    max_never_granted: u32,
) -> Result<AttemptCounts, Error> {
    let format: String =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_one(&mut *conn)
            .await?;
    let format = format
        .parse::<u32>()
        .map_err(|_| Error::Invalid("format"))?;
    let sql = match format {
        f if f >= crate::provider_limit::FORMAT => COUNTS_368,
        f if f >= DECLINE_DETAIL_FORMAT => COUNTS_322,
        f if f >= crate::fresh::FORMAT => COUNTS_157,
        f if f >= crate::holds::OVERRIDES_FORMAT => COUNTS_151,
        _ => COUNTS,
    };
    let row = sqlx::query(sql).bind(task).fetch_one(conn).await?;
    let value = |name: &str| {
        u32::try_from(row.get::<i64, _>(name)).map_err(|_| Error::Invalid("attempt history bound"))
    };
    Ok(AttemptCounts {
        started: value("started")?,
        history: value("history")?,
        never_granted: value("never_granted")?,
        admission_races: value("admission_races")?,
        launch_failures: value("launch_failures")?,
        max_never_granted,
    })
}

/// The distinct launch errors of `task`, newest first, at most `limit`: what its
/// never-granted offers and failed launches said (never an admission race, a
/// cancellation or a provider limit). The never-granted hold's comment lists them.
pub async fn launch_errors(
    conn: &mut PgConnection,
    task: Uuid,
    limit: i64,
) -> Result<Vec<String>, Error> {
    let format: String =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_one(&mut *conn)
            .await?;
    if format
        .parse::<u32>()
        .map_err(|_| Error::Invalid("format"))?
        < crate::provider_limit::FORMAT
    {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_scalar(concat!(
        "SELECT left(e,300) FROM (",
        "SELECT c.reason||COALESCE(': '||c.detail,'') AS e,c.closed_at_ms AS at ",
        "FROM profiled_never_granted_closures c JOIN execution_attempts a USING(attempt_id) ",
        "WHERE a.task_id=$1 AND c.reason<>'cancelled' AND NOT COALESCE(starts_with(c.detail,'admission_race: '),FALSE) ",
        "UNION ALL SELECT 'launch_failed: '||(convert_from(r.report_bytes,'UTF8')::jsonb->>'conclusion'),",
        "(convert_from(r.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::BIGINT ",
        "FROM profiled_result_heads h JOIN profiled_result_reports r ON (r.attempt_id,r.report_id)=(h.attempt_id,h.report_id) ",
        "JOIN execution_attempts a ON a.attempt_id=h.attempt_id WHERE a.task_id=$1 AND ",
        crate::launch_failure_sql!("r"),
        " AND NOT ",
        crate::provider_limited_sql!("r"),
        " UNION ALL SELECT CASE WHEN c.attempt_id IS NULL THEN $4::text ELSE $3::text END",
        "||COALESCE(': '||e.detail,''),COALESCE(c.recorded_at_ms,e.reported_at_ms,0) ",
        "FROM profiled_authority_hot ah JOIN execution_attempts a USING(attempt_id) ",
        "LEFT JOIN profiled_launch_closures c USING(attempt_id) ",
        "LEFT JOIN profiled_launch_errors e USING(attempt_id) ",
        "WHERE a.task_id=$1 AND ah.state#>>'{stop,kind}'='not_started'",
        ") x GROUP BY e ORDER BY max(at) DESC LIMIT $2"
    ))
    .bind(task)
    .bind(limit)
    .bind(crate::closed_launch::CLOSED)
    .bind(crate::lapse::REASON)
    .fetch_all(conn)
    .await?)
}

/// The next held pre-grant attempts for the bounded expiry sweep.
pub async fn ungranted_candidates(
    pool: &sqlx::PgPool,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<(Uuid, Uuid)>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL statement_timeout='2s'")
        .execute(&mut *tx)
        .await?;
    let candidates = sqlx::query_as(
        "SELECT a.attempt_id,a.node_id FROM execution_attempts a \
             JOIN profiled_authority_hot h USING(attempt_id) \
             WHERE a.kind='profiled_v1' AND a.holds_task \
             AND h.state->>'status' IN ('offered','preparing') \
             AND (h.state->'grant' IS NULL OR h.state->'grant'='null'::jsonb) \
             AND ($1::UUID IS NULL OR a.attempt_id>$1) \
             ORDER BY a.attempt_id LIMIT $2",
    )
    .bind(after)
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(never_granted: u32, admission_races: u32) -> AttemptCounts {
        AttemptCounts {
            started: 0,
            history: never_granted + admission_races,
            never_granted,
            admission_races,
            launch_failures: 0,
            max_never_granted: 8,
        }
    }

    #[test]
    fn launch_failures_after_a_grant_count_toward_the_same_bound() {
        let mut mixed = counts(5, 0);
        mixed.launch_failures = 2;
        assert!(!mixed.never_granted_bound_exhausted());
        mixed.launch_failures = 3;
        assert!(mixed.never_granted_bound_exhausted());
    }

    #[test]
    fn admission_races_do_not_exhaust_the_never_granted_bound_below_the_backstop() {
        assert!(!counts(0, 8).never_granted_bound_exhausted());
        assert!(!counts(7, 63).never_granted_bound_exhausted());
        assert!(counts(8, 0).never_granted_bound_exhausted());
        assert!(counts(0, 64).never_granted_bound_exhausted());
    }

    #[test]
    fn only_the_detail_format_query_classifies_races() {
        assert!(COUNTS_322.contains(&format!("'{ADMISSION_RACE_DETAIL}'")));
        for sql in [COUNTS, COUNTS_151, COUNTS_157] {
            assert!(!sql.contains("c.detail"), "{sql}");
        }
        assert!(COUNTS_368.contains("not_started") && !COUNTS_322.contains("not_started"));
    }
}
