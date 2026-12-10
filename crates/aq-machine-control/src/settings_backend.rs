//! The settings command backend for the owner's availability switch (spec
//! 0007 Q2; settings design §3.2): `global.availability`, with `.available`.
//! Its revision is the switch generation. The key is owner-write (design
//! §6.3), so only the owner sets it.
use crate::{
    Availability, Error as StoreError, OwnerChange, owner_availability, set_owner_availability,
};
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest, journal,
};
use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
<<<<<<< HEAD
=======
use uuid::Uuid;
>>>>>>> refs/remotes/central/main

pub const KEY: &str = "global.availability";

const PATTERNS: &[Pattern] = &[Pattern {
    key: KEY,
    shape: Shape::Unit,
    fields: true,
    class: Class::Global,
    value_type: "object",
    summary: "The owner's availability switch: while on, the owner attests their own credentials",
    grammar: "Object: available (boolean; null while never set)",
    replaces: None,
}];

fn store_error(error: StoreError) -> Error {
    match error {
        StoreError::Db(error) => error.into(),
        error => {
            tracing::error!(%error, "owner availability settings backend");
            Error::Internal
        }
    }
}

fn available(state: Availability) -> Value {
    match state {
        Availability::Unset => Value::Null,
        Availability::On => json!(true),
        Availability::Off => json!(false),
    }
}

pub struct OwnerSwitch<'a> {
    pool: &'a PgPool,
}

impl<'a> OwnerSwitch<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl Backend for OwnerSwitch<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        PATTERNS
    }

<<<<<<< HEAD
    async fn list(&self, _: &Pattern) -> Result<Vec<Unit>, Error> {
        let current = owner_availability(&mut *self.pool.acquire().await?)
            .await
            .map_err(store_error)?;
        Ok(vec![Unit {
            id: String::new(),
            revision: current.generation.to_string(),
        }])
=======
    async fn list(&self, pattern: &Pattern, _: Option<Uuid>) -> Result<Vec<Unit>, Error> {
        let current = owner_availability(&mut *self.pool.acquire().await?)
            .await
            .map_err(store_error)?;
        Ok(vec![Unit::new(pattern.key.into(), current.generation)])
>>>>>>> refs/remotes/central/main
    }

    async fn read(&self, _: Member<'_>) -> Result<Option<Read>, Error> {
        let current = owner_availability(&mut *self.pool.acquire().await?)
            .await
            .map_err(store_error)?;
        Ok(Some(Read {
            revision: current.generation.to_string(),
            value: json!({"available": available(current.state)}),
            default: Some(json!({"available": null})),
            parsed: Some(json!({
                "updated_at_ms": current.updated_at_ms,
                "set_by_former_owner": current.set_by_former_owner,
            })),
            problem: None,
<<<<<<< HEAD
=======
            ..Read::default()
>>>>>>> refs/remotes/central/main
        }))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let key = request.set.key.as_str();
        let field = format!("{KEY}.available");
        let operation_id = request.set.operation_id;
        let request_digest = journal::request_digest(&request);
        let mut tx = self.pool.begin().await?;
        let kept = journal::kept(&mut tx).await?;
        if let Some(receipt) = journal::replay(&mut tx, operation_id, &request_digest).await? {
            return Ok(receipt);
        }
        let used: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM owner_availability_changes WHERE operation_id=$1)",
        )
        .bind(operation_id)
        .fetch_one(&mut *tx)
        .await?;
        if used {
            return Err(Error::Conflict(operation_id));
        }
        let expected = request
            .set
            .expected_revision
            .parse::<u64>()
            .ok()
            .filter(|g| *g >= 1 && g.to_string() == request.set.expected_revision)
            .ok_or(Error::Request(
                "expected_revision must be the switch generation as a decimal string.",
            ))?;
        let current = owner_availability(&mut tx).await.map_err(store_error)?;
        if expected != current.generation {
            return Err(Error::Stale {
                key: key.into(),
                unit: KEY.into(),
                current_revision: current.generation.to_string(),
            });
        }
        let before = json!({"available": available(current.state)});
        let after = match request.member.field {
            Some("available") => json!({"available": request.set.value}),
            Some(_) => return Err(Error::Unknown(key.into())),
            None => request.set.value.clone(),
        };
        let fields = after.as_object();
        if let Some(extra) = fields
            .into_iter()
            .flatten()
            .map(|(name, _)| name)
            .find(|name| *name != "available")
        {
            return Err(Error::invalid(
                &format!("{KEY}.{extra}"),
                "Not a field of the availability switch",
            ));
        }
        let Some(on) = after["available"].as_bool() else {
            return Err(Error::invalid(&field, "Supply true or false"));
        };
        let changed = aq_settings::changed_fields(KEY, &before, &after);
        aq_settings::authorize_changes(request.actor.caller, Class::Global, None, &changed)?;
        let now = Utc
            .timestamp_millis_opt(request.now_ms)
            .single()
            .ok_or(Error::Internal)?;
        let change = OwnerChange {
            expected_generation: expected,
            actor: request.actor.on_behalf_of.unwrap_or(request.actor.id),
            operation_id,
            now,
        };
        let set = match set_owner_availability(&mut tx, on, change).await {
            Ok(set) => set,
            Err(StoreError::Conflict { generation }) => {
                return Err(Error::Stale {
                    key: key.into(),
                    unit: KEY.into(),
                    current_revision: generation.to_string(),
                });
            }
            Err(error) => return Err(store_error(error)),
        };
        let receipt = Receipt {
            key: key.into(),
            unit: KEY.into(),
            previous_revision: expected.to_string(),
            revision: set.generation.to_string(),
            replayed: false,
            digest: None,
        };
        journal::record(&mut tx, &request, &request_digest, &receipt, &changed, kept).await?;
        tx.commit().await?;
        Ok(receipt)
    }
}
