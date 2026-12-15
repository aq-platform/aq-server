//! Settings command backends (design §3.2, §5.5) for the routing switch,
//! `global.routing`, and the playbook sources, `global.playbooks.sources.<id>`.
//! A source's document is the only writable part: its record (binding,
//! purpose, commands, events) changes through `playbook.source.register`,
//! and a built-in source's document is kept by the server.
use crate::{Server, SourceKind, SourceRecord, builtin, complete, runs, store, view};
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest,
    decode_segment, encode_segment, journal,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub const ROUTING_KEY: &str = "global.routing";
pub const SOURCES_KEY: &str = "global.playbooks.sources";
/// Why routing stays off (spec 0013 §7), as `routing.set` answers.
pub const ROUTING_NEEDS_PLAYBOOK: &str =
    "Routing can be turned on once a routing playbook is active";
const REGISTER: &str = "playbook.source.register";
/// Receipts `routing_state_operations` keeps.
const ROUTING_OPERATIONS_KEPT: i64 = 4096;

const ROUTING: &[Pattern] = &[Pattern {
    key: ROUTING_KEY,
    shape: Shape::Unit,
    fields: true,
    class: Class::Global,
    value_type: "object",
    summary: "Whether automatic routing is on (on only while a routing playbook is active)",
    grammar: "Object: enabled (boolean)",
    replaces: Some("routing.show"),
}];

const SOURCES: &[Pattern] = &[Pattern {
    key: SOURCES_KEY,
    shape: Shape::Collection,
    fields: true,
    class: if cfg!(feature = "scoped_playbooks") {
        Class::OwnerWrite
    } else {
        Class::Global
    },
    value_type: "object",
    summary: "Playbook source: its document, its record and the playbook in effect",
    grammar: if cfg!(feature = "scoped_playbooks") {
        "Only the owner can save a registered description here. Use the playbook library to edit or compile."
    } else {
        "Object; only markdown is writable, and a set starts authoring. The record changes \
              through playbook.source.register; a built-in source's document is a global.documents key"
    },
    replaces: None,
}];

fn expected_revision(request: &WriteRequest<'_>) -> Result<i64, Error> {
    let raw = &request.set.expected_revision;
    raw.parse::<i64>()
        .ok()
        .filter(|r| *r >= 0 && r.to_string() == *raw)
        .ok_or(Error::Request(
            "expected_revision must be a decimal revision string.",
        ))
}

fn store_error(key: &str, error: crate::Error) -> Error {
    match error {
        crate::Error::Invalid(message) | crate::Error::Conflict(message) => {
            Error::invalid(key, message)
        }
        crate::Error::NotFound(_) => Error::Unknown(key.into()),
        error => {
            tracing::error!(%error, "playbook settings backend");
            Error::Internal
        }
    }
}

/// The unit value after a set of the whole unit or of one field.
fn after(request: &WriteRequest<'_>, before: &Value) -> Result<Value, Error> {
    let value = request.set.value.clone();
    match request.member.field {
        Some(path) => {
            if aq_settings::field_value(before, path).is_none() {
                return Err(Error::Unknown(request.set.key.clone()));
            }
            let mut after = before.clone();
            let parts: Vec<&str> = path.split('.').collect();
            aq_settings::merge_field(&mut after, &parts, value);
            Ok(after)
        }
        None if value.is_object() => Ok(value),
        None => Err(Error::invalid(
            request.member.key,
            "Supply an object with the unit's fields, or set one field by its key",
        )),
    }
}

/// The routing switch, fenced by `routing_state.revision`.
pub struct Routing<'a> {
    pool: &'a PgPool,
}

impl<'a> Routing<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }
}

async fn routing_state(conn: &mut PgConnection, lock: &str) -> Result<(bool, i64), Error> {
    Ok(sqlx::query_as(&format!(
        "SELECT enabled,revision FROM routing_state WHERE singleton{lock}"
    ))
    .fetch_one(conn)
    .await?)
}

