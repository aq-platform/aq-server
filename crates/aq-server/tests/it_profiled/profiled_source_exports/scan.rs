//! Task d5580838: the orphan reaper's candidate scan on a production-sized
//! store. The reaper runs it every second, so it must stay cheap, and it
//! must keep selecting exactly what it selected before.
use super::*;
use serde_json::json;
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

/// Historical released receipts: most rows of a long-lived store.
const RELEASED: i64 = 2000;
/// Verified exports linked to attempts whose custody is still pending: never
/// eligible, so every scan has to look at all of them again.
const PROTECTED: i64 = 320;
/// Verified exports linked to attempts whose custody is retained: eligible.
const RETAINED: i64 = 30;
/// Pending exports younger than the orphan age: not eligible yet.
const YOUNG: i64 = 150;
/// Old pending exports whose owner (another session) holds the operation lock.
const HELD: i64 = 100;
/// Old pending exports without an owner: eligible.
const ORPHANS: i64 = 60;
/// Scan bound (p95) agreed for the task.
const P95_BOUND: Duration = Duration::from_millis(50);
const RUNS: usize = 40;

const LOCK_KEY: &str = "hashtextextended(o::TEXT,719247032)";

struct Seeded {
    protected: Vec<Uuid>,
    retained: Vec<Uuid>,
    young: Vec<Uuid>,
    held: Vec<Uuid>,
    orphans: Vec<Uuid>,
}

async fn ids(tx: &mut Transaction<'_, Postgres>, kind: &str) -> Vec<Uuid> {
    sqlx::query_scalar("SELECT op FROM scan_seed WHERE kind=$1 ORDER BY op")
        .bind(kind)
        .fetch_all(&mut **tx)
        .await
        .unwrap()
}

