//! The settings command backend for internal work (design §3.2):
//! `global.internal_work`, with `.default_profile_id` and
//! `.overrides.<purpose>`. A set takes the same fence and validation as
//! `internal.settings.set`, records its receipt in the same operation table
//! and writes the journal row in the same transaction.
use crate::{
    Purpose,
    settings::{self, Document},
};
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Problem, Read, Receipt, Shape, Unit, WriteRequest,
    journal,
};
use async_trait::async_trait;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet};
<<<<<<< HEAD
use uuid::Uuid;
=======
>>>>>>> refs/remotes/central/main

pub const KEY: &str = "global.internal_work";
/// Receipts `internal_work_settings_operations` keeps, as `settings::save`.
const OPERATIONS_KEPT: i64 = 100_000;

const PATTERNS: &[Pattern] = &[Pattern {
    key: KEY,
    shape: Shape::Unit,
    fields: true,
    class: Class::Global,
    value_type: "object",
    summary: "Which level internal work runs on, by default and per purpose",
    grammar: "Object: default_profile_id and overrides.<purpose>, each a level ID or null (null: \
              the purpose runs on the default). A unit set replaces both",
    replaces: Some("internal.settings.show"),
}];

fn purpose_name(purpose: Purpose) -> String {
    serde_json::to_value(purpose)
        .ok()
        .and_then(|name| name.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The unit's value: every purpose is a field, `null` where it has no override.
pub fn unit_value(document: &Document) -> Value {
    let overrides: Map<String, Value> = Purpose::ALL
        .iter()
        .map(|purpose| {
            (
                purpose_name(*purpose),
                json!(document.overrides.get(purpose)),
            )
        })
        .collect();
    json!({"default_profile_id": document.default_profile_id, "overrides": overrides})
}

fn problem(field: &str, message: impl Into<String>) -> Problem {
    Problem {
        key: format!("{KEY}.{field}"),
        message: message.into(),
    }
}

fn level(
    field: &str,
    value: &Value,
    levels: &BTreeSet<String>,
    problems: &mut Vec<Problem>,
) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(id) if levels.contains(id) => Some(id.clone()),
        Value::String(id) => {
            let known: Vec<_> = levels.iter().map(String::as_str).collect();
            problems.push(problem(
                field,
                format!(
                    "Choose an Intelligence profile that exists: there is no level {id:?} (levels: {})",
                    known.join(", ")
                ),
            ));
            None
        }
        _ => {
            problems.push(problem(field, "Supply a level ID or null"));
            None
        }
    }
}

/// The document a unit value states, or every problem with it, each naming
/// its field key.
fn document(value: &Value, levels: &BTreeSet<String>) -> Result<Document, Error> {
    let Some(fields) = value.as_object() else {
        return Err(Error::invalid(
            KEY,
            "Supply an object with default_profile_id and overrides, or set one field by its key",
        ));
    };
    let mut problems = Vec::new();
    for name in fields.keys() {
        if !matches!(name.as_str(), "default_profile_id" | "overrides") {
            problems.push(problem(name, "Not a field of the internal work settings"));
        }
    }
    let null = Value::Null;
    let default_profile_id = level(
        "default_profile_id",
        fields.get("default_profile_id").unwrap_or(&null),
        levels,
        &mut problems,
    );
    let mut overrides = BTreeMap::new();
    match fields.get("overrides").unwrap_or(&null) {
        Value::Null => {}
        Value::Object(stated) => {
            for (name, value) in stated {
                let field = format!("overrides.{name}");
                match serde_json::from_value::<Purpose>(Value::String(name.clone())) {
                    Ok(purpose) => {
                        if let Some(id) = level(&field, value, levels, &mut problems) {
                            overrides.insert(purpose, id);
                        }
                    }
                    Err(_) => {
                        let names: Vec<_> = Purpose::ALL.iter().map(|p| purpose_name(*p)).collect();
                        problems.push(problem(
                            &field,
                            format!("Not a purpose; the purposes are {}", names.join(", ")),
                        ));
                    }
                }
            }
        }
        _ => problems.push(problem(
            "overrides",
            "Supply an object of purpose to level ID",
        )),
    }
    if problems.is_empty() {
        Ok(Document {
            default_profile_id,
            overrides,
        })
    } else {
        Err(Error::Invalid(problems))
    }
}

