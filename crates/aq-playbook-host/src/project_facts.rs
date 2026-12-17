//! Optional project facts on work.read. Historical contracts remain accepted,
//! so already compiled playbooks continue to run without an added output field.
use crate::model::{CommandContract, Registry, Schema};
use std::collections::BTreeMap;

// The check names are passed to pull_request.await_checks unchanged. Match
// its input bounds so every value accepted in Settings can be delivered.
pub fn required_checks_schema() -> Schema {
    checks(64, 256)
}

fn checks(max_items: usize, max_length: usize) -> Schema {
    Schema::Nullable {
        inner: Box::new(Schema::Array {
            items: Box::new(Schema::string(max_length)),
            max_items,
        }),
    }
}

pub fn schema() -> Schema {
    project(required_checks_schema())
}

fn project(checks: Schema) -> Schema {
    Schema::object(BTreeMap::from([
        ("project_id".into(), Schema::string(36)),
        (
            "repository".into(),
            Schema::Nullable {
                inner: Box::new(Schema::string(1_048_576)),
            },
        ),
        ("required_checks".into(), checks),
        ("renumber_migrations".into(), Schema::Boolean),
    ]))
}

// A nullable expression cannot be passed to a command requiring an array,
// even behind a decision. Omit an unset list so the playbook can test
// existence and pass the exact typed list (including []) to await_checks.
fn read_schema() -> Schema {
    let Schema::Nullable { inner } = required_checks_schema() else {
        unreachable!()
    };
    let mut shape = project(*inner);
    if let Schema::Object { required, .. } = &mut shape {
        required.remove("required_checks");
    }
    shape
}

pub fn for_read(contract: &CommandContract, mut facts: serde_json::Value) -> serde_json::Value {
    if matches!(contract.outcomes.get("observed"), Some(Schema::Object { properties, .. }) if properties.get("project_facts")==Some(&read_schema()))
        && let Some(map) = facts.as_object_mut()
        && let Some(value) = map.get("required_checks")
        && (value.is_null() || required_checks_schema().validate(value).is_err())
    {
        map.remove("required_checks");
    }
    facts
}

pub fn extend(mut registry: Registry) -> Registry {
    if let Some(read) = registry.commands.get_mut("work.read")
        && let Some(Schema::Object { properties, .. }) = read.outcomes.get_mut("observed")
    {
        properties.insert("project_facts".into(), read_schema());
    }
    if let Some(hold) = registry.commands.get_mut("work.hold")
        && let Schema::Object { properties, .. } = &mut hold.input
    {
        properties.insert("detail".into(), Schema::string(1024));
    }
    registry
}

// Only the optional explanation differs. Never accept a change to the reason
// enum, authority, outcome or any other part of the installed contract.
pub(crate) fn hold_compatible(current: &CommandContract, proposed: &CommandContract) -> bool {
    fn legacy(mut hold: CommandContract) -> CommandContract {
        if let Schema::Object {
            properties,
            required,
        } = &mut hold.input
            && !required.contains("detail")
            && properties.get("detail") == Some(&Schema::string(1024))
        {
            properties.remove("detail");
        }
        hold
    }
    legacy(current.clone()) == legacy(proposed.clone())
}

pub fn requested(contract: &CommandContract) -> bool {
    let Some(Schema::Object { properties, .. }) = contract.outcomes.get("observed") else {
        return false;
    };
    let Some(facts) = properties.get("project_facts") else {
        return false;
    };
    // Retain the first scoped read contract for already sealed artifacts.
    facts == &read_schema() || facts == &project(checks(100_000, 1_048_576))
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
        let Schema::Object { properties, .. } =
            &registry.commands["pull_request.await_checks"].input
        else {
            panic!()
        };
        assert_eq!(
            required_checks_schema(),
            Schema::Nullable {
                inner: Box::new(properties["required"].clone())
            }
        );
        let mut historical = extended.commands["work.read"].clone();
        if let Some(Schema::Object { properties, .. }) = historical.outcomes.get_mut("observed") {
            properties.insert("project_facts".into(), project(checks(100_000, 1_048_576)));
        }
        assert!(requested(&historical));
        let old = &registry.commands["work.read"];
        let new = &extended.commands["work.read"];
        assert!(requested(new));
        for checks in [
            serde_json::Value::Null,
            serde_json::json!([]),
            serde_json::json!(["required"]),
        ] {
            let facts = serde_json::json!({"project_id":"project","repository":null,"required_checks":checks,"renumber_migrations":false});
            assert_eq!(for_read(&historical, facts.clone()), facts);
            let current = for_read(new, facts);
            assert_eq!(current.get("required_checks").is_some(), !checks.is_null());
            assert_eq!(current["required_checks"], checks);
            read_schema().validate(&current).unwrap();
        }
        assert!(
            required_checks_schema()
                .validate(&serde_json::json!(vec!["test"; 65]))
                .is_err()
        );
        assert!(
            required_checks_schema()
                .validate(&serde_json::json!(["x".repeat(257)]))
                .is_err()
        );
        assert!(!requested(old));
        assert_eq!(without_facts(new).as_ref(), Some(old));
        for host in [&registry, &extended] {
            assert!(crate::accepts_command(host, old));
            assert!(crate::accepts_command(host, new));
            assert!(crate::accepts_command(host, &historical));
            let mut changed = extended.commands["work.hold"].clone();
            assert!(crate::accepts_command(
                host,
                &registry.commands["work.hold"]
            ));
            assert!(crate::accepts_command(host, &changed));
            changed.deadline_ms += 1;
            assert!(!crate::accepts_command(host, &changed));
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
