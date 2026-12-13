//! Optional project facts on work.read. Historical contracts remain accepted,
//! so already compiled playbooks continue to run without an added output field.
use crate::model::{CommandContract, Registry, Schema};
use std::collections::BTreeMap;

// The engine's schema grammar ceilings, not workflow policy limits.
pub fn required_checks_schema() -> Schema {
    Schema::Nullable {
        inner: Box::new(Schema::Array {
            items: Box::new(Schema::string(1_048_576)),
            max_items: 100_000,
        }),
    }
}

pub fn schema() -> Schema {
    Schema::object(BTreeMap::from([
        ("project_id".into(), Schema::string(36)),
        (
            "repository".into(),
            Schema::Nullable {
                inner: Box::new(Schema::string(1_048_576)),
            },
        ),
        ("required_checks".into(), required_checks_schema()),
        ("renumber_migrations".into(), Schema::Boolean),
    ]))
}

pub fn extend(mut registry: Registry) -> Registry {
    if let Some(read) = registry.commands.get_mut("work.read")
        && let Some(Schema::Object { properties, .. }) = read.outcomes.get_mut("observed")
    {
        properties.insert("project_facts".into(), schema());
    }
    registry
}

pub fn requested(contract: &CommandContract) -> bool {
    matches!(contract.outcomes.get("observed"), Some(Schema::Object { properties, .. }) if properties.get("project_facts") == Some(&schema()))
}

pub fn without_facts(contract: &CommandContract) -> Option<CommandContract> {
    if contract.name != "work.read" || !requested(contract) {
        return None;
    }
    let mut legacy = contract.clone();
    if let Some(Schema::Object { properties, .. }) = legacy.outcomes.get_mut("observed") {
        properties.remove("project_facts");
    }
    Some(legacy)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extends_work_read_and_keeps_historical_contracts() {
        let registry: Registry = serde_json::from_str(include_str!(
            "../../../vendor/aq-host-catalog-2.3.0/registry.json"
        ))
        .unwrap();
        let extended = extend(registry.clone());
        let old = &registry.commands["work.read"];
        let new = &extended.commands["work.read"];
        assert!(requested(new));
        assert!(!requested(old));
        assert_eq!(without_facts(new).as_ref(), Some(old));
        for host in [&registry, &extended] {
            assert!(crate::accepts_command(host, old));
            assert!(crate::accepts_command(host, new));
        }
        let mut changed = new.clone();
        changed.deadline_ms += 1;
        assert!(!crate::accepts_command(&registry, &changed));
        for checks in [
            serde_json::Value::Null,
            serde_json::json!([]),
            serde_json::json!(["correctness"]),
        ] {
            schema().validate(&serde_json::json!({"project_id":"project", "repository":null,"required_checks":checks,"renumber_migrations":false})).unwrap();
        }
    }
}
