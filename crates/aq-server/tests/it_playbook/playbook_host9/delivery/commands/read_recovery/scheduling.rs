//! Disposable mixed-load measurement. Both variants use the production quantum
//! and automatic loop with the same limits, protected storage, and fixture peers.
use super::*;
use aq_playbook_host::drive::{self, Backoff};
use aq_playbook_host::runner::Storage;
use aq_routing::classify::Offer;
use sqlx::Row;
use std::time::{Duration, Instant};
use tokio::sync::watch;

const PER_PROJECT: usize = 6;
const INTERVAL: Duration = Duration::from_secs(1);
const OBSERVATION: Duration = Duration::from_secs(360);

fn routing_draft() -> Value {
    let mut draft: Value = serde_json::from_str(DRAFT).unwrap();
    let fields = draft["entries"]["main"]["input"]["properties"]
        .as_object_mut()
        .unwrap();
    fields.remove("project");
    fields.remove("result");
    draft["entries"]["main"]["input"]["required"] = json!(["task", "version"]);
    draft["triggers"] = json!([{
        "id": "route-needed", "event": "aq.work.route_needed", "entry": "main",
        "input": {"op": "object", "fields": {
            "task": {"op": "ref", "root": "event", "path": ["subject", "id"]},
            "version": {"op": "ref", "root": "event", "path": ["subject", "revision"]}
        }}
    }]);
    let steps = draft["steps"].as_object_mut().unwrap();
    steps.remove("await_publish");
    steps.remove("publish");
    steps.get_mut("read").unwrap()["edges"]["observed"] = json!("route");
    let subject = steps["read"]["op"]["input"]["fields"]["subject"].clone();
    steps.insert("route".into(), json!({
        "op": {"kind":"invoke", "command":"work.route", "bind":"route", "input": {
            "op":"object", "fields": {
                "subject":subject, "level":{"op":"literal","value":"standard-high"},
                "harnesses":{"op":"literal","value":[]}, "providers":{"op":"literal","value":[]},
                "prefer":{"op":"literal","value":[]}, "hold":{"op":"literal","value":false},
                "reasons":{"op":"literal","value":[{"code":"level_from_kind","detail":"Fixture route"}]},
                "classification":{"op":"literal","value":null}
            }
        }},
        "edges":{"routed":"delivered","refused":"failed","stale":"failed"},
        "on_error":"failed"
    }));
    draft
}

pub(super) fn with_scope_branch(mut draft: Value) -> Value {
    draft["entries"]["main"]["start"] = json!("scope");
    draft["steps"]["scope"] = json!({
        "op": {"kind":"decide", "predicate":{"op":"literal","value":true}},
        "edges":{"true":"read","false":"ended","unknown":"failed"}
    });
    draft
}

async fn seed_wave(h: &D, pool: &sqlx::PgPool) -> Vec<Pending> {
    let projects = [h.scope.project_id, h.other_project];
    h.routing.on_router.lock().unwrap().extend(projects);
    h.routing.options.lock().unwrap().classes.insert(
        "standard-high".parse().unwrap(),
        vec![Offer {
            provider: "openai".into(),
            harness: "codex".into(),
        }],
    );
    let mut results = Vec::new();
    for position in 0..PER_PROJECT {
        for (project_order, project) in projects.into_iter().enumerate() {
            let (task, result) = h.stopped(project, "success");
            h.seed_publication_result(&identity(task, &result, &oid('a')))
                .await;
            results.push(result);

            let task = h.graph.task("Ready for a route", json!({}));
            h.routing
                .located
                .lock()
                .unwrap()
                .insert(task, (h.scope.workspace_id, project));
            sqlx::query("INSERT INTO route_needed_emissions(task_id,task_version,emitted_at_ms,wanted_version,wanted_at_ms,workspace_id,project_id,wanted_since_ms) VALUES($1,0,0,3,$2,$3,$4,$2)")
                .bind(task).bind(h.clock() - 100 + (2 * position + project_order) as i64)
                .bind(h.scope.workspace_id).bind(project)
                .execute(pool).await.unwrap();
        }
    }
    results
}

