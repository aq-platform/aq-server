//! Task 38ec75aa: delivery decisions stalled with `playbook_capacity_exhausted`
//! while the rolling deletion of finished `playbook_effects` ran. Its pass
//! checked every finished effect of the namespace generation before it skipped
//! the newest keep_finished, under the driver gate that admits and ticks runs
//! and under the namespace row lock that every bridge write takes. Measured
//! numbers are in `docs/operations/2026-12-21-effect-retention-capacity.md`.
use super::*;

/// The commands a delivery namespace records effects for, in turn.
const COMMANDS: [&str; 4] = ["work.read", "branch.publish", "work.complete", "main.sync"];

/// A delivery backlog in the namespace `scope` (id, generation and engine
/// namespace), oldest first: `stranded` accepted effects whose runs the
/// engine's history no longer holds (they read as unfinished, so they are
/// kept for good), then `finished` accepted effects of runs in the history,
/// created at `stranded + 1..`. Each has its completed host operation. Effect
/// `i` is `effect-{i}` of run `run-{i}`, created at `i`.
pub(crate) async fn seed_effect_backlog(
    pool: &sqlx::PgPool,
    scope: (Uuid, i64, String),
    grant: Uuid,
    stranded: i64,
    finished: i64,
) {
    let (ns, g, engine) = scope;
    let n = stranded + finished;
    // Without an engine the history table is made here, as `finish_run` does;
    // an engine's own table takes its namespace writer.
    sqlx::raw_sql("CREATE SCHEMA IF NOT EXISTS aq_playbooks; CREATE TABLE IF NOT EXISTS aq_playbooks.run_history(namespace text,kind text,item_key text,run_id text,root_id text,sequence bigint,finished_at_ms bigint,public_value jsonb,PRIMARY KEY(namespace,kind,item_key)); CREATE INDEX IF NOT EXISTS run_history_by_run ON aq_playbooks.run_history(namespace,kind,run_id,item_key)")
        .execute(pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('aq_playbooks.writer_namespace',$1,true)")
        .bind(&engine)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO aq_playbooks.run_history SELECT $1,'runs','run-'||i,'run-'||i,'run-'||i,i,i,'{}' FROM generate_series($2,$3) i ON CONFLICT DO NOTHING")
        .bind(&engine)
        .bind(stranded + 1)
        .bind(n)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    sqlx::query("INSERT INTO playbook_effects(namespace_id,generation,intent_id,run_id,command_name,request_digest,command_fingerprint,input_digest,grant_id,grant_revision,operation_id,status,receipt,created_at_ms) SELECT $1,$2,'effect-'||i,'run-'||i,($5::text[])[1+i%4],$4,$4,$4,$3,1,gen_random_uuid(),'accepted','{\"handle\":\"h\"}',i FROM generate_series(1,$6) i")
        .bind(ns).bind(g).bind(grant).bind("a".repeat(64)).bind(COMMANDS.as_slice()).bind(n)
        .execute(pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms) SELECT gen_random_uuid(),$1,$2,'effect-'||i,'main.sync','work-'||i,1,'{}','synced','{}',i,i FROM generate_series(1,$3) i")
        .bind(ns).bind(g).bind(n)
        .execute(pool).await.unwrap();
    sqlx::raw_sql("ANALYZE playbook_effects; ANALYZE playbook_host_operations; ANALYZE aq_playbooks.run_history")
        .execute(pool)
        .await
        .unwrap();
}

fn scope(e: &Env) -> (Uuid, i64, String) {
    let ns = &e.service.namespace;
    (ns.namespace_id, ns.generation, ns.engine_namespace())
}

pub(crate) fn effects_table() -> usize {
    aq_playbook_host::retention::TABLES
        .iter()
        .position(|(table, _)| *table == "playbook_effects")
        .unwrap()
}

/// One pass over 50,000 stranded and 10,200 finished effects. The old
/// statement checked all 60,200 (1.4 to 1.6 s on a 24-core PostgreSQL 17, of
/// it 0.5 s JIT compilation its cost estimate triggered; production's
/// database has half a CPU). A pass now reads the newest keep_finished in the
/// retention index and checks one batch, keeps what it kept before (a live
/// run's effect, an effect whose operation runs, an unanswered review
/// decision, every stranded effect), and deletes the rest of the batch.
#[tokio::test]
async fn a_playbook_effects_backlog_is_deleted_in_bounded_passes() {
    const STRANDED: i64 = 50_000;
    const FINISHED: i64 = 10_200;
    let e = setup().await;
    let pool = e.f.db.pool().await;
    let (ns, g, _) = scope(&e);
    let retention = aq_playbook_host::retention::Retention::default();
    let (keep, batch) = retention.bounds().unwrap();
    seed_effect_backlog(&pool, scope(&e), e.grant, STRANDED, FINISHED).await;
    // The oldest three finished effects fall in the pass's batch and stay.
    let (live, running, unanswered) = (STRANDED + 1, STRANDED + 2, STRANDED + 3);
    sqlx::query("UPDATE playbook_effects SET run_id='live' WHERE namespace_id=$1 AND intent_id=$2")
        .bind(ns)
        .bind(format!("effect-{live}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE playbook_host_operations SET status='running',output=NULL,completed_at_ms=NULL WHERE namespace_id=$1 AND intent_id=$2")
        .bind(ns)
        .bind(format!("effect-{running}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE playbook_effects SET command_name='decision.request',receipt=jsonb_build_object('handle',gen_random_uuid(),'subject','{}'::jsonb) WHERE namespace_id=$1 AND intent_id=$2")
        .bind(ns)
        .bind(format!("effect-{unanswered}"))
        .execute(&pool)
        .await
        .unwrap();

    // What one pass reads: the newest keep_finished in the index, then one
    // batch. No JIT: the plan is cheap.
    let (_, sql) = aq_playbook_host::retention::TABLES[effects_table()];
    let mut tx = pool.begin().await.unwrap();
    let plan: serde_json::Value =
        sqlx::query_scalar(&format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {sql}"))
            .bind(ns)
            .bind(g)
            .bind(keep)
            .bind(batch)
            .bind(NOW as i64)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    tx.rollback().await.unwrap();
    let mut read = Default::default();
    rows_read(&plan[0]["Plan"], &mut read);
    let effects = read["playbook_effects"];
    assert!(
        effects <= (keep + 3 * batch) as f64,
        "{effects} effects read: {read:?}"
    );
    let operations = read
        .get("playbook_host_operations")
        .copied()
        .unwrap_or_default();
    assert!(
        operations <= (2 * batch) as f64,
        "{operations} operations read: {read:?}"
    );
    assert!(plan[0].get("JIT").is_none(), "{}", plan[0]["JIT"]);

    // At the defaults, inside the bridge's own timeouts: the finished
    // effects past the newest keep_finished, except the three kept ones.
    let started = std::time::Instant::now();
    let deleted = e
        .service
        .prune(&e.runtime, &retention, effects_table())
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(deleted, (FINISHED - keep - 3) as u64);
    let count = |above: i64| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM playbook_effects WHERE namespace_id=$1 AND created_at_ms>$2",
            )
            .bind(ns)
            .bind(above)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(count(STRANDED).await, keep + 3);
    assert_eq!(count(0).await, STRANDED + keep + 3);
    for kept in [live, running, unanswered] {
        let found: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM playbook_effects WHERE namespace_id=$1 AND intent_id=$2",
        )
        .bind(ns)
        .bind(format!("effect-{kept}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(found, 1, "effect-{kept}");
    }
    // Only kept effects are left past the newest keep_finished: the next
    // pass checks them again, deletes nothing and stays as cheap.
    let started = std::time::Instant::now();
    let again = e
        .service
        .prune(&e.runtime, &retention, effects_table())
        .await
        .unwrap();
    assert_eq!(again, 0);
    assert!(started.elapsed() < Duration::from_secs(2));
}

/// Waits until a session's `DELETE FROM {table}` waits on a lock.
async fn deletion_waits(pool: &sqlx::PgPool, table: &str) {
    for _ in 0..2_000 {
        let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE $1)")
            .bind(format!("DELETE FROM {table} %"))
            .fetch_one(pool)
            .await
            .unwrap();
        if waiting {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("no deletion from {table} waited");
}

/// The drive deletes one table's finished rows after each quantum, once the
/// driver gate is released, on its own gate. A pass that waits (here on a
/// row lock of its batch) holds neither: another quantum is admitted and runs
/// meanwhile, and the pass's failure is reported, not read as the quantum's
/// capacity. `playbook.status` shows each table's last pass (duration, rows
/// deleted, failure) and why capacity was last exhausted.
#[tokio::test]
async fn retention_runs_outside_the_driver_gate_and_playbook_status_reports_it() {
    let e = setup().await;
    let pool = e.f.db.pool().await;
    let limits = aq_playbook_host::Limits {
        retention: aq_playbook_host::retention::Retention {
            keep_finished: 2,
            delete_batch: 2,
        },
        ..Default::default()
    };
    let driver = aq_server::playbooks::driver::Driver::start(
        e.service.clone(),
        limits,
        protected_factory(source_url(&e)),
    )
    .await
    .unwrap();
    let driver = Arc::new(driver);
    // Five finished effects: the pass keeps effect-5 and effect-4 and takes
    // effect-3 and effect-2.
    seed_effect_backlog(&pool, scope(&e), e.grant, 0, 5).await;
    // The passes go in table order, one per quantum: outbox, admissions.
    for _ in 0..2 {
        driver.quantum().await.unwrap();
    }
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM playbook_effects WHERE intent_id='effect-3' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    // The first quantum's effect pass waits on the held row; the second
    // quantum is admitted meanwhile.
    let first = driver.quantum();
    let second = async {
        deletion_waits(&pool, "playbook_effects").await;
        driver.quantum().await
    };
    let (first, second) = tokio::join!(first, second);
    holder.rollback().await.unwrap();
    first.unwrap();
    second.unwrap();
    let status = status_read(&e, &driver).await;
    let effects = &status["retention"]["tables"]["playbook_effects"];
    assert_eq!(effects["failures"], 1, "{status}");
    assert_eq!(effects["last_deleted"], 0, "{status}");
    let failure = effects["last_error"].as_str().unwrap_or_default();
    assert!(
        failure.contains("playbook_capacity_exhausted") && failure.contains("55P03"),
        "{status}"
    );
    assert_eq!(status["capacity"]["exhausted_quanta"], 0, "{status}");
    assert_eq!(status["automatic_driver_reason"], json!(null), "{status}");
    assert_eq!(status["retention"]["keep_finished"], 2, "{status}");
    assert_eq!(status["retention"]["delete_batch"], 2, "{status}");
    for table in ["playbook_outbox", "playbook_admissions"] {
        let pass = &status["retention"]["tables"][table];
        assert_eq!(pass["passes"], 1, "{table}: {status}");
        assert_eq!(pass["last_error"], json!(null), "{table}: {status}");
    }
    // The effect table's next turn deletes the batch.
    for _ in 0..9 {
        driver.quantum().await.unwrap();
    }
    let status = status_read(&e, &driver).await;
    let effects = &status["retention"]["tables"]["playbook_effects"];
    assert_eq!(effects["passes"], 2, "{status}");
    assert_eq!(effects["last_deleted"], 2, "{status}");
    assert_eq!(effects["deleted"], 2, "{status}");
    assert_eq!(effects["last_error"], json!(null), "{status}");
    assert!(
        effects["last_duration_ms"].as_u64().unwrap() < 2_000,
        "{status}"
    );
    assert!(effects["last_at_ms"].as_i64().unwrap() > 0, "{status}");
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT intent_id FROM playbook_effects WHERE namespace_id=$1 ORDER BY 1",
    )
    .bind(e.service.namespace.namespace_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(left, ["effect-1", "effect-4", "effect-5"]);

    // Two quanta at once: the second is refused, and the status says that a
    // quantum held the driver gate.
    let (a, b) = tokio::join!(driver.quantum(), driver.quantum());
    assert!(a.is_ok(), "{a:?}");
    assert_eq!(b.unwrap_err(), Error::Overloaded);
    let status = status_read(&e, &driver).await;
    let capacity = &status["capacity"];
    assert_eq!(capacity["exhausted_quanta"], 1, "{status}");
    assert_eq!(
        capacity["last_exhausted_reason"], "the driver gate, held by a quantum",
        "{status}"
    );
    assert!(
        capacity["last_exhausted_at_ms"].as_i64().is_some(),
        "{status}"
    );
    driver.stop().await.unwrap();
}
