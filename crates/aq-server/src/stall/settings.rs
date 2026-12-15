//! Settings backend for stall sweep limits.
use crate::AppState;
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest, journal,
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
    summary: "Harness silence limit used by each stall sweep",
    grammar: "harness_silence_secs: integer seconds from 1 through 604800 (one week).",
    replaces: None,
}];
pub struct Store(pub PgPool);

impl Store {
    /// Seed once from the legacy TOML; later starts never overwrite an operator edit.
    pub async fn seed(&self, seconds: u64) -> Result<(), Error> {
        validate(&json!({"harness_silence_secs": seconds}))?;
        sqlx::query("INSERT INTO stall_settings(singleton,value) VALUES(true,$1) ON CONFLICT(singleton) DO NOTHING")
            .bind(json!({"harness_silence_secs": seconds}))
            .execute(&self.0).await?;
        Ok(())
    }
}

fn validate(value: &Value) -> Result<(), Error> {
    if value.as_object().is_some_and(|v| v.len() == 1)
        && value["harness_silence_secs"]
            .as_u64()
            .is_some_and(|v| (1..=604800).contains(&v))
    {
        Ok(())
    } else {
        Err(Error::invalid(
            "global.stall_limits.harness_silence_secs",
            "Supply integer seconds from 1 through 604800.",
        ))
    }
}

/// Read the current setting at the sweep boundary, without caching it at startup.
pub(crate) async fn policy(state: &AppState) -> Result<super::policy::ExecutionPolicy, Error> {
    let store = Store(state.store.pool.clone());
    store
        .seed(state.config.workers.harness_silence_secs)
        .await?;
    let value: Value = sqlx::query_scalar("SELECT value FROM stall_settings WHERE singleton")
        .fetch_one(&store.0)
        .await?;
    validate(&value)?;
    Ok(super::policy::ExecutionPolicy {
        silence_bound_ms: value["harness_silence_secs"]
            .as_u64()
            .ok_or(Error::Internal)?
            * 1000,
        ..super::policy::ExecutionPolicy::v1()
    })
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
            default: Some(
                json!({"harness_silence_secs": aq_stall_ladder::policy::DEFAULT_SILENCE_BOUND_SECS}),
            ),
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
    fn silence_seconds_require_one_bounded_integer_field() {
        for seconds in [1, 3600, 21600, 604800] {
            assert!(validate(&json!({"harness_silence_secs": seconds})).is_ok());
        }
        for seconds in [
            json!(0),
            json!(604801),
            json!(-1),
            json!(1.5),
            json!("120"),
            Value::Null,
        ] {
            assert!(validate(&json!({"harness_silence_secs": seconds})).is_err());
        }
        for value in [
            json!({}),
            json!({"harness_silence_secs": 120, "unknown": 1}),
            json!([]),
        ] {
            assert!(validate(&value).is_err());
        }
        assert_eq!(aq_stall_ladder::policy::DEFAULT_SILENCE_BOUND_SECS, 3600);
    }
}
