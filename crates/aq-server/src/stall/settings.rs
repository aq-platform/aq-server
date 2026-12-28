//! Settings backend for stall sweep limits.
use crate::AppState;
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest, journal,
};
use aq_stall_ladder::policy::{
    DEFAULT_REPLACEMENT_CEILING, DEFAULT_SILENCE_BOUND_SECS, ExecutionPolicy, MAX_NUDGES,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;
pub static PATTERNS: &[Pattern] = &[Pattern {
    key: "global.stall_limits",
    shape: Shape::Unit,
    fields: true,
    class: Class::Global,
    value_type: "object",
    summary: "The stall ladder's limits, read by each stall sweep",
    grammar: "Every field is a non-negative integer; durations are seconds up to 604800 (one week). \
harness_silence_secs: from 1; an attempt with no output or events for this long is stopped and its task offered again from its last pushed commit. \
replacement_ceiling: stall replacements per task lineage; 0 means no ceiling. At the ceiling a silence stop holds the task instead. \
evidence_window_secs: no progress for this long opens a suspected stall; 0 means lack of progress never opens one. \
grace_secs: from 1; how long a suspected stall waits before its first nudge, and how old the newest observation may be before the attempt cannot be judged. \
nudge_limit: nudges per attempt, up to 8; 0 means none. \
nudge_backoff_secs: the wait between nudges, doubled after each; 0 means no wait. \
max_deferrals: nudges that may be deferred before the owner is notified; 0 means no limit. \
notify_grace_secs: how long after the notification the attempt is stopped; 0 means it is never stopped for lack of progress. \
stop_confirm_secs: a stop not proven within this long holds the task; 0 means it waits for the proof. \
long_check_secs: an open tool call younger than this explains lack of progress; 0 means one of any age does. \
report_overdue_secs: how long a stopped attempt's worker has to report before the server settles the attempt itself; 0 means it is never overdue. \
deadline_notice_secs: up to 3600; how long before its execution deadline a live session is mailed a notice to push its work and report its result; 0 means no notice.",
    replaces: None,
}];
pub struct Store(pub PgPool);

const WEEK: u64 = 604800;
/// Every field of the unit: its name, default, and least and greatest value.
/// The defaults are [`ExecutionPolicy::v1`]. `report_overdue_secs` and
/// `deadline_notice_secs` are no part of that policy: the stopped-attempt sweep
/// reads the first ([`report_overdue_ms`]), the deadline notice sweep the
/// second ([`deadline_notice_ms`]).
const FIELDS: [(&str, u64, u64, u64); 12] = [
    ("harness_silence_secs", DEFAULT_SILENCE_BOUND_SECS, 1, WEEK),
    (
        "replacement_ceiling",
        DEFAULT_REPLACEMENT_CEILING as u64,
        0,
        u32::MAX as u64,
    ),
    ("evidence_window_secs", 900, 0, WEEK),
    ("grace_secs", 300, 1, WEEK),
    ("nudge_limit", 2, 0, MAX_NUDGES as u64),
    ("nudge_backoff_secs", 300, 0, WEEK),
    ("max_deferrals", 3, 0, u32::MAX as u64),
    ("notify_grace_secs", 600, 0, WEEK),
    ("stop_confirm_secs", 300, 0, WEEK),
    ("long_check_secs", 3600, 0, WEEK),
    ("report_overdue_secs", DEFAULT_REPORT_OVERDUE_SECS, 0, WEEK),
    (
        "deadline_notice_secs",
        DEFAULT_DEADLINE_NOTICE_SECS,
        0,
        MAX_DEADLINE_NOTICE_SECS,
    ),
];

/// The default of `deadline_notice_secs`: 15 minutes before the deadline.
pub const DEFAULT_DEADLINE_NOTICE_SECS: u64 = 900;
/// The longest lead time of a deadline notice: one hour.
pub const MAX_DEADLINE_NOTICE_SECS: u64 = 3600;
/// Fields the stall ladder's policy does not carry.
#[cfg(test)]
const NOT_POLICY: [&str; 2] = ["report_overdue_secs", "deadline_notice_secs"];

/// The default of `report_overdue_secs`.
pub const DEFAULT_REPORT_OVERDUE_SECS: u64 = 1800;

/// `report_overdue_secs` in milliseconds; `None` when it is off.
pub(crate) async fn report_overdue_ms(
    conn: &mut sqlx::PgConnection,
) -> Result<Option<u64>, sqlx::Error> {
    let seconds: Option<Option<i64>> = sqlx::query_scalar(
        "SELECT (value->>'report_overdue_secs')::bigint FROM stall_settings WHERE singleton",
    )
    .fetch_optional(conn)
    .await?;
    let seconds = (seconds.flatten())
        .and_then(|s| u64::try_from(s).ok())
        .unwrap_or(DEFAULT_REPORT_OVERDUE_SECS);
    Ok((seconds > 0).then(|| seconds * 1000))
}

/// `deadline_notice_secs` in milliseconds; `None` when it is off. A value
/// outside its bounds (or none) reads as the default.
pub(crate) async fn deadline_notice_ms(
    conn: &mut sqlx::PgConnection,
) -> Result<Option<u64>, sqlx::Error> {
    let seconds: Option<Option<i64>> = sqlx::query_scalar(
        "SELECT (value->>'deadline_notice_secs')::bigint FROM stall_settings WHERE singleton",
    )
    .fetch_optional(conn)
    .await?;
    let seconds = (seconds.flatten())
        .and_then(|s| u64::try_from(s).ok())
        .filter(|s| *s <= MAX_DEADLINE_NOTICE_SECS)
        .unwrap_or(DEFAULT_DEADLINE_NOTICE_SECS);
    Ok((seconds > 0).then(|| seconds * 1000))
}

impl Store {
    /// Seed once from the legacy TOML; later starts never overwrite an operator edit.
    pub async fn seed(&self, seconds: u64) -> Result<(), Error> {
        let value = defaults(seconds);
        validate(&value)?;
        sqlx::query("INSERT INTO stall_settings(singleton,value) VALUES(true,$1) ON CONFLICT(singleton) DO NOTHING")
            .bind(value)
            .execute(&self.0).await?;
        Ok(())
    }
}

fn defaults(seconds: u64) -> Value {
    let mut value: Value = (FIELDS.iter())
        .map(|(field, default, ..)| ((*field).to_owned(), json!(default)))
        .collect::<serde_json::Map<_, _>>()
        .into();
    value["harness_silence_secs"] = json!(seconds);
    value
}

fn validate(value: &Value) -> Result<(), Error> {
    for (field, _, least, most) in FIELDS {
        if !value[field]
            .as_u64()
            .is_some_and(|v| (least..=most).contains(&v))
        {
            return Err(Error::invalid(
                &format!("global.stall_limits.{field}"),
                format!("Supply an integer from {least} through {most}."),
            ));
        }
    }
    if value.as_object().is_none_or(|v| v.len() != FIELDS.len()) {
        return Err(Error::invalid(
            "global.stall_limits",
            "Supply every field of the unit and no other.",
        ));
    }
    Ok(())
}

/// The sweep's policy from a valid unit value.
fn policy_of(value: &Value) -> Option<ExecutionPolicy> {
    let secs = |field: &str| Some(value[field].as_u64()? * 1000);
    let count = |field: &str| u32::try_from(value[field].as_u64()?).ok();
    Some(ExecutionPolicy {
        evidence_window_ms: secs("evidence_window_secs")?,
        grace_ms: secs("grace_secs")?,
        nudge_limit: count("nudge_limit")?,
        nudge_backoff_ms: secs("nudge_backoff_secs")?,
        max_deferrals: count("max_deferrals")?,
        notify_grace_ms: secs("notify_grace_secs")?,
        stop_confirm_ms: secs("stop_confirm_secs")?,
        replacement_ceiling: count("replacement_ceiling")?,
        long_check_ms: secs("long_check_secs")?,
        silence_bound_ms: secs("harness_silence_secs")?,
        ..ExecutionPolicy::v1()
    })
}

/// Read the current setting at the sweep boundary, without caching it at startup.
pub(crate) async fn policy(state: &AppState) -> Result<ExecutionPolicy, Error> {
    let store = Store(state.store.pool.clone());
    store
        .seed(state.config.workers.harness_silence_secs)
        .await?;
    let value: Value = sqlx::query_scalar("SELECT value FROM stall_settings WHERE singleton")
        .fetch_one(&store.0)
        .await?;
    validate(&value)?;
    policy_of(&value).ok_or(Error::Internal)
}
/// The windows a read judges an attempt's observations by: the sweep's, so the
/// two agree. The defaults stand in when the Setting cannot be read.
pub(crate) async fn windows(state: &AppState) -> ExecutionPolicy {
    policy(state)
        .await
        .unwrap_or_else(|_| ExecutionPolicy::v1())
}
#[async_trait]
impl Backend for Store {
    fn patterns(&self) -> &'static [Pattern] {
        PATTERNS
    }
    async fn list(&self, pattern: &Pattern, _: Option<Uuid>) -> Result<Vec<Unit>, Error> {
        let revision: i64 =
            sqlx::query_scalar("SELECT revision FROM stall_settings WHERE singleton")
                .fetch_one(&self.0)
                .await?;
        Ok(vec![Unit::new(pattern.key.into(), revision)])
    }
    async fn read(&self, _: Member<'_>) -> Result<Option<Read>, Error> {
        let (value, revision): (Value, i64) =
            sqlx::query_as("SELECT value,revision FROM stall_settings WHERE singleton")
                .fetch_one(&self.0)
                .await?;
        Ok(Some(Read {
            value,
            revision: revision.to_string(),
            default: Some(defaults(DEFAULT_SILENCE_BOUND_SECS)),
            ..Read::default()
        }))
    }
    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let digest = journal::request_digest(&request);
        let mut tx = self.0.begin().await?;
        journal::lock_operation(&mut tx, request.set.operation_id).await?;
        let (before, revision): (Value, i64) =
            sqlx::query_as("SELECT value,revision FROM stall_settings WHERE singleton FOR UPDATE")
                .fetch_one(&mut *tx)
                .await?;
        if let Some(receipt) = journal::replay(&mut tx, request.set.operation_id, &digest).await? {
            return Ok(receipt);
        }
        if request.set.expected_revision != revision.to_string() {
            return Err(Error::Stale {
                key: request.set.key.clone(),
                unit: request.member.key.into(),
                current_revision: revision.to_string(),
            });
        }
        let after = aq_settings::merged(&request, &before, false)?;
        validate(&after)?;
        let changed = aq_settings::changed_fields(request.member.key, &before, &after);
        aq_settings::authorize_changes(request.actor.caller, Class::Global, None, &changed)?;
        sqlx::query("UPDATE stall_settings SET value=$1,revision=revision+1 WHERE singleton")
            .bind(after)
            .execute(&mut *tx)
            .await?;
        let receipt = Receipt {
            key: request.set.key.clone(),
            unit: request.member.key.into(),
            previous_revision: revision.to_string(),
            revision: (revision + 1).to_string(),
            replayed: false,
            digest: None,
        };
        let kept = journal::kept(&mut tx).await?;
        journal::record(&mut tx, &request, &digest, &receipt, &changed, kept).await?;
        tx.commit().await?;
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_require_every_field_as_a_bounded_integer() {
        let with = |field: &str, value: Value| {
            let mut v = defaults(3600);
            v[field] = value;
            v
        };
        for (field, _, least, most) in FIELDS {
            for bound in [least, most] {
                assert!(validate(&with(field, json!(bound))).is_ok(), "{field}");
            }
            let below = least.checked_sub(1).map_or(json!(-1), |v| json!(v));
            for invalid in [
                below,
                json!(most + 1),
                json!(1.5),
                json!("120"),
                Value::Null,
            ] {
                assert!(validate(&with(field, invalid)).is_err(), "{field}");
            }
        }
        // Only these two have no off value.
        let no_off = FIELDS.iter().filter(|f| f.2 > 0).map(|f| f.0);
        assert_eq!(
            no_off.collect::<Vec<_>>(),
            ["harness_silence_secs", "grace_secs"]
        );
        for value in [
            json!({}),
            json!({"harness_silence_secs": 120, "replacement_ceiling": 1}),
            with("unknown", json!(1)),
            json!([]),
        ] {
            assert!(validate(&value).is_err());
        }
    }

    #[test]
    fn the_defaults_are_the_v1_policy_and_every_field_reaches_the_sweep() {
        assert_eq!(DEFAULT_SILENCE_BOUND_SECS, 3600);
        assert_eq!(DEFAULT_REPLACEMENT_CEILING, 1);
        let value = defaults(DEFAULT_SILENCE_BOUND_SECS);
        assert_eq!(policy_of(&value), Some(ExecutionPolicy::v1()));
        // Each field moves the policy, and zero is passed on as off.
        let policy_fields = FIELDS.iter().filter(|f| !NOT_POLICY.contains(&f.0));
        for (field, _, least, _) in policy_fields {
            let mut changed = value.clone();
            changed[*field] = json!(least);
            let policy = policy_of(&changed).unwrap();
            assert_ne!(policy, ExecutionPolicy::v1(), "{field}");
            assert_eq!(policy.validate(), Ok(()), "{field}");
        }
    }
}