#[async_trait]
impl Backend for Routing<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        ROUTING
    }

    async fn list(&self, pattern: &Pattern, _: Option<Uuid>) -> Result<Vec<Unit>, Error> {
        let (_, revision) = routing_state(&mut *self.pool.acquire().await?, "").await?;
        Ok(vec![Unit::new(pattern.key.into(), revision)])
    }

    async fn read(&self, _: Member<'_>) -> Result<Option<Read>, Error> {
        let (enabled, revision) = routing_state(&mut *self.pool.acquire().await?, "").await?;
        let in_effect = runs::active(self.pool, builtin::ROUTING)
            .await
            .map_err(|e| store_error(ROUTING_KEY, e))?
            .is_some_and(|run| run.deployed);
        Ok(Some(Read {
            revision: revision.to_string(),
            value: json!({"enabled": enabled}),
            default: Some(json!({"enabled": false})),
            parsed: Some(json!({"playbook_in_effect": in_effect, "source": builtin::ROUTING})),
            problem: None,
            ..Read::default()
        }))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let key = request.set.key.as_str();
        let operation_id = request.set.operation_id;
        let request_digest = journal::request_digest(&request);
        let actor = request.actor.on_behalf_of.unwrap_or(request.actor.id);
        let mut tx = self.pool.begin().await?;
        let (enabled, current) = routing_state(&mut tx, " FOR UPDATE").await?;
        let kept = journal::kept(&mut tx).await?;
        if let Some(receipt) = journal::replay(&mut tx, operation_id, &request_digest).await? {
            return Ok(receipt);
        }
        let stored: Option<(String, Value)> = sqlx::query_as(
            "SELECT request_digest,receipt FROM routing_state_operations WHERE operation_id=$1",
        )
        .bind(operation_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((digest, receipt)) = stored {
            if digest != request_digest {
                return Err(Error::Conflict(operation_id));
            }
            let mut receipt: Receipt =
                serde_json::from_value(receipt).map_err(|_| Error::Internal)?;
            receipt.replayed = true;
            return Ok(receipt);
        }
        let expected = expected_revision(&request)?;
        if expected != current {
            return Err(Error::Stale {
                key: key.into(),
                unit: ROUTING_KEY.into(),
                current_revision: current.to_string(),
            });
        }
        let before = json!({"enabled": enabled});
        let after = after(&request, &before)?;
        let mut problems = Vec::new();
        for (name, _) in after.as_object().into_iter().flatten() {
            if name != "enabled" {
                problems.push(aq_settings::Problem {
                    key: format!("{ROUTING_KEY}.{name}"),
                    message: "Not a field of the routing switch".into(),
                });
            }
        }
        let on = after["enabled"].as_bool();
        let in_effect = match on {
            Some(true) => runs::active(self.pool, builtin::ROUTING)
                .await
                .map_err(|e| store_error(ROUTING_KEY, e))?
                .is_some_and(|run| run.deployed),
            _ => true,
        };
        let field = format!("{ROUTING_KEY}.enabled");
        match on {
            None => problems.push(aq_settings::Problem {
                key: field,
                message: "Supply true or false".into(),
            }),
            Some(true) if !in_effect => problems.push(aq_settings::Problem {
                key: field,
                message: ROUTING_NEEDS_PLAYBOOK.into(),
            }),
            Some(_) => {}
        }
        if !problems.is_empty() {
            return Err(Error::Invalid(problems));
        }
        let changed = aq_settings::changed_fields(ROUTING_KEY, &before, &after);
        aq_settings::authorize_changes(request.actor.caller, Class::Global, None, &changed)?;
        let revision = if changed.is_empty() {
            expected
        } else {
            sqlx::query(
                "UPDATE routing_state SET enabled=$1,revision=$2,updated_by=$3,updated_at_ms=$4 WHERE singleton",
            )
            .bind(on)
            .bind(expected + 1)
            .bind(actor)
            .bind(request.now_ms)
            .execute(&mut *tx)
            .await?;
            expected + 1
        };
        let receipt = Receipt {
            key: key.into(),
            unit: ROUTING_KEY.into(),
            previous_revision: expected.to_string(),
            revision: revision.to_string(),
            replayed: false,
            digest: None,
        };
        sqlx::query(
            "INSERT INTO routing_state_operations(operation_id,actor_id,request_digest,receipt,created_at_ms)
             VALUES($1,$2,$3,$4,$5)",
        )
        .bind(operation_id)
        .bind(actor)
        .bind(&request_digest)
        .bind(serde_json::to_value(&receipt).map_err(|_| Error::Internal)?)
        .bind(request.now_ms)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM routing_state_operations WHERE operation_id IN (
                SELECT operation_id FROM routing_state_operations
                ORDER BY created_at_ms DESC, operation_id OFFSET $1)",
        )
        .bind(ROUTING_OPERATIONS_KEPT)
        .execute(&mut *tx)
        .await?;
        journal::record(&mut tx, &request, &request_digest, &receipt, &changed, kept).await?;
        tx.commit().await?;
        Ok(receipt)
    }
}

