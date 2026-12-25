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
    with_check_wait(with_limits(project(required_checks_schema())))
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

/// The delivery limits (`max_returns`, `max_check_runs`) added to `shape`; 0
/// means the limit is off.
fn with_limits(mut shape: Schema) -> Schema {
    if let Schema::Object {
        properties,
        required,
    } = &mut shape
    {
        for limit in ["max_returns", "max_check_runs"] {
            let count = Schema::Integer {
                minimum: 0,
                maximum: i64::MAX,
            };
            properties.insert(limit.into(), count);
            required.insert(limit.into());
        }
    }
    shape
}

/// `longest_check_wait_ms` (Settings `delivery-limits`) added to `shape`, in
/// the bounds of `pull_request.await_checks`'s `deadline_ms`, so a playbook
/// passes it on unchanged.
fn with_check_wait(mut shape: Schema) -> Schema {
    if let Schema::Object {
        properties,
        required,
    } = &mut shape
    {
        let wait = Schema::Integer {
            minimum: 1000,
            maximum: 604_800_000,
        };
        properties.insert("longest_check_wait_ms".into(), wait);
        required.insert("longest_check_wait_ms".into());
    }
    shape
}

// A nullable expression cannot be passed to a command requiring an array,
// even behind a decision. Omit an unset list so the playbook can test
// existence and pass the exact typed list (including []) to await_checks.
fn read_schema() -> Schema {
    with_check_wait(read_schema_without_check_wait())
}

/// The read sealed before `longest_check_wait_ms`, which an installed
/// playbook keeps until it is compiled again.
fn read_schema_without_check_wait() -> Schema {
    with_limits(read_schema_without_limits())
}

/// The read sealed before the delivery limits, which the installed delivery
/// playbook keeps until it is compiled again.
fn read_schema_without_limits() -> Schema {
    let Schema::Nullable { inner } = required_checks_schema() else {
        unreachable!()
    };
    let mut shape = project(*inner);
    if let Schema::Object { required, .. } = &mut shape {
        required.remove("required_checks");
    }
    shape
}

/// `facts` in the shape `contract` sealed: only the facts it names, and no
/// check list where it may be absent and is unset or outside the host limits.
pub fn for_read(contract: &CommandContract, mut facts: serde_json::Value) -> serde_json::Value {
    let Some(Schema::Object { properties, .. }) = contract.outcomes.get("observed") else {
        return facts;
    };
    let Some(Schema::Object {
        properties: named,
        required,
    }) = properties.get("project_facts")
    else {
        return facts;
    };
    if let Some(map) = facts.as_object_mut() {
        map.retain(|fact, _| named.contains_key(fact));
        if !required.contains("required_checks")
            && map.get("required_checks").is_some_and(|value| {
                value.is_null() || required_checks_schema().validate(value).is_err()
            })
        {
            map.remove("required_checks");
        }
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
    without_detail(current.clone()) == without_detail(proposed.clone())
}

/// `work.hold` without the optional `detail` [`extend`] adds.
pub(crate) fn without_detail(mut hold: CommandContract) -> CommandContract {
    if hold.name == "work.hold"
        && let Schema::Object {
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

pub fn requested(contract: &CommandContract) -> bool {
    let Some(Schema::Object { properties, .. }) = contract.outcomes.get("observed") else {
        return false;
    };
    let Some(facts) = properties.get("project_facts") else {
        return false;
    };
    // Retain the first scoped read contract for already sealed artifacts.
    facts == &read_schema()
        || facts == &read_schema_without_check_wait()
        || facts == &read_schema_without_limits()
        || facts == &project(checks(100_000, 1_048_576))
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
            let unlimited = serde_json::json!({"project_id":"project","repository":null,"required_checks":checks,"renumber_migrations":false});
            let mut facts = unlimited.clone();
            facts["max_returns"] = serde_json::json!(3);
            facts["max_check_runs"] = serde_json::json!(0);
            facts["longest_check_wait_ms"] = serde_json::json!(3_600_000);
            assert_eq!(for_read(&historical, facts.clone()), unlimited);
            let current = for_read(new, facts);
            assert_eq!(current.get("required_checks").is_some(), !checks.is_null());
            assert_eq!(current["required_checks"], checks);
            assert_eq!(
                (&current["max_returns"], &current["max_check_runs"]),
                (&serde_json::json!(3), &serde_json::json!(0))
            );
            assert_eq!(current["longest_check_wait_ms"], 3_600_000);
            read_schema().validate(&current).unwrap();
            // A read sealed before the check wait, or before the limits, gets
            // its own shape.
            for (shape, limits) in [
                (read_schema_without_check_wait(), true),
                (read_schema_without_limits(), false),
            ] {
                let mut sealed = new.clone();
                if let Some(Schema::Object { properties, .. }) = sealed.outcomes.get_mut("observed")
                {
                    properties.insert("project_facts".into(), shape.clone());
                }
                assert!(requested(&sealed));
                assert!(crate::accepts_command(&extended, &sealed));
                let read = for_read(&sealed, current.clone());
                assert!(read.get("longest_check_wait_ms").is_none());
                assert_eq!(read.get("max_returns").is_some(), limits);
                assert_eq!(read.get("max_check_runs").is_some(), limits);
                shape.validate(&read).unwrap();
            }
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
            schema().validate(&serde_json::json!({"project_id":"project", "repository":null,"required_checks":checks,"renumber_migrations":false,"max_returns":3,"max_check_runs":5,"longest_check_wait_ms":3_600_000})).unwrap();
        }
    }
}
