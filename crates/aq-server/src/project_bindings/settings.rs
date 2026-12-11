//! Project binding settings use the same verification and retained mutation as project.set.
use super::{
    AppError, AppState, ProjectBinding, existing_receipt, install_profiled_policies_after_commit,
    lock_binding, mutate_locked, prepare_binding,
};
use aq_profiles::roles::Snapshot;
use aq_settings::{
    Backend, Caller, Class, Error, Member, Pattern, Problem, Read, Receipt, Shape, Unit,
    WriteRequest, authorize_changes, changed_fields, encode_segment, field_value, journal,
    merge_field,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::PgConnection;
use std::collections::BTreeMap;
use uuid::Uuid;

const BINDING: Pattern = Pattern {
    key: "project.<id>.binding",
    shape: Shape::Unit,
    fields: true,
    class: Class::Project,
    value_type: "object",
    summary: "Project execution binding",
    grammar: "Project binding object. List with depth=fields for field keys.",
    replaces: Some("project.set"),
};
const STATE: Pattern = Pattern {
    key: "project.<id>.state",
    shape: Shape::Unit,
    fields: true,
    class: Class::ReadOnly,
    value_type: "object",
    summary: "Project pause and enablement state",
    grammar: "Object containing enabled and paused. A pause includes its reason and actor.",
    replaces: None,
};

pub(crate) struct Bindings<'a>(pub &'a AppState);

#[async_trait]
impl Backend for Bindings<'_> {
    fn patterns(&self) -> &'static [Pattern] {
        &[BINDING, STATE]
    }

    async fn list(&self, pattern: &Pattern, project: Option<Uuid>) -> Result<Vec<Unit>, Error> {
        let rows: Vec<(Uuid, i64)> = sqlx::query_as(&format!(
            "SELECT project_id,revision FROM project_execution_bindings b
             WHERE ($1::uuid IS NULL OR project_id=$1) AND {}",
            super::delete::NOT_DELETED
        ))
        .bind(project)
        .fetch_all(&self.0.store.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, revision)| Unit::new(pattern.base(Some(id)), revision))
            .collect())
    }

    async fn read(&self, member: Member<'_>) -> Result<Option<Read>, Error> {
        let project = member.project.ok_or(Error::Internal)?;
        let mut conn = self.0.store.pool.acquire().await?;
        if member.pattern.key == STATE.key {
            let state: Option<(i64, Value)> = sqlx::query_as(&format!(
                "SELECT revision,jsonb_build_object('enabled',binding->'enabled','paused',paused)
                 FROM project_execution_bindings b WHERE project_id=$1 AND {}",
                super::delete::NOT_DELETED
            ))
            .bind(project)
            .fetch_optional(&mut *conn)
            .await?;
            return Ok(state.map(|(revision, value)| Read {
                revision: revision.to_string(),
                value,
                ..Read::default()
            }));
        }
        let Some((revision, value)) = current(&mut conn, project).await? else {
            return Ok(None);
        };
        let active = aq_role_settings::active_snapshot(&mut *conn)
            .await
            .map_err(role_error)?;
        Ok(Some(Read {
            revision: revision.to_string(),
            field_schemas: schemas(&value, active.as_ref().map(|active| &active.snapshot)),
            value,
            ..Read::default()
        }))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Receipt, Error> {
        let project = request.member.project.ok_or(Error::Internal)?;
        let pool = &self.0.store.pool;
        let actor = request.actor.store_actor();
        let operation = request.set.operation_id;
        let digest = journal::request_digest(&request);
        let backend_digest = digest.strip_prefix("sha256:").ok_or(Error::Internal)?;
        let mut tx = pool.begin().await?;
        journal::lock_operation(&mut tx, operation).await?;
        if let Some(receipt) = journal::replay(&mut tx, operation, &digest).await? {
            return Ok(receipt);
        }
        // A binding receipt stays replayable after its journal row rolls off.
        if let Some(saved) = existing_receipt(&mut *tx, actor, operation, backend_digest)
            .await
            .map_err(|error| match error {
                AppError::Conflict(_) => Error::Conflict(operation),
                _ => Error::Internal,
            })?
        {
            let revision = saved["record"]["revision"]
                .as_i64()
                .ok_or(Error::Internal)?;
            return Ok(request.receipt(revision, true));
        }

        let current = current(&mut tx, project).await?;
        let revision = current.as_ref().map_or(0, |(revision, _)| *revision);
        request.fence(revision)?;
        if current.is_none() && matches!(request.actor.caller, Caller::ProjectSupervisor(_)) {
            return Err(Error::forbidden(&request.set.key, Class::Project));
        }
        let before = current.map(|(_, value)| value);
        let active = aq_role_settings::active_snapshot(&mut *tx)
            .await
            .map_err(role_error)?;
        let snapshot = active.as_ref().map(|active| &active.snapshot);
        let (binding, changed) = replacement(&request, before.as_ref(), snapshot)?;
        let observation = prepare_binding(self.0, &mut tx, &binding)
            .await
            .map_err(|error| binding_error(&request, error))?;

        lock_binding(&mut tx)
            .await
            .map_err(|error| binding_error(&request, error))?;
        let current_revision = sqlx::query_scalar::<_, i64>(
            "SELECT revision FROM project_execution_bindings WHERE project_id=$1",
        )
        .bind(project)
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or(0);
        request.fence(current_revision)?;
        mutate_locked(
            self.0,
            &mut tx,
            actor,
            project,
            operation,
            revision as u64,
            backend_digest,
            Some((binding, observation)),
            false,
        )
        .await
        .map_err(|error| binding_error(&request, error))?;
        let receipt = request.receipt(revision + 1, false);
        journal::record_project(&mut tx, &request, &digest, &receipt, &changed).await?;
        tx.commit().await?;
        install_profiled_policies_after_commit(self.0).await;
        Ok(receipt)
    }
}

