//! Launch health of a node and harness (`node_harness_launch_health`). A launch
//! failure on the pair (a worker's launch-failure report, a stop before the
//! agent's first turn, a verified nonstart) adds one to its streak. An admission
//! race, a transport error, low sandbox disk and a provider limit are not launch
//! failures of the pair and add nothing. An attempt's first agent turn, observed on
//! the pair after its latest failure, ends the streak ([`TURN_OBSERVED`]), and so
//! does a result with an agent turn, a new worker boot or build, or a pass of a
//! project's node check there (`aq_environments::qualify`). At the streak
//! limit Setting the pair gets one offer at a time, spaced by the launch retry
//! backoff Setting from its latest failure. A task is never held for this: the
//! scheduler skips it on that pair only, and other pairs keep getting it.
use sqlx::{PgConnection, Row};
use uuid::Uuid;

/// The scheduling decision of a task skipped on a pair that is backing off.
pub const FAILING: &str = "node_harness_launch_failing";
/// A progress event of the stall ladder (`aq_stall_ladder::evidence::PROGRESS_SQL`) in
/// the observation ledger row aliased `$e`: an agent's turn.
macro_rules! turn {
    ($e:literal) => {
        concat!(
            "(",
            $e,
            ".record->'body'->'kind'->>'kind' IN ('turn_boundary','tool_started','tool_result','question') OR (",
            $e,
            ".record->'body'->'kind'->>'kind'='text_reference' AND ",
            $e,
            ".record->'body'->'kind'->>'role'='assistant'))"
        )
    };
}
/// The pair `h` has a running attempt whose agent the server saw take its first turn
/// after the pair's latest failure. An attempt that was already taking turns before that
/// failure says nothing about whether the pair can launch now, so its later turns do not
/// count: on a node with several slots one healthy older attempt would otherwise end
/// every streak before it reached the limit.
const TURN_OBSERVED: &str = concat!(
    "EXISTS(SELECT 1 FROM execution_attempts ta",
    " JOIN profiled_launches tl ON tl.attempt_id=ta.attempt_id",
    " JOIN observation_events e ON e.attempt_id=ta.attempt_id",
    " WHERE ta.node_id=h.node_id AND ta.holds_task AND tl.launch_manifest#>>'{harness,harness}'=h.harness",
    " AND e.recorded_at_ms>h.last_failed_at_ms AND ",
    turn!("e"),
    " AND NOT EXISTS(SELECT 1 FROM observation_events p WHERE p.attempt_id=ta.attempt_id",
    " AND p.recorded_at_ms<=h.last_failed_at_ms AND ",
    turn!("p"),
    "))"
);
/// Bytes of the last error kept (the column allows a little more).
const MAX_ERROR_BYTES: usize = 1024;

/// The current Settings this module reads: `launch_failure_streak_limit` (0 is
/// off) and `launch_retry_backoff`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub streak_limit: u32,
    pub initial_delay_ms: u64,
    pub max_delay_ms: u64,
}
impl Limits {
    /// The wait after the latest failure of a pair with `streak` failures in a row,
    /// or None below the limit (or with the limit off).
    pub fn delay(&self, streak: u32) -> Option<u64> {
        if self.streak_limit == 0 || streak < self.streak_limit {
            return None;
        }
        let doublings = (streak - self.streak_limit).min(63);
        Some(
            self.initial_delay_ms
                .saturating_mul(1u64 << doublings)
                .min(self.max_delay_ms),
        )
    }
}

/// What the project supervisor is told, once per streak, when it reaches the limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub project: Option<Uuid>,
    pub node: Uuid,
    pub node_name: String,
    pub harness: String,
    pub streak: u32,
    pub error: String,
}
impl Notice {
    pub fn text(&self) -> String {
        format!(
            "Launches of {} on node {} ({}) failed {} times in a row. AQ now offers this node and harness one launch at a time, spaced by the launch retry backoff, until AQ sees an agent's turn on it or the node's worker boot or build changes. Other nodes keep getting the work. Last error: {}",
            self.harness, self.node_name, self.node, self.streak, self.error
        )
    }
}