#[derive(Debug)]
struct Sample {
    run: String,
    cohort: String,
    admitted: i64,
    branch: Option<i64>,
    intent: Option<i64>,
    dispatch: Option<i64>,
    routed: Option<i64>,
    rejection: bool,
    read_dispatches: i64,
}

// Routing events retain their destinations in the engine's replay window.
// Read that mapping after the driver stops so cohort assignment has no effect
// on timing and works even for runs that never reached work.read.
async fn routing_projects(h: &D) -> BTreeMap<String, Uuid> {
    let url = engine_database(h);
    let namespace = h.service.namespace.engine_namespace();
    let state = tokio::task::spawn_blocking(move || {
        engine_storage(&url)
            .unwrap()
            .load(&namespace)
            .unwrap()
            .state
    })
    .await
    .unwrap();
    let located = h.routing.located.lock().unwrap();
    let mut projects = BTreeMap::new();
    for event in state.events.values() {
        if event.envelope.contract.name != "aq.work.route_needed" {
            continue;
        }
        let task = Uuid::parse_str(event.envelope.subject.as_deref().unwrap()).unwrap();
        let (_, project) = located[&task];
        for run in event.destinations.iter().filter_map(|d| d.run.as_ref()) {
            projects.insert(run.clone(), project);
        }
    }
    projects
}

// A single SQL snapshot sees runs either in the live projection or in history,
// including runs with no first intent yet.
async fn samples(h: &D, pool: &sqlx::PgPool, routing: &str) -> Vec<Sample> {
    let routed = json!(routing_projects(h).await);
    sqlx::query(
        "WITH delivery AS (
           SELECT jsonb_array_elements_text(engine_receipt->'runs') AS run_id,
             engine_receipt#>>'{result_ready,project_id}' AS project
           FROM playbook_outbox WHERE namespace_id=$2 AND generation=1 AND engine_receipt ? 'result_ready'
         ), rows AS (
           SELECT run_id,kind,public_value FROM aq_playbooks.inspection_rows WHERE namespace=$1
           UNION ALL
           SELECT run_id,kind,public_value FROM aq_playbooks.run_history WHERE namespace=$1
         )
         SELECT r.run_id, (CASE WHEN d.run_id IS NULL THEN 'routing' ELSE 'delivery' END) ||
           (CASE WHEN COALESCE(d.project, $5::jsonb->>r.run_id)=$4 THEN '/home'
                 WHEN COALESCE(d.project, $5::jsonb->>r.run_id) IS NULL THEN '/unknown'
                 ELSE '/other' END) AS cohort,
           (r.public_value->>'admitted_at_ms')::bigint AS admitted, times.*
         FROM rows r LEFT JOIN delivery d USING(run_id)
         CROSS JOIN LATERAL (
           SELECT min((public_value->>'at_ms')::bigint) FILTER (WHERE public_value->>'kind'='branch') AS branch,
             min((public_value->>'at_ms')::bigint) FILTER (WHERE public_value->>'kind'='intent') AS intent,
             min((public_value->>'at_ms')::bigint) FILTER (WHERE public_value->>'kind'='dispatch') AS dispatch,
             min((public_value->>'at_ms')::bigint) FILTER (
               WHERE public_value->>'kind'='command_result' AND public_value->>'step'='route'
                 AND public_value#>>'{detail,outcome}'='routed') AS routed,
             count(*) FILTER (WHERE public_value->>'kind' IN ('command_deadline_expired','operation_rejected'))>0 AS rejection,
             count(*) FILTER (WHERE public_value->>'kind'='dispatch' AND public_value->>'step'='read') AS read_dispatches
           FROM rows WHERE kind='receipts' AND run_id=r.run_id
         ) times
         WHERE r.kind='runs' AND (d.run_id IS NOT NULL OR r.public_value->>'artifact'=$3)",
    )
    .bind(h.service.namespace.engine_namespace())
    .bind(h.service.namespace.namespace_id)
    .bind(routing)
    .bind(h.scope.project_id.to_string())
    .bind(routed)
    .map(|row| Sample {
        run: row.get("run_id"),
        cohort: row.get("cohort"),
        admitted: row.get("admitted"),
        branch: row.get("branch"),
        intent: row.get("intent"),
        dispatch: row.get("dispatch"),
        routed: row.get("routed"),
        rejection: row.get("rejection"),
        read_dispatches: row.get("read_dispatches"),
    })
    .fetch_all(pool).await.unwrap()
}

