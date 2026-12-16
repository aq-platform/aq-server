//! Role, intelligence and environment field schemas for project settings.
use aq_profiles::roles::Snapshot;
use aq_settings::{Error, Problem, encode_segment};
use serde_json::{Value, json};
use std::collections::BTreeMap;
pub fn schemas(value: &Value, snapshot: Option<&Snapshot>) -> BTreeMap<String, Value> {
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

pub fn validate_choices(
    unit: &str,
    value: &Value,
    snapshot: Option<&Snapshot>,
) -> Result<(), Error> {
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

pub fn reference_problem(key: &str, choice: &Value, allowed: &Value) -> Problem {
    Problem {
        key: key.into(),
        message: format!("Unknown reference {choice}. Valid IDs: {allowed}."),
    }
}