fn bounded(error: &str) -> String {
    let error = error.trim();
    let error = if error.is_empty() { "unknown" } else { error };
    let mut end = error.len().min(MAX_ERROR_BYTES);
    while !error.is_char_boundary(end) {
        end -= 1;
    }
    error[..end].to_owned()
}

/// The launch of `attempt` failed with `error` at `now_ms`: one more failure on its
/// node and harness (counted once per attempt). Returns the notice when this failure
/// reached the streak limit and the supervisor was not yet told about this streak.
pub async fn failed(
    conn: &mut PgConnection,
    attempt: Uuid,
    error: &str,
    now_ms: i64,
    limits: Limits,
) -> sqlx::Result<Option<Notice>> {
    // A turn seen since the pair's latest failure ended that streak: this one starts anew.
    sqlx::query(&format!(
        "DELETE FROM node_harness_launch_health h USING execution_attempts a, profiled_launches l
          WHERE a.attempt_id=$1 AND l.attempt_id=a.attempt_id AND h.node_id=a.node_id
            AND h.harness=l.launch_manifest#>>'{{harness,harness}}'
            AND h.last_attempt_id<>a.attempt_id AND {TURN_OBSERVED}"
    ))
    .bind(attempt)
    .execute(&mut *conn)
    .await?;
    let row = sqlx::query(
        "WITH pair AS (
           SELECT a.node_id, l.launch_manifest#>>'{harness,harness}' AS harness,
                  (l.launch_binding#>>'{session,boot_id}')::uuid AS boot_id, n.worker_version
             FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
             JOIN nodes n ON n.id=a.node_id WHERE a.attempt_id=$1)
         INSERT INTO node_harness_launch_health AS h(node_id,harness,boot_id,worker_build,streak,
           last_attempt_id,last_error,last_failed_at_ms)
         SELECT node_id,harness,boot_id,worker_version,1,$1,$2,$3 FROM pair
          WHERE harness IS NOT NULL AND boot_id IS NOT NULL
         ON CONFLICT(node_id,harness) DO UPDATE SET
           streak=CASE WHEN h.last_attempt_id=EXCLUDED.last_attempt_id THEN h.streak
                       WHEN (h.boot_id,h.worker_build)=(EXCLUDED.boot_id,EXCLUDED.worker_build)
                       THEN h.streak+1 ELSE 1 END,
           notified=h.notified AND (h.boot_id,h.worker_build)=(EXCLUDED.boot_id,EXCLUDED.worker_build),
           boot_id=EXCLUDED.boot_id, worker_build=EXCLUDED.worker_build,
           last_attempt_id=EXCLUDED.last_attempt_id, last_error=EXCLUDED.last_error,
           last_failed_at_ms=GREATEST(h.last_failed_at_ms,EXCLUDED.last_failed_at_ms)
         RETURNING node_id, harness, streak",
    )
    .bind(attempt)
    .bind(bounded(error))
    .bind(now_ms.max(1))
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let (node, harness): (Uuid, String) = (row.try_get("node_id")?, row.try_get("harness")?);
    let streak = u32::try_from(row.try_get::<i32, _>("streak")?).unwrap_or(0);
    if limits.delay(streak).is_none() {
        return Ok(None);
    }
    // Once per streak: the flag is set by the failure that reached the limit.
    let told = sqlx::query(
        "UPDATE node_harness_launch_health h SET notified=TRUE FROM nodes n, execution_attempts a
          WHERE h.node_id=$1 AND h.harness=$2 AND NOT h.notified AND n.id=h.node_id AND a.attempt_id=$3
          RETURNING n.name, h.last_error,
            (a.state#>>'{offer,manifest,bindings,project_id}')::uuid AS project_id",
    )
    .bind(node)
    .bind(&harness)
    .bind(attempt)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(told) = told else {
        return Ok(None);
    };
    Ok(Some(Notice {
        project: told.try_get("project_id")?,
        node,
        node_name: told.try_get("name")?,
        harness,
        streak,
        error: told.try_get("last_error")?,
    }))
}

/// The notice of this streak was not delivered: the next failure tells the supervisor.
pub async fn untold(conn: &mut PgConnection, node: Uuid, harness: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE node_harness_launch_health SET notified=FALSE WHERE node_id=$1 AND harness=$2",
    )
    .bind(node)
    .bind(harness)
    .execute(conn)
    .await?;
    Ok(())
}

