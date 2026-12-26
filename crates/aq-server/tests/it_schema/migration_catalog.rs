#[path = "../../migration_catalog.rs"]
mod catalog;

mod installed {
    include!(concat!(env!("OUT_DIR"), "/migration_catalog.rs"));
}

use installed::{MIGRATIONS, READABLE_STATE_FORMATS, STATE_FORMAT_VERSION};

use std::path::PathBuf;

fn paths(names: &[&str]) -> Vec<PathBuf> {
    names.iter().map(PathBuf::from).collect()
}

#[test]
fn rejects_duplicate_missing_and_out_of_order_numbers() {
    for names in [
        vec!["0001_a.sql", "0001_b.sql"],
        vec!["0001_a.sql", "0003_c.sql"],
        vec!["0002_b.sql", "0001_a.sql"],
    ] {
        let error = catalog::validate(&paths(&names)).unwrap_err();
        assert!(error.contains("duplicate, missing or out-of-order"));
    }
}

#[test]
fn rejects_empty_and_noncanonical_catalogs() {
    assert!(catalog::validate(&[]).is_err());
    for name in [
        "1_a.sql",
        "0000_a.sql",
        "0001_.sql",
        "0001_B.sql",
        "0001_é.sql",
        "０００１_a.sql",
        "0001_a.sql.sql",
        "0001_a-b.sql",
        "0001_a.SQL",
    ] {
        assert!(catalog::validate(&paths(&[name])).is_err(), "{name}");
    }
}

#[test]
fn canonical_names_preserve_generated_source_bytes() {
    let entries = catalog::validate(&paths(&["0001_a_2.sql", "0002__.sql"])).unwrap();
    assert_eq!(
        catalog::rust_source(&entries),
        concat!(
            "pub(crate) const MIGRATIONS: &[(i32, &str)] = &[\n",
            "    (1, include_str!(\"0001_a_2.sql\")),\n",
            "    (2, include_str!(\"0002__.sql\")),\n",
            "];\n",
            "pub const STATE_FORMAT_VERSION: u32 = 2;\n",
            "pub const READABLE_STATE_FORMATS: &[u32] = &[1,2,];\n",
            "#[allow(dead_code)]\n",
            "pub(crate) const MIGRATION_NAMES: &[(u32, &str)] = &[\n",
            "    (1, \"a_2\"),\n",
            "    (2, \"_\"),\n",
            "];\n",
        )
    );
}

#[test]
fn directory_additions_generate_registration_and_state_formats() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join("0001_a.sql");
    std::fs::write(&first, "-- first").unwrap();
    let entries = catalog::discover(directory.path()).unwrap();
    assert_eq!(entries.len(), 1);
    // No registration edits: adding a file alone changes all derived metadata.
    let second = directory.path().join("0002_b.sql");
    std::fs::write(&second, "-- second").unwrap();
    let entries = catalog::discover(directory.path()).unwrap();
    assert_eq!(entries, vec![(1, first), (2, second.clone())]);
    let generated = catalog::rust_source(&entries);
    assert!(generated.contains(&format!(
        "(2, include_str!({:?}))",
        second.to_str().unwrap()
    )));
    assert!(generated.contains("STATE_FORMAT_VERSION: u32 = 2;"));
    assert!(generated.contains("READABLE_STATE_FORMATS: &[u32] = &[1,2,];"));
    std::fs::write(directory.path().join("0002_duplicate.sql"), "-- duplicate").unwrap();
    assert!(catalog::discover(directory.path()).is_err());
}

#[tokio::test]
async fn node_slots_135_preserves_existing_counts_at_one_and_defaults_new_nodes_to_two() {
    use aq_server::test_support::{TestDb, migrate_profile};
    use uuid::Uuid;
    let db = TestDb::create().await;
    let pool = db.pool().await;
    migrate_profile(&pool, 134).await.unwrap();
    let existing = Uuid::new_v4();
    let insert = "INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at) VALUES($1,'node',$2,'test',2,now())";
    sqlx::query(insert)
        .bind(existing)
        .bind(existing.to_string())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO worker_settings(kind,id,max_agents,revision) VALUES('node',$1,8,1)")
        .bind(existing.to_string())
        .execute(&pool)
        .await
        .unwrap();
    migrate_profile(&pool, 135).await.unwrap();
    let new = Uuid::new_v4();
    sqlx::query(insert)
        .bind(new)
        .bind(new.to_string())
        .execute(&pool)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        aq_machine_control::slots::count(&mut conn, existing)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        aq_machine_control::slots::count(&mut conn, new)
            .await
            .unwrap(),
        2
    );
}