/// Clone the fixture's export, attempt, launch and authority rows into a
/// store the size of production. Triggers (quota guards, foreign keys) are off
/// while seeding; CHECK constraints and unique indexes still apply.
async fn seed(f: &common::profiled::Fixture, template: Uuid, now: i64) -> Seeded {
    let pool = f.db.pool().await;
    let attempt = f.profiled.offer.binding.attempt_id;
    use aq_server::execution::authority::hot::HotState;
    let initial = HotState::from_compat(&f.profiled).unwrap();
    sqlx::query("INSERT INTO profiled_authority_hot VALUES($1,$2,1,1,0)")
        .bind(attempt)
        .bind(json!(initial))
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    for sql in [
        "SET LOCAL session_replication_role=replica",
        "CREATE TEMP TABLE scan_seed(op UUID PRIMARY KEY,attempt UUID,kind TEXT NOT NULL) ON COMMIT DROP",
    ] {
        sqlx::query(sql).execute(&mut *tx).await.unwrap();
    }
    for (kind, n) in [
        ("released", RELEASED),
        ("protected", PROTECTED),
        ("retained", RETAINED),
        ("young", YOUNG),
        ("held", HELD),
        ("orphan", ORPHANS),
    ] {
        sqlx::query(
            "INSERT INTO scan_seed SELECT gen_random_uuid(), \
             CASE WHEN $1 IN ('protected','retained') THEN gen_random_uuid() END,$1 \
             FROM generate_series(1,$2)",
        )
        .bind(kind)
        .bind(n)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    let old = now - 8 * 24 * 3_600_000;
    sqlx::query(
        "INSERT INTO profiled_source_exports SELECT (jsonb_populate_record(NULL::profiled_source_exports, \
           to_jsonb(e) || jsonb_build_object('operation_id',s.op,'request_bytes',r.bytes, \
             'request_digest',encode(sha256(r.bytes),'hex'),'created_at_ms', \
             CASE s.kind WHEN 'young' THEN $3 ELSE $2 - (row_number() OVER (ORDER BY s.op)) END) \
           || CASE WHEN s.kind IN ('young','held','orphan') THEN jsonb_build_object('state','pending', \
                'charged_bytes',e.reserved_bytes,'verified_bytes',NULL,'verified_digest',NULL) \
              WHEN s.kind='released' THEN jsonb_build_object('state','released','charged_bytes',0, \
                'released_at_ms',$2,'release_actor','scan-seed') \
              ELSE '{}'::jsonb END)).* \
         FROM profiled_source_exports e CROSS JOIN scan_seed s \
         CROSS JOIN LATERAL (SELECT convert_to(jsonb_set(convert_from(e.request_bytes,'UTF8')::jsonb, \
           '{operation_id}',to_jsonb(s.op::TEXT))::TEXT,'UTF8') AS bytes) r \
         WHERE e.operation_id=$1",
    )
    .bind(template)
    .bind(old)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    for table in [
        "execution_attempts",
        "profiled_launches",
        "profiled_authority_hot",
    ] {
        let extra = if table == "execution_attempts" {
            "'offer_id',gen_random_uuid(),'session_id',gen_random_uuid(),'holds_task',false"
        } else {
            "'attempt_id',s.attempt"
        };
        sqlx::query(&format!(
            "INSERT INTO {table} SELECT (jsonb_populate_record(NULL::{table}, \
             to_jsonb(t) || jsonb_build_object('attempt_id',s.attempt,{extra}))).* \
             FROM {table} t CROSS JOIN scan_seed s WHERE t.attempt_id=$1 AND s.attempt IS NOT NULL"
        ))
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    // Finished attempts whose task claim is released: custody still pending
    // protects the export, retained custody does not.
    sqlx::query(
        "UPDATE profiled_authority_hot h SET state=jsonb_set(h.state || $1,'{retention}', \
           CASE s.kind WHEN 'retained' THEN $2 ELSE '{\"kind\":\"pending\"}'::jsonb END) \
         FROM scan_seed s WHERE h.attempt_id=s.attempt",
    )
    .bind(json!({
        "status":"finished",
        "stop":{"kind":"stopped","receipt":{"id":"fixture-stop","version":"1","digest":Digest::of(b"scan")}},
        "owner":{"guardian_id":Uuid::new_v4(),"launch_id":Uuid::new_v4(),"reservation_id":Uuid::new_v4()},
    }))
    .bind(json!({"kind":"retained","receipt":{
        "id":"aq.git-import-receipt/fixture","version":"1","digest":Digest::of(b"scan")
    }}))
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO profiled_launch_source_exports(attempt_id,operation_id) \
         SELECT attempt,op FROM scan_seed WHERE attempt IS NOT NULL",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let seeded = Seeded {
        protected: ids(&mut tx, "protected").await,
        retained: ids(&mut tx, "retained").await,
        young: ids(&mut tx, "young").await,
        held: ids(&mut tx, "held").await,
        orphans: ids(&mut tx, "orphan").await,
    };
    tx.commit().await.unwrap();
    sqlx::query("ANALYZE profiled_source_exports")
        .execute(&pool)
        .await
        .unwrap();
    // The fixture is only meaningful if custody protects what it should.
    let protected: Vec<bool> =
        sqlx::query_scalar("SELECT profiled_source_export_protected(o) FROM unnest($1::uuid[]) o")
            .bind([seeded.protected.clone(), seeded.retained.clone()].concat())
            .fetch_all(&pool)
            .await
            .unwrap();
    let (p, r) = protected.split_at(seeded.protected.len());
    assert!(p.iter().all(|v| *v), "pending custody protects its export");
    assert!(r.iter().all(|v| !*v), "retained custody does not");
    seeded
}

/// Another session owns these operations, the way a producer does.
async fn hold(pool: &PgPool, operations: &[Uuid]) -> (Transaction<'static, Postgres>, i32) {
    let mut owner = pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar(&format!(
        "SELECT pg_backend_pid() FROM (SELECT count(pg_advisory_xact_lock({LOCK_KEY})) \
         FROM unnest($1::uuid[]) o) held"
    ))
    .bind(operations)
    .fetch_one(&mut *owner)
    .await
    .unwrap();
    (owner, pid)
}

/// One dry candidate page as the reaper takes it, and how long the scan took.
async fn scan(pool: &PgPool, cutoff: i64) -> (Vec<Uuid>, Duration) {
    let mut tx = pool.begin().await.unwrap();
    aq_history_caps::source_exports::set_timeouts(&mut tx)
        .await
        .unwrap();
    aq_history_caps::source_exports::lock_staging(&mut tx)
        .await
        .unwrap();
    let start = Instant::now();
    let items =
        aq_history_caps::source_exports::orphans::reconcile(&mut tx, cutoff, 0, true, "scan")
            .await
            .unwrap();
    let elapsed = start.elapsed();
    tx.rollback().await.unwrap();
    (items.iter().map(|i| i.operation_id).collect(), elapsed)
}

/// Repeated dry scans: they agree, and their p95 is within the bound.
async fn measure(pool: &PgPool, cutoff: i64, label: &str) -> Vec<Uuid> {
    let mut times = Vec::with_capacity(RUNS);
    let mut pages = BTreeSet::new();
    for _ in 0..RUNS {
        let (page, elapsed) = scan(pool, cutoff).await;
        times.push(elapsed);
        pages.insert(page);
    }
    times.sort();
    let p95 = times[RUNS * 95 / 100 - 1];
    println!(
        "candidate scan {label}: p50 {:?}, p95 {:?}, max {:?}",
        times[RUNS / 2],
        p95,
        times[RUNS - 1]
    );
    assert_eq!(pages.len(), 1, "a dry scan is repeatable");
    assert!(
        p95 < P95_BOUND,
        "candidate scan p95 {p95:?} >= {P95_BOUND:?}"
    );
    pages.into_iter().next().unwrap()
}

fn set(ids: &[Uuid]) -> BTreeSet<Uuid> {
    ids.iter().copied().collect()
}

#[tokio::test]
async fn candidate_scan_is_fast_on_a_production_sized_store_and_selects_as_before() {
    let (f, request, _dir) = setup().await;
    let template = request.operation_id;
    let Reservation::Pending(token) = source_exports::reserve(&f.state, request).await.unwrap()
    else {
        panic!("expected a new export");
    };
    source_exports::finalize(&f.state, &token, &synthetic_fact(&token))
        .await
        .unwrap();
    let now = (NOW + 8 * 24 * 3_600_000) as i64;
    f.time.store(now, Ordering::SeqCst);
    let seeded = seed(&f, template, now).await;
    let pool = f.db.pool().await;
    let (owner, owner_pid) = hold(&pool, &seeded.held).await;
    let age = {
        let mut conn = pool.acquire().await.unwrap();
        aq_role_settings::selection_defaults(&mut conn)
            .await
            .unwrap()
            .source_export_orphan_age_ms as i64
    };
    let cutoff = now - age;

    let plan: Vec<String> = {
        let mut tx = pool.begin().await.unwrap();
        let sql = aq_history_caps::source_exports::orphans::candidate_scan_sql();
        let plan = sqlx::query_scalar(&format!("EXPLAIN (ANALYZE, BUFFERS) {sql}"))
            .bind(cutoff)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        plan
    };
    println!("candidate scan plan:\n{}", plan.join("\n"));
    let page = measure(&pool, cutoff, "with eligible exports").await;
    assert_eq!(page.len(), 64, "a page is bounded");

    // Releasing: every eligible export exactly once, across pages and two
    // concurrent reapers; nothing protected, young or owned.
    let eligible: BTreeSet<Uuid> = [&seeded.orphans[..], &seeded.retained[..], &[template]]
        .concat()
        .into_iter()
        .collect();
    let mut released = Vec::new();
    loop {
        let (a, b) = tokio::join!(
            source_exports::orphans::reconcile(&f.state, false, "reaper"),
            source_exports::orphans::reconcile(&f.state, false, "reaper"),
        );
        let mut tick = 0;
        for report in [a.unwrap(), b.unwrap()] {
            for item in report["items"].as_array().unwrap() {
                assert_eq!(item["released"], true, "{item}");
                released
                    .push(serde_json::from_value::<Uuid>(item["operation_id"].clone()).unwrap());
                tick += 1;
            }
        }
        if tick == 0 {
            break;
        }
    }
    assert_eq!(
        released.len(),
        eligible.len(),
        "no export is selected twice"
    );
    assert_eq!(set(&released), eligible);
    let states = |ids: Vec<Uuid>| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT state FROM profiled_source_exports WHERE operation_id=ANY($1)",
            )
            .bind(ids)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(states(seeded.protected.clone()).await, ["verified"]);
    assert_eq!(states(seeded.young.clone()).await, ["pending"]);
    assert_eq!(states(seeded.held.clone()).await, ["pending"]);

    // The steady state the reaper sees every second: nothing eligible, so
    // the scan has to look at every unreleased export.
    assert!(
        measure(&pool, cutoff, "with nothing eligible")
            .await
            .is_empty()
    );

    // No reaper session is left idle in a transaction holding an operation
    // lock. Only the owner still holds its locks. pg_locks also includes
    // parallel tests running in other databases on this cluster.
    let lingering: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks k JOIN pg_stat_activity a USING(pid) \
         WHERE a.datname=current_database() AND k.locktype='advisory' AND k.objsubid=1 AND k.pid<>$1 AND k.pid<>pg_backend_pid() \
         AND a.state LIKE 'idle in transaction%'",
    )
    .bind(owner_pid)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(lingering, 0);

    // Once the owner ends, its exports are eligible and released exactly once.
    owner.rollback().await.unwrap();
    let mut freed = Vec::new();
    loop {
        let report = source_exports::orphans::reconcile(&f.state, false, "reaper")
            .await
            .unwrap();
        let items = report["items"].as_array().unwrap();
        if items.is_empty() {
            break;
        }
        for item in items {
            freed.push(serde_json::from_value::<Uuid>(item["operation_id"].clone()).unwrap());
        }
    }
    assert_eq!(freed.len(), seeded.held.len());
    assert_eq!(set(&freed), set(&seeded.held));
    assert_eq!(states(seeded.protected).await, ["verified"]);
    assert_eq!(states(seeded.young).await, ["pending"]);
}