fn report(samples: &[Sample]) {
    let mut groups: BTreeMap<&str, Vec<&Sample>> = BTreeMap::new();
    let mut changes = Vec::new();
    for s in samples {
        groups.entry(&s.cohort).or_default().push(s);
        changes.push((s.admitted, 1));
        changes.extend(s.intent.map(|at| (at, -1)));
    }
    // Every pre-intent path in this fixture consists of one Decide followed
    // by Invoke. Its admitted runs are runnable throughout this interval.
    changes.sort_unstable_by_key(|&(at, delta)| (at, -delta));
    let peak = changes
        .iter()
        .scan(0, |backlog, (_, delta)| {
            *backlog += delta;
            Some(*backlog)
        })
        .max()
        .unwrap_or(0);
    println!("peak pre-intent runnable backlog={peak} (admissions ordered first at equal ms)");
    let without_intent = samples.iter().filter(|s| s.intent.is_none()).count();
    println!("admitted without first intent at observation end={without_intent}");
    for (group, runs) in groups {
        println!("{group} admitted={}", runs.len());
        let statistics = |label: &str, elapsed: Vec<Option<i64>>| {
            let mut observed: Vec<_> = elapsed.into_iter().flatten().collect();
            observed.sort_unstable();
            let quantile = |numerator: usize| {
                observed.get((observed.len() * numerator).div_ceil(10).saturating_sub(1))
            };
            println!(
                "{group} {label} ms: n={} censored={} median={:?} p90={:?}",
                observed.len(),
                runs.len() - observed.len(),
                quantile(5),
                quantile(9)
            );
        };
        statistics(
            "admission→branch",
            runs.iter()
                .map(|r| r.branch.map(|at| at - r.admitted))
                .collect(),
        );
        statistics(
            "branch→intent",
            runs.iter().map(|r| Some(r.intent? - r.branch?)).collect(),
        );
        statistics(
            "admission→intent",
            runs.iter()
                .map(|r| r.intent.map(|at| at - r.admitted))
                .collect(),
        );
        statistics(
            "intent→dispatch",
            runs.iter().map(|r| Some(r.dispatch? - r.intent?)).collect(),
        );
        statistics(
            "admission→dispatch",
            runs.iter()
                .map(|r| r.dispatch.map(|at| at - r.admitted))
                .collect(),
        );
        if group.starts_with("routing") {
            statistics(
                "admission→routed",
                runs.iter()
                    .map(|r| r.routed.map(|at| at - r.admitted))
                    .collect(),
            );
        }
    }
}

