//! Scoped assignment Settings and project facts, against PostgreSQL.
use aq_playbook_authoring::scoped_settings::{PATTERNS, Settings, project_facts};
use aq_settings::{Backend, Caller};
use serde_json::{Value, json};
use uuid::Uuid;

/// Run only against a disposable database. The temporary tables leave the
/// real settings and source catalog untouched, and use one connection.
#[tokio::test]
async fn postgres_assignments_states_and_project_facts() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    sqlx::raw_sql("CREATE TEMP TABLE meta(key TEXT PRIMARY KEY,value TEXT);
        INSERT INTO meta VALUES ('state_format_version','276');
        CREATE TEMP TABLE playbook_sources(id TEXT PRIMARY KEY, parent_source_id TEXT, deleted_at_ms BIGINT);
        SET search_path TO pg_temp;
        CREATE TEMP TABLE project_execution_bindings(project_id UUID PRIMARY KEY,binding JSONB NOT NULL);
        CREATE TEMP TABLE repository_onboardings(project_id UUID,repository_id UUID,step TEXT,state JSONB);
        CREATE TEMP TABLE role_settings(singleton BOOLEAN,limits JSONB,delivery_limits JSONB);
        INSERT INTO role_settings VALUES(true,'{}');").execute(&mut *conn).await.unwrap();
    sqlx::raw_sql(include_str!(
        "../../migrations/0277_scoped_playbook_settings.sql"
    ))
    .execute(&mut *conn)
    .await
    .unwrap();
    sqlx::raw_sql(include_str!("../../migrations/0239_settings_journal.sql"))
        .execute(&mut *conn)
        .await
        .unwrap();
    let seeded: (i64,i64) = sqlx::query_as("SELECT count(*),count(*) FILTER (WHERE key LIKE '%.renumber_migrations' AND value='true'::jsonb) FROM scoped_playbook_settings").fetch_one(&mut *conn).await.unwrap();
    assert_eq!(seeded, (14, 1));
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    sqlx::query("INSERT INTO playbook_sources(id,parent_source_id,project_id,deleted_at_ms) VALUES ('shared',NULL,NULL,NULL),('own',NULL,$1,NULL),('foreign',NULL,$2,NULL),('child','own',NULL,NULL)").bind(a).bind(b).execute(&mut *conn).await.unwrap();
    let key = format!("project.{a}.playbooks.delivery");
    let member = aq_settings::resolve(PATTERNS, &key).unwrap();
    let checks_key = format!("project.{a}.delivery.required_checks");
    let facts = project_facts(&mut conn, a).await.unwrap();
    assert_eq!(facts["required_checks"], Value::Null);
    assert_eq!(
        (&facts["max_returns"], &facts["max_check_runs"]),
        (&json!(3), &json!(5))
    );
    // The check wait is the global delivery limit: its default until saved.
    assert_eq!(facts["longest_check_wait_ms"], json!(3_600_000));
    sqlx::query("UPDATE role_settings SET delivery_limits='{\"longest_check_wait_ms\":7200000}'")
        .execute(&mut *conn)
        .await
        .unwrap();
    for project in [a, b] {
        let facts = project_facts(&mut conn, project).await.unwrap();
        assert_eq!(facts["longest_check_wait_ms"], json!(7_200_000));
    }
    for (limit, value) in [("max_returns", json!(0)), ("max_check_runs", json!(2))] {
        sqlx::query("INSERT INTO scoped_playbook_settings VALUES($1,$2,1)")
            .bind(format!("project.{a}.delivery.{limit}"))
            .bind(&value)
            .execute(&mut *conn)
            .await
            .unwrap();
        assert_eq!(project_facts(&mut conn, a).await.unwrap()[limit], value);
        assert_eq!(
            project_facts(&mut conn, b).await.unwrap()[limit],
            json!(if limit == "max_returns" { 3 } else { 5 })
        );
    }
    for value in [json!([]), json!(["correctness"]), Value::Null] {
        sqlx::query("INSERT INTO scoped_playbook_settings VALUES($1,$2,1) ON CONFLICT(key) DO UPDATE SET value=excluded.value").bind(&checks_key).bind(&value).execute(&mut *conn).await.unwrap();
        assert_eq!(
            project_facts(&mut conn, a).await.unwrap()["required_checks"],
            value
        );
    }
    for (project, names) in [(a, json!(["correctness"])), (b, json!(["deployment"]))] {
        let repository = Uuid::new_v4();
        sqlx::query("INSERT INTO project_execution_bindings VALUES($1,$2)")
            .bind(project)
            .bind(json!({"repository_id":repository,"repository_binding_generation":1,"enabled":true}))
            .execute(&mut *conn).await.unwrap();
        sqlx::query("INSERT INTO repository_onboardings VALUES($1,$2,'bound',$3)")
            .bind(project).bind(repository)
            .bind(json!({"binding_generation":1,"default_branch":"main","request":{"github":{"owner":"org","name":format!("repo-{project}")}}}))
            .execute(&mut *conn).await.unwrap();
        assert_eq!(
            project_facts(&mut conn, project).await.unwrap()["repository"],
            json!(format!("org/repo-{project}"))
        );
        sqlx::query("INSERT INTO scoped_playbook_settings VALUES($1,$2,1) ON CONFLICT(key) DO UPDATE SET value=excluded.value").bind(format!("project.{project}.delivery.required_checks")).bind(names).execute(&mut *conn).await.unwrap();
    }
    assert_eq!(
        project_facts(&mut conn, a).await.unwrap()["required_checks"],
        json!(["correctness"])
    );
    assert_eq!(
        project_facts(&mut conn, b).await.unwrap()["required_checks"],
        json!(["deployment"])
    );
    drop(conn);
    let backend = Settings(&pool);
    let inherited = backend.read(member).await.unwrap().unwrap();
    assert_eq!(inherited.value, json!(""));
    assert_eq!(inherited.effective, Some(json!("delivery")));
    let service = aq_settings::Service::new(&pool).with(backend);
    let owner = Uuid::new_v4();
    for (index, value) in [Value::Null, json!([]), json!(["new check"])]
        .into_iter()
        .enumerate()
    {
        let current = service.get(Caller::Owner, &checks_key, None).await.unwrap();
        let set = aq_settings::Set {
            key: checks_key.clone(),
            value: value.clone(),
            expected_revision: current["revision"].as_str().unwrap().into(),
            operation_id: Uuid::new_v4(),
            reason: None,
        };
        let actor = aq_settings::Actor {
            caller: if index == 0 {
                Caller::Owner
            } else {
                Caller::ProjectSupervisor(a)
            },
            id: owner,
            on_behalf_of: Some(owner),
        };
        let receipt = service.set(actor, &set, 1).await.unwrap();
        assert!(!receipt.replayed);
        assert!(service.set(actor, &set, 1).await.unwrap().replayed);
        assert_eq!(
            service
                .get(Caller::ProjectSupervisor(a), &checks_key, None)
                .await
                .unwrap()["value"],
            value
        );
        assert!(
            service
                .get(Caller::ProjectSupervisor(b), &checks_key, None)
                .await
                .is_err()
        );
    }
    let actor = aq_settings::Actor {
        caller: Caller::ProjectSupervisor(a),
        id: owner,
        on_behalf_of: Some(owner),
    };
    for value in ["shared", "own", "child", ""] {
        let current = service.get(actor.caller, &key, None).await.unwrap();
        let set = aq_settings::Set {
            key: key.clone(),
            value: json!(value),
            expected_revision: current["revision"].as_str().unwrap().into(),
            operation_id: Uuid::new_v4(),
            reason: None,
        };
        service.set(actor, &set, 1).await.unwrap();
    }
    let current = service.get(actor.caller, &key, None).await.unwrap();
    assert_eq!(current["effective"], json!("delivery"));
    let set = aq_settings::Set {
        key: key.clone(),
        value: json!("foreign"),
        expected_revision: current["revision"].as_str().unwrap().into(),
        operation_id: Uuid::new_v4(),
        reason: None,
    };
    assert!(service.set(actor, &set, 1).await.is_err());
    let owner_actor = aq_settings::Actor {
        caller: Caller::Owner,
        id: owner,
        on_behalf_of: None,
    };
    for value in ["own", "foreign", "missing", ""] {
        let set = aq_settings::Set {
            key: "global.playbooks.delivery".into(),
            value: json!(value),
            expected_revision: "0".into(),
            operation_id: Uuid::new_v4(),
            reason: None,
        };
        assert!(service.set(owner_actor, &set, 1).await.is_err());
    }
    let set = aq_settings::Set {
        key: "global.playbooks.delivery".into(),
        value: json!("shared"),
        expected_revision: "0".into(),
        operation_id: Uuid::new_v4(),
        reason: None,
    };
    service.set(owner_actor, &set, 1).await.unwrap();
    assert_eq!(
        service.get(actor.caller, &key, None).await.unwrap()["effective"],
        json!("shared")
    );
}

