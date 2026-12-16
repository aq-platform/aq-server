use super::*;
use authoring::scoped_activations::binding;
use sqlx::PgPool;
use std::time::Duration;
use tokio::time::timeout;

async fn save(state: &aq_server::AppState, primary: bool) -> i64 {
    let pool: &PgPool = state.as_ref();
    let mut markdown = SECOND.to_owned();
    let mut claim = outcome(false, false);
    if primary {
        // Add an uncalled child while keeping every existing case intact.
        // Its activation must come from the selected family, not a call pin.
        markdown.push_str("\n## Primary\n\nReturn primary.\n");
        claim["children"] = outcome(true, false)["children"].clone();
    }
    sqlx::query("UPDATE playbook_sources SET description_markdown=$1,revision=revision+1 WHERE id='routing'")
        .bind(markdown).execute(pool).await.unwrap();
    let run = authoring::author(state, ROUTING).await.unwrap().unwrap();
    let task = authoring::task_for(pool, run).await.unwrap().unwrap();
    authoring::completed(state, task, &answered(claim))
        .await
        .unwrap();
    let (status, reason): (String, Option<String>) =
        sqlx::query_as("SELECT status, COALESCE(refusal,question->>'question') FROM playbook_authoring_runs WHERE id=$1")
            .bind(run)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(status, "saved", "{reason:?}");
    assert_eq!(
        authoring::active(pool, ROUTING).await.unwrap().unwrap().id,
        run
    );
    run
}

// Wait for a particular database lock, independent of machine speed.
async fn blocked(pool: &PgPool, lock: &str) {
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_locks
             WHERE database=(SELECT oid FROM pg_database WHERE datname=current_database())
             AND NOT granted AND locktype=$1 AND
               (relation='playbook_engine_bindings'::regclass OR objid=72521))",
        )
        .bind(lock)
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting {
            break;
        }
        tokio::task::yield_now().await;
    }
}

async fn assert_selected(pool: &PgPool, driver: &Driver, members: i64) {
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM playbook_engine_bindings")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(count, members);
    let child = binding(
        driver.service.namespace.project_id,
        &format!("{ROUTING_BINDING}.primary"),
    );
    let expected: Option<String> =
        sqlx::query_scalar("SELECT artifact FROM playbook_engine_bindings WHERE binding=$1")
            .bind(&child)
            .fetch_optional(pool)
            .await
            .unwrap();
    assert_eq!(expected.is_some(), members == 3);
    let actual = driver.inspect_binding(child).await.ok();
    assert_eq!(
        actual.as_ref().and_then(|a| a["artifact"].as_str()),
        expected.as_deref()
    );
}

async fn interrupt(
    pool: &PgPool,
    driver: &Driver,
    app: &axum::Router,
    action: &str,
    body: Option<Value>,
    target: i64,
    members: i64,
) {
    // Block the binding projection *after* engine publication, then drop
    // the response future exactly as the General admission deadline does.
    let mut barrier = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE playbook_engine_bindings IN SHARE MODE")
        .execute(&mut *barrier)
        .await
        .unwrap();
    let mut commit = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(72521)")
        .execute(&mut *commit)
        .await
        .unwrap();
    // Model the machine bridge's request extensions. Only the in-flight
    // switch can keep the credential lock alive after the router is dropped.
    let mut fence = None;
    let (app, url) = if action == "library" {
        let guard = Arc::new(pool.begin().await.unwrap());
        fence = Some(Arc::downgrade(&guard));
        let supervisor = aq_supervisor_control::read::DelegatedSupervisor {
            actor_id: Uuid::new_v4(),
            project_id: None,
        };
        (
            app.clone()
                .layer(axum::Extension(supervisor))
                .layer(axum::Extension(guard)),
            format!("/api/playbooks/library/routing/compiles/{target}/restore"),
        )
    } else {
        (
            app.clone(),
            format!("/api/playbooks/sources/routing/{action}"),
        )
    };
    tokio::select! {
        response = async move { request(&app, "POST", &url, body).await } => panic!("unexpected response: {response:?}"),
        () = blocked(pool, "relation") => {}
    }
    if let Some(fence) = &fence {
        assert!(fence.upgrade().is_some());
    }
    barrier.commit().await.unwrap();
    // The source writer is now in a deferred trigger, after releasing the
    // binding lock. The reader would still see the previous run here.
    blocked(pool, "advisory").await;
    assert_ne!(
        authoring::active(pool, ROUTING).await.unwrap().unwrap().id,
        target
    );
    assert_selected(pool, driver, members).await;
    let refresh = driver.quantum();
    tokio::pin!(refresh);
    assert!(
        timeout(Duration::from_millis(50), &mut refresh)
            .await
            .is_err()
    );
    commit.commit().await.unwrap();
    refresh.await.unwrap();
    if let Some(fence) = &fence {
        assert!(fence.upgrade().is_none());
    }
    assert_eq!(
        authoring::active(pool, ROUTING).await.unwrap().unwrap().id,
        target
    );
    assert_selected(pool, driver, members).await;
}

