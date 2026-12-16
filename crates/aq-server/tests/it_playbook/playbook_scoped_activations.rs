//! Database resolution of default and explicit assignments; no clock or network races.
use aq_playbook_authoring::scoped_activations::assignments;
use uuid::Uuid;

#[tokio::test]
async fn new_projects_inherit_and_clearing_restores_the_default() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    sqlx::raw_sql("SET search_path TO pg_temp;
        CREATE TEMP TABLE project_execution_bindings(project_id UUID PRIMARY KEY,deleted JSONB);
        CREATE TEMP TABLE scoped_playbook_settings(key TEXT PRIMARY KEY,value JSONB);
        CREATE TEMP TABLE playbook_sources(id TEXT PRIMARY KEY,binding TEXT,parent_source_id TEXT,deleted_at_ms BIGINT,project_id UUID);
        CREATE TEMP TABLE playbook_source_grants(source_id TEXT,grant_id UUID,revision BIGINT,revoked_at_ms BIGINT);
        INSERT INTO playbook_sources(id,binding,parent_source_id,deleted_at_ms) VALUES ('first','first',NULL,NULL),('second','second',NULL,NULL);
        INSERT INTO scoped_playbook_settings VALUES ('global.playbooks.delivery','\"first\"');")
        .execute(&mut *conn).await.unwrap();
    for source in ["first", "second"] {
        sqlx::query("INSERT INTO playbook_source_grants VALUES($1,$2,1,NULL)")
            .bind(source)
            .bind(Uuid::new_v4())
            .execute(&mut *conn)
            .await
            .unwrap();
    }
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    sqlx::query("INSERT INTO project_execution_bindings(project_id) VALUES($1)")
        .bind(a)
        .execute(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    let resolved = assignments(&pool).await.unwrap();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].source, "first");
    // The default predates this project. No new Settings row is written.
    sqlx::query("INSERT INTO project_execution_bindings(project_id) VALUES($1)")
        .bind(b)
        .execute(&pool)
        .await
        .unwrap();
    let resolved = assignments(&pool).await.unwrap();
    assert_eq!(resolved.len(), 2);
    assert!(resolved.iter().all(|a| a.source == "first"));
    let key = format!("project.{a}.playbooks.delivery");
    sqlx::query("INSERT INTO scoped_playbook_settings VALUES($1,'\"second\"')")
        .bind(&key)
        .execute(&pool)
        .await
        .unwrap();
    let resolved = assignments(&pool).await.unwrap();
    assert_eq!(
        resolved.iter().find(|row| row.project == a).unwrap().source,
        "second"
    );
    assert_eq!(
        resolved.iter().find(|row| row.project == b).unwrap().source,
        "first"
    );
    sqlx::query("UPDATE scoped_playbook_settings SET value='\"\"' WHERE key=$1")
        .bind(&key)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        assignments(&pool)
            .await
            .unwrap()
            .iter()
            .all(|row| row.source == "first")
    );
    sqlx::query("UPDATE scoped_playbook_settings SET value='\"second\"' WHERE key='global.playbooks.delivery'").execute(&pool).await.unwrap();
    assert!(
        assignments(&pool)
            .await
            .unwrap()
            .iter()
            .all(|row| row.source == "second")
    );
    sqlx::query("UPDATE playbook_sources SET project_id=$1 WHERE id='second'")
        .bind(a)
        .execute(&pool)
        .await
        .unwrap();
    let scoped = assignments(&pool).await.unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].project, a);
    sqlx::query("UPDATE project_execution_bindings SET deleted='{}' WHERE project_id=$1")
        .bind(a)
        .execute(&pool)
        .await
        .unwrap();
    assert!(assignments(&pool).await.unwrap().is_empty());
    pool.close().await;
}