fn store_error(error: crate::Error) -> Error {
    match error {
        crate::Error::Invalid(message) => Error::invalid(KEY, message),
        error => {
            tracing::error!(%error, "internal work settings backend");
            Error::Internal
        }
    }
}

fn decode(document: Value) -> Result<Document, Error> {
    serde_json::from_value(document).map_err(|_| {
        tracing::error!("stored internal work settings are unreadable");
        Error::Internal
    })
}

pub struct InternalWork<'a> {
    pool: &'a PgPool,
}

impl<'a> InternalWork<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl Backend for InternalWork<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        PATTERNS
    }

<<<<<<< HEAD
    async fn list(&self, pattern: &Pattern, _: Option<Uuid>) -> Result<Vec<Unit>, Error> {
=======
    async fn list(&self, _: &Pattern) -> Result<Vec<Unit>, Error> {
>>>>>>> refs/remotes/central/main
        let revision: i64 =
            sqlx::query_scalar("SELECT revision FROM internal_work_settings WHERE singleton")
                .fetch_one(self.pool)
                .await?;
<<<<<<< HEAD
        Ok(vec![Unit::new(pattern.key.into(), revision)])
=======
        Ok(vec![Unit {
            id: String::new(),
            revision: revision.to_string(),
        }])
>>>>>>> refs/remotes/central/main
    }

    async fn read(&self, _: Member<'_>) -> Result<Option<Read>, Error> {
        let (revision, stored): (i64, Value) =
            sqlx::query_as("SELECT revision,document FROM internal_work_settings WHERE singleton")
                .fetch_one(self.pool)
                .await?;
        let document = decode(stored)?;
        let levels = settings::levels(self.pool).await.map_err(store_error)?;
        let missing = settings::missing(&document, &levels);
        Ok(Some(Read {
            revision: revision.to_string(),
            value: unit_value(&document),
            default: Some(unit_value(&Document::default())),
            parsed: Some(json!({"missing": missing})),
            problem: None,
<<<<<<< HEAD
            ..Read::default()
=======
>>>>>>> refs/remotes/central/main
        }))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let key = request.set.key.as_str();
        let operation_id = request.set.operation_id;
        let request_digest = journal::request_digest(&request);
        // The store's receipts reference the approving owner, as `internal.settings.set`.
        let actor = request.actor.on_behalf_of.unwrap_or(request.actor.id);
        // Read before the transaction, as `settings::save` does.
        let levels = settings::levels(self.pool).await.map_err(store_error)?;
        let mut tx = self.pool.begin().await?;
        let (current, stored): (i64, Value) = sqlx::query_as(
            "SELECT revision,document FROM internal_work_settings WHERE singleton FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await?;
        let kept = journal::kept(&mut tx).await?;
        if let Some(receipt) = journal::replay(&mut tx, operation_id, &request_digest).await? {
            return Ok(receipt);
        }
        let used: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM internal_work_settings_operations WHERE actor_id=$1 AND operation_id=$2)",
        )
        .bind(actor)
        .bind(operation_id)
        .fetch_one(&mut *tx)
        .await?;
        if used {
            return Err(Error::Conflict(operation_id));
        }
        let expected = request
            .set
            .expected_revision
            .parse::<i64>()
            .ok()
            .filter(|r| *r >= 0 && r.to_string() == request.set.expected_revision)
            .ok_or(Error::Request(
                "expected_revision must be a decimal revision string.",
            ))?;
        if expected != current {
            return Err(Error::Stale {
                key: key.into(),
                unit: KEY.into(),
                current_revision: current.to_string(),
            });
        }
        let stored = decode(stored)?;
        let before = unit_value(&stored);
        let after = match request.member.field {
            Some(path) => {
                if aq_settings::field_value(&before, path).is_none() {
                    return Err(Error::Unknown(key.into()));
                }
                let mut after = before.clone();
                let parts: Vec<&str> = path.split('.').collect();
                aq_settings::merge_field(&mut after, &parts, request.set.value.clone());
                after
            }
            None => request.set.value.clone(),
        };
        let document = document(&after, &levels)?;
        let after = unit_value(&document);
        let changed = aq_settings::changed_fields(KEY, &before, &after);
        aq_settings::authorize_changes(request.actor.caller, Class::Global, None, &changed)?;
        let revision = if changed.is_empty() {
            expected
        } else {
            expected + 1
        };
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM internal_work_settings_operations")
                .fetch_one(&mut *tx)
                .await?;
        if count >= OPERATIONS_KEPT {
            return Err(Error::invalid(
                KEY,
                "Internal work settings save history limit reached",
            ));
        }
        let stored_document = serde_json::to_value(&document).map_err(|_| Error::Internal)?;
        sqlx::query("UPDATE internal_work_settings SET revision=$1,document=$2 WHERE singleton")
            .bind(revision)
            .bind(stored_document)
            .execute(&mut *tx)
            .await?;
        let mut response = settings::snapshot(revision, &levels, &document).map_err(store_error)?;
        response["operation_id"] = json!(operation_id);
        response["disposition"] = json!(if changed.is_empty() {
            "unchanged"
        } else {
            "saved"
        });
        sqlx::query("INSERT INTO internal_work_settings_operations(actor_id,operation_id,payload_digest,response) VALUES($1,$2,$3,$4)")
            .bind(actor).bind(operation_id).bind(&request_digest).bind(&response)
            .execute(&mut *tx).await?;
        let receipt = Receipt {
            key: key.into(),
            unit: KEY.into(),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn levels() -> BTreeSet<String> {
        ["standard-high", "deep-high"].map(String::from).into()
    }

    #[test]
    fn every_purpose_is_a_field_and_null_drops_an_override() {
        let mut stored = Document::default();
        stored
            .overrides
            .insert(Purpose::PlaybookCall, "deep-high".into());
        let value = unit_value(&stored);
        assert_eq!(
            value["overrides"].as_object().unwrap().len(),
            Purpose::ALL.len()
        );
        assert_eq!(value["overrides"]["playbook_call"], "deep-high");
        assert!(value["overrides"]["result_processing"].is_null());
        let mut after = value.clone();
        after["overrides"]["playbook_call"] = Value::Null;
        after["overrides"]["result_processing"] = json!("standard-high");
        let document = document(&after, &levels()).unwrap();
        assert_eq!(
            document.overrides,
            BTreeMap::from([(Purpose::ResultProcessing, "standard-high".to_owned())])
        );
        assert_eq!(
            aq_settings::changed_fields(KEY, &value, &unit_value(&document)),
            [
                "global.internal_work.overrides.playbook_call",
                "global.internal_work.overrides.result_processing"
            ]
        );
    }

    #[test]
    fn every_bad_field_is_named() {
        let value = json!({
            "default_profile_id": "missing",
            "overrides": {"result_processing": 3, "unknown_purpose": "deep-high"},
            "extra": true,
        });
        let Err(Error::Invalid(problems)) = document(&value, &levels()) else {
            panic!("refused");
        };
        let keys: Vec<_> = problems.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "global.internal_work.extra",
                "global.internal_work.default_profile_id",
                "global.internal_work.overrides.result_processing",
                "global.internal_work.overrides.unknown_purpose",
            ]
        );
        assert!(problems[1].message.contains("deep-high, standard-high"));
    }
}