/// Every migration is a state-format change. The updater decides whether
/// a rollback must restore the pre-update backup by comparing manifest
/// state formats, while the server refuses a database holding any
/// migration newer than it knows. Generate both from the same catalog so
/// rollback always restores data when the schema changes.
#[test]
fn state_format_is_the_latest_migration() {
    let numbers: Vec<i32> = MIGRATIONS.iter().map(|m| m.0).collect();
    let expected: Vec<i32> = (1..=numbers.len() as i32).collect();
    assert_eq!(
        numbers, expected,
        "migrations must be numbered 1, 2, 3, ... with no gaps"
    );
    let latest = *numbers.last().expect("at least one migration") as u32;
    assert_eq!(
        STATE_FORMAT_VERSION, latest,
        "STATE_FORMAT_VERSION must equal the newest migration number: every migration is a \
         state-format change. Both must be generated from the migration catalog"
    );
    assert_eq!(STATE_FORMAT_VERSION, aq_server::STATE_FORMAT_VERSION);
    assert_eq!(READABLE_STATE_FORMATS, aq_server::READABLE_STATE_FORMATS);
    assert!(READABLE_STATE_FORMATS.contains(&STATE_FORMAT_VERSION));
    for (n, sql) in MIGRATIONS {
        assert!(
            sql.contains("state_format_version") && sql.contains(&format!("'{n}'")),
            "migration {n} must set meta.state_format_version to '{n}'"
        );
    }
}

#[test]
fn catalog_contains_one_provider_records_migration() {
    assert_eq!(
        MIGRATIONS
            .iter()
            .filter(|(_, sql)| sql.contains("CREATE TABLE provider_records ("))
            .count(),
        1
    );
}

#[tokio::test]
async fn latest_observation_event_has_an_unfiltered_ordered_index() {
    let db = aq_server::test_support::TestDb::create().await;
    let store = db.store().await;
    let pool = aq_server::test_support::store_pool(&store);
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan=off")
        .execute(&mut *tx)
        .await
        .unwrap();
    let plan: serde_json::Value = sqlx::query_scalar(
        "EXPLAIN (FORMAT JSON) SELECT max(o.recorded_at_ms) FROM observation_events o WHERE o.attempt_id=$1",
    ).bind(uuid::Uuid::nil()).fetch_one(&mut *tx).await.unwrap();
    assert!(
        plan.to_string().contains("observation_attempt_last_event"),
        "{plan}"
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn delivery_holds_upgrade_from_the_previous_migration() {
    use aq_server::test_support::{TestDb, migrate_profile, migration};
    let before = migration("delivery_holds") - 1;
    let db = TestDb::create().await;
    let pool = db.pool().await;
    migrate_profile(&pool, before).await.unwrap();
    async fn version(pool: &sqlx::PgPool) -> String {
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_one(pool)
            .await
            .unwrap()
    }
    assert_eq!(version(&pool).await, before.to_string());
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT to_regclass('delivery_admission_holds') IS NOT NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    );
    migrate_profile(&pool, STATE_FORMAT_VERSION).await.unwrap();
    assert_eq!(version(&pool).await, STATE_FORMAT_VERSION.to_string());
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT tablename FROM pg_tables WHERE schemaname='public'
         AND tablename IN ('delivery_admission_holds','delivery_admission_releases','delivery_admission_withdrawals','delivery_approved_merge_dispatches')
         ORDER BY tablename",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        tables,
        [
            "delivery_admission_holds",
            "delivery_admission_releases",
            "delivery_admission_withdrawals",
            "delivery_approved_merge_dispatches"
        ]
    );
}

#[tokio::test]
async fn stall_settings_upgrade_leaves_the_toml_seed_to_the_application() {
    use aq_server::test_support::{TestDb, migrate_profile, migration};
    let stall = migration("stall_settings");
    let db = TestDb::create().await;
    let pool = db.pool().await;
    migrate_profile(&pool, stall - 1).await.unwrap();
    migrate_profile(&pool, stall).await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM stall_settings")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let store = aq_server::stall::settings::Store(pool.clone());
    store.seed(21600).await.unwrap();
    store.seed(3600).await.unwrap();
    migrate_profile(&pool, stall).await.unwrap();
    let (value, revision): (serde_json::Value, i64) =
        sqlx::query_as("SELECT value,revision FROM stall_settings WHERE singleton")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(value["harness_silence_secs"], 21600);
    assert_eq!(revision, 1);
    let version: String =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(version, stall.to_string());
}

