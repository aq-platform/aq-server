//! The settings command backend for supervisor controls (design §3.2):
//! `global.supervisors.<conversation_id>`, with `.enabled` and
//! `.intelligence_profile` (`{profile_id, candidate_id}`), over the same
//! store, fence and receipt table as `supervisor.set`. The global
//! supervisor's own entry is owner-write (design §6.3).
use crate::api::{
    ControlChange, choices, deleted_project, owner_approves, resolve_stored, store_control, stored,
};
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Problem, Read, Receipt, Shape, Unit, WriteRequest,
    journal,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;

pub const KEY: &str = "global.supervisors";
/// Receipts `supervisor_control_operations` holds before it needs maintenance.
const OPERATIONS_KEPT: i64 = 4096;

const PATTERNS: &[Pattern] = &[Pattern {
    key: KEY,
    shape: Shape::Collection,
    fields: true,
    class: Class::Global,
    value_type: "object",
    summary: "Supervisor control: whether it runs, and its level and candidate",
    grammar: "Object: enabled (boolean) and intelligence_profile ({profile_id, candidate_id} of the \
              active snapshot, or null). The global supervisor's own entry is the owner's",
    replaces: Some("supervisor.set"),
}];

/// The global supervisor's conversation, whose control is owner-write.
pub async fn global_conversation(pool: &PgPool) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT conversation_id FROM global_supervisor_conversation WHERE singleton")
        .fetch_optional(pool)
        .await
}

/// The level and candidate of a stored choice; `null` for none (or a stored
/// value naming neither).
fn selection(profile: &Value) -> Value {
    match (
        profile["profile_id"].as_str(),
        profile["candidate_id"].as_str(),
    ) {
        (Some(level), Some(candidate)) => json!({"profile_id": level, "candidate_id": candidate}),
        _ => Value::Null,
    }
}

fn unit_value(enabled: bool, profile: &Value) -> Value {
    json!({"enabled": enabled, "intelligence_profile": selection(profile)})
}

fn conversation(member: &Member<'_>) -> Option<Uuid> {
    Uuid::parse_str(member.id)
        .ok()
        .filter(|id| id.to_string() == member.id)
}

fn manual_error(key: &str, error: aq_manual_sessions::Error) -> Error {
    if error.0.is_server_error() {
        Error::Internal
    } else {
        Error::invalid(key, error.1)
    }
}

fn problem(unit: &str, field: &str, message: &str) -> Problem {
    Problem {
        key: format!("{unit}.{field}"),
        message: message.into(),
    }
}

/// Every problem with the shape of a unit value, each naming its field.
fn check(unit: &str, value: &Value) -> Vec<Problem> {
    let Some(fields) = value.as_object() else {
        return vec![Problem {
            key: unit.into(),
            message: "Supply an object with enabled and intelligence_profile".into(),
        }];
    };
    let mut problems: Vec<_> = fields
        .keys()
        .filter(|name| !matches!(name.as_str(), "enabled" | "intelligence_profile"))
        .map(|name| problem(unit, name, "Not a field of a supervisor control"))
        .collect();
    if !fields.get("enabled").is_some_and(Value::is_boolean) {
        problems.push(problem(unit, "enabled", "Supply true or false"));
    }
    match fields.get("intelligence_profile") {
        Some(Value::Null) => {}
        Some(Value::Object(choice))
            if choice.len() == 2
                && ["profile_id", "candidate_id"]
                    .iter()
                    .all(|name| choice.get(*name).is_some_and(Value::is_string)) => {}
        _ => problems.push(problem(
            unit,
            "intelligence_profile",
            "Supply {profile_id, candidate_id} or null",
        )),
    }
    problems
}

pub struct Supervisors<'a> {
    pool: &'a PgPool,
}

impl<'a> Supervisors<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl Backend for Supervisors<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        PATTERNS
    }

