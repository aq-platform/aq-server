//! Settings for the Results feed: the progress window and the Graph task
//! projection's refresh cadence and page size.
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest, journal,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

pub static PATTERNS: &[Pattern] = &[Pattern {
    key: "global.results.feed",
    shape: Shape::Unit,
    fields: true,
    class: Class::Global,
    value_type: "object",
    summary: "Results feed progress window and Graph task projection refresh",
    grammar: "Positive progress_window_ms (how long a finished spec stays in progress), review_scan_limit (reports inspected per needs_review page), sync_interval_ms (at least 1000) and sync_page_size (1 to 200 tasks per Graph page).",
    replaces: None,
}];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedSettings {
    pub progress_window_ms: i64,
    pub sync_interval_ms: u64,
    pub sync_page_size: u16,
    pub review_scan_limit: usize,
}
impl Default for FeedSettings {
    fn default() -> Self {
        Self {
            progress_window_ms: 7 * 24 * 60 * 60 * 1000,
            sync_interval_ms: 60_000,
            sync_page_size: 50,
            review_scan_limit: 1000,
        }
    }
}
impl FeedSettings {
    pub fn valid(&self) -> bool {
        self.progress_window_ms > 0
            && self.review_scan_limit > 0
            && self.sync_interval_ms >= 1000
            && (1..=200).contains(&self.sync_page_size)
    }
    /// The stored value; the default when the store has none or it is invalid.
    pub async fn load(pool: &PgPool) -> Self {
        let value: Option<Value> =
            sqlx::query_scalar("SELECT value FROM result_feed_settings WHERE singleton")
                .fetch_optional(pool)
                .await
                .ok()
                .flatten();
        value
            .and_then(|v| serde_json::from_value::<Self>(v).ok())
            .filter(Self::valid)
            .unwrap_or_default()
    }
}

pub struct Store(pub PgPool);
#[async_trait]
impl Backend for Store {
    fn patterns(&self) -> &'static [Pattern] {
        PATTERNS
    }
    async fn list(&self, pattern: &Pattern, _: Option<Uuid>) -> Result<Vec<Unit>, Error> {
        let revision: i64 =
            sqlx::query_scalar("SELECT revision FROM result_feed_settings WHERE singleton")
                .fetch_one(&self.0)
                .await?;
        Ok(vec![Unit::new(pattern.key.into(), revision)])
    }
    async fn read(&self, _: Member<'_>) -> Result<Option<Read>, Error> {
        let (value, revision): (Value, i64) =
            sqlx::query_as("SELECT value,revision FROM result_feed_settings WHERE singleton")
                .fetch_one(&self.0)
                .await?;
        Ok(Some(Read {
            value,
            revision: revision.to_string(),
            default: Some(json!(FeedSettings::default())),
            ..Read::default()
        }))
    }
    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let digest = journal::request_digest(&request);
        let mut tx = self.0.begin().await?;
        let (before, revision): (Value, i64) = sqlx::query_as(
            "SELECT value,revision FROM result_feed_settings WHERE singleton FOR UPDATE",
        )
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
        let settings: FeedSettings = serde_json::from_value(after.clone())
            .map_err(|e| Error::invalid(request.member.key, e.to_string()))?;
        if !settings.valid() {
            return Err(Error::invalid(
                request.member.key,
                "A positive progress window and review scan limit, an interval of at least 1000 ms and a page size of 1 to 200 are required.",
            ));
        }
        let changed = aq_settings::changed_fields(request.member.key, &before, &after);
        aq_settings::authorize_changes(request.actor.caller, Class::Global, None, &changed)?;
        sqlx::query("UPDATE result_feed_settings SET value=$1,revision=revision+1 WHERE singleton")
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
