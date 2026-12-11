//! The settings command backend for the role store: the three document
//! collections and every Settings value (design §3.1).
use super::{
    mutation::{self, ApplyError, Operation},
    values::{self, GROUPS, Group},
    *,
};
use aq_settings::{
    Backend, Class, Member, Pattern, Read, Shape, Unit, WriteRequest, changed_fields, journal,
};
use async_trait::async_trait;
use serde_json::Value;
use std::{result::Result, sync::LazyLock};

const PATTERNS: &[(Kind, Pattern)] = &[
    (
        Kind::Intelligence,
        pattern(
            "global.intelligence.profiles",
            "Intelligence level: candidates and selection overrides",
            Some("intelligence.list"),
        ),
    ),
    (
        Kind::Role,
        pattern("global.roles", "Role: agent instructions and grants", None),
    ),
    (
        Kind::Execution,
        pattern(
            "global.execution.profiles",
            "Execution profile: harness and runtime configuration",
            None,
        ),
    ),
];

const fn pattern(
    collection: &'static str,
    summary: &'static str,
    replaces: Option<&'static str>,
) -> Pattern {
    Pattern {
        key: collection,
        shape: Shape::Collection,
        fields: false,
        class: Class::Global,
        value_type: "markdown_document",
        summary,
        replaces,
        grammar: "Profile Markdown grammar in crates/aq-profiles/README.md",
    }
}

impl values::Spec {
    fn pattern(&self) -> Pattern {
        let (value_type, fields, grammar) = match self.group {
            group if group.document() => (
                "markdown_document",
                false,
                "Markdown text; the empty text means the built-in default",
            ),
            Group::Snapshot => ("object", true, "Read-only; changes with every profile set"),
            group if group.partial() => (
                "object",
                true,
                "Object; a unit set merges the fields it states. List with depth=fields for the field keys",
            ),
            _ => (
                "object",
                true,
                "Object; a unit set replaces every field. List with depth=fields for the field keys",
            ),
        };
        Pattern {
            key: self.key,
            shape: Shape::Unit,
            fields,
            class: match self.group {
                Group::Snapshot => Class::ReadOnly,
                _ => Class::Global,
            },
            value_type,
            summary: self.summary,
            grammar,
            replaces: self.replaces,
        }
    }
}

/// The document collections, then every value unit, in one catalog.
static CATALOG: LazyLock<Vec<Pattern>> = LazyLock::new(|| {
    PATTERNS
        .iter()
        .map(|(_, pattern)| *pattern)
        .chain(GROUPS.iter().map(values::Spec::pattern))
        .collect()
});

/// The settings catalog of the role store.
pub fn catalog() -> &'static [Pattern] {
    CATALOG.as_slice()
}

enum Target {
    Documents(Kind),
    Value(Group),
}

fn target(pattern: &Pattern) -> Target {
    if let Some((kind, _)) = PATTERNS.iter().find(|(_, p)| p.key == pattern.key) {
        return Target::Documents(*kind);
    }
    let spec = GROUPS
        .iter()
        .find(|spec| spec.key == pattern.key)
        .expect("role store settings pattern");
    Target::Value(spec.group)
}

fn kind(pattern: &Pattern) -> Kind {
    match target(pattern) {
        Target::Documents(kind) => kind,
        Target::Value(_) => unreachable!("a value unit is not a document collection"),
    }
}

/// The owner route whose saves author a playbook, for the unit `key`.
pub fn owner_path(key: &str) -> Option<&'static str> {
    GROUPS
        .iter()
        .find(|spec| spec.key == key)
        .and_then(|spec| spec.path)
}

pub struct RoleStore<'a> {
    pool: &'a PgPool,
    references: References,
}

impl<'a> RoleStore<'a> {
    pub fn new(pool: &'a PgPool, references: References) -> Self {
        Self { pool, references }
    }
}

