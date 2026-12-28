//! Task 04507839. After 69bfbd7b (rolling deletion outside the driver gate,
//! task 38ec75aa) production still showed released attempts whose retained
//! results sat in `result_ready` with no delivery decision (8dd41107 among
//! them, with `published_without_pull_request`), and
//! `playbook.inspection.runs` refused with `playbook_capacity_exhausted`.
//!
//! Real here, as in the parent modules: the driver's quanta, the engine on
//! protected PostgreSQL, the host's delivery commands, the operation runner,
//! the retained-publication fence, and the server's own record of results
//! ([`PgDelivery`]): it alone names the result waiting for a decision and
//! fences its announcement on the attempt's claim. The attempt is in the
//! shape settlement leaves it: finished, stopped, its source retained and its
//! effects quiescent. Synthetic: Graph, the facts of the latest result (the
//! fixture port), central Git and the forge ([`super::Fake`]).
use super::*;
use aq_server::playbooks::domain::delivery_store::{DeliveryPort, PgDelivery};
use sqlx::Connection;
use std::time::Duration;

/// What settlement leaves of a released attempt (aq-server 38ec75aa/9d17fab3
/// and the others of the report): finished and stopped, its source retained,
/// its effects quiescent.
fn released_state() -> Value {
    json!({"schema_version": 1, "status": "finished", "revoked": false,
        "stop": {"kind": "stopped"}, "retention": {"kind": "retained"},
        "effects": {"kind": "quiescent"}})
}

/// The server's record of results decides which results wait for a decision
/// and fences their announcement; the facts of a task's latest result stay the
/// fixture port's (they need no retained source here).
struct Recorded {
    db: PgDelivery,
    fixture: Arc<Port>,
}
#[async_trait::async_trait]
impl DeliveryPort for Recorded {
    async fn pending(&self, projects: Option<&[Uuid]>, limit: u32) -> Result<Vec<Pending>> {
        self.db.pending(projects, limit).await
    }
    async fn lock_pending(&self, db: &mut sqlx::PgConnection, result: &Pending) -> Result<bool> {
        self.db.lock_pending(db, result).await
    }
    async fn lock_announcement(
        &self,
        db: &mut sqlx::PgConnection,
        pending: &Pending,
    ) -> Result<bool> {
        self.db.lock_announcement(db, pending).await
    }
    async fn latest(&self, task: Uuid) -> Result<Option<Latest>> {
        self.fixture.latest(task).await
    }
    async fn bound(&self, project: Uuid) -> Result<bool> {
        self.fixture.bound(project).await
    }
    async fn has_result(&self, task: Uuid, result: Uuid) -> Result<bool> {
        self.fixture.has_result(task, result).await
    }
}