/// The playbook sources, read through the server `S`. A document set starts
/// authoring in [`after_set`].
pub struct Sources<'a, S> {
    server: &'a S,
}

impl<'a, S: Server> Sources<'a, S> {
    pub fn new(server: &'a S) -> Self {
        Self { server }
    }

    fn pool(&self) -> &'a PgPool {
        self.server.as_ref()
    }
}

fn source_value(record: &SourceRecord, markdown: &str) -> Value {
    json!({
        "markdown": markdown,
        "kind": record.kind,
        "binding": record.binding,
        "scope": record.scope,
        "purpose": record.purpose,
        "judgment_purpose": record.judgment_purpose,
        "commands": record.commands,
        "events": record.events,
        "capabilities": record.capabilities,
        "facts": record.facts,
    })
}

fn is_builtin(id: &str) -> bool {
    matches!(id, builtin::ROUTING | builtin::DELIVERY)
}

#[async_trait]
impl<S: Server> Backend for Sources<'_, S> {
    fn patterns(&self) -> &'static [Pattern] {
        SOURCES
    }

    async fn list(&self, pattern: &Pattern, _: Option<Uuid>) -> Result<Vec<Unit>, Error> {
        let records = store::list(self.pool())
            .await
            .map_err(|e| store_error(SOURCES_KEY, e))?;
        let mut units = vec![Unit::collection(pattern.key.into())];
        units.extend(records.into_iter().map(|record| {
            Unit::new(
                format!("{}.{}", pattern.key, encode_segment(&record.id)),
                record.revision,
            )
        }));
        Ok(units)
    }

    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, Error> {
        let key = member.key;
        let Some(id) = decode_segment(member.id) else {
            return Ok(None);
        };
        let Some(record) = store::get(self.pool(), &id)
            .await
            .map_err(|e| store_error(key, e))?
        else {
            return Ok(None);
        };
        // A built-in source the server has no document for yet still lists.
        let (markdown, problem) = match crate::source::markdown(self.server, &record).await {
            Ok((markdown, _)) => (Some(markdown), None),
            Err(crate::Error::Host(problem)) => (None, Some(problem)),
            Err(error) => return Err(store_error(key, error)),
        };
        let view = view::view(self.pool(), &record, self.server.now_ms())
            .await
            .map_err(|e| store_error(key, e))?;
        let mut value = source_value(&record, markdown.as_deref().unwrap_or_default());
        if markdown.is_none() {
            value["markdown"] = Value::Null;
        }
        Ok(Some(Read {
            revision: record.revision.to_string(),
            value,
            default: None,
            parsed: Some(json!({"active": view["active"], "latest": view["latest"]})),
            problem,
            ..Read::default()
        }))
    }

    /// Only `markdown` of a registered source is writable.
    fn field(&self, member: &Member<'_>) -> Option<(Class, Option<&'static str>)> {
        match member.field {
            Some("markdown") if is_builtin(member.id) => Some((Class::ReadOnly, None)),
            Some("markdown") | None => None,
            Some(_) => Some((Class::ReadOnly, Some(REGISTER))),
        }
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let key = request.set.key.as_str();
        let unit = request.member.key;
        let operation_id = request.set.operation_id;
        let request_digest = journal::request_digest(&request);
        let id = decode_segment(request.member.id).ok_or_else(|| Error::Unknown(key.into()))?;
        #[cfg(feature = "scoped_playbooks")]
        let by = {
            if request.actor.caller != aq_settings::Caller::Owner {
                return Err(Error::forbidden(key, Class::OwnerWrite));
            }
            crate::library::supervision::owner_by(self.pool(), request.actor.id)
                .await
                .map_err(|e| store_error(unit, e))?
        };
        let mut tx = self.pool().begin().await?;
        let row: Option<(String, Option<String>, i64)> = sqlx::query_as(
            "SELECT kind,CASE WHEN $2 THEN COALESCE(description_markdown,markdown) ELSE markdown END,revision FROM playbook_sources
             WHERE id=$1 AND deleted_at_ms IS NULL FOR UPDATE",
        )
        .bind(&id)
        .bind(cfg!(feature = "scoped_playbooks"))
        .fetch_optional(&mut *tx)
        .await?;
        let Some((kind, markdown, current)) = row else {
            return Err(Error::Unknown(key.into()));
        };
        let kept = journal::kept(&mut tx).await?;
        if let Some(receipt) = journal::replay(&mut tx, operation_id, &request_digest).await? {
            return Ok(receipt);
        }
        if let Some((source, digest, revision)) = store::edit_receipt(&mut tx, operation_id)
            .await
            .map_err(|e| store_error(unit, e))?
        {
            if source != id || digest != request_digest {
                return Err(Error::Conflict(operation_id));
            }
            return Ok(Receipt {
                key: key.into(),
                unit: unit.into(),
                previous_revision: request.set.expected_revision.clone(),
                revision: revision.to_string(),
                replayed: true,
                digest: None,
            });
        }
        let document = format!("{unit}.markdown");
        if SourceKind::parse(&kind) != Some(SourceKind::Registered) {
            return Err(Error::read_only(&document, None));
        }
        let expected = expected_revision(&request)?;
        if expected != current {
            return Err(Error::Stale {
                key: key.into(),
                unit: unit.into(),
                current_revision: current.to_string(),
            });
        }
        let record = store::get(self.pool(), &id)
            .await
            .map_err(|e| store_error(unit, e))?
            .ok_or_else(|| Error::Unknown(key.into()))?;
        let before = source_value(&record, markdown.as_deref().unwrap_or_default());
        let after = after(&request, &before)?;
        let changed = aq_settings::changed_fields(unit, &before, &after);
        if let Some(field) = changed.iter().find(|field| **field != document) {
            return Err(Error::read_only(field, Some(REGISTER)));
        }
        aq_settings::authorize_changes(request.actor.caller, Class::Global, None, &changed)?;
        let Some(text) = after["markdown"].as_str() else {
            return Err(Error::invalid(&document, "Supply the document as a string"));
        };
        let revision = if changed.is_empty() {
            current as u64
        } else {
            #[cfg(feature = "scoped_playbooks")]
            let revision = crate::library::save_description(
                &mut tx,
                &id,
                text,
                expected as u64,
                &by,
                request.now_ms,
            )
            .await
            .map_err(|e| store_error(unit, e))? as u64;
            #[cfg(not(feature = "scoped_playbooks"))]
            let revision = store::update_markdown(&mut tx, &id, text, expected as u64)
                .await
                .map_err(|e| store_error(unit, e))?
                .ok_or(Error::Internal)?;
            revision
        };
        store::record_edit(&mut tx, operation_id, &id, &request_digest, revision)
            .await
            .map_err(|e| store_error(unit, e))?;
        let receipt = Receipt {
            key: key.into(),
            unit: unit.into(),
            previous_revision: expected.to_string(),
            revision: revision.to_string(),
            replayed: false,
            digest: None,
        };
        journal::record(&mut tx, &request, &request_digest, &receipt, &changed, kept).await?;
        tx.commit().await?;
        Ok(receipt)
    }
}

/// After an applied set: a new source document starts authoring, as
/// `playbook.source.edit` does. The host calls it once the set has committed.
pub async fn after_set<S: Server>(server: &S, receipt: &Receipt) {
    let Some(id) = receipt
        .unit
        .strip_prefix(SOURCES_KEY)
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(decode_segment)
    else {
        return;
    };
    if cfg!(feature = "scoped_playbooks")
        || receipt.replayed
        || receipt.revision == receipt.previous_revision
    {
        return;
    }
    if let Err(error) = complete::author(server, &id).await {
        // The document is saved; `playbook.source.author` starts the run again.
        tracing::warn!(%error, source = %id, "the saved playbook source was not authored");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_ids_round_trip_through_key_segments() {
        for id in ["routing", "my.source", "Release Notes", "_x"] {
            let key = format!("{SOURCES_KEY}.{}", encode_segment(id));
            assert!(aq_settings::Key::parse(&key).is_some(), "{key}");
            let member = aq_settings::resolve(SOURCES, &key).unwrap();
            assert_eq!(decode_segment(member.id).as_deref(), Some(id));
        }
    }
}
