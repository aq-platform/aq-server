//! The settings command backend for worker management (settings design
//! §3.2): `global.workers.default_slots`, `global.workers.machines.<key>` and
//! `global.workers.nodes.<id>`, over the owner route's save.
use crate::management::{self, Change};
use aq_settings::{
    Backend, Class, Error, Member, Pattern, Read, Receipt, Shape, Unit, WriteRequest,
    changed_fields, decode_segment, encode_segment, journal,
};
use async_trait::async_trait;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub const DEFAULT_SLOTS: &str = "global.workers.default_slots";
pub const MACHINES: &str = "global.workers.machines";
pub const NODES: &str = "global.workers.nodes";

const MEMBER_GRAMMAR: &str = "Object: label (at most 64 characters, or null), max_agents (null: the reported or default slots) and removed. A unit set replaces every field";

pub static PATTERNS: &[Pattern] = &[
    Pattern {
        key: DEFAULT_SLOTS,
        shape: Shape::Unit,
        fields: false,
        class: Class::Global,
        value_type: "integer",
        summary: "Worker slots of a node without its own agent maximum",
        grammar: "Integer, 0 to 1024",
        replaces: None,
    },
    Pattern {
        key: MACHINES,
        shape: Shape::Collection,
        fields: true,
        class: Class::Global,
        value_type: "object",
        summary: "Worker machine: name, agent maximum and retirement",
        grammar: MEMBER_GRAMMAR,
        replaces: None,
    },
    Pattern {
        key: NODES,
        shape: Shape::Collection,
        fields: true,
        class: Class::Global,
        value_type: "object",
        summary: "Worker node: name, agent maximum and retirement",
        grammar: MEMBER_GRAMMAR,
        replaces: None,
    },
];

/// The worker settings: the default slots and every machine and node.
pub struct Workers<'a> {
    pool: &'a PgPool,
}

impl<'a> Workers<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }
}

/// The store kind and ID a catalog member names.
fn target(member: &Member<'_>) -> Option<(&'static str, String)> {
    match member.pattern.key {
        DEFAULT_SLOTS => Some(("default", "node-slots".into())),
        MACHINES => decode_segment(member.id).map(|id| ("machine", id)),
        NODES => Uuid::parse_str(member.id)
            .ok()
            .filter(|id| id.to_string() == member.id)
            .map(|id| ("node", id.to_string())),
        _ => None,
    }
}

/// The value and revision of one worker setting; `None` when the machine or
/// node is not known. A node without its own row shows its current slots.
async fn current(
    conn: &mut PgConnection,
    (kind, id): (&str, &str),
) -> Result<Option<(Value, i64)>, Error> {
    if kind == "default" {
        let (slots, revision): (i32, i64) =
            sqlx::query_as("SELECT slots,revision FROM node_slot_default")
                .fetch_one(&mut *conn)
                .await?;
        return Ok(Some((json!(slots), revision)));
    }
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM worker_machine_members WHERE ($1='node' AND node_id::text=$2) OR ($1='machine' AND machine_id=$2))",
    )
    .bind(kind)
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    if !known {
        return Ok(None);
    }
    let row: Option<(Option<String>, Option<i32>, bool, i64)> = sqlx::query_as(
        "SELECT label,max_agents,removed,revision FROM worker_settings WHERE kind=$1 AND id=$2",
    )
    .bind(kind)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let (label, mut max_agents, removed, revision) = row.unwrap_or((None, None, false, 0));
    if kind == "node"
        && max_agents.is_none()
        && let Ok(node) = Uuid::parse_str(id)
    {
        let slots = aq_machine_control::slots::count(&mut *conn, node)
            .await
            .map_err(|_| Error::Internal)?;
        max_agents = i32::try_from(slots).ok();
    }
    Ok(Some((
        json!({"label": label, "max_agents": max_agents, "removed": removed}),
        revision,
    )))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    label: Option<String>,
    max_agents: Option<u32>,
    removed: bool,
}

fn refused(request: &WriteRequest<'_>, error: crate::Error) -> Error {
    let crate::Error(status, message) = error;
    match status {
        StatusCode::BAD_REQUEST => Error::invalid(request.member.key, message),
        StatusCode::CONFLICT => Error::Conflict(request.set.operation_id),
        StatusCode::NOT_FOUND => Error::Unknown(request.set.key.clone()),
        _ => {
            tracing::error!(status = %status, message, "worker settings backend");
            Error::Internal
        }
    }
}

#[async_trait]
impl Backend for Workers<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        PATTERNS
    }

