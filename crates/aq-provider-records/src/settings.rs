//! Owner Settings for provider limits and accounting rate cards.
use crate::{Limits, store};
use aq_accounting::pricing::{RateCardBook, RateCardRevision};
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest, journal,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub const LIMITS: &str = "global.provider_limits";
pub const RATES: &str = "global.rate_cards";
const PATTERNS: &[Pattern] = &[
    Pattern {
        key: LIMITS,
        shape: Shape::Unit,
        fields: true,
        class: Class::OwnerWrite,
        value_type: "object",
        summary: "Provider record limits",
        grammar: "max_records, max_machines and login_max_bytes",
        replaces: None,
    },
    Pattern {
        key: RATES,
        shape: Shape::Unit,
        fields: true,
        class: Class::OwnerWrite,
        value_type: "object",
        summary: "Accounting rate card revisions",
        grammar: "cards: validated rate card revisions",
        replaces: None,
    },
];

pub async fn rates(conn: &mut PgConnection) -> sqlx::Result<(i64, Vec<RateCardRevision>)> {
    let row: Option<(i64, Value)> =
        sqlx::query_as("SELECT revision,cards FROM provider_rate_cards WHERE singleton")
            .fetch_optional(conn)
            .await?;
    let (revision, cards) = row.unwrap_or((0, json!([])));
    Ok((
        revision,
        serde_json::from_value(cards).map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
    ))
}

pub async fn import_rates(conn: &mut PgConnection, cards: &[RateCardRevision]) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO provider_rate_cards(singleton,revision,cards) VALUES(TRUE,1,$1) ON CONFLICT(singleton) DO NOTHING")
        .bind(json!(cards)).execute(conn).await?;
    Ok(())
}

pub struct Settings<'a>(pub &'a PgPool);

async fn value(conn: &mut PgConnection, key: &str) -> Result<(i64, Value), Error> {
    if key == LIMITS {
        let (revision, limits) = store::limits(conn).await?;
        Ok((revision, json!(limits)))
    } else {
        let (revision, cards) = rates(conn).await?;
        Ok((revision, json!({"cards": cards})))
    }
}

fn validate(key: &str, value: &Value) -> Result<(), Error> {
    if key == LIMITS {
        let limits: Limits = serde_json::from_value(value.clone())
            .map_err(|e| Error::invalid(key, e.to_string()))?;
        limits
            .validate()
            .map_err(|e| Error::invalid(key, e.to_string()))
    } else {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Cards {
            cards: Vec<RateCardRevision>,
        }
        let cards: Cards = serde_json::from_value(value.clone())
            .map_err(|e| Error::invalid(key, e.to_string()))?;
        RateCardBook::new(cards.cards)
            .map_err(|_| Error::invalid(key, "Invalid rate card revisions"))?;
        Ok(())
    }
}

#[async_trait]
impl Backend for Settings<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        PATTERNS
    }
    async fn list(&self, pattern: &Pattern, _: Option<Uuid>) -> Result<Vec<Unit>, Error> {
        let (revision, _) = value(&mut *self.0.acquire().await?, pattern.key).await?;
        Ok(vec![Unit::new(pattern.key.into(), revision as u64)])
    }
    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, Error> {
        let (revision, value) = value(&mut *self.0.acquire().await?, member.pattern.key).await?;
        Ok(Some(Read {
            revision: revision.to_string(),
            value,
            ..Read::default()
        }))
    }
    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let unit = request.member.pattern.key;
        let mut tx = self.0.begin().await?;
        let kept = journal::kept(&mut tx).await?;
        let digest = journal::request_digest(&request);
        if let Some(receipt) = journal::replay(&mut tx, request.set.operation_id, &digest).await? {
            return Ok(receipt);
        }
        sqlx::query("SELECT pg_advisory_xact_lock(712009)")
            .execute(&mut *tx)
            .await?;
        let (revision, before) = value(&mut tx, unit).await?;
        if revision.to_string() != request.set.expected_revision {
            return Err(Error::Stale {
                key: request.set.key.clone(),
                unit: unit.into(),
                current_revision: revision.to_string(),
            });
        }
        let after = aq_settings::merged(&request, &before, false)?;
        validate(unit, &after)?;
        let changed = aq_settings::changed_fields(unit, &before, &after);
        aq_settings::authorize_changes(request.actor.caller, Class::OwnerWrite, None, &changed)?;
        let next = revision.checked_add(1).ok_or(Error::Internal)?;
        if unit == LIMITS {
            let limits: Limits = serde_json::from_value(after).map_err(|_| Error::Internal)?;
            store::set_limits(&mut tx, revision, &limits)
                .await?
                .ok_or(Error::Internal)?;
        } else {
            sqlx::query("INSERT INTO provider_rate_cards(singleton,revision,cards) VALUES(TRUE,$1,$2) ON CONFLICT(singleton) DO UPDATE SET revision=excluded.revision,cards=excluded.cards")
                .bind(next).bind(&after["cards"]).execute(&mut *tx).await?;
        }
        let receipt = Receipt {
            key: request.set.key.clone(),
            unit: unit.into(),
            previous_revision: revision.to_string(),
            revision: next.to_string(),
            replayed: false,
            digest: None,
        };
        journal::record(&mut tx, &request, &digest, &receipt, &changed, kept).await?;
        tx.commit().await?;
        Ok(receipt)
    }
}