#[async_trait]
impl Backend for RoleStore<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        catalog()
    }

    async fn list(
        &self,
        pattern: &Pattern,
        _project: Option<Uuid>,
    ) -> Result<Vec<Unit>, aq_settings::Error> {
        if let Target::Value(group) = target(pattern) {
            let conn = &mut *self.pool.acquire().await?;
            let state = read_settings(conn, Lock::None)
                .await
                .map_err(|e| store_error(pattern.key, e))?;
            let (_, revision) = values::read_group(conn, &state, group)
                .await
                .map_err(|e| store_error(pattern.key, e))?;
            return Ok(vec![Unit::new(pattern.key.into(), revision)]);
        }
        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT id,revision FROM role_documents WHERE kind=$1 ORDER BY id")
                .bind(kind_name(kind(pattern)))
                .fetch_all(self.pool)
                .await?;
        let mut units = vec![Unit::collection(pattern.key.into())];
        units.extend(
            rows.into_iter()
                .map(|(id, revision)| Unit::new(format!("{}.{id}", pattern.key), revision)),
        );
        Ok(units)
    }

    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, aq_settings::Error> {
        let key = member.key;
        if let Target::Value(group) = target(member.pattern) {
            let conn = &mut *self.pool.acquire().await?;
            let state = read_settings(conn, Lock::None)
                .await
                .map_err(|e| store_error(key, e))?;
            let (value, revision) = values::read_group(conn, &state, group)
                .await
                .map_err(|e| store_error(key, e))?;
            return Ok(Some(Read {
                revision: revision.to_string(),
                value,
                default: values::default_value(group).map_err(|e| store_error(key, e))?,
                ..Read::default()
            }));
        }
        get(self.pool, kind(member.pattern), member.id)
            .await
            .map_err(|e| store_error(key, e))?
            .map(|document| {
                let (parsed, problem) =
                    crate::http::parsed(&document).map_err(|e| store_error(key, e))?;
                Ok(Read {
                    revision: document.revision.to_string(),
                    value: Value::String(document.markdown),
                    parsed: (!parsed.is_null()).then_some(parsed),
                    problem: problem.as_str().map(str::to_owned),
                    ..Read::default()
                })
            })
            .transpose()
    }

    async fn write(
        &self,
        request: WriteRequest<'_>,
    ) -> Result<aq_settings::Receipt, aq_settings::Error> {
        if let Target::Value(group) = target(request.member.pattern) {
            return self.write_value(request, group).await;
        }
        let key = request.member.key;
        let request_digest = journal::request_digest(&request);
        let mut tx = self.pool.begin().await?;
        journal::lock_operation(&mut tx, request.set.operation_id).await?;
        let state = read_settings(&mut tx, Lock::Update)
            .await
            .map_err(|e| store_error(key, e))?;
        let kept = state.limits.settings_journal_kept;
        if let Some(receipt) =
            journal::replay(&mut tx, request.set.operation_id, &request_digest).await?
        {
            return Ok(receipt);
        }
        let kind = kind(request.member.pattern);
        let id = request.member.id.to_owned();
        let change = match &request.set.value {
            Value::String(markdown) => Change::Save {
                kind,
                id,
                markdown: markdown.clone(),
            },
            Value::Null => Change::Delete { kind, id },
            _ => {
                return Err(aq_settings::Error::invalid(
                    key,
                    "Supply Markdown or null to delete the document.",
                ));
            }
        };
        let revision = expected_revision(&request)?;
        let mutation = Mutation {
            change,
            expected_revision: revision,
            operation_id: request.set.operation_id,
        };
        let writer = Writer::new(
            self.pool,
            request.actor.on_behalf_of.unwrap_or(request.actor.id),
            request.now_ms,
        );
        let operation = Operation::new(writer, &mutation, Some(request_digest.clone()))
            .map_err(|e| store_error(key, e))?;
        let applied = mutation::apply_locked(&mut tx, state, &operation, Some(self.references))
            .await
            .map_err(|error| apply_error(&request, error))?;
        let receipt = aq_settings::Receipt {
            key: key.into(),
            unit: key.into(),
            previous_revision: revision.to_string(),
            revision: applied.receipt.revision.to_string(),
            digest: Some(applied.receipt.digest),
            replayed: applied.replayed,
        };
        if !applied.replayed {
            let changed = if applied.changed {
                vec![key.to_owned()]
            } else {
                Vec::new()
            };
            journal::record(&mut tx, &request, &request_digest, &receipt, &changed, kept).await?;
        }
        tx.commit().await?;
        Ok(receipt)
    }
}

