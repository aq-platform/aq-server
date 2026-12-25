//! Settings backend for `global.environments`: the AQ base template that
//! project environments are built on, and the nodes that build them (spec
//! 0017 §6.3, §6.4). An owner or the global supervisor sets both with
//! `settings.set`; neither is read from a host file. A new base is recorded
//! as the next base version in the transaction that saves the Setting.
use aq_environments::commands::{Base, record_base};
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest, journal,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

const KEY: &str = "global.environments";
pub static PATTERNS: &[Pattern] = &[Pattern {
    key: KEY,
    shape: Shape::Unit,
    fields: true,
    class: Class::Global,
    value_type: "object",
    summary: "AQ base template for project environments, and the nodes that build them",
    grammar: "base: null, or {id, image, harnesses} with image as repo@sha256:<64 hex> and harnesses a list of {harness, version}; \
an image digest other than the newest base's is recorded as the next base version, and null keeps the recorded bases. \
builders: list of enrolled node IDs that may claim and complete environment build and try jobs.",
    replaces: None,
}];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Environments {
    base: Option<Base>,
    builders: Vec<Uuid>,
}

/// The value as it is stored, once every field is usable.
async fn checked(conn: &mut PgConnection, value: &Value) -> Result<Environments, Error> {
    let parsed: Environments = serde_json::from_value(value.clone())
        .map_err(|e| Error::invalid(KEY, format!("Supply base and builders only: {e}.")))?;
    if let Some(base) = &parsed.base {
        base.validate()
            .map_err(|problem| Error::invalid("global.environments.base", problem))?;
    }
    let enrolled: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM nodes WHERE id=ANY($1) AND revoked_at IS NULL")
            .bind(&parsed.builders)
            .fetch_all(conn)
            .await?;
    if let Some(unknown) = parsed.builders.iter().find(|id| !enrolled.contains(id)) {
        return Err(Error::invalid(
            "global.environments.builders",
            format!("{unknown} is not an enrolled node."),
        ));
    }
    Ok(parsed)
}

pub struct Store(pub PgPool);
#[async_trait]
impl Backend for Store {
    fn patterns(&self) -> &'static [Pattern] {
        PATTERNS
    }
    async fn list(&self, pattern: &Pattern, _: Option<Uuid>) -> Result<Vec<Unit>, Error> {
        let revision: i64 =
            sqlx::query_scalar("SELECT revision FROM environment_settings WHERE singleton")
                .fetch_one(&self.0)
                .await?;
        Ok(vec![Unit::new(pattern.key.into(), revision)])
    }
    async fn read(&self, _: Member<'_>) -> Result<Option<Read>, Error> {
        let (value, revision): (Value, i64) =
            sqlx::query_as("SELECT value,revision FROM environment_settings WHERE singleton")
                .fetch_one(&self.0)
                .await?;
        Ok(Some(Read {
            value,
            revision: revision.to_string(),
            default: Some(json!({"base": null, "builders": []})),
            ..Read::default()
        }))
    }
    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let digest = journal::request_digest(&request);
        let mut tx = self.0.begin().await?;
        journal::lock_operation(&mut tx, request.set.operation_id).await?;
        let (before, revision): (Value, i64) = sqlx::query_as(
            "SELECT value,revision FROM environment_settings WHERE singleton FOR UPDATE",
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
        let environments = checked(&mut tx, &after).await?;
        let changed = aq_settings::changed_fields(request.member.key, &before, &after);
        aq_settings::authorize_changes(request.actor.caller, Class::Global, None, &changed)?;
        if let Some(base) = &environments.base {
            record_base(&mut tx, base).await?;
        }
        sqlx::query("UPDATE environment_settings SET value=$1,revision=revision+1 WHERE singleton")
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
