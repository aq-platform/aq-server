#![cfg(all(feature = "scoped_playbooks", feature = "postgres-tests"))]
#[path = "../../aq-playbooks-runner/tests/fixtures/scoped_playbooks.rs"]
mod scoped;

#[test]
fn memory_and_postgres_agree_on_project_scopes() {
    let url = std::env::var("AQ_PLAYBOOKS_TEST_DATABASE_URL")
        .expect("set AQ_PLAYBOOKS_TEST_DATABASE_URL to a disposable PostgreSQL database");
    let expected = scoped::scenario(aq_playbooks_runner::MemoryStorage::default(), "scoped");
    // Exercise snapshot, protected snapshot and record storage paths.
    for (mode, store) in [
        (
            "snapshot",
            aq_playbooks_postgres::PostgresStorage::connect(&url).unwrap(),
        ),
        (
            "records",
            aq_playbooks_postgres::PostgresStorage::connect_records(&url).unwrap(),
        ),
        (
            "protected",
            aq_playbooks_postgres::PostgresStorage::connect_protected(
                &url,
                aq_playbooks_postgres::ProtectionKeyring::new(
                    "test",
                    std::collections::BTreeMap::from([("test".into(), [7; 32])]),
                )
                .unwrap(),
            )
            .unwrap(),
        ),
    ] {
        let namespace = format!("scoped_{}_{}", std::process::id(), mode);
        assert_eq!(scoped::scenario(store, &namespace), expected);
    }
}