<<<<<<< HEAD
    async fn list(&self, pattern: &Pattern, _: Option<Uuid>) -> Result<Vec<Unit>, Error> {
=======
    async fn list(&self, _: &Pattern) -> Result<Vec<Unit>, Error> {
>>>>>>> refs/remotes/central/main
        let rows: Vec<(Uuid, i64)> = sqlx::query_as(
            "SELECT conversation_id,revision FROM supervisor_controls ORDER BY conversation_id",
        )
        .fetch_all(self.pool)
        .await?;
<<<<<<< HEAD
        let mut units = vec![Unit::collection(pattern.key.into())];
        units.extend(
            rows.into_iter()
                .map(|(id, revision)| Unit::new(format!("{}.{id}", pattern.key), revision)),
        );
        Ok(units)
=======
        Ok(rows
            .into_iter()
            .map(|(id, revision)| Unit {
                id: id.to_string(),
                revision: revision.to_string(),
            })
            .collect())
>>>>>>> refs/remotes/central/main
    }

    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, Error> {
        let Some(id) = conversation(&member) else {
            return Ok(None);
        };
        let row = sqlx::query(
            "SELECT c.revision,c.enabled,c.profile,i.project_id FROM supervisor_controls c
             JOIN supervisor_conversation_ids i USING(conversation_id) WHERE c.conversation_id=$1",
        )
        .bind(id)
        .fetch_optional(self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let profile = row
            .get::<Option<Value>, _>("profile")
            .unwrap_or(Value::Null);
        let problem = if profile.is_null() {
            None
        } else {
            resolve_stored(self.pool, &profile)
                .await
                .map_err(|e| manual_error(member.key, e))?
                .err()
        };
        Ok(Some(Read {
            revision: row.get::<i64, _>("revision").to_string(),
            value: unit_value(row.get("enabled"), &profile),
            default: None,
            parsed: Some(json!({
                "project_id": row.get::<Option<Uuid>, _>("project_id"),
                "profile": profile,
            })),
            problem,
<<<<<<< HEAD
            ..Read::default()
=======
>>>>>>> refs/remotes/central/main
        }))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let key = request.set.key.as_str();
        let unit = request.member.key;
        let operation_id = request.set.operation_id;
        let request_digest = journal::request_digest(&request);
        let id = conversation(&request.member).ok_or_else(|| Error::Unknown(key.into()))?;
        // The store references users: it keeps the approving owner, as `supervisor.set`.
        let actor = request.actor.on_behalf_of.unwrap_or(request.actor.id);
        let global = global_conversation(self.pool).await?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(109109)")
            .execute(&mut *tx)
            .await?;
        let current = sqlx::query(
            "SELECT revision,enabled,profile FROM supervisor_controls WHERE conversation_id=$1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| Error::Unknown(key.into()))?;
        let kept = journal::kept(&mut tx).await?;
        if let Some(receipt) = journal::replay(&mut tx, operation_id, &request_digest).await? {
            return Ok(receipt);
        }
        let used: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_control_operations WHERE operation_id=$1)",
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
            .parse::<i64>()
            .ok()
            .filter(|r| *r >= 0 && r.to_string() == request.set.expected_revision)
            .ok_or(Error::Request(
                "expected_revision must be a decimal revision string.",
            ))?;
        let current_revision: i64 = current.get("revision");
        if expected != current_revision {
            return Err(Error::Stale {
                key: key.into(),
                unit: unit.into(),
                current_revision: current_revision.to_string(),
            });
        }
        let current_profile = current
            .get::<Option<Value>, _>("profile")
            .unwrap_or(Value::Null);
        let before = unit_value(current.get("enabled"), &current_profile);
        let after = match request.member.field {
            Some(path) => {
                let mut after = before.clone();
                let parts: Vec<&str> = path.split('.').collect();
                let known = matches!(path, "enabled" | "intelligence_profile")
                    || (path.starts_with("intelligence_profile.")
                        && aq_settings::field_value(&before, path).is_some());
                if !known
                    || !aq_settings::merge_field(&mut after, &parts, request.set.value.clone())
                {
                    return Err(Error::Unknown(key.into()));
                }
                after
            }
            None => request.set.value.clone(),
        };
        let problems = check(unit, &after);
        if !problems.is_empty() {
            return Err(Error::Invalid(problems));
        }
        let changed = aq_settings::changed_fields(unit, &before, &after);
        aq_settings::authorize_changes(request.actor.caller, Class::Global, global, &changed)?;
        let enabled = after["enabled"] == true;
        let mut problems = Vec::new();
        if enabled && deleted_project(&mut tx, id).await? {
            problems.push(problem(
                unit,
                "enabled",
                "The supervisor's project is deleted",
            ));
        }
        let chosen = &after["intelligence_profile"];
        let profile = if *chosen == before["intelligence_profile"] {
            current_profile.clone()
        } else if chosen.is_null() {
            Value::Null
        } else {
            let found = choices(self.pool)
                .await
                .map_err(|e| manual_error(unit, e))?
                .into_iter()
                .find(|p| {
                    p["profile_id"] == chosen["profile_id"]
                        && p["candidate_id"] == chosen["candidate_id"]
                });
            match found {
                Some(choice) => stored(choice),
                None => {
                    problems.push(problem(
                        unit,
                        "intelligence_profile",
                        "Choose a level and candidate of the active snapshot that a supervisor can run",
                    ));
                    Value::Null
                }
            }
        };
        if enabled && profile.is_null() && problems.is_empty() {
            problems.push(problem(
                unit,
                "intelligence_profile",
                "Choose a supervisor intelligence profile",
            ));
        }
        if !problems.is_empty() {
            return Err(Error::Invalid(problems));
        }
        let revision = if changed.is_empty() {
            expected
        } else {
            if !owner_approves(&mut tx, actor).await? {
                return Err(Error::Forbidden {
                    key: key.into(),
                    class: Class::Global,
                    needs: "owner",
                });
            }
            let count: i64 =
                sqlx::query_scalar("SELECT count(*) FROM supervisor_control_operations")
                    .fetch_one(&mut *tx)
                    .await?;
            if count >= OPERATIONS_KEPT {
                return Err(Error::invalid(
                    unit,
                    "Supervisor control history needs maintenance",
                ));
            }
            let revision = expected + 1;
            let control_request = json!({"conversation_id": id, "expected_revision": expected,
                "enabled": enabled, "intelligence_profile": selection(&profile)});
            let control_receipt = json!({"operation_id": operation_id, "conversation_id": id,
                "revision": revision, "enabled": enabled, "profile": profile});
            let change = ControlChange {
                id,
                enabled,
                revision,
                profile: &profile,
                actor,
                operation_id,
                request: &control_request,
                receipt: &control_receipt,
                at_ms: request.now_ms,
            };
            store_control(&mut tx, change).await?;
            revision
        };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_control_names_each_bad_field() {
        let unit = "global.supervisors.00000000-0000-0000-0000-000000000001";
        assert!(check(unit, &unit_value(false, &Value::Null)).is_empty());
        let chosen = json!({"profile_id": "standard-high", "candidate_id": "a:b:c", "model": "b"});
        assert_eq!(
            unit_value(true, &chosen)["intelligence_profile"],
            json!({"profile_id": "standard-high", "candidate_id": "a:b:c"})
        );
        let bad = json!({"enabled": "yes", "intelligence_profile": {"profile_id": 1}, "x": 1});
        let keys: Vec<_> = check(unit, &bad).into_iter().map(|p| p.key).collect();
        assert_eq!(
            keys,
            [
                format!("{unit}.x"),
                format!("{unit}.enabled"),
                format!("{unit}.intelligence_profile"),
            ]
        );
    }
}