/// All migrations below run in the connection's temporary schema.
#[tokio::test]
async fn postgres_fresh_compiled_defaults() {
    use aq_playbook_authoring::complete::defaults::install;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    sqlx::raw_sql("SET search_path TO pg_temp;
        CREATE TEMP TABLE meta(key TEXT PRIMARY KEY, value TEXT);
        CREATE TEMP TABLE role_settings(singleton BOOLEAN,revision BIGINT,active_digest TEXT,routing_markdown TEXT,delivery_markdown TEXT);
        INSERT INTO role_settings VALUES(TRUE,0,NULL,NULL,NULL);
        CREATE TEMP TABLE role_default_installs(id TEXT);
        CREATE TEMP TABLE project_execution_bindings(project_id UUID);
        CREATE TEMP TABLE scheduler_projects(project_id UUID);
        CREATE TEMP TABLE settings_journal(id BIGINT);
        CREATE TEMP TABLE internal_tasks(escalation TEXT,affected_kind TEXT, affected_id TEXT,purpose TEXT,status TEXT);
        CREATE TEMP TABLE internal_work_settings(singleton BOOLEAN,document JSONB);").execute(&mut *conn).await.unwrap();
    for migration in [
        include_str!("../../migrations/0122_playbook_authoring.sql"),
        include_str!("../../migrations/0130_playbook_authoring_saves.sql"),
        include_str!("../../migrations/0131_playbook_authoring_deployed.sql"),
        include_str!("../../migrations/0234_playbook_source_callees.sql"),
        include_str!("../../migrations/0266_playbook_source_children.sql"),
        include_str!("../../migrations/0277_scoped_playbook_settings.sql"),
        include_str!("../../migrations/0284_scoped_playbooks.sql"),
        include_str!("../../migrations/0293_playbook_compile_starter.sql"),
        include_str!("../../migrations/0295_playbook_supervisor_fixes.sql"),
    ] {
        sqlx::raw_sql(migration).execute(&mut *conn).await.unwrap();
    }
    drop(conn);
    // A previous installation without a playbook must stay that way.
    sqlx::query("INSERT INTO role_default_installs VALUES ('role')")
        .execute(&pool)
        .await
        .unwrap();
    assert!(!install(&pool).await.unwrap());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM scoped_playbook_settings")
            .fetch_one(&pool)
            .await
            .unwrap(),
        14
    );
    sqlx::query("DELETE FROM role_default_installs")
        .execute(&pool)
        .await
        .unwrap();
    assert!(install(&pool).await.unwrap());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM scoped_playbook_settings")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    let installed:(i64,i64,i64,i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE s.parent_source_id IS NULL AND s.project_id IS NULL
              AND s.description_markdown=r.markdown AND r.description=r.markdown),
         count(*) FILTER (WHERE r.active AND r.deployed AND r.status='saved' AND r.artifact IS NOT NULL
              AND r.description IS NOT NULL AND r.started_by->>'name'='Installed default' AND NOT r.compile_notice_pending),
         count(r.internal_task_id)
         FROM playbook_sources s JOIN playbook_authoring_runs r ON s.id=r.source_id"
    ).fetch_one(&pool).await.unwrap();
    // Delivery and its six children, routing and its child, and `checks`.
    assert_eq!(installed, (10, 3, 10, 0));
    for role in ["delivery", "routing"] {
        let key = format!("global.playbooks.{role}");
        let member = aq_settings::resolve(PATTERNS, &key).unwrap();
        assert_eq!(
            Settings(&pool).read(member).await.unwrap().unwrap().value,
            role
        );
        assert!(
            aq_playbook_authoring::active(&pool, role)
                .await
                .unwrap()
                .is_some()
        );
    }
    check_delivery_visibility(&pool).await;
    sqlx::query("UPDATE playbook_sources SET description_markdown='My edited policy',revision=2 WHERE id='delivery'")
        .execute(&pool).await.unwrap();
    sqlx::query("UPDATE playbook_sources SET deleted_at_ms=1 WHERE id='routing'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(!install(&pool).await.unwrap());
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT description_markdown FROM playbook_sources WHERE id='delivery'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        "My edited policy"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT deleted_at_ms FROM playbook_sources WHERE id='routing'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
}