impl RoleStore<'_> {
    /// A unit or field set of a Settings value: fence, field merge, the
    /// caller's write check on every changed field, validation naming every
    /// bad field, then the same save as the owner route, all in one
    /// transaction with the journal row.
    async fn write_value(
        &self,
        request: WriteRequest<'_>,
        group: Group,
    ) -> Result<aq_settings::Receipt, aq_settings::Error> {
        let unit = request.member.key;
        let key = request.set.key.as_str();
        let request_digest = journal::request_digest(&request);
        let mut tx = self.pool.begin().await?;
        journal::lock_operation(&mut tx, request.set.operation_id).await?;
        let state = read_settings(&mut tx, Lock::Update)
            .await
            .map_err(|e| store_error(unit, e))?;
        let kept = state.limits.settings_journal_kept;
        if let Some(receipt) =
            journal::replay(&mut tx, request.set.operation_id, &request_digest).await?
        {
            return Ok(receipt);
        }
        let revision = expected_revision(&request)?;
        let (before, current) = values::read_group(&mut tx, &state, group)
            .await
            .map_err(|e| store_error(unit, e))?;
        if revision != current {
            return Err(aq_settings::Error::Stale {
                key: key.into(),
                unit: unit.into(),
                current_revision: current.to_string(),
            });
        }
        let value = request.set.value.clone();
        let after = match request.member.field {
            Some(path) => {
                if aq_settings::field_value(&before, path).is_none() {
                    return Err(aq_settings::Error::Unknown(key.into()));
                }
                let mut after = before.clone();
                let parts: Vec<&str> = path.split('.').collect();
                aq_settings::merge_field(&mut after, &parts, value);
                after
            }
            None if group.document() => value,
            None => match (value, group.partial()) {
                (Value::Object(stated), true) => {
                    let mut after = before.clone();
                    if let Value::Object(fields) = &mut after {
                        fields.extend(stated);
                    }
                    after
                }
                (value @ Value::Object(_), false) => value,
                _ => {
                    return Err(aq_settings::Error::invalid(
                        unit,
                        "Supply an object with the unit's fields, or set one field by its key.",
                    ));
                }
            },
        };
        let changed = changed_fields(unit, &before, &after);
        aq_settings::authorize_changes(
            request.actor.caller,
            request.member.pattern.class,
            None,
            &changed,
        )?;
        let problems = values::problems(group, &before, &after);
        if !problems.is_empty() {
            return Err(aq_settings::Error::Invalid(problems));
        }
        let change =
            values::change_of(group, after).map_err(|m| aq_settings::Error::invalid(unit, m))?;
        let mutation = Mutation {
            change,
            expected_revision: revision,
            operation_id: request.set.operation_id,
        };
        let mut writer = Writer::new(
            self.pool,
            request.actor.on_behalf_of.unwrap_or(request.actor.id),
            request.now_ms,
        );
        if request.actor.caller != aq_settings::Caller::Owner {
            writer = writer.for_supervisor();
        }
        let operation = Operation::new(writer, &mutation, Some(request_digest.clone()))
            .map_err(|e| store_error(unit, e))?;
        let applied = mutation::apply_locked(&mut tx, state, &operation, None)
            .await
            .map_err(|error| apply_error(&request, error))?;
        let digest: Option<String> =
            sqlx::query_scalar("SELECT active_digest FROM role_settings WHERE singleton")
                .fetch_one(&mut *tx)
                .await?;
        let receipt = aq_settings::Receipt {
            key: key.into(),
            unit: unit.into(),
            previous_revision: revision.to_string(),
            revision: applied.receipt.revision.to_string(),
            digest,
            replayed: applied.replayed,
        };
        if !applied.replayed {
            journal::record(&mut tx, &request, &request_digest, &receipt, &changed, kept).await?;
        }
        tx.commit().await?;
        Ok(receipt)
    }
}