/// The launch of `attempt` reached the agent's first turn: its pair is healthy again.
pub async fn succeeded(conn: &mut PgConnection, attempt: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM node_harness_launch_health h USING execution_attempts a, profiled_launches l
          WHERE a.attempt_id=$1 AND l.attempt_id=a.attempt_id AND h.node_id=a.node_id
            AND h.harness=l.launch_manifest#>>'{harness,harness}'",
    )
    .bind(attempt)
    .execute(conn)
    .await?;
    Ok(())
}

/// Why `node` (polling under `boot`) gets no offer of `task` on `harness` now: the
/// pair's last error while it is past the streak limit and either inside its backoff or
/// running another task's attempt (one at a time). None when it may be offered.
pub async fn backing_off(
    conn: &mut PgConnection,
    (node, harness, boot): (Uuid, &str, Uuid),
    task: Uuid,
    now_ms: i64,
    limits: Limits,
) -> sqlx::Result<Option<String>> {
    if limits.streak_limit == 0 {
        return Ok(None);
    }
    let row = sqlx::query(
        "SELECT h.streak, h.last_failed_at_ms, h.last_error,
                EXISTS(SELECT 1 FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
                        WHERE a.node_id=h.node_id AND a.holds_task AND a.task_id<>$4
                          AND l.launch_manifest#>>'{harness,harness}'=h.harness) AS in_flight
           FROM node_harness_launch_health h JOIN nodes n ON n.id=h.node_id
          WHERE h.node_id=$1 AND h.harness=$2 AND h.boot_id=$3 AND h.worker_build=n.worker_version",
    )
    .bind(node)
    .bind(harness)
    .bind(boot)
    .bind(task)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let streak = u32::try_from(row.try_get::<i32, _>("streak")?).unwrap_or(0);
    let Some(delay) = limits.delay(streak) else {
        return Ok(None);
    };
    // The first agent turn the server sees on the pair ends its streak; it need not
    // wait for that attempt's result.
    let cleared = sqlx::query(&format!(
        "DELETE FROM node_harness_launch_health h WHERE h.node_id=$1 AND h.harness=$2 AND {TURN_OBSERVED}"
    ))
    .bind(node)
    .bind(harness)
    .execute(conn)
    .await?;
    if cleared.rows_affected() > 0 {
        return Ok(None);
    }
    let last: i64 = row.try_get("last_failed_at_ms")?;
    let waiting = now_ms < last.saturating_add(i64::try_from(delay).unwrap_or(i64::MAX));
    let in_flight: bool = row.try_get("in_flight")?;
    Ok((waiting || in_flight).then(|| row.get("last_error")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delay_starts_at_the_limit_doubles_and_is_capped() {
        let limits = Limits {
            streak_limit: 3,
            initial_delay_ms: 30_000,
            max_delay_ms: 100_000,
        };
        assert_eq!(limits.delay(2), None);
        assert_eq!(limits.delay(3), Some(30_000));
        assert_eq!(limits.delay(4), Some(60_000));
        assert_eq!(limits.delay(5), Some(100_000));
        assert_eq!(limits.delay(u32::MAX), Some(100_000));
        let off = Limits {
            streak_limit: 0,
            ..limits
        };
        assert_eq!(off.delay(100), None);
    }

    #[test]
    fn the_error_is_bounded_on_a_character_boundary() {
        assert_eq!(bounded("  "), "unknown");
        let long = "é".repeat(600);
        let kept = bounded(&long);
        assert!(kept.len() <= MAX_ERROR_BYTES && long.starts_with(&kept));
    }
}