<<<<<<< HEAD
    async fn list(&self, pattern: &Pattern) -> Result<Vec<Unit>, Error> {
=======
    async fn list(&self, pattern: &Pattern, _: Option<Uuid>) -> Result<Vec<Unit>, Error> {
>>>>>>> refs/remotes/central/main
        let sql = match pattern.key {
            DEFAULT_SLOTS => "SELECT '', revision FROM node_slot_default",
            MACHINES => {
                "SELECT m.id, COALESCE(s.revision,0) FROM (SELECT DISTINCT machine_id AS id FROM worker_machine_members) m \
                 LEFT JOIN worker_settings s ON s.kind='machine' AND s.id=m.id ORDER BY m.id"
            }
            _ => {
                "SELECT n.node_id::text, COALESCE(s.revision,0) FROM worker_machine_members n \
                 LEFT JOIN worker_settings s ON s.kind='node' AND s.id=n.node_id::text ORDER BY 1"
            }
        };
        let rows: Vec<(String, i64)> = sqlx::query_as(sql).fetch_all(self.pool).await?;
<<<<<<< HEAD
        Ok(rows
            .into_iter()
            .map(|(id, revision)| Unit {
                id: encode_segment(&id),
                revision: revision.to_string(),
            })
            .collect())
=======
        if pattern.shape == Shape::Unit {
            return Ok(rows
                .into_iter()
                .map(|(_, revision)| Unit::new(pattern.key.into(), revision))
                .collect());
        }
        let mut units = vec![Unit::collection(pattern.key.into())];
        units.extend(rows.into_iter().map(|(id, revision)| {
            Unit::new(format!("{}.{}", pattern.key, encode_segment(&id)), revision)
        }));
        Ok(units)
>>>>>>> refs/remotes/central/main
    }

    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, Error> {
        let Some((kind, id)) = target(&member) else {
            return Ok(None);
        };
        let conn = &mut *self.pool.acquire().await?;
        Ok(current(conn, (kind, &id))
            .await?
            .map(|(value, revision)| Read {
                revision: revision.to_string(),
                value,
<<<<<<< HEAD
                default: None,
                parsed: None,
                problem: None,
=======
                ..Read::default()
>>>>>>> refs/remotes/central/main
            }))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let unit = request.member.key;
        let key = request.set.key.as_str();
        let (kind, id) =
            target(&request.member).ok_or_else(|| Error::Unknown(request.set.key.clone()))?;
        let raw = &request.set.expected_revision;
        let expected = raw
            .parse::<u64>()
            .ok()
            .filter(|r| r.to_string() == *raw)
            .ok_or(Error::Request(
                "expected_revision must be a decimal revision string.",
            ))?;
        let request_digest = journal::request_digest(&request);
        let mut tx = self.pool.begin().await?;
        if let Some(receipt) =
            journal::replay(&mut tx, request.set.operation_id, &request_digest).await?
        {
            return Ok(receipt);
        }
        let (before, revision) = current(&mut tx, (kind, &id))
            .await?
            .ok_or_else(|| Error::Unknown(key.into()))?;
        if revision.to_string() != *raw {
            return Err(Error::Stale {
                key: key.into(),
                unit: unit.into(),
                current_revision: revision.to_string(),
            });
        }
        let (after, change) = if kind == "default" {
            let slots = request
                .set
                .value
                .as_u64()
                .and_then(|slots| u32::try_from(slots).ok())
                .ok_or_else(|| Error::invalid(unit, "Supply the slots as an integer."))?;
            let change = Change {
                operation_id: request.set.operation_id,
                expected_revision: expected,
                label: None,
                max_agents: Some(slots),
                remove: false,
            };
            (json!(slots), change)
        } else {
            let after = aq_settings::merged(&request, &before, false)?;
            let entry: Entry = serde_json::from_value(after.clone())
                .map_err(|error| Error::invalid(unit, error.to_string()))?;
            let change = Change {
                operation_id: request.set.operation_id,
                expected_revision: expected,
                label: entry.label,
                max_agents: entry.max_agents,
                remove: entry.removed,
            };
            (after, change)
        };
        let changed = changed_fields(unit, &before, &after);
        aq_settings::authorize_changes(request.actor.caller, Class::Global, None, &changed)?;
        let actor = request.actor.on_behalf_of.unwrap_or(request.actor.id);
        let saved = management::apply(&mut tx, actor, (kind, &id), change)
            .await
            .map_err(|error| refused(&request, error))?;
        let receipt = Receipt {
            key: key.into(),
            unit: unit.into(),
            previous_revision: revision.to_string(),
            revision: saved.receipt["revision"].to_string(),
            replayed: false,
            digest: None,
        };
        let kept = journal::kept(&mut tx).await?;
        journal::record(&mut tx, &request, &request_digest, &receipt, &changed, kept).await?;
        tx.commit().await?;
        saved
            .drain(self.pool)
            .await
            .map_err(|error| refused(&request, error))?;
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_settings::resolve;

    #[test]
    fn worker_keys_name_their_store_rows() {
        let node = Uuid::new_v4();
        let key = format!("{NODES}.{node}.max_agents");
        let member = resolve(PATTERNS, &key).unwrap();
        assert_eq!(member.field, Some("max_agents"));
        assert_eq!(target(&member), Some(("node", node.to_string())));
        let machine = format!("{MACHINES}.{}", encode_segment("node:abc"));
        assert_eq!(machine, "global.workers.machines.node%3aabc");
        let member = resolve(PATTERNS, &machine).unwrap();
        assert_eq!(target(&member), Some(("machine", "node:abc".into())));
        let member = resolve(PATTERNS, DEFAULT_SLOTS).unwrap();
        assert_eq!(target(&member), Some(("default", "node-slots".into())));
        let upper = format!("{NODES}.{}", node.to_string().to_uppercase());
        assert!(resolve(PATTERNS, &upper).is_none_or(|m| target(&m).is_none()));
    }
}