// A delivery listener in another project does not make this attempt deliverable.
// Exercise the exact shipped triggers and specialization, including routing-only.
async fn check_delivery_visibility(pool: &sqlx::PgPool) {
    use aq_playbook_authoring::scoped_activations::Catalog;
    use aq_playbook_domain::delivery_store::active_for_attempt;

    let catalog = Catalog::read(pool).await.unwrap();
    let mut db = pool.acquire().await.unwrap();
    sqlx::raw_sql("ALTER TABLE project_execution_bindings ADD COLUMN deleted JSONB;
        CREATE TEMP TABLE profiled_launches(attempt_id UUID,execution_spec JSONB);
        CREATE TEMP TABLE playbook_scoped_artifacts(digest TEXT,original_digest TEXT);
        CREATE TEMP TABLE playbook_engine_bindings(namespace_id UUID,generation BIGINT,binding TEXT,artifact TEXT);")
        .execute(&mut *db).await.unwrap();
    let ns = (Uuid::new_v4(), 1);
    let enabled = Uuid::new_v4();
    let blocked = Uuid::new_v4();
    let attempt = Uuid::new_v4();
    let other = Uuid::new_v4();
    for (project, id) in [(enabled, attempt), (blocked, other)] {
        sqlx::query("INSERT INTO project_execution_bindings(project_id) VALUES($1)")
            .bind(project)
            .execute(&mut *db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO profiled_launches VALUES($1,$2)")
            .bind(id)
            .bind(json!({"lifecycle":{"project_id":project}}))
            .execute(&mut *db)
            .await
            .unwrap();
    }
    assert!(!active_for_attempt(&mut db, ns, attempt).await.unwrap());
    sqlx::query("INSERT INTO playbook_engine_bindings VALUES($1,1,'aq.delivery','legacy')")
        .bind(ns.0)
        .execute(&mut *db)
        .await
        .unwrap();
    assert!(active_for_attempt(&mut db, ns, attempt).await.unwrap());
    for (project, role) in [(enabled, "aq.delivery"), (blocked, "aq.routing")] {
        let original = &catalog.active[role];
        let derived = catalog.specialize(project, original).unwrap();
        let artifact = &derived[original];
        sqlx::query("INSERT INTO playbook_scoped_artifacts VALUES($1,$2)")
            .bind(&artifact.digest)
            .bind(original)
            .execute(&mut *db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO playbook_engine_bindings VALUES($1,1,$2,$3)")
            .bind(ns.0)
            .bind(&artifact.content.playbook.id)
            .bind(&artifact.digest)
            .execute(&mut *db)
            .await
            .unwrap();
        assert!(active_for_attempt(&mut db, ns, attempt).await.unwrap());
        assert!(!active_for_attempt(&mut db, ns, other).await.unwrap());
    }
}