#[tokio::test]
async fn stall_replacement_ceiling_upgrade_adds_the_default_and_keeps_the_silence_limit() {
    use aq_server::test_support::{TestDb, migrate_profile, migration};
    let ceiling = migration("stall_replacement_ceiling");
    let db = TestDb::create().await;
    let pool = db.pool().await;
    migrate_profile(&pool, ceiling - 1).await.unwrap();
    sqlx::query("INSERT INTO stall_settings(singleton,value) VALUES(true,'{\"harness_silence_secs\":21600}')")
        .execute(&pool)
        .await
        .unwrap();
    migrate_profile(&pool, ceiling).await.unwrap();
    let (value, revision): (serde_json::Value, i64) =
        sqlx::query_as("SELECT value,revision FROM stall_settings WHERE singleton")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        value,
        serde_json::json!({"harness_silence_secs": 21600, "replacement_ceiling": 1})
    );
    assert_eq!(revision, 1);
}

#[tokio::test]
async fn stopped_attempt_report_limit_upgrade_adds_the_default_and_keeps_the_other_limits() {
    use aq_server::test_support::{TestDb, migrate_profile, migration};
    let limit = migration("stopped_attempt_report_limit");
    let db = TestDb::create().await;
    let pool = db.pool().await;
    migrate_profile(&pool, limit - 1).await.unwrap();
    sqlx::query("INSERT INTO stall_settings(singleton,value) VALUES(true,'{\"harness_silence_secs\":21600,\"replacement_ceiling\":2}')")
        .execute(&pool)
        .await
        .unwrap();
    migrate_profile(&pool, limit).await.unwrap();
    let value: serde_json::Value =
        sqlx::query_scalar("SELECT value FROM stall_settings WHERE singleton")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        value,
        serde_json::json!({"harness_silence_secs": 21600, "replacement_ceiling": 2,
            "report_overdue_secs": 1800})
    );
}

#[tokio::test]
async fn execution_deadline_reports_upgrade_adds_the_notice_default_and_keeps_the_other_limits() {
    use aq_server::test_support::{TestDb, migrate_profile, migration};
    let reports = migration("execution_deadline_reports");
    let db = TestDb::create().await;
    let pool = db.pool().await;
    migrate_profile(&pool, reports - 1).await.unwrap();
    sqlx::query("INSERT INTO stall_settings(singleton,value) VALUES(true,'{\"harness_silence_secs\":21600,\"report_overdue_secs\":0}')")
        .execute(&pool)
        .await
        .unwrap();
    migrate_profile(&pool, reports).await.unwrap();
    let value: serde_json::Value =
        sqlx::query_scalar("SELECT value FROM stall_settings WHERE singleton")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        value,
        serde_json::json!({"harness_silence_secs": 21600, "report_overdue_secs": 0,
            "deadline_notice_secs": 900})
    );
}

#[tokio::test]
async fn stall_ladder_limits_upgrade_adds_the_defaults_and_keeps_stored_fields() {
    use aq_server::test_support::{TestDb, migrate_profile, migration};
    let limits = migration("stall_ladder_limits");
    let db = TestDb::create().await;
    let pool = db.pool().await;
    migrate_profile(&pool, limits - 1).await.unwrap();
    let stored = serde_json::json!({"harness_silence_secs": 21600, "replacement_ceiling": 2});
    sqlx::query("INSERT INTO stall_settings(singleton,value) VALUES(true,$1)")
        .bind(&stored)
        .execute(&pool)
        .await
        .unwrap();
    migrate_profile(&pool, limits).await.unwrap();
    let value: serde_json::Value =
        sqlx::query_scalar("SELECT value FROM stall_settings WHERE singleton")
            .fetch_one(&pool)
            .await
            .unwrap();
    let mut expected = serde_json::json!({"evidence_window_secs": 900, "grace_secs": 300,
        "nudge_limit": 2, "nudge_backoff_secs": 300, "max_deferrals": 3,
        "notify_grace_secs": 600, "stop_confirm_secs": 300, "long_check_secs": 3600});
    for (field, kept) in stored.as_object().unwrap() {
        expected[field] = kept.clone();
    }
    assert_eq!(value, expected);
}

