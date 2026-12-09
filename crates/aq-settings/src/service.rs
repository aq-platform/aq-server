use crate::{
    Actor, Caller, Class, Error, Key, Receipt,
    journal::{self, JOURNAL_KEY},
    key::under,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// A catalog collection whose children are individual units.
#[derive(Clone, Copy)]
pub struct Pattern {
    pub collection: &'static str,
    pub class: Class,
    pub value_type: &'static str,
    pub summary: &'static str,
    pub grammar: &'static str,
    pub replaces: Option<&'static str>,
}

#[derive(Clone, Copy)]
pub struct Member<'a> {
    pub pattern: &'static Pattern,
    pub id: &'a str,
    pub key: &'a str,
}

pub struct Unit {
    pub id: String,
    pub revision: String,
}

pub struct Read {
    pub revision: String,
    pub value: Value,
    pub parsed: Option<Value>,
    pub problem: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Set {
    pub key: String,
    pub value: Value,
    pub expected_revision: String,
    pub operation_id: Uuid,
    pub reason: Option<String>,
}

pub struct WriteRequest<'a> {
    pub member: Member<'a>,
    pub set: &'a Set,
    pub actor: Actor,
    pub now_ms: i64,
}

/// The backend owns validation and the transaction containing the fence, replay
/// check, write and journal insert. List returns unit metadata without values.
#[async_trait]
pub trait Backend: Sync {
    fn patterns(&self) -> &'static [Pattern];
    async fn list(&self, pattern: &Pattern) -> Result<Vec<Unit>, Error>;
    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, Error>;
    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error>;
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Depth {
    #[default]
    Units,
    Fields,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct List {
    prefix: String,
    project_id: Option<Uuid>,
    #[serde(rename = "depth")]
    _depth: Depth,
    after: Option<String>,
    limit: Option<usize>,
}

pub struct Service<'a, B> {
    backend: B,
    pool: &'a PgPool,
}

impl<'a, B: Backend> Service<'a, B> {
    pub fn new(pool: &'a PgPool, backend: B) -> Self {
        Self { pool, backend }
    }