#[tokio::test]
#[ignore = "disposable PostgreSQL mixed-load measurement"]
async fn mixed_automatic_driver_first_dispatch() {
    let (mut h, fake) = harness().await;
    h.service.installation_routing = true;
    // The fixture measures the first announcement. Suppress a repeat after
    // the fixture publisher finishes because the result port keeps it pending.
    h.limits(DeliveryLimits {
        decision_repeat_ms: 600_000,
        ..DeliveryLimits::default()
    })
    .await;
    let pool = h.pool().await;
    let driver = open_driver(&h).await;
    install_draft(
        &h,
        &driver,
        builtin::delivery(false),
        with_scope_branch(serde_json::from_str(DRAFT).unwrap()),
    )
    .await;
    let routing = install_draft(
        &h,
        &driver,
        builtin::routing(),
        with_scope_branch(routing_draft()),
    )
    .await;
    let results = seed_wave(&h, &pool).await;

    let namespace = h.service.namespace.engine_namespace();
    let revision = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT revision FROM aq_playbooks.namespaces WHERE namespace=$1",
        )
        .bind(&namespace)
        .fetch_one(&pool)
    };
    let before = revision().await.unwrap();
    let (stop, receiver) = watch::channel(false);
    let start = Instant::now();
    let start_utc = chrono::Utc::now();
    let initial = h.clock();
    let clock = h.f.time.clone();
    let clock_task = tokio::spawn(async move {
        loop {
            clock.store(
                initial + start.elapsed().as_millis() as i64,
                Ordering::SeqCst,
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let driver = Arc::new(driver);
    let drive_task = tokio::spawn(drive::run(
        receiver,
        Backoff::new(INTERVAL, Duration::from_secs(30)),
        {
            let driver = driver.clone();
            move || {
                let driver = driver.clone();
                async move { driver.quantum().await.map(|tick| tick["more"] == true) }
            }
        },
        |error, delay| panic!("failed quantum {error:?}, retry in {delay:?}"),
    ));

    let pushes = || {
        fake.log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with("publish "))
            .count()
    };
    // Use the same observation cap in both variants. The measured endpoints
    // are dispatch, a recorded route, and fenced publication.
    while start.elapsed() < OBSERVATION {
        if h.routing.writes.lock().unwrap().len() >= 2 * PER_PROJECT && pushes() >= results.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let _ = stop.send(true);
    drive_task.await.unwrap();
    clock_task.abort();
    println!(
        "observation {} to {} ({} ms), offered={} namespace revisions={}",
        start_utc,
        chrono::Utc::now(),
        start.elapsed().as_millis(),
        4 * PER_PROJECT,
        revision().await.unwrap() - before
    );
    let samples = samples(&h, &pool, &routing).await;
    report(&samples);
    if let Some(first) = samples
        .iter()
        .filter(|s| s.cohort.starts_with("delivery"))
        .min_by_key(|s| (s.admitted, &s.run))
    {
        println!("delivery receipt timestamps (fixture epoch {initial} = {start_utc}): {first:?}");
    }
    assert_eq!(samples.len(), 4 * PER_PROJECT);
    for cohort in [
        "delivery/home",
        "delivery/other",
        "routing/home",
        "routing/other",
    ] {
        assert_eq!(
            samples.iter().filter(|s| s.cohort == cohort).count(),
            PER_PROJECT,
            "{cohort}"
        );
    }
    for s in &samples {
        assert!(s.admitted <= s.branch.unwrap());
        assert!(s.branch.unwrap() <= s.intent.unwrap());
        assert!(s.intent.unwrap() <= s.dispatch.unwrap());
        if s.cohort.starts_with("routing") {
            assert!(s.dispatch.unwrap() <= s.routed.unwrap());
        }
        assert_eq!(s.read_dispatches, 1);
        assert!(!s.rejection, "{s:?}");
    }
    let writes = h.routing.writes.lock().unwrap().clone();
    assert_eq!(writes.len(), 2 * PER_PROJECT);
    assert_eq!(
        writes
            .iter()
            .map(|(task, _)| task)
            .collect::<BTreeSet<_>>()
            .len(),
        writes.len()
    );
    assert_eq!(pushes(), results.len());
    for result in results {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM retained_publication_dispatches WHERE report_id=$1",
        )
        .bind(result.result_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1, "one fenced publication per result");
    }
    driver.stop().await.unwrap();
}
