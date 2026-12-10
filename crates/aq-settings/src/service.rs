use crate::{
    Actor, Caller, Class, Error, Key, Receipt, field_class,
    journal::{self, JOURNAL_KEY},
    key::under,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// Whether a catalog pattern names one unit or a collection of units by ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// `key.<id>`: members are created and deleted by ID.
    Collection,
    /// `key` itself is the unit.
    Unit,
}

/// One catalog entry: a collection whose children are units, or a single unit.
#[derive(Clone, Copy)]
pub struct Pattern {
    pub key: &'static str,
    pub shape: Shape,
    /// Whether keys below a unit address the fields of its object value.
    pub fields: bool,
    pub class: Class,
    pub value_type: &'static str,
    pub summary: &'static str,
    pub grammar: &'static str,
    pub replaces: Option<&'static str>,
}

impl Pattern {
    pub fn project_scoped(&self) -> bool {
        self.key.starts_with("project.<id>.")
    }

    pub fn base(&self, project: Option<Uuid>) -> String {
        match project {
            Some(project) => self.key.replacen("<id>", &project.to_string(), 1),
            None => self.key.into(),
        }
    }
}

/// A key resolved against the catalog: its unit and, below it, the field path.
#[derive(Clone, Copy)]
pub struct Member<'a> {
    pub pattern: &'static Pattern,
    pub project: Option<Uuid>,
    /// The collection member's ID; empty for a single unit.
    pub id: &'a str,
    /// The unit key.
    pub key: &'a str,
    /// The dot-separated field path below the unit, for a field key.
    pub field: Option<&'a str>,
}

/// Resolve `key` to its unit and field. `None` when no pattern has it.
pub fn resolve<'k>(patterns: &'static [Pattern], key: &'k str) -> Option<Member<'k>> {
    let project = Key::parse(key)?.project();
    patterns.iter().find_map(|pattern| {
        if pattern.project_scoped() != project.is_some() {
            return None;
        }
        let (path, base) = match pattern.key.strip_prefix("project.<id>.") {
            Some(base) => (key.splitn(3, '.').nth(2)?, base),
            None => (key, pattern.key),
        };
        let rest = path.strip_prefix(base)?;
        let base_len = key.len() - rest.len();
        let (unit_len, id, field) = match pattern.shape {
            Shape::Unit if rest.is_empty() => (base_len, "", None),
            Shape::Unit => (base_len, "", Some(rest.strip_prefix('.')?)),
            Shape::Collection => {
                let rest = rest.strip_prefix('.')?;
                let (id, field) = match rest.split_once('.') {
                    Some((id, field)) => (id, Some(field)),
                    None => (rest, None),
                };
                (base_len + 1 + id.len(), id, field)
            }
        };
        if (pattern.shape == Shape::Collection && id.is_empty())
            || field.is_some_and(|field| !pattern.fields || field.is_empty())
        {
            return None;
        }
        Some(Member {
            pattern,
            project,
            id,
            key: &key[..unit_len],
            field,
        })
    })
}

/// The value at a dot-separated field path of an object value.
pub fn field_value<'v>(value: &'v Value, path: &str) -> Option<&'v Value> {
    path.split('.').try_fold(value, |value, part| {
        value
            .as_object()?
            .get(crate::decode_segment(part)?.as_str())
    })
}

pub struct Unit {
    pub key: String,
    /// Collections have no revision.
    pub revision: Option<String>,
}

impl Unit {
    pub fn new(key: String, revision: impl ToString) -> Self {
        Self {
            key,
            revision: Some(revision.to_string()),
        }
    }

    pub fn collection(key: String) -> Self {
        Self {
            key,
            revision: None,
        }
    }
}

#[derive(Default)]
pub struct Read {
    pub revision: String,
    pub value: Value,
    /// The value used when nothing is stored, when the backend has one.
    pub default: Option<Value>,
    pub effective: Option<Value>,
    pub inherited_from: Option<String>,
    pub parsed: Option<Value>,
    pub problem: Option<String>,
    /// Schemas for specific fields, including fields whose value is absent.
    pub field_schemas: std::collections::BTreeMap<String, Value>,
}