    fn member<'k>(&self, key: &'k str) -> Option<Member<'k>> {
        self.backend.patterns().iter().find_map(|pattern| {
            let id = key.strip_prefix(pattern.collection)?.strip_prefix('.')?;
            (!id.contains('.')).then_some(Member { pattern, id, key })
        })
    }

    fn class(&self, key: &str) -> Class {
        if key == JOURNAL_KEY {
            Class::ReadOnly
        } else {
            self.member(key).map_or(Class::Global, |m| m.pattern.class)
        }
    }

    async fn entries(&self, caller: Caller, prefix: &str) -> Result<Vec<Value>, Error> {
        // S1 has no project backend. Read metadata only for authorized collections.
        if matches!(caller, Caller::ProjectSupervisor(_)) {
            return Ok(Vec::new());
        }
        let mut entries = Vec::new();
        if under(JOURNAL_KEY, prefix) {
            entries.push(json!({
                "key": JOURNAL_KEY, "kind": "unit", "type": "array", "class": Class::ReadOnly,
                "summary": "Applied settings changes", "revision": journal::revision(self.pool).await?,
                "access": {"read": true, "write": false},
            }));
        }
        for pattern in self.backend.patterns() {
            if !(under(pattern.collection, prefix) || under(prefix, pattern.collection)) {
                continue;
            }
            let entry = |key: &str, kind: &str| {
                let access = pattern
                    .class
                    .access(&Key::parse(key).expect("catalog key"), caller);
                let mut entry = json!({
                    "key": key, "kind": kind, "class": pattern.class, "access": access,
                    "type": pattern.value_type, "summary": pattern.summary,
                    "schema": {"description": pattern.grammar},
                });
                if let Some(replaces) = pattern.replaces {
                    entry["replaces"] = json!(replaces);
                }
                entry
            };
            if under(pattern.collection, prefix) {
                let mut collection = entry(pattern.collection, "collection");
                collection["access"]["write"] = json!(false);
                entries.push(collection);
            }
            for unit in self.backend.list(pattern).await? {
                let key = format!("{}.{id}", pattern.collection, id = unit.id);
                if under(&key, prefix) && Key::parse(&key).is_some() {
                    let mut value = entry(&key, "unit");
                    value["revision"] = json!(unit.revision);
                    entries.push(value);
                }
            }
        }
        entries.sort_unstable_by(|a, b| entry_key(a).cmp(entry_key(b)));
        Ok(entries)
    }

    pub async fn list(&self, caller: Caller, query: &List) -> Result<Value, Error> {
        let limit = query.limit.unwrap_or(100);
        if !(1..=200).contains(&limit) {
            return Err(Error::Request("limit must be between 1 and 200."));
        }
        let prefix = match (query.project_id, query.prefix.as_str()) {
            (Some(id), "") => format!("project.{id}"),
            (Some(id), prefix) if !under(prefix, &format!("project.{id}")) => {
                return Err(Error::Request("prefix must be in project_id."));
            }
            _ => query.prefix.clone(),
        };
        if !prefix.is_empty() && prefix != "project" && Key::parse(&prefix).is_none() {
            return Err(Error::Request("prefix must end on a valid key segment."));
        }
        // Both depths list the same units in S1. Markdown has no field keys.
        let after = &query.after;
        let mut page: Vec<_> = self
            .entries(caller, &prefix)
            .await?
            .into_iter()
            .filter(|entry| {
                after
                    .as_deref()
                    .is_none_or(|after| entry_key(entry) > after)
            })
            .take(limit + 1)
            .collect();
        let next = if page.len() > limit {
            page.pop();
            page.last().map(entry_key)
        } else {
            None
        };
        Ok(json!({"entries": page, "next_after": next}))
    }

    fn authorized<'k>(&self, caller: Caller, text: &'k str, write: bool) -> Result<Key<'k>, Error> {
        let class = self.class(text);
        if matches!(caller, Caller::ProjectSupervisor(_)) {
            return Err(Error::forbidden(text, class));
        }
        let key = Key::parse(text).ok_or_else(|| Error::Unknown(text.into()))?;
        let access = class.access(&key, caller);
        if write {
            match class {
                Class::Secret => return Err(Error::Secret(text.into())),
                Class::ReadOnly => return Err(Error::ReadOnly(text.into())),
                _ => {}
            }
        }
        if !access.read || (write && !access.write) {
            return Err(Error::forbidden(text, class));
        }
        Ok(key)
    }

    pub async fn get(&self, caller: Caller, key: &str, after: Option<i64>) -> Result<Value, Error> {
        let parsed_key = self.authorized(caller, key, false)?;
        let class = self.class(key);
        let access = class.access(&parsed_key, caller);
        if key == JOURNAL_KEY {
            if after.is_some_and(|cursor| cursor <= 0) {
                return Err(Error::Request("after must be a journal entry cursor."));
            }
            return journal::page(self.pool, after, access).await;
        }
        if after.is_some() {
            return Err(Error::Request("after applies to the settings journal."));
        }
        let member = self.member(key).ok_or_else(|| Error::Unknown(key.into()))?;
        let read = self
            .backend
            .read(member)
            .await?
            .ok_or_else(|| Error::Unknown(key.into()))?;
        let mut value = json!({
            "key": key, "unit": key, "class": class, "access": access,
            "revision": read.revision, "value": read.value,
        });
        if let Some(parsed) = read.parsed {
            value["parsed"] = parsed;
        }
        if let Some(problem) = read.problem {
            value["problem"] = json!(problem);
        }
        Ok(value)
    }

    pub async fn set(&self, actor: Actor, set: &Set, now_ms: i64) -> Result<Receipt, Error> {
        self.authorized(actor.caller, &set.key, true)?;
        if actor.caller == Caller::GlobalSupervisor && actor.on_behalf_of.is_none() {
            return Err(Error::Forbidden {
                key: set.key.clone(),
                class: self.class(&set.key),
                needs: "owner",
            });
        }
        if set.operation_id.is_nil() {
            return Err(Error::Request("operation_id must be a non-nil UUID."));
        }
        if set
            .reason
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.len() > 1024)
        {
            return Err(Error::Request("reason must be between 1 and 1024 bytes."));
        }
        let member = self
            .member(&set.key)
            .ok_or_else(|| Error::Unknown(set.key.clone()))?;
        self.backend
            .write(WriteRequest {
                member,
                set,
                actor,
                now_ms,
            })
            .await
    }

    pub async fn nearest(&self, caller: Caller, text: &str) -> Result<Value, Error> {
        let entries = self.entries(caller, "").await?;
        let mut prefix = text;
        loop {
            let children: Vec<_> = entries
                .iter()
                .map(entry_key)
                .filter(|key| *key != prefix && under(key, prefix))
                .take(5)
                .collect();
            if !children.is_empty()
                || prefix.is_empty()
                || entries.iter().any(|entry| entry_key(entry) == prefix)
            {
                return Ok(json!({"prefix": prefix, "children": children}));
            }
            prefix = prefix.rsplit_once('.').map_or("", |(parent, _)| parent);
        }
    }
}

fn entry_key(entry: &Value) -> &str {
    entry["key"].as_str().expect("catalog entry key")
}