async fn current(conn: &mut PgConnection, project: Uuid) -> Result<Option<(i64, Value)>, Error> {
    let row: Option<(i64, Value)> = sqlx::query_as(&format!(
        "SELECT revision,binding FROM project_execution_bindings b
         WHERE project_id=$1 AND {}",
        super::delete::NOT_DELETED
    ))
    .bind(project)
    .fetch_optional(conn)
    .await?;
    row.map(|(revision, value)| {
        let binding: ProjectBinding = serde_json::from_value(value).map_err(|_| Error::Internal)?;
        Ok((revision, binding_value(&binding)))
    })
    .transpose()
}

// Keep optional fields addressable even when the legacy serialization omits them.
fn binding_value(binding: &ProjectBinding) -> Value {
    let mut value = json!(binding);
    value["role_notes"] = json!(binding.role_notes);
    value["allow_enrolled_nodes"] = json!(binding.allow_enrolled_nodes);
    value["publication"] = json!(binding.publication);
    #[cfg(feature = "project_environments")]
    {
        value["default_environment"] = json!(binding.default_environment);
    }
    value
}

fn schemas(value: &Value, snapshot: Option<&Snapshot>) -> BTreeMap<String, Value> {
    let roles: Vec<_> = snapshot
        .into_iter()
        .flat_map(Snapshot::roles)
        .map(|role| &role.id)
        .collect();
    let levels: Vec<_> = snapshot
        .into_iter()
        .flat_map(Snapshot::intelligence_profiles)
        .map(|level| &level.id)
        .collect();
    let mut schemas = BTreeMap::from([
        ("default_role".into(), json!({"type":"string","enum":roles})),
        (
            "default_intelligence".into(),
            json!({"type":"string","enum":levels}),
        ),
        (
            "role_notes".into(),
            json!({"type":"object","propertyNames":{"enum":roles},"additionalProperties":{"type":"string"}}),
        ),
    ]);
    for role in roles {
        schemas.insert(
            format!("role_notes.{}", encode_segment(role)),
            json!({"type":["string","null"]}),
        );
    }
    if value.get("default_environment").is_some() {
        let mut choices = value["allowed_environments"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        choices.push(Value::Null);
        schemas.insert(
            "default_environment".into(),
            json!({"type":["string","null"],"enum":choices}),
        );
    }
    schemas
}

fn replacement(
    request: &WriteRequest<'_>,
    before: Option<&Value>,
    snapshot: Option<&Snapshot>,
) -> Result<(ProjectBinding, Vec<String>), Error> {
    let unit = request.member.key;
    let key = &request.set.key;
    let after = match request.member.field {
        None => request.set.value.clone(),
        Some(path) => {
            let mut after = before.cloned().ok_or_else(|| Error::Unknown(key.clone()))?;
            if field_value(&after, path).is_none() && !path.starts_with("role_notes.") {
                return Err(Error::Unknown(key.clone()));
            }
            if !merge_field(
                &mut after,
                &path.split('.').collect::<Vec<_>>(),
                request.set.value.clone(),
            ) {
                return Err(Error::Unknown(key.clone()));
            }
            if let Some(role) = path.strip_prefix("role_notes.")
                && request.set.value.is_null()
            {
                let role =
                    aq_settings::decode_segment(role).ok_or_else(|| Error::Unknown(key.clone()))?;
                if snapshot.and_then(|snapshot| snapshot.role(&role)).is_none() {
                    let allowed = &schemas(&after, snapshot)["role_notes"]["propertyNames"]["enum"];
                    return Err(Error::Invalid(vec![reference_problem(
                        key,
                        &json!(role),
                        allowed,
                    )]));
                }
                after["role_notes"]
                    .as_object_mut()
                    .ok_or(Error::Internal)?
                    .remove(&role);
            }
            after
        }
    };
    let binding: ProjectBinding =
        serde_json::from_value(after).map_err(|error| Error::invalid(key, error.to_string()))?;
    let after = binding_value(&binding);
    let changed = changed_fields(unit, before.unwrap_or(&Value::Null), &after);
    if before.is_some() {
        authorize_changes(request.actor.caller, Class::Project, None, &changed)?;
    }
    if Some(binding.project_id) != request.member.project {
        return Err(Error::invalid(
            &format!("{unit}.project_id"),
            "Use the project ID in the key.",
        ));
    }
    validate_choices(unit, &after, snapshot)?;
    Ok((binding, changed))
}

fn validate_choices(unit: &str, value: &Value, snapshot: Option<&Snapshot>) -> Result<(), Error> {
    let mut problems = Vec::new();
    let schemas = schemas(value, snapshot);
    let mut check = |field: &str, choice: &Value, allowed: &Value| {
        if allowed.as_array().is_some_and(|ids| !ids.contains(choice)) {
            problems.push(reference_problem(
                &format!("{unit}.{field}"),
                choice,
                allowed,
            ));
        }
    };
    for field in [
        "default_role",
        "default_intelligence",
        "default_environment",
    ] {
        if let Some(schema) = schemas.get(field) {
            check(field, &value[field], &schema["enum"]);
        }
    }
    if let Some(notes) = value["role_notes"].as_object() {
        for role in notes.keys() {
            check(
                &format!("role_notes.{}", encode_segment(role)),
                &json!(role),
                &schemas["role_notes"]["propertyNames"]["enum"],
            );
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(Error::Invalid(problems))
    }
}

fn reference_problem(key: &str, choice: &Value, allowed: &Value) -> Problem {
    Problem {
        key: key.into(),
        message: format!("Unknown reference {choice}. Valid IDs: {allowed}."),
    }
}

fn role_error(error: aq_role_settings::Error) -> Error {
    tracing::error!(%error, "project settings role snapshot");
    Error::Internal
}

fn binding_error(request: &WriteRequest<'_>, error: AppError) -> Error {
    match error {
        AppError::BadRequest(message) | AppError::Conflict(message) => {
            let key = match message.split_once(": ") {
                Some((field @ ("default_role" | "default_intelligence" | "role_notes"), _)) => {
                    format!("{}.{field}", request.member.key)
                }
                _ => request.set.key.clone(),
            };
            Error::invalid(&key, message)
        }
        AppError::NotFound(_) => Error::Unknown(request.set.key.clone()),
        _ => Error::Internal,
    }
}