#[tokio::test]
async fn scoped_upgrade_keeps_all_changes_in_the_store_transaction() {
    use aq_server::test_support::{TestDb, migrate_profile, migration};
    let before = migration("stall_settings") - 1;
    let db = TestDb::create().await;
    let pool = db.pool().await;
    migrate_profile(&pool, before).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    for (version, sql) in MIGRATIONS {
        if *version as u32 > before {
            sqlx::raw_sql(sql).execute(&mut *tx).await.unwrap();
        }
    }
    tx.rollback().await.unwrap();
    let state: (String, bool, bool, bool) = sqlx::query_as(
        "SELECT value, to_regclass('stall_settings') IS NULL,
          to_regclass('playbook_scoped_artifacts') IS NULL AND to_regclass('playbook_project_grants') IS NULL,
          NOT EXISTS (SELECT FROM information_schema.columns WHERE table_schema = 'public'
            AND table_name='playbook_authoring_runs' AND column_name='started_by')
         FROM meta WHERE key='state_format_version'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, (before.to_string(), true, true, true));
    migrate_profile(&pool, STATE_FORMAT_VERSION).await.unwrap();
    let last: i32 = sqlx::query_scalar("SELECT max(version) FROM schema_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(last as u32, STATE_FORMAT_VERSION);
}

#[tokio::test]
async fn results_feed_upgrade_starts_empty_and_reopens() {
    use aq_server::test_support::{TestDb, migrate_profile};
    const HIGHLIGHTS_FORMAT: u32 = 300;
    let db = TestDb::create().await;
    let pool = db.pool().await;
    // The preceding schema must still attest successfully without the new
    // profiled_result_reports index, which arrives with the highlights schema.
    migrate_profile(&pool, HIGHLIGHTS_FORMAT - 1).await.unwrap();
    migrate_profile(&pool, HIGHLIGHTS_FORMAT).await.unwrap();
    migrate_profile(&pool, HIGHLIGHTS_FORMAT).await.unwrap();
    let cards: i64 = sqlx::query_scalar("SELECT count(*) FROM result_highlights")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(cards, 0);
    // Startup must continue to attest the index used by the per-attempt feed.
    sqlx::query("DROP INDEX result_reports_supersedes")
        .execute(&pool)
        .await
        .unwrap();
    assert!(migrate_profile(&pool, HIGHLIGHTS_FORMAT).await.is_err());
}

/// Task d4894acd: source approvals committed before the refs-only record keep
/// results admitted before them publishable once the migration has run. A
/// branch change in between is not backfilled and still fences them.
#[tokio::test]
async fn source_approvals_before_the_upgrade_are_recorded_as_refs_only() {
    use aq_server::test_support::{TestDb, migrate_profile, migration};
    use serde_json::json;
    use uuid::Uuid;
    let before = migration("repository_binding_ref_changes") - 1;
    let db = TestDb::create().await;
    let pool = db.pool().await;
    migrate_profile(&pool, before).await.unwrap();
    let (actor, project, repository) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    sqlx::query(
        "INSERT INTO users(id,email,role,created_at) VALUES($1,'refs@localhost','owner',now())",
    )
    .bind(actor)
    .execute(&pool)
    .await
    .unwrap();
    let binding = |generation: i64, target: &str| {
        json!({"name":"refs","repository_id":repository,"repository_binding_generation":generation,
            "publication":{"target":target}})
    };
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,4,$2,1,'{}')")
        .bind(project).bind(binding(5, "refs/heads/release")).execute(&pool).await.unwrap();
    // Revision 2: an approval; 3: a branch change; 4: a missing branch whose
    // approval was restored (two generations).
    for (revision, generation, target) in [
        (1, 1, "refs/heads/main"),
        (2, 2, "refs/heads/main"),
        (3, 3, "refs/heads/release"),
        (4, 5, "refs/heads/release"),
    ] {
        sqlx::query("INSERT INTO project_execution_binding_history(project_id,revision,record,actor_id,created_at_ms) VALUES($1,$2,$3,$4,$5)")
            .bind(project).bind(revision as i64)
            .bind(json!({"revision":revision,"binding":binding(generation, target)}))
            .bind(actor).bind(1000 + revision as i64).execute(&pool).await.unwrap();
    }
    let refs = |revision: i64, generation: i64, disposition: &str| {
        json!({"operation_id":Uuid::new_v4(),"project_id":project,"revision":revision,
            "repository_binding_generation":generation,"allowed_refs":["refs/heads/main"],
            "allowed_targets":["refs/heads/main"],"disposition":disposition,"refusal":null})
    };
    let branch = json!({"operation_id":Uuid::new_v4(),"project_id":project,"revision":3,
        "branch":"release","target":"refs/heads/release","previous_target":"refs/heads/main",
        "repository_binding_generation":3,"previous_generation":2,"disposition":"changed",
        "allowed_refs":[],"allowed_targets":[]});
    for response in [refs(2, 2, "changed"), branch, refs(4, 5, "refused")] {
        sqlx::query("INSERT INTO project_execution_operations(actor_id,operation_id,payload_digest,response) VALUES($1,$2,repeat('a',64),$3)")
            .bind(actor).bind(Uuid::new_v4()).bind(response).execute(&pool).await.unwrap();
    }
    migrate_profile(&pool, STATE_FORMAT_VERSION).await.unwrap();
    let recorded: Vec<(i64, Uuid)> = sqlx::query_as(
        "SELECT generation,project_id FROM repository_binding_ref_changes WHERE repository_id=$1 ORDER BY generation",
    )
    .bind(repository)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(recorded, [(2, project), (4, project), (5, project)]);
}
