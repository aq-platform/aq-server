//! Host13 extends the frozen routing catalog without changing older artifacts.
use super::*;

pub(super) fn registry() -> Registry {
    let mut registry = HOST11_CATALOG.load();
    let route = registry
        .commands
        .get_mut("work.route")
        .expect("routing command");
    aq_playbook_host::qualified_route::add_balancing(route);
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
            new.commands["work.route"].fingerprint().unwrap(),
            "sha256:d73a811a6088f7a72cba20437767d4f5c36659759286d5d7405d0814b79a619d"
        );
        assert_eq!(
            CatalogProfile::from_number(13),
            Some(CatalogProfile::Host13)
        );
    }
}

#[cfg(test)]
mod qualified_route {
    use super::*;
    use aq_playbook_host::{accepts_command, qualified_route::contract};

    /// Re-seal the checked-in routing example against Host10 so manual
    /// validation exercises the same canonical bytes as an owner install.
    fn example(route: &CommandContract) -> Vec<u8> {
        let mut artifact: Artifact = serde_json::from_str(include_str!(
            "../../../../vendor/aq-playbooks-e8b8241f/crates/aq-playbooks-compiler/authoring-examples/escalate-on-judgment/previous.artifact.json"
        )).unwrap();
        let content = &mut artifact.content;
        let host = CatalogProfile::Host10.registry();
        for command in [&host.commands["work.read"], route] {
            content
                .registry
                .commands
                .insert(command.name.clone(), command.clone());
        }
        for step in content.playbook.steps.values_mut() {
            if let Operation::Invoke { command, .. } = &mut step.op {
                command.fingerprint = content.registry.commands[&command.name]
                    .fingerprint()
                    .unwrap();
            }
        }
        let sealed = Artifact::seal(artifact.content).unwrap();
        sealed.verify().unwrap();
        canonical_bytes(&sealed).unwrap()
    }

    #[test]
    fn owner_install_and_rollback_accept_only_exact_host10_route_pins() {
        let host = CatalogProfile::Host10.registry();
        let new = example(contract());
        let old = example(&host.commands["work.route"]);
        let engine = aq_playbook_host::runner::Engine::new(
            aq_playbook_host::MemoryStorage::default(),
            "route-test",
            "owner",
        )
        .unwrap();
        for bytes in [&old, &new, &old] {
            let artifact = crate::artifacts::validate(&host, bytes).unwrap();
            let playbook = &artifact.content.playbook;
            let authority = Authority {
                actor: "owner".into(),
                scope: playbook.scope.clone(),
                capabilities: playbook.required_capabilities.clone(),
            };
            engine.install(artifact.clone()).unwrap();
            engine
                .activate(&playbook.id, &artifact.digest, authority)
                .unwrap();
        }
        let mut changed = contract().clone();
        changed.deadline_ms += 1;
        assert!(crate::artifacts::validate(&host, &example(&changed)).is_err());
        for profile in [
            CatalogProfile::Host9,
            CatalogProfile::Host11,
            CatalogProfile::Host13,
        ] {
            assert!(!accepts_command(&profile.registry(), contract()));
        }
        #[cfg(feature = "project_environments")]
        assert!(!accepts_command(
            &CatalogProfile::Host12.registry(),
            contract()
        ));
    }
}