pub struct Presence {
    pub revision: String,
    pub present: bool,
    pub state: Value,
}

pub struct Presence {
    pub revision: String,
    pub present: bool,
    pub state: Value,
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

impl WriteRequest<'_> {
    pub fn expected_revision(&self) -> Result<i64, Error> {
        self.set
            .expected_revision
            .parse::<i64>()
            .ok()
            .filter(|revision| {
                (0..i64::MAX).contains(revision)
                    && revision.to_string() == self.set.expected_revision
            })
            .ok_or(Error::Request(
                "expected_revision must be a decimal revision string.",
            ))
    }

    pub fn fence(&self, current: i64) -> Result<(), Error> {
        if self.expected_revision()? != current {
            return Err(Error::Stale {
                key: self.set.key.clone(),
                unit: self.member.key.into(),
                current_revision: current.to_string(),
            });
        }
        Ok(())
    }

    pub fn receipt(&self, revision: i64, replayed: bool) -> Receipt {
        Receipt {
            key: self.set.key.clone(),
            unit: self.member.key.into(),
            previous_revision: self.set.expected_revision.clone(),
            revision: revision.to_string(),
            replayed,
            digest: None,
        }
    }
}

/// The backend owns validation and the transaction containing the fence, replay
/// check, write and journal insert. List returns unit metadata without values;
/// read returns the whole unit, whatever field the member names.
#[async_trait]
pub trait Backend: Sync {
    fn patterns(&self) -> &'static [Pattern];
    async fn list(&self, pattern: &Pattern, project: Option<Uuid>) -> Result<Vec<Unit>, Error>;
    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, Error>;
    /// The public presence and state of a secret unit.
    async fn read_presence(&self, _member: Member<'_>) -> Result<Option<Presence>, Error> {
        Err(Error::Internal)
    }
    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error>;
    /// The class of a field key when it differs from its unit's and, for a
    /// read-only field, the command that changes it.
    fn field(&self, _member: &Member<'_>) -> Option<(Class, Option<&'static str>)> {
        None
    }
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Depth {
    #[default]
    Units,
    Fields,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct List {
    pub prefix: String,
    pub project_id: Option<Uuid>,
    pub depth: Depth,
    pub after: Option<String>,
    pub limit: Option<usize>,
}

/// The settings service over every registered backend. Each key resolves
/// against the first backend whose catalog has it.
pub struct Service<'a> {
    backends: Vec<Box<dyn Backend + Send + 'a>>,
    pool: &'a PgPool,
    global_conversation: Option<Uuid>,
}

impl<'a> Service<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self {
            backends: Vec::new(),
            pool,
            global_conversation: None,
        }
    }

    pub fn with(mut self, backend: impl Backend + Send + 'a) -> Self {
        self.backends.push(Box::new(backend));
        self
    }

    /// The global supervisor's conversation: its own `global.supervisors`
    /// entry is owner-write (design §6.3).
    pub fn global_conversation(mut self, conversation: Option<Uuid>) -> Self {
        self.global_conversation = conversation;
        self
    }

    fn member<'k>(&self, key: &'k str) -> Option<(&(dyn Backend + Send + 'a), Member<'k>)> {
        self.backends.iter().find_map(|backend| {
            resolve(backend.patterns(), key).map(|member| (backend.as_ref(), member))
        })
    }

    /// The class of any key: its unit's or the backend's for the field,
    /// unless the key is owner-write; and for a read-only field, the command
    /// that changes it.
    fn classify(&self, key: &str, fallback: Class) -> (Class, Option<&'static str>) {
        if key == JOURNAL_KEY {
            return (Class::ReadOnly, None);
        }
        let (unit, use_command) = match self.member(key) {
            Some((backend, member)) => backend
                .field(&member)
                .unwrap_or((member.pattern.class, None)),
            None => (fallback, None),
        };
        (
            field_class(key, unit, self.global_conversation),
            use_command,
        )
    }

    fn class(&self, key: &str) -> Class {
<<<<<<< HEAD
        self.classify(key, Class::Global).0
=======
        self.classify(key, fallback_class(key)).0
>>>>>>> refs/remotes/central/main
    }

    fn entry(&self, caller: Caller, pattern: &Pattern, key: &str, kind: &str) -> Option<Value> {
        let class = self.classify(key, pattern.class).0;
<<<<<<< HEAD
        let access = class.access(&Key::parse(key)?, caller);
=======
        let access = crate::scope::setting_access(class, &Key::parse(key)?, caller);
        if !access.read {
            return None;
        }
>>>>>>> refs/remotes/central/main
        let mut entry = json!({
            "key": key, "kind": kind, "class": class, "access": access,
            "type": pattern.value_type, "summary": pattern.summary,
            "schema": {"description": pattern.grammar},
        });
        if let Some(replaces) = pattern.replaces {
            entry["replaces"] = json!(replaces);
        }
        Some(entry)
    }

    async fn entries(
        &self,
        caller: Caller,
        prefix: &str,
        depth: Depth,
    ) -> Result<Vec<Value>, Error> {
        let scoped = match caller {
            Caller::ProjectSupervisor(project) => {
                let own = format!("project.{project}");
                if !(under(prefix, &own) || under(&own, prefix)) {
                    return Ok(Vec::new());
                }
                Some(project)
            }
            _ => Key::parse(prefix).and_then(|key| key.project()),
        };
        let mut entries = Vec::new();
        if scoped.is_none() && under(JOURNAL_KEY, prefix) {
            entries.push(json!({
                "key": JOURNAL_KEY, "kind": "unit", "type": "array", "class": Class::ReadOnly,
                "summary": "Applied settings changes", "revision": journal::revision(self.pool).await?,
                "access": {"read": true, "write": false},
            }));
        }
        for backend in &self.backends {
            for pattern in backend.patterns() {
<<<<<<< HEAD
                self.pattern_entries(
                    &mut entries,
                    backend.as_ref(),
                    caller,
                    pattern,
                    prefix,
                    depth,
                )
                .await?;
            }
        }
        entries.sort_unstable_by(|a, b| entry_key(a).cmp(entry_key(b)));
        Ok(entries)
    }

    /// The collection, unit and (with `depth=fields`) field entries of one pattern.
    async fn pattern_entries(
        &self,
        entries: &mut Vec<Value>,
        backend: &(dyn Backend + Send + 'a),
        caller: Caller,
        pattern: &'static Pattern,
        prefix: &str,
        depth: Depth,
    ) -> Result<(), Error> {
        {
            if !(under(pattern.key, prefix) || under(prefix, pattern.key)) {
                return Ok(());
            }
            if pattern.shape == Shape::Collection && under(pattern.key, prefix) {
                let mut collection = self
                    .entry(caller, pattern, pattern.key, "collection")
                    .ok_or(Error::Internal)?;
                collection["access"]["write"] = json!(false);
                entries.push(collection);
            }
            for unit in backend.list(pattern).await? {
                let key = pattern.unit_key(&unit.id);
                if under(&key, prefix)
                    && let Some(mut entry) = self.entry(caller, pattern, &key, "unit")
=======
                let project_pattern = pattern.project_scoped();
                if (scoped.is_some() && !project_pattern)
                    || (project_pattern && under(prefix, "global"))
>>>>>>> refs/remotes/central/main
                {
                    continue;
                }
<<<<<<< HEAD
                if depth == Depth::Fields
                    && pattern.fields
                    && pattern.class != Class::Secret
                    && (under(&key, prefix) || under(prefix, &key))
                {
                    let member = Member {
                        pattern,
                        id: &unit.id,
                        key: &key,
                        field: None,
                    };
                    let Some(read) = backend.read(member).await? else {
                        continue;
                    };
                    let mut fields = Vec::new();
                    collect_fields(&key, &read.value, &mut fields);
                    for (field, value_type) in fields {
                        if under(&field, prefix)
                            && let Some(mut entry) = self.entry(caller, pattern, &field, "field")
                        {
                            entry["type"] = json!(value_type);
                            entry["unit"] = json!(key);
                            entries.push(entry);
                        }
                    }
=======
                let base = if project_pattern && scoped.is_none() {
                    "project".into()
                } else {
                    pattern.base(scoped)
                };
                if !(under(&base, prefix) || under(prefix, &base)) {
                    continue;
                }
                for unit in backend.list(pattern, scoped).await? {
                    self.list_unit(
                        backend.as_ref(),
                        caller,
                        prefix,
                        depth,
                        pattern,
                        unit,
                        &mut entries,
                    )
                    .await?;
>>>>>>> refs/remotes/central/main
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn list_unit(
        &self,
        backend: &dyn Backend,
        caller: Caller,
        prefix: &str,
        depth: Depth,
        pattern: &Pattern,
        unit: Unit,
        entries: &mut Vec<Value>,
    ) -> Result<(), Error> {
        let key = &unit.key;
        let collection = unit.revision.is_none();
        let kind = if collection { "collection" } else { "unit" };
        let Some(mut entry) = self.entry(caller, pattern, key, kind) else {
            return Ok(());
        };
        if under(key, prefix) {
            if let Some(revision) = unit.revision {
                entry["revision"] = json!(revision);
            } else {
                entry["access"]["write"] = json!(false);
            }
            entries.push(entry);
        }
        if collection
            || depth != Depth::Fields
            || !pattern.fields
            || pattern.class == Class::Secret
            || !(under(key, prefix) || under(prefix, key))
        {
            return Ok(());
        }
        let member = resolve(backend.patterns(), key).ok_or(Error::Internal)?;
        let Some(read) = backend.read(member).await? else {
            return Ok(());
        };
        let mut fields = Vec::new();
        collect_fields(key, &read.value, &mut fields);
        for path in read.field_schemas.keys() {
            if field_value(&read.value, path).is_none() {
                fields.push((format!("{key}.{path}"), "nullable"));
            }
        }
        for (field, value_type) in fields {
            if under(&field, prefix)
                && let Some(mut entry) = self.entry(caller, pattern, &field, "field")
            {
                let path = &field[key.len() + 1..];
                entry["type"] = json!(
                    read.field_schemas
                        .get(path)
                        .and_then(|schema| schema["type"]
                            .as_str()
                            .or_else(|| schema["type"][0].as_str()))
                        .unwrap_or(value_type)
                );
                if let Some(schema) = read.field_schemas.get(path) {
                    entry["schema"] = schema.clone();
                }
                entry["unit"] = json!(key);
                entries.push(entry);
            }
        }
        Ok(())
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
        let after = &query.after;
        let mut page: Vec<_> = self
            .entries(caller, &prefix, query.depth)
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
<<<<<<< HEAD
        let (class, use_command) = self.classify(text, Class::Global);
        if matches!(caller, Caller::ProjectSupervisor(_)) {
=======
        let (class, use_command) = self.classify(text, fallback_class(text));
        let parsed = Key::parse(text);
        if let Caller::ProjectSupervisor(project) = caller
            && parsed.as_ref().and_then(Key::project) != Some(project)
        {
>>>>>>> refs/remotes/central/main
            return Err(Error::forbidden(text, class));
        }
        let key = parsed.ok_or_else(|| Error::Unknown(text.into()))?;
        let access = crate::scope::setting_access(class, &key, caller);
        if write {
            match class {
                Class::Secret => return Err(Error::Secret(text.into())),
                Class::ReadOnly => return Err(Error::read_only(text, use_command)),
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
        let access = crate::scope::setting_access(class, &parsed_key, caller);
        if key == JOURNAL_KEY {
            if after.is_some_and(|cursor| cursor <= 0) {
                return Err(Error::Request("after must be a journal entry cursor."));
            }
            return journal::page(self.pool, after, access).await;
        }
        if after.is_some() {
            return Err(Error::Request("after applies to the settings journal."));
        }
        let (backend, member) = self.member(key).ok_or_else(|| Error::Unknown(key.into()))?;
        if class == Class::Secret {
            if member.field.is_some() {
                return Err(Error::Secret(key.into()));
            }
            let read = backend
                .read_presence(member)
                .await?
                .ok_or_else(|| Error::Unknown(key.into()))?;
            return Ok(json!({
                "key": key, "revision": read.revision, "present": read.present, "state": read.state,
            }));
        }
        let unit = Member {
            field: None,
            ..member
        };
        let read = backend
            .read(unit)
            .await?
            .ok_or_else(|| Error::Unknown(key.into()))?;
        let (value, default) = match member.field {
            None => (read.value, read.default),
            Some(path) => (
                field_value(&read.value, path)
                    .cloned()
                    .or_else(|| read.field_schemas.contains_key(path).then_some(Value::Null))
                    .ok_or_else(|| Error::Unknown(key.into()))?,
                read.default
                    .as_ref()
                    .and_then(|default| field_value(default, path))
                    .cloned(),
            ),
        };
        let mut answer = json!({
            "key": key, "unit": member.key, "class": class, "access": access,
            "revision": read.revision, "value": value,
        });
        if let Some(default) = default {
            answer["default"] = default;
        }
        if let Some(path) = member.field
            && let Some(schema) = read.field_schemas.get(path)
        {
            answer["schema"] = schema.clone();
        }
        if member.field.is_none() {
            if let Some(effective) = read.effective {
                answer["effective"] = effective;
            }
            if let Some(inherited_from) = read.inherited_from {
                answer["inherited_from"] = json!(inherited_from);
            }
            if let Some(parsed) = read.parsed {
                answer["parsed"] = parsed;
            }
            if let Some(problem) = read.problem {
                answer["problem"] = json!(problem);
            }
        }
        Ok(answer)
    }

    pub async fn set(&self, actor: Actor, set: &Set, now_ms: i64) -> Result<Receipt, Error> {
        self.authorized(actor.caller, &set.key, true)?;
        if actor.caller != Caller::Owner && actor.on_behalf_of.is_none() {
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
        let (backend, member) = self
            .member(&set.key)
            .ok_or_else(|| Error::Unknown(set.key.clone()))?;
        backend
            .write(WriteRequest {
                member,
                set,
                actor,
                now_ms,
            })
            .await
    }

    pub async fn nearest(&self, caller: Caller, text: &str) -> Result<Value, Error> {
        let project_prefix = Key::parse(text)
            .and_then(|key| key.project())
            .map(|project| format!("project.{project}"));
        let entries = if let Some(prefix) = &project_prefix {
            self.entries(caller, prefix, Depth::Fields).await?
        } else {
            self.entries(caller, "", Depth::Units).await?
        };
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

/// Every field key of an object value, at every depth, with its JSON type.
pub fn collect_fields(key: &str, value: &Value, fields: &mut Vec<(String, &'static str)>) {
    let Some(object) = value.as_object() else {
        return;
    };
    for (name, value) in object {
        let field = format!("{key}.{}", crate::encode_segment(name));
        if Key::parse(&field).is_none() {
            continue;
        }
        let value_type = match value {
            Value::Null => "nullable",
            Value::Bool(_) => "boolean",
            Value::Number(number) if number.is_f64() => "number",
            Value::Number(_) => "integer",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        fields.push((field.clone(), value_type));
        collect_fields(&field, value, fields);
    }
}

fn entry_key(entry: &Value) -> &str {
    entry["key"].as_str().expect("catalog entry key")
}

fn fallback_class(key: &str) -> Class {
    if key.starts_with("project.") {
        Class::Project
    } else {
        Class::Global
    }
}