/// The released attempt of `p`, as the server records it: its authority in
/// [`released_state`], `p` its result head, and its launch's task workspace.
async fn release(h: &D, p: &Pending) {
    let pool = h.pool().await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_authority_hot(attempt_id,state,record_revision,authority_revision,grant_revision) VALUES($1,$2,1,1,0)")
        .bind(p.attempt_id).bind(released_state()).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO profiled_result_heads(attempt_id,report_id) VALUES($1,$2)")
        .bind(p.attempt_id)
        .bind(p.result_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_launches SET execution_spec=jsonb_set(execution_spec,'{task}',jsonb_build_object('workspace_id',$2::uuid)) WHERE attempt_id=$1")
        .bind(p.attempt_id).bind(p.workspace_id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

/// The engine's storage, whose commits wait up to `lock` for a row lock.
fn storage(
    url: &reqwest::Url,
    lock: Duration,
) -> std::result::Result<store::PostgresStorage, HostError> {
    let config: pg::Config = url.as_str().parse().unwrap();
    let client = config.connect(pg::NoTls).map_err(|_| HostError::Unknown)?;
    let keys =
        store::ProtectionKeyring::new("test", BTreeMap::from([("test".into(), [9; 32])])).unwrap();
    protected::storage(client, keys, Duration::from_secs(10), lock)
}

/// A delivery namespace whose active playbook is [`OPENS`], with one released
/// attempt's retained result (head `a…`) that only the server's record names.
async fn released(limits: aq_playbook_host::Limits, lock: Duration) -> Recovery {
    let (h, fake) = harness().await;
    let (task, original) = h.stopped(h.scope.project_id, "success");
    h.seed_publication_result(&identity(task, &original, &oid('a')))
        .await;
    release(&h, &original).await;
    // The fixture port names no pending result: the server's record does.
    h.port.pending.lock().unwrap().clear();
    let pool = h.pool().await;
    let pending = PgDelivery(pool.clone()).pending(None, 8).await.unwrap();
    assert_eq!(pending, [original]);
    h.service.retire_runtime(&h.runtime).await.unwrap();
    let recorded = Recorded {
        db: PgDelivery(pool),
        fixture: h.port.clone(),
    };
    let service = h.service.clone().with_delivery(Arc::new(recorded));
    let url = engine_database(&h);
    let driver = Driver::start(service, limits, move || storage(&url, lock));
    let driver = driver.await.unwrap();
    let draft = serde_json::from_str(OPENS).unwrap();
    install_draft(&h, &driver, builtin::delivery(false), draft).await;
    Recovery {
        h,
        fake,
        driver,
        task,
        original,
    }
}

impl Recovery {
    /// Quanta at the current time until the task read shows the pull
    /// request's check wait (`PR #7`).
    async fn until_checking(&self) -> String {
        for _ in 0..40 {
            self.driver.quantum().await.unwrap();
            if let Some(checking) = self.checking().await {
                return checking;
            }
        }
        panic!(
            "no pull request: {:?} {:?} {:?}",
            self.runs().await,
            self.publications().await,
            self.task_read().await
        );
    }
    /// The decision delivery recorded for the original result.
    async fn decision(&self) -> Option<String> {
        let sql = "SELECT decision FROM delivery_decisions WHERE result_id=$1";
        let query = sqlx::query_scalar(sql).bind(self.original.result_id);
        query.fetch_optional(&self.h.pool().await).await.unwrap()
    }
}

/// Criterion 1: a released attempt's retained result with its
/// `aq.work.result_ready` gets its delivery decision from the one run that
/// event starts: the run reads the task, publishes the branch once and opens
/// the pull request; once checks pass it merges and records the decision.
#[tokio::test]
async fn a_released_retained_result_is_delivered_by_the_first_run_its_event_starts() {
    let r = released(Default::default(), Duration::from_millis(500)).await;
    let checking = r.until_checking().await;
    assert!(checking.contains("PR #7"), "{checking}");
    let announced = r.announced().await;
    assert_eq!(
        announced.len(),
        1,
        "one aq.work.result_ready: {announced:?}"
    );
    let runs = r.runs().await;
    assert_eq!(runs.len(), 1, "{runs:?}");
    let run = &runs[0].id;
    assert_eq!(announced[0].1, json!([run]), "{announced:?}");
    let publications = r.publications().await;
    assert_eq!(publications.len(), 1, "{publications:?}");
    assert_eq!(
        (&publications[0].run, publications[0].status.as_str()),
        (run, "published")
    );
    assert_eq!(
        r.effect(run, "pull_request.open").await.as_deref(),
        Some("completed")
    );
    assert_eq!((r.pushes().len(), r.opened()), (1, 1));
    let wait = r.task_read().await;
    assert!(wait.get("reason_code").is_none(), "{wait}");
    assert!(
        wait["message"].as_str().unwrap().contains("PR #7"),
        "{wait}"
    );
    assert_eq!(r.decision().await, None, "checks are pending");

    // Checks pass: the same run merges, completes the task and records it.
    *r.fake.checks.lock().unwrap() = (aq_delivery::ChecksState::Passed, vec![]);
    let poll = aq_role_settings::delivery::DeliveryLimits::default().github_poll_interval_ms;
    r.h.later(poll as i64);
    let runs = r
        .until("the run delivers", |runs| {
            runs.iter()
                .any(|item| &item.id == run && item.outcome.as_deref() == Some("delivered"))
        })
        .await;
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(r.settled(), [("complete".into(), r.original.result_id)]);
    let decision = r.decision().await;
    assert!(decision.is_some(), "no delivery decision recorded");
    println!(
        "evidence: {}",
        json!({"task": r.task, "result": r.original.result_id, "run": run,
            "decision": decision, "pushes": r.pushes().len(), "opened": r.opened()})
    );
    r.driver.stop().await.unwrap();
}

/// Criterion 1, the `published_without_pull_request` case (8dd41107): the
/// first run's publication completes after the run stopped waiting for it,
/// so the result is published and no pull request is open. The next
/// announcement starts exactly one run, which reuses the publication without
/// a second push and opens the pull request.
#[tokio::test]
async fn a_released_result_published_without_its_pull_request_gets_it_from_the_next_run() {
    let r = released(Default::default(), Duration::from_millis(500)).await;
    let repeat = aq_role_settings::delivery::DeliveryLimits::default().decision_repeat_ms as i64;
    for _ in 0..40 {
        r.driver.quantum().await.unwrap();
        if !r.publications().await.is_empty() {
            break;
        }
    }
    *r.fake.stalled.lock().unwrap() = true;
    let first = r.publications().await;
    assert_eq!(first.len(), 1, "{first:?}");
    r.h.later(PUBLISH_JOIN_MS + 1);
    let runs = r
        .until("the first run stops waiting", |runs| {
            runs.len() == 1 && runs[0].step == "failed"
        })
        .await;
    let first_run = runs[0].id.clone();
    *r.fake.stalled.lock().unwrap() = false;
    r.until("the first run finishes", |runs| {
        runs.iter()
            .any(|run| run.id == first_run && run.status == "completed")
    })
    .await;
    assert_eq!(r.operations("branch.publish").await[0].1, "published");
    assert_eq!((r.pushes().len(), r.opened()), (1, 0));
    let wait = r.task_read().await;
    assert_eq!(wait["code"], "result_ready", "{wait}");
    assert_eq!(wait["wake_condition"], "delivery_reconciliation", "{wait}");
    assert_eq!(
        wait["reason_code"], "published_without_pull_request",
        "{wait}"
    );
    assert_eq!(r.decision().await, None);
    assert_eq!(r.announced().await.len(), 1);

    // The ordinary timer: one more announcement, one more run, the pull request.
    r.h.later(repeat);
    let checking = r.until_checking().await;
    assert!(checking.contains("PR #7"), "{checking}");
    let announced = r.announced().await;
    assert_eq!(announced.len(), 2, "{announced:?}");
    let runs = r.runs().await;
    assert_eq!(runs.len(), 2, "{runs:?}");
    let next = runs.iter().find(|run| run.id != first_run).unwrap();
    assert_eq!(announced[1].1, json!([next.id]), "{announced:?}");
    assert_eq!(
        r.effect(&next.id, "pull_request.open").await.as_deref(),
        Some("completed")
    );
    assert_eq!(r.published_without_pull_request().await, None);
    assert_eq!((r.pushes().len(), r.opened()), (1, 1), "no second push");
    let wait = r.task_read().await;
    assert!(wait.get("reason_code").is_none(), "{wait}");
    r.driver.stop().await.unwrap();
}

/// Whether the engine's session waits for a row lock on its namespace.
async fn commit_waits(engine: &sqlx::PgPool) -> bool {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE '%aq_playbooks.namespaces%FOR UPDATE%')")
        .fetch_one(engine)
        .await
        .unwrap()
}

/// Criterion 2: `playbook.inspection.runs` is read-only and takes no engine
/// admission capacity. The owner thread is held in a commit and its work
/// queue is full, so the next engine call is refused as
/// `playbook_capacity_exhausted`; the inspection of the runs is still
/// answered, as soon as the commit ends.
#[tokio::test]
async fn inspection_runs_is_answered_while_the_engine_work_queue_is_full() {
    use aq_server::playbooks::domain::Error;
    let limits = aq_playbook_host::Limits {
        work_queue: 1,
        ..Default::default()
    };
    // A commit waits up to 5 s for its namespace row.
    let r = released(limits, Duration::from_secs(5)).await;
    let runs = r.until("a run starts", |runs| !runs.is_empty()).await;
    let url = engine_database(&r.h);
    let engine = sqlx::PgPool::connect(url.as_str()).await.unwrap();

    // A reader holds the engine namespace row: commits wait, reads do not.
    let mut reader = sqlx::PgConnection::connect(url.as_str()).await.unwrap();
    let mut held = reader.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM aq_playbooks.namespaces WHERE namespace=$1 FOR SHARE")
        .bind(r.h.service.namespace.engine_namespace())
        .fetch_one(&mut *held)
        .await
        .unwrap();
    // The owner thread commits an install, and waits for the row.
    let source = builtin::delivery(false);
    let catalog = request::pinned_catalog(&source).unwrap();
    let artifact = draft::seal(&draft::Workspace {
        markdown: source.purpose.clone(),
        record: request::engine_record(&source, "inspection-capacity"),
        catalog: request::catalog_for(&source, &catalog).unwrap(),
        facts: BTreeMap::new(),
        draft: serde_json::from_str(OPENS).unwrap(),
    })
    .unwrap();
    let install = r.driver.install(artifact);
    tokio::pin!(install);
    let waits = async {
        while !commit_waits(&engine).await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        biased;
        installed = &mut install => panic!("the install did not wait: {installed:?}"),
        () = waits => {}
    }
    // Work fills the work queue until the next call is refused for capacity.
    loop {
        match tokio::time::timeout(Duration::from_millis(50), r.driver.recover()).await {
            Ok(Err(Error::Overloaded)) => break,
            Ok(other) => panic!("the work queue took more: {other:?}"),
            // Queued behind the install: it holds the work queue's one slot.
            Err(_) => {}
        }
    }
    // The inspection is taken while the queue is full and answered once the
    // commit ends (the reader lets go of the row).
    let release_row = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        held.rollback().await.unwrap();
    };
    let (page, ()) = tokio::join!(
        r.driver.inspect_runs(r.h.f.actor, Default::default()),
        release_row
    );
    assert_ne!(
        page.as_ref().err(),
        Some(&Error::Overloaded),
        "playbook_capacity_exhausted"
    );
    let page = page.unwrap();
    assert!(
        page.items.iter().any(|run| run.id == runs[0].id),
        "{page:?}"
    );
    install.await.unwrap();
    r.driver.stop().await.unwrap();
}
