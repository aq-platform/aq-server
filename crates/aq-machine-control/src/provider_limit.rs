//! Provider account limits (`provider_account_limits`). A worker's typed
//! provider-limit stop makes its attempt's provider account unavailable until
//! the reset the provider named, or for the Setting `provider_limit_recheck_ms`
//! when it named none. Selection then sees that account's credentials as
//! switched off, so work goes to another account or waits; past the instant
//! the account is offered again by itself. A task is never held or charged.
use sqlx::PgConnection;
use uuid::Uuid;

/// The first state format with the table.
pub const FORMAT: u32 = 369;
/// A reset further away than the longest provider window (a week) is the worker's
/// mistake, not a limit: it is cut to this.
const LONGEST_WINDOW_MS: i64 = 7 * 24 * 3_600_000;

/// When the account of a limit reported at `now_ms` is offered again: the
/// provider's `reset_at_ms` (cut to a week, never in the past), else after
/// `recheck_ms`. None: no reset and the Setting is 0 (off).
pub fn until(reset_at_ms: Option<u64>, recheck_ms: u64, now_ms: i64) -> Option<i64> {
    let wait = match reset_at_ms {
        Some(reset) => i64::try_from(reset).unwrap_or(i64::MAX) - now_ms,
        None => i64::try_from(recheck_ms).unwrap_or(i64::MAX),
    };
    (wait > 0).then(|| now_ms.saturating_add(wait.min(LONGEST_WINDOW_MS)))
}

/// A recorded limit, and what the project supervisor is told when it is new.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub provider: String,
    pub account: String,
    pub until_ms: i64,
    pub reset_reported: bool,
    /// The account was available until this report.
    pub newly: bool,
    pub project: Option<Uuid>,
}
impl Recorded {
    pub fn text(&self, attempt: Uuid) -> String {
        let until = chrono::DateTime::from_timestamp_millis(self.until_ms)
            .map_or_else(|| self.until_ms.to_string(), |at| at.to_rfc3339());
        let why = match self.reset_reported {
            true => "the reset the provider named",
            false => "Setting global.selection_defaults provider_limit_recheck_ms",
        };
        format!(
            "Provider account {} of {} reported a rate or quota limit (attempt {attempt}). AQ offers nothing on this account until {until} ({why}), then offers on it again by itself; its work goes to other accounts or waits. The attempt was not charged to its task and counts against no node.",
            self.account, self.provider
        )
    }
}

/// The provider account `attempt` ran on is unavailable until `until_ms`. A later
/// instant already recorded for the account stays. None: the attempt has no
/// sealed selection.
pub async fn record(
    conn: &mut PgConnection,
    attempt: Uuid,
    (until_ms, reset_reported): (i64, bool),
    now_ms: i64,
) -> sqlx::Result<Option<Recorded>> {
    let row = sqlx::query(
        "WITH account AS (
           SELECT s.selection#>>'{choice,provider}' AS p,s.selection#>>'{choice,account_reference}' AS a
             FROM intelligence_attempt_selections s WHERE s.attempt_id=$1),
         was AS (SELECT l.unavailable_until_ms FROM provider_account_limits l
                   JOIN account ON (l.provider,l.account_reference)=(account.p,account.a)),
         up AS (
           INSERT INTO provider_account_limits AS l(provider,account_reference,unavailable_until_ms,
             reset_reported,reported_at_ms,attempt_id)
           SELECT p,a,$2,$3,$4,$1 FROM account WHERE p<>'' AND a<>''
           ON CONFLICT(provider,account_reference) DO UPDATE SET
             reset_reported=CASE WHEN EXCLUDED.unavailable_until_ms>=l.unavailable_until_ms
                                 THEN EXCLUDED.reset_reported ELSE l.reset_reported END,
             unavailable_until_ms=GREATEST(l.unavailable_until_ms,EXCLUDED.unavailable_until_ms),
             reported_at_ms=EXCLUDED.reported_at_ms, attempt_id=EXCLUDED.attempt_id
           RETURNING provider,account_reference,unavailable_until_ms,reset_reported)
         SELECT up.*,COALESCE((SELECT unavailable_until_ms FROM was),0)<=$4 AS newly,
           (SELECT (a.state#>>'{offer,manifest,bindings,project_id}')::uuid
              FROM execution_attempts a WHERE a.attempt_id=$1) AS project_id FROM up",
    )
    .bind(attempt)
    .bind(until_ms)
    .bind(reset_reported)
    .bind(now_ms.max(1))
    .fetch_optional(conn)
    .await?;
    row.map(|row| {
        use sqlx::Row;
        Ok(Recorded {
            provider: row.try_get("provider")?,
            account: row.try_get("account_reference")?,
            until_ms: row.try_get("unavailable_until_ms")?,
            reset_reported: row.try_get("reset_reported")?,
            newly: row.try_get("newly")?,
            project: row.try_get("project_id")?,
        })
    })
    .transpose()
}

/// Selection's mask (after membership and the record switches): a credential of
/// an account that is unavailable at `now_ms` is not in the pool.
pub async fn mask(
    conn: &mut PgConnection,
    credentials: &mut [aq_selection::AuthorizedCredential],
    now_ms: i64,
) -> sqlx::Result<()> {
    let limited: Vec<(String, String)> = sqlx::query_as(
        "SELECT provider,account_reference FROM provider_account_limits WHERE unavailable_until_ms>$1",
    )
    .bind(now_ms)
    .fetch_all(conn)
    .await?;
    for credential in credentials {
        credential.enabled &= !limited.iter().any(|(provider, account)| {
            *provider == credential.provider && *account == credential.account_reference
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_account_waits_for_the_reset_or_for_the_recheck_setting() {
        let now = 1_000_000;
        assert_eq!(until(Some(1_600_000), 900_000, now), Some(1_600_000));
        assert_eq!(until(None, 900_000, now), Some(1_900_000));
        // Off, or a reset that already passed: the account stays available.
        assert_eq!(until(None, 0, now), None);
        assert_eq!(until(Some(999_999), 900_000, now), None);
        assert_eq!(
            until(Some(u64::MAX), 900_000, now),
            Some(now + LONGEST_WINDOW_MS)
        );
    }
}