/// The 0281 per-export definition, verbatim, as `pg_temp.protected_0281`.
async fn previous_definition(tx: &mut Transaction<'_, Postgres>) {
    let src = include_str!("../../../migrations/0281_profiled_source_bundle_deletions.sql");
    let start = src
        .find("CREATE FUNCTION profiled_source_export_protected")
        .unwrap();
    let end = start + src[start..].find("$$;").unwrap() + 3;
    let sql = src[start..end].replace("profiled_source_export_protected", "pg_temp.protected_0281");
    sqlx::raw_sql(&sql).execute(&mut **tx).await.unwrap();
}

/// 0307 changes how protection is evaluated, not what it is: the set form
/// and the per-export form answer exactly as 0281 did, across attempt
/// statuses and custody kinds, with and without a hot authority row.
#[tokio::test]
async fn protection_set_answers_exactly_as_the_previous_definition() {
    let (f, request, _dir) = setup().await;
    let template = request.operation_id;
    let Reservation::Pending(token) = source_exports::reserve(&f.state, request).await.unwrap()
    else {
        panic!("expected a new export");
    };
    source_exports::finalize(&f.state, &token, &synthetic_fact(&token))
        .await
        .unwrap();
    let now = (NOW + 8 * 24 * 3_600_000) as i64;
    seed(&f, template, now).await;
    let pool = f.db.pool().await;
    let mut tx = pool.begin().await.unwrap();
    previous_definition(&mut tx).await;
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE profiled_authority_hot h SET state=CASE WHEN v.retention IS NULL \
           THEN jsonb_set(h.state,'{status}',to_jsonb(v.status)) #- '{retention}' \
           ELSE jsonb_set(jsonb_set(h.state,'{status}',to_jsonb(v.status)),'{retention}',v.retention) END \
         FROM (SELECT l.attempt_id, \
           (ARRAY['finished','declined','never_granted','granted','cancelling','offered'])[n%6+1] AS status, \
           (ARRAY['{\"kind\":\"pending\"}','{\"kind\":\"retained\"}','{\"kind\":\"not_required\"}', \
                  '{\"kind\":\"unknown\"}',NULL]::jsonb[])[(n/6)%5+1] AS retention \
           FROM (SELECT attempt_id,row_number() OVER (ORDER BY attempt_id)::int AS n \
                 FROM profiled_launch_source_exports) l) v \
         WHERE h.attempt_id=v.attempt_id",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "DELETE FROM profiled_authority_hot WHERE attempt_id IN \
         (SELECT attempt_id FROM profiled_launch_source_exports ORDER BY attempt_id LIMIT 7)",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let (rows, protected, differ, set_differ): (i64, i64, i64, i64) = sqlx::query_as(
        "WITH ops AS (SELECT operation_id AS op,pg_temp.protected_0281(operation_id) AS before \
                      FROM profiled_launch_source_exports), \
         set AS (SELECT * FROM profiled_source_exports_protected(ARRAY(SELECT op FROM ops)) s(op)) \
         SELECT count(*),count(*) FILTER (WHERE before), \
           count(*) FILTER (WHERE before<>profiled_source_export_protected(op)), \
           count(*) FILTER (WHERE before<>(op IN (SELECT op FROM set))) FROM ops",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(rows, PROTECTED + RETAINED);
    assert!(protected > 0 && protected < rows, "{protected} of {rows}");
    assert_eq!((differ, set_differ), (0, 0));
}
