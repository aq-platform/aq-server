#[allow(dead_code)]
#[path = "fixtures/scoped_playbooks.rs"]
mod scoped;

#[cfg(feature = "scoped_playbooks")]
#[test]
fn exact_project_scopes_in_memory() {
    scoped::scenario(aq_playbooks_runner::MemoryStorage::default(), "scoped");
}

#[cfg(not(feature = "scoped_playbooks"))]
#[test]
fn legacy_scope_valid_and_project_uuid_artifacts_disabled_by_default() {
    assert!(
        aq_playbooks_model::Artifact::seal(scoped::content("project"))
            .unwrap()
            .verify()
            .is_ok()
    );
    assert!(
        aq_playbooks_model::Artifact::seal(scoped::content(scoped::A))
            .unwrap()
            .verify()
            .is_err()
    );
    assert!(!aq_playbooks_model::scope_allowed(
        &scoped::contract().scopes,
        scoped::A
    ));
}