fn expected_revision(request: &WriteRequest<'_>) -> Result<i64, aq_settings::Error> {
    let raw = &request.set.expected_revision;
    raw.parse::<i64>()
        .ok()
        .filter(|r| *r >= 0 && r.to_string() == *raw)
        .ok_or(aq_settings::Error::Request(
            "expected_revision must be a decimal revision string.",
        ))
}

fn apply_error(request: &WriteRequest<'_>, error: ApplyError) -> aq_settings::Error {
    let unit = request.member.key;
    match error {
        ApplyError::Store(error) => store_error(unit, error),
        ApplyError::Stale(current) => aq_settings::Error::Stale {
            key: request.set.key.clone(),
            unit: unit.into(),
            current_revision: current.to_string(),
        },
        ApplyError::OperationConflict => aq_settings::Error::Conflict(request.set.operation_id),
        ApplyError::Forbidden(field) => aq_settings::Error::forbidden(&field, Class::OwnerWrite),
    }
}

fn store_error(key: &str, error: Error) -> aq_settings::Error {
    match error {
        Error::Invalid(message) => aq_settings::Error::invalid(key, message),
        Error::Problems(problems) => aq_settings::Error::Invalid(
            problems
                .into_iter()
                .map(|p| aq_settings::Problem {
                    key: key.into(),
                    message: p.to_string(),
                })
                .collect(),
        ),
        Error::NotFound(_) => aq_settings::Error::Unknown(key.into()),
        Error::Forbidden(field) => aq_settings::Error::forbidden(&field, Class::OwnerWrite),
        error => {
            tracing::error!(%error, "role document settings backend");
            aq_settings::Error::Internal
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_settings::{Caller, resolve};
    use serde_json::json;

    fn unit(key: &str) -> bool {
        resolve(catalog(), key).is_some_and(|m| m.key == key && m.field.is_none())
    }

    /// Every role-store route and document kind has a key, and every value
    /// group a unit (the `Change` match in `values::group_of` is exhaustive).
    #[test]
    fn every_role_store_route_and_document_kind_has_a_key() {
        let http = include_str!("../http.rs");
        let paths: Vec<_> = http
            .split(".route(")
            .skip(1)
            .filter_map(|route| route.trim_start().strip_prefix('"')?.split_once('"'))
            .map(|(path, _)| path)
            .collect();
        assert!(paths.len() >= 18, "{paths:?}");
        for path in paths {
            let segment = path.trim_start_matches("/api/settings/").split('/').next();
            let document = crate::http::KINDS
                .iter()
                .any(|(name, _)| Some(*name) == segment);
            assert!(
                document || GROUPS.iter().any(|spec| spec.path == Some(path)),
                "{path} has no settings key"
            );
        }
        for kind in [Kind::Role, Kind::Intelligence, Kind::Execution] {
            assert!(PATTERNS.iter().any(|(k, _)| *k == kind), "{kind:?}");
        }
        for spec in GROUPS {
            assert!(unit(spec.key), "{}", spec.key);
            assert_eq!(spec.group.spec().key, spec.key);
            let Some(default) = values::default_value(spec.group).unwrap() else {
                continue;
            };
            let mut fields = Vec::new();
            aq_settings::collect_fields(spec.key, &default, &mut fields);
            let leaves = |value: &Value| {
                fn count(value: &Value) -> usize {
                    value.as_object().map_or(1, |o| o.values().map(count).sum())
                }
                count(value)
            };
            if let Value::Object(_) = default {
                let listed = fields.iter().filter(|(_, t)| *t != "object").count();
                assert_eq!(listed, leaves(&default), "{}", spec.key);
                for (field, _) in fields {
                    assert!(
                        resolve(catalog(), &field).is_some_and(|m| m.key == spec.key),
                        "{field}"
                    );
                }
            }
        }
    }

    #[test]
    fn legacy_settings_commands_name_keys_the_catalog_resolves() {
        let legacy: Vec<_> = aq_command_registry::catalog()
            .into_iter()
            .filter(|c| c.name.starts_with("settings.") && c.replaced_by.is_some())
            .collect();
        assert_eq!(legacy.len(), 24);
        for command in legacy {
            let key = command.replaced_by.unwrap().key;
            assert!(unit(key), "{}: {key}", command.name);
        }
    }

    #[test]
    fn every_bad_field_is_named_with_its_range() {
        let group = Group::SupervisorLimits;
        let before = values::default_value(group).unwrap().unwrap();
        let mut after = before.clone();
        after["digest_interval_ms"] = json!(u64::MAX);
        after["inspect_actions"] = json!(0);
        after["notes_max_bytes"] = json!("many");
        let problems = values::problems(group, &before, &after);
        let named: Vec<_> = problems.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(
            named,
            [
                "global.supervisor_limits.digest_interval_ms",
                "global.supervisor_limits.inspect_actions",
                "global.supervisor_limits.notes_max_bytes",
            ]
        );
        assert!(
            problems[0].message.contains("between 0 and 604800000"),
            "{}",
            problems[0].message
        );
        assert!(problems[1].message.contains("between 1 and 10000"));

        let mut unknown = before.clone();
        unknown["surprise"] = json!(1);
        let problems = values::problems(group, &before, &unknown);
        assert_eq!(problems[0].key, "global.supervisor_limits.surprise");
        assert!(values::problems(group, &before, &before).is_empty());

        let group = Group::Node;
        let before = values::default_value(group).unwrap().unwrap();
        let mut missing = before.clone();
        missing
            .as_object_mut()
            .unwrap()
            .remove("build_cache_keys_kept");
        let problems = values::problems(group, &before, &missing);
        assert_eq!(problems[0].key, "global.node_limits.build_cache_keys_kept");
    }

    #[test]
    fn an_owner_write_change_is_found_in_a_unit_and_a_document() {
        let group = Group::SupervisorLimits;
        let before = values::default_value(group).unwrap().unwrap();
        let mut after = before.clone();
        after["digest_interval_ms"] = json!(60_000);
        assert_eq!(values::owner_write_change(group, &before, &after), None);
        after["server_deploy_enabled"] = json!(1);
        assert_eq!(
            values::owner_write_change(group, &before, &after).as_deref(),
            Some("global.supervisor_limits.server_deploy_enabled")
        );
        let changed = changed_fields(group.spec().key, &before, &after);
        assert!(
            aq_settings::authorize_changes(Caller::GlobalSupervisor, Class::Global, None, &changed)
                .is_err()
        );
        aq_settings::authorize_changes(Caller::Owner, Class::Global, None, &changed).unwrap();

        let document = Group::GlobalSupervisor;
        assert_eq!(
            values::owner_write_change(document, &json!("a"), &json!("b")).as_deref(),
            Some("global.documents.global_supervisor")
        );
        assert_eq!(
            values::owner_write_change(document, &json!("a"), &json!("a")),
            None
        );
        assert!(values::guarded(&Change::GlobalSupervisorDocument(String::new())).is_some());
        assert!(values::guarded(&Change::RoutingDocument(String::new())).is_none());
    }

    #[test]
    fn a_whole_value_becomes_the_change_the_owner_route_applies() {
        for spec in GROUPS.iter().filter(|s| s.group != Group::Snapshot) {
            let value = values::default_value(spec.group).unwrap().unwrap();
            values::check(spec.group, &value).unwrap();
            let change = values::change_of(spec.group, value).unwrap();
            assert_eq!(values::group_of(&change), Some(spec.group));
        }
    }
}