#[tokio::test]
async fn interrupted_switches_commit_the_selected_family_before_refresh() {
    let c = setup().await;
    // The normal two-connection fixture pool cannot hold both barriers,
    // a supervisor admission and the independent observer at the same time.
    let pool = &sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect_with(c.env.env._db.options())
        .await
        .unwrap();
    let (state, driver, app, _) = fixture(&c).await;
    let first = save(&state, false).await;
    let expected = authoring::active(pool, ROUTING)
        .await
        .unwrap()
        .unwrap()
        .artifact_digest;
    let second = save(&state, true).await;
    sqlx::raw_sql(
        "CREATE FUNCTION pause_switch() RETURNS trigger LANGUAGE plpgsql AS $$
          BEGIN PERFORM pg_advisory_xact_lock(72521); RETURN NULL; END; $$;
        CREATE CONSTRAINT TRIGGER pause_switch AFTER UPDATE ON playbook_authoring_runs
          DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
          WHEN (NEW.source_id='routing' AND NEW.active) EXECUTE PROCEDURE pause_switch();",
    )
    .execute(pool)
    .await
    .unwrap();
    let body = json!({"run":second, "expected_artifact":expected});
    timeout(
        Duration::from_secs(15),
        interrupt(pool, &driver, &app, "rollback", None, first, 2),
    )
    .await
    .unwrap();
    timeout(
        Duration::from_secs(15),
        interrupt(
            pool,
            &driver,
            &app,
            "restore",
            Some(body.clone()),
            second,
            3,
        ),
    )
    .await
    .unwrap();
    let (status, _) = request(
        &app,
        "POST",
        "/api/playbooks/sources/routing/restore",
        Some(body),
    )
    .await;
    assert_eq!(status, 409);
    timeout(
        Duration::from_secs(15),
        interrupt(pool, &driver, &app, "library", None, first, 2),
    )
    .await
    .unwrap();
    // Lose the binding write after the engine accepted the family. The
    // committed source is unchanged, so a cached revision would skip repair.
    sqlx::raw_sql(
        "CREATE FUNCTION reject_projection() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN RAISE EXCEPTION 'injected projection failure'; END; $$;
        CREATE TRIGGER reject_projection BEFORE DELETE ON playbook_engine_bindings
          FOR EACH STATEMENT EXECUTE PROCEDURE reject_projection();",
    )
    .execute(pool)
    .await
    .unwrap();
    let url = format!("/api/playbooks/library/routing/compiles/{second}/restore");
    let (status, _) = request(&app, "POST", &url, None).await;
    assert_eq!(status, 409);
    assert_eq!(
        authoring::active(pool, ROUTING).await.unwrap().unwrap().id,
        first
    );
    let child = binding(
        driver.service.namespace.project_id,
        &format!("{ROUTING_BINDING}.primary"),
    );
    assert!(driver.inspect_binding(child).await.unwrap()["artifact"].is_string());

    sqlx::query("DROP TRIGGER reject_projection ON playbook_engine_bindings")
        .execute(pool)
        .await
        .unwrap();
    driver.quantum().await.unwrap();
    assert_selected(pool, &driver, 2).await;
    driver.stop().await.unwrap();
}
