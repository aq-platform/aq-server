//! Settings backend for presentation admission limits.
use super::Limits;
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest, journal,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::PgPool;
pub static PATTERNS: &[Pattern] = &[Pattern {
    key: "global.results.presentation",
    shape: Shape::Unit,
    fields: true,
    class: Class::Global,
    value_type: "object",
    summary: "Milestone headline, summary, demo URL and media admission limits",
    grammar: "Positive requirement_bytes (up to the capture policy storage ceiling), headline_chars, summary_chars, demo_url_chars, media_count, image_bytes and video_bytes. Media limits may be lowered below the storage codec ceilings.",
    replaces: None,
}];
pub struct Store(pub PgPool);
#[async_trait]
impl Backend for Store {
    fn patterns(&self) -> &'static [Pattern] {
        PATTERNS
    }
    async fn list(&self, _: &Pattern) -> Result<Vec<Unit>, Error> {
        let revision: i64 =
            sqlx::query_scalar("SELECT revision FROM result_presentation_settings WHERE singleton")
                .fetch_one(&self.0)
                .await?;
        Ok(vec![Unit {
            id: String::new(),
            revision: revision.to_string(),
        }])
    }
    async fn read(&self, _: Member<'_>) -> Result<Option<Read>, Error> {
        let (value, revision): (Value, i64) = sqlx::query_as(
            "SELECT value,revision FROM result_presentation_settings WHERE singleton",
        )
        .fetch_one(&self.0)
        .await?;
        Ok(Some(Read {
            value,
            revision: revision.to_string(),
            default: Some(json!(Limits::default())),
            parsed: None,
            problem: None,
        }))
    }
    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let digest = journal::request_digest(&request);
        let mut tx = self.0.begin().await?;
        let (before, revision): (Value, i64) = sqlx::query_as(
            "SELECT value,revision FROM result_presentation_settings WHERE singleton FOR UPDATE",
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
        let limits: Limits = serde_json::from_value(after.clone())
            .map_err(|e| Error::invalid(request.member.key, e.to_string()))?;
        if !limits.valid() {
            return Err(Error::invalid(
                request.member.key,
                "Positive limits within the PNG/MP4 storage ceilings are required.",
            ));
        }
        let changed = aq_settings::changed_fields(request.member.key, &before, &after);
        aq_settings::authorize_changes(request.actor.caller, Class::Global, None, &changed)?;
        sqlx::query(
            "UPDATE result_presentation_settings SET value=$1,revision=revision+1 WHERE singleton",
        )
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
