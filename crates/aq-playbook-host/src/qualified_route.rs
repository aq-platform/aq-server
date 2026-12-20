//! Additional artifact pin for the Host10 delivery namespace. The namespace
//! registry itself stays frozen, including the original 1.0.0 route.
use crate::model::{CommandContract, Registry, Schema};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

static HOST10: LazyLock<Registry> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../../vendor/aq-host-catalog-2.3.0/registry.json"
    ))
    .expect("vendored Host10 catalog parses")
});

/// The policy shared with the frozen Host13 work.route 1.1.0 command.
fn policy() -> BTreeMap<String, Schema> {
    let integer = |maximum| Schema::Integer {
        minimum: 0,
        maximum,
    };
    let names = || Schema::Array {
        items: Box::new(Schema::string(128)),
        max_items: 16,
    };
    BTreeMap::from([
        ("availability_weight".into(), integer(100)),
        ("usage_weight".into(), integer(100)),
        ("hard_ceiling_percent".into(), integer(100)),
        (
            "stale_after_ms".into(),
            Schema::Integer {
                minimum: 1,
                maximum: i64::MAX,
            },
        ),
        ("required_harnesses".into(), names()),
        ("required_providers".into(), names()),
    ])
}

fn route(command: &mut CommandContract, version: &str, policy: BTreeMap<String, Schema>) {
    command.version = version.into();
    let Schema::Object { properties, .. } = &mut command.input else {
        panic!("routing input must be an object");
    };
    properties.insert(
        "balancing".into(),
        Schema::Nullable {
            inner: Box::new(Schema::Object {
                properties: policy,
                required: BTreeSet::new(),
            }),
        },
    );
}

/// Build Host13's unmodified balancing contract from the Host11 route.
pub fn add_balancing(command: &mut CommandContract) {
    route(command, "1.1.0", policy());
}

fn qualification() -> Schema {
    let choices = |values: &[&str]| Schema::String {
        max_length: values.iter().map(|s| s.len()).max().unwrap(),
        values: values.iter().map(|s| (*s).into()).collect(),
    };
    // The bounded model has no regex or uniqueItems. The routing adapter
    // enforces both for capability identifiers before writing a route.
    Schema::object(BTreeMap::from([
        (
            "risk".into(),
            choices(&["low", "medium", "high", "very_high"]),
        ),
        (
            "locality".into(),
            choices(&["balanced", "prefer_local", "local_only"]),
        ),
        (
            "capabilities".into(),
            Schema::Array {
                items: Box::new(Schema::string(32)),
                max_items: 12,
            },
        ),
    ]))
}

/// Opt in at compile time by replacing just the artifact's work.route pin.
pub fn contract() -> &'static CommandContract {
    static CONTRACT: LazyLock<CommandContract> = LazyLock::new(|| {
        let mut fields = policy();
        fields.insert("qualification".into(), qualification());
        let mut command = HOST10.commands["work.route"].clone();
        route(&mut command, "1.2.0", fields);
        command
    });
    &CONTRACT
}

/// Additional plugin commands are independent. Require every frozen Host10
/// command and event, and compare the entire alternative contract.
pub fn accepts(registry: &Registry, candidate: &CommandContract) -> bool {
    candidate == contract()
        && HOST10
            .commands
            .iter()
            .all(|(n, c)| registry.commands.get(n) == Some(c))
        && HOST10
            .events
            .iter()
            .all(|(n, e)| registry.events.get(n) == Some(e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{accepts_base, accepts_command};
    use serde_json::json;

    #[test]
    fn qualified_route_is_an_exact_additional_host10_pin() {
        let old = &HOST10.commands["work.route"];
        let new = contract();
        assert_eq!(
            new.fingerprint().unwrap(),
            "sha256:a79214fcf9e951a654f0a6e0806a94822d490065f7b3fba269a4c140b7223e2e"
        );
        assert_eq!(old.version, "1.0.0");
        let mut artifact = HOST10.clone();
        artifact.commands.insert("work.route".into(), new.clone());
        assert!(accepts_base(&HOST10, &artifact));
        assert!(accepts_base(&HOST10, &HOST10));
        let mut changed = new.clone();
        changed.deadline_ms += 1;
        assert!(!accepts_command(&HOST10, &changed));
        changed = old.clone();
        changed.version = new.version.clone();
        assert!(!accepts_command(&HOST10, &changed));
        let mut partial = HOST10.clone();
        partial.commands.remove("branch.publish");
        assert!(!accepts_command(&partial, new));
        let mut altered = HOST10.clone();
        altered.events.remove("aq.work.result_ready");
        assert!(!accepts_command(&altered, new));
    }

    #[test]
    fn bounded_qualification_requires_all_three_fields_when_supplied() {
        let mut input = json!({"level":"standard-high","harnesses":[],"providers":[],"prefer":[],
            "hold":false,"reasons":[],"classification":null,"subject":{"id":"task","revision":1}});
        let schema = &contract().input;
        schema.validate_definition().unwrap();
        schema.validate(&input).unwrap();
        input["balancing"] = json!({"required_harnesses":["opencode"]});
        schema.validate(&input).unwrap();
        let qualified =
            json!({"risk":"very_high","locality":"prefer_local","capabilities":["pg17"]});
        input["balancing"]["qualification"] = qualified.clone();
        schema.validate(&input).unwrap();
        assert!(
            HOST10.commands["work.route"]
                .input
                .validate(&input)
                .is_err()
        );
        for missing in ["risk", "locality", "capabilities"] {
            let mut incomplete = qualified.clone();
            incomplete.as_object_mut().unwrap().remove(missing);
            input["balancing"]["qualification"] = incomplete;
            assert!(schema.validate(&input).is_err());
        }
        for (field, value) in [
            ("risk", json!("unsafe")),
            ("locality", json!("remote")),
            ("capabilities", json!(vec!["git"; 13])),
            ("capabilities", json!(["a".repeat(33)])),
            ("unexpected", json!(true)),
        ] {
            input["balancing"]["qualification"] = qualified.clone();
            input["balancing"]["qualification"][field] = value;
            assert!(schema.validate(&input).is_err());
        }
    }
}
