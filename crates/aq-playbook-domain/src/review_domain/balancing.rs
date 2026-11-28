//! Host13 extends the frozen routing catalog without changing older artifacts.
use super::*;

pub(super) fn registry() -> Registry {
    let mut registry = HOST11_CATALOG.load();
    let route = registry
        .commands
        .get_mut("work.route")
        .expect("routing command");
    route.version = "1.1.0".into();
    if let Schema::Object { properties, .. } = &mut route.input {
        let integer = |maximum| Schema::Integer {
            minimum: 0,
            maximum,
        };
        let names = || Schema::Array {
            items: Box::new(Schema::string(128)),
            max_items: 16,
        };
        let properties_policy = BTreeMap::from([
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
        ]);
        properties.insert(
            "balancing".into(),
            Schema::Nullable {
                inner: Box::new(Schema::Object {
                    properties: properties_policy,
                    required: BTreeSet::new(),
                }),
            },
        );
    }
    registry
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routing_balancing_is_explicit_and_old_catalog_is_frozen() {
        let old = CatalogProfile::Host11.registry();
        let new = CatalogProfile::Host13.registry();
        let mut input = serde_json::json!({"level":"standard-high","harnesses":[],"providers":[],"prefer":[],"hold":false,"reasons":[],"classification":null,"subject":{"id":"task","revision":1}});
        assert!(old.commands["work.route"].input.validate(&input).is_ok());
        input["balancing"] = serde_json::json!({"usage_weight":3,"hard_ceiling_percent":90,"required_harnesses":["codex"]});
        assert!(new.commands["work.route"].input.validate(&input).is_ok());
        assert!(old.commands["work.route"].input.validate(&input).is_err());
        assert_eq!(new.commands["work.route"].version, "1.1.0");
        assert_eq!(
            CatalogProfile::from_number(13),
            Some(CatalogProfile::Host13)
        );
    }
}
