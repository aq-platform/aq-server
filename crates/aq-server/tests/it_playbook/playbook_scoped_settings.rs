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
        CREATE TEMP TABLE role_settings(singleton BOOLEAN,limits JSONB);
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
    assert_eq!(
        project_facts(&mut conn, a).await.unwrap()["required_checks"],
        Value::Null
    );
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
