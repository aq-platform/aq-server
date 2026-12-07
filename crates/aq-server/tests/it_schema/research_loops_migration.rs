//! The research loops migration (epic research-loops, task B2): one running
//! loop per project, batch and task states, one score task per run and finite
//! scores only.
use aq_server::test_support::TestDb;
use sqlx::PgPool;
use uuid::Uuid;

async fn source(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,commands,
            events,capabilities,facts,markdown,revision,updated_at_ms)
         VALUES('research','registered','aq.research','project','Research','research',
            '[]','[]','[]','[]','# Research',1,1)",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn add_loop(pool: &PgPool, project: Uuid, state: &str) -> sqlx::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO research_loops(id,project_id,source_id,state,direction,created_at,stopped_at)
         VALUES($1,$2,'research',$3,'higher_is_better',now(),
            CASE WHEN $3='stopped' THEN now() END)",
    )
    .bind(id)
    .bind(project)
    .bind(state)
    .execute(pool)
    .await
    .map(|_| id)
}

async fn add_task(
    pool: &PgPool,
    batch: Uuid,
    item: i64,
    kind: &str,
    pair_run: Option<Uuid>,
    state: &str,
    score: Option<f64>,
) -> sqlx::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO research_tasks(task_id,batch_id,item_index,kind,pair_run,base_task,state,score)
         VALUES($1,$2,$3,$4,$5,$5,$6,$7)",
    )
    .bind(id)
    .bind(batch)
    .bind(item)
    .bind(kind)
    .bind(pair_run)
    .bind(state)
    .bind(score)
    .execute(pool)
    .await
    .map(|_| id)
}

#[tokio::test]
async fn research_loops_migration_applies_with_its_constraints() {
    let db = TestDb::create().await;
    drop(db.store().await);
    let pool = db.pool().await;
    source(&pool).await;

    // One running loop per project; stopped loops do not count.
    let project = Uuid::new_v4();
    let running = add_loop(&pool, project, "running").await.unwrap();
    assert!(add_loop(&pool, project, "running").await.is_err());
    add_loop(&pool, project, "stopped").await.unwrap();
    add_loop(&pool, Uuid::new_v4(), "running").await.unwrap();
    assert!(add_loop(&pool, project, "paused").await.is_err());

    // A batch is running only once every chunk is posted.
    let batch = Uuid::new_v4();
    let insert_batch = |id: Uuid, state: &'static str, posted: i32| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO research_batches(id,loop_id,round,stage,state,deadline_at,spec,
                    chunks_total,chunks_posted,created_at,finished_at)
                 VALUES($1,$2,1,'run',$3,now() + interval '1 hour','{}',2,$4,now(),
                    CASE WHEN $3='finished' THEN now() END)",
            )
            .bind(id)
            .bind(running)
            .bind(state)
            .bind(posted)
            .execute(&pool)
            .await
        }
    };
    assert!(insert_batch(Uuid::new_v4(), "running", 1).await.is_err());
    assert!(insert_batch(Uuid::new_v4(), "creating", 3).await.is_err());
    insert_batch(batch, "creating", 1).await.unwrap();

    // A score task pairs with one run and starts from its commit; only a
    // finished score task holds a score, and only a finite one.
    let run = add_task(&pool, batch, 0, "run", None, "finished", None)
        .await
        .unwrap();
    assert!(
        add_task(&pool, batch, 1, "run", None, "finished", Some(1.0))
            .await
            .is_err()
    );
    for score in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(
            add_task(&pool, batch, 0, "score", Some(run), "finished", Some(score))
                .await
                .is_err(),
            "{score}"
        );
    }
    assert!(
        add_task(&pool, batch, 0, "score", Some(run), "pending", Some(0.5))
            .await
            .is_err()
    );
    assert!(
        add_task(&pool, batch, 0, "score", None, "pending", None)
            .await
            .is_err()
    );
    add_task(&pool, batch, 0, "score", Some(run), "finished", Some(0.5))
        .await
        .unwrap();
    // One score task per run, even under another item index.
    assert!(
        add_task(&pool, batch, 1, "score", Some(run), "pending", None)
            .await
            .is_err()
    );
    // A score task's base is its run.
    let other = add_task(&pool, batch, 2, "run", None, "pending", None)
        .await
        .unwrap();
    assert!(
        sqlx::query("UPDATE research_tasks SET base_task=$1 WHERE pair_run=$2")
            .bind(other)
            .bind(run)
            .execute(&pool)
            .await
            .is_err()
    );

    let version: String =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(version.parse::<u32>().unwrap() >= 226, "{version}");
}
