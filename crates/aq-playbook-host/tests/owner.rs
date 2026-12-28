use aq_playbook_host::{Error, Limits as HostLimits, Owner, Request};
use aq_playbooks_model::*;
use aq_playbooks_runner::{IndexPage, IndexQuery, MemoryStorage, Storage, StorageError};
#[path = "common/observed.rs"]
mod observed;
use observed::{Observed, Probe};

use std::{
    collections::BTreeSet,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
mod common;
use common::{artifact, install};
const DEADLINE: Duration = Duration::from_secs(5);
#[tokio::test(flavor = "current_thread")]
async fn actual_engine_install_admit_tick_inspect_and_explicit_stop() {
    let store = MemoryStorage::default();
    let inspect = store.clone();
    let owner = Owner::start("pure".into(), HostLimits::default(), move || Ok(store))
        .await
        .unwrap();
    let run = install(&owner).await;
    let live = Request::Runs {
        after: None,
        limit: 1,
    };
    let page = owner.call(live, DEADLINE).await.unwrap();
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    owner
        .call(Request::Tick { now_ms: 2 }, DEADLINE)
        .await
        .unwrap();
    // A finished run leaves the State in the commit that finishes it;
    // inspection serves it from history.
    assert!(inspect.load("pure").unwrap().state.runs.get(&run).is_none());
    let page = owner
        .call(
            Request::Runs {
                after: None,
                limit: 1,
            },
            DEADLINE,
        )
        .await
        .unwrap();
    assert!(page["items"].as_array().unwrap().is_empty());
    let page = owner
        .call(
            Request::Inspect {
                query: aq_playbooks_runner::InspectionQuery {
                    kind: aq_playbooks_runner::InspectionKind::Runs,
                    run: Some(run.clone()),
                    after: None,
                    limit: 1,
                },
            },
            DEADLINE,
        )
        .await
        .unwrap();
    assert_eq!(page["items"][0]["id"], run.as_str());
    assert_eq!(page["items"][0]["status"], "completed");
    #[cfg(feature = "scoped_playbooks")]
    assert_eq!(
        page["items"][0].get("output"),
        Some(&serde_json::Value::Null)
    );
    #[cfg(not(feature = "scoped_playbooks"))]
    assert!(page["items"][0].get("output").is_none());
    owner.call(Request::Stop, DEADLINE).await.unwrap();
    assert!(matches!(
        owner.call(Request::Tick { now_ms: 3 }, DEADLINE).await,
        Err(Error::Stopped)
    ));
}
#[tokio::test]
async fn unsupported_contracts_and_bounds_refused_before_install() {
    let store = MemoryStorage::default();
    let inspect = store.clone();
    let owner = Owner::start("refuse".into(), HostLimits::default(), move || Ok(store))
        .await
        .unwrap();
    let mut a = artifact();
    a.content.registry.events.insert(
        "fake.event".into(),
        EventContract {
            sensitive_payload_fields: BTreeSet::new(),
            name: "fake.event".into(),
            version: "1".into(),
            payload: Schema::Null,
            trusted_producers: BTreeSet::new(),
            scopes: BTreeSet::new(),
            correlation_fields: BTreeSet::new(),
            subject_field: None,
            revision_field: None,
            max_payload_bytes: 100,
            retention_ms: 1,
        },
    );
    assert!(matches!(
        owner
            .call(
                Request::Install {
                    artifact: Box::new(a)
                },
                DEADLINE
            )
            .await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        owner
            .call(
                Request::Runs {
                    after: None,
                    limit: 101
                },
                DEADLINE
            )
            .await,
        Err(Error::Invalid)
    ));
    assert!(inspect.load("refuse").unwrap().state.artifacts.is_empty());
}
#[derive(Clone, Default)]
struct Gate {
    entered: Arc<AtomicBool>,
    state: Arc<(Mutex<bool>, Condvar)>,
    /// The next commit blocks too (once).
    commit: Arc<AtomicBool>,
}
impl Gate {
    fn block(&self) {
        self.entered.store(true, Ordering::Release);
        let (lock, cv) = &*self.state;
        let mut open = lock.lock().unwrap();
        while !*open {
            open = cv.wait(open).unwrap();
        }
    }
    fn release(&self) {
        let (lock, cv) = &*self.state;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
}
impl Probe for Gate {
    fn supports_catalog(&self) -> bool {
        true
    }
    fn swapping(&self) {
        if self.commit.swap(false, Ordering::AcqRel) {
            self.block();
        }
    }
    fn query(
        &self,
        store: &MemoryStorage,
        namespace: &str,
        query: &IndexQuery,
    ) -> Result<IndexPage, StorageError> {
        self.block();
        store.query(namespace, query)
    }
}
#[tokio::test(flavor = "current_thread")]
async fn blocked_storage_does_not_block_async_control_and_control_queue_is_reserved() {
    let gate = Gate::default();
    let backend = Observed {
        inner: MemoryStorage::default(),
        probe: gate.clone(),
    };
    let owner = Owner::start(
        "blocked".into(),
        HostLimits {
            work_queue: 1,
            control_queue: 1,
            read_queue: 1,
            ..Default::default()
        },
        move || Ok(backend),
    )
    .await
    .unwrap();
    let blocked = start_blocked_query(&owner, &gate).await;
    // Current-thread executor remains responsive despite synchronous storage hold.
    tokio::time::timeout(Duration::from_millis(100), async {
        tokio::task::yield_now().await;
    })
    .await
    .unwrap();
    assert!(matches!(
        owner
            .call(
                Request::Runs {
                    after: None,
                    limit: 1
                },
                Duration::from_millis(10)
            )
            .await,
        Err(Error::Unknown)
    ));
    assert!(matches!(
        owner
            .call(
                Request::Runs {
                    after: None,
                    limit: 1
                },
                DEADLINE
            )
            .await,
        Err(Error::Overloaded)
    ));
    assert!(matches!(
        owner.call(Request::Stop, Duration::from_millis(10)).await,
        Err(Error::Unknown)
    ));
    // Control remains queued independently but cannot interrupt the blocked call.
    assert!(matches!(
        owner.call(Request::Stop, DEADLINE).await,
        Err(Error::Overloaded)
    ));
    gate.release();
    blocked.await.unwrap().unwrap();
    wait_until_retired(&owner).await;
}

/// Task 04507839: inspection is read-only and takes no admission capacity.
/// While the owner thread is busy and its work queue is full, so that the
/// next admission is refused as `Overloaded` (`playbook_capacity_exhausted`),
/// an inspection of the runs is still taken and answered.
#[tokio::test(flavor = "current_thread")]
async fn inspection_is_answered_while_the_work_queue_is_full() {
    use aq_playbooks_runner::{InspectionKind, InspectionQuery};
    let gate = Gate::default();
    let backend = Observed {
        inner: MemoryStorage::default(),
        probe: gate.clone(),
    };
    let limits = HostLimits {
        work_queue: 1,
        ..Default::default()
    };
    let owner = Owner::start("busy".into(), limits, move || Ok(backend))
        .await
        .unwrap();
    let run = install(&owner).await;
    // The owner thread is held in storage.
    let blocked = start_blocked_query(&owner, &gate).await;
    // Work fills the work queue: the next admission is refused for capacity.
    let tick = |now_ms, deadline| owner.call(Request::Tick { now_ms }, deadline);
    assert!(matches!(
        tick(2, Duration::from_millis(10)).await,
        Err(Error::Unknown)
    ));
    let admit = owner.call(admit_once("refused", None, 2), DEADLINE).await;
    assert!(matches!(admit, Err(Error::Overloaded)), "{admit:?}");
    // The inspection is queued (not refused) and answered once storage moves.
    let inspect = Request::Inspect {
        query: InspectionQuery {
            kind: InspectionKind::Runs,
            run: None,
            after: None,
            limit: 10,
        },
    };
    let (page, ()) = tokio::join!(biased;
        owner.call(inspect, DEADLINE),
        async { gate.release() },
    );
    let page = page.unwrap();
    assert_eq!(page["items"][0]["id"], run.as_str(), "{page}");
    blocked.await.unwrap().unwrap();
    owner.call(Request::Stop, DEADLINE).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn dropping_last_handle_never_joins_stalled_owner_on_async_thread() {
    let gate = Gate::default();
    let backend = Observed {
        inner: MemoryStorage::default(),
        probe: gate.clone(),
    };
    let owner = Owner::start("drop".into(), HostLimits::default(), move || Ok(backend))
        .await
        .unwrap();
    assert!(matches!(
        owner
            .call(
                Request::Runs {
                    after: None,
                    limit: 1
                },
                Duration::from_millis(10)
            )
            .await,
        Err(Error::Unknown)
    ));
    assert!(gate.entered.load(Ordering::Acquire));
    // The gate opens only after the drop: a drop that joined the stalled
    // owner would never return.
    drop(owner);
    // The held call is still real. Release it explicitly for deterministic cleanup.
    gate.release();
}

#[tokio::test]
async fn changed_artifact_bytes_and_large_request_never_enter_namespace() {
    let store = MemoryStorage::default();
    let inspect = store.clone();
    let owner = Owner::start("integrity".into(), HostLimits::default(), move || Ok(store))
        .await
        .unwrap();
    let mut changed = artifact();
    changed.content.playbook.purpose = "changed after seal".into();
    assert!(matches!(
        owner
            .call(
                Request::Install {
                    artifact: Box::new(changed)
                },
                DEADLINE
            )
            .await,
        Err(Error::Engine(_))
    ));
    let mut large = artifact();
    large.content.playbook.purpose = "x".repeat(300_000);
    assert!(matches!(
        owner
            .call(
                Request::Install {
                    artifact: Box::new(large)
                },
                DEADLINE
            )
            .await,
        Err(Error::Invalid)
    ));
    assert!(
        inspect
            .load("integrity")
            .unwrap()
            .state
            .artifacts
            .is_empty()
    );
}

// There are no namespace limits: the deprecated `max_runs` is accepted and
// ignored, so a second keyed admission is admitted while the first is live,
// and a replay of the first still returns its receipt.
#[tokio::test]
async fn ignored_engine_limits_admit_new_work_and_keep_existing_work() {
    let store = MemoryStorage::default();
    let inspect = store.clone();
    let mut limits = HostLimits::default();
    limits.engine.max_runs = 1;
    let owner = Owner::start("bounded-admissions".into(), limits, move || Ok(store))
        .await
        .unwrap();
    activate(&owner).await;
    let first = owner
        .call(admit_once("one", None, 1), DEADLINE)
        .await
        .unwrap();
    owner
        .call(admit_once("two", None, 2), DEADLINE)
        .await
        .unwrap();
    let replay = owner
        .call(admit_once("one", None, 3), DEADLINE)
        .await
        .unwrap();
    assert_eq!(first["receipt"], replay["receipt"]);
    assert_eq!(replay["duplicate"], true);
    assert_eq!(
        inspect.load("bounded-admissions").unwrap().state.runs.len(),
        2
    );
    owner.call(Request::Stop, DEADLINE).await.unwrap();
}

// A request for a key the engine does not remember, whose request time is
// older than the admission window, is refused as `Error::Stale` and writes
// nothing. The owner stays usable for the requests behind it.
#[tokio::test]
async fn a_stale_keyed_admission_is_typed_and_writes_nothing() {
    let store = MemoryStorage::default();
    let inspect = store.clone();
    let owner = Owner::start(
        "stale-admissions".into(),
        HostLimits::default(),
        move || Ok(store),
    )
    .await
    .unwrap();
    activate(&owner).await;
    let window = inspect
        .load("stale-admissions")
        .unwrap()
        .state
        .retention
        .policy
        .admission_replay_ms as i64;
    let now = 2 * window;
    let stale = owner
        .call(admit_once("old", Some(now - window), now), DEADLINE)
        .await;
    assert!(
        matches!(&stale, Err(Error::Stale(text)) if text.starts_with("stale request")),
        "{stale:?}"
    );
    let state = inspect.load("stale-admissions").unwrap().state;
    assert!(state.runs.is_empty() && state.keyed_admissions.get("old").is_none());
    let fresh = owner
        .call(admit_once("new", Some(now - window + 1), now), DEADLINE)
        .await
        .unwrap();
    assert_eq!(fresh["duplicate"], false);
    owner.call(Request::Stop, DEADLINE).await.unwrap();
}

// The configured engine windows are written into the namespace at open; an
// open with the same values writes nothing more.
#[tokio::test]
async fn the_owner_applies_configured_event_and_admission_windows() {
    let store = MemoryStorage::default();
    let inspect = store.clone();
    let limits = HostLimits {
        engine_retention: aq_playbook_host::engine_retention::EngineRetention {
            event_replay_ms: 600_000,
            admission_replay_ms: 600_000,
            ..Default::default()
        },
        ..HostLimits::default()
    };
    for _ in 0..2 {
        let store = store.clone();
        let owner = Owner::start("windows".into(), limits.clone(), move || Ok(store))
            .await
            .unwrap();
        let policy = inspect.load("windows").unwrap().state.retention.policy;
        assert_eq!(
            (policy.event_replay_ms, policy.admission_replay_ms),
            (600_000, 600_000)
        );
        assert_eq!((policy.replay_keep, policy.history_keep), (256, 10_000));
        owner.call(Request::Stop, DEADLINE).await.unwrap();
    }
    let zero = HostLimits {
        engine_retention: aq_playbook_host::engine_retention::EngineRetention {
            replay_keep: 0,
            ..Default::default()
        },
        ..HostLimits::default()
    };
    let refused = Owner::start("windows".into(), zero, move || Ok(store)).await;
    assert!(matches!(refused, Err(Error::Invalid)));
}

async fn activate(owner: &Owner) {
    let a = artifact();
    owner
        .call(
            Request::Install {
                artifact: Box::new(a.clone()),
            },
            DEADLINE,
        )
        .await
        .unwrap();
    owner
        .call(
            Request::Activate {
                binding: "bounded".into(),
                artifact: a.digest.clone(),
                authority: common::authority(),
            },
            DEADLINE,
        )
        .await
        .unwrap();
}

fn admit_once(key: &str, requested_at_ms: Option<i64>, now_ms: i64) -> Request {
    Request::AdmitOnce {
        request: Box::new(aq_playbooks_runner::KeyedAdmissionRequest {
            key: key.into(),
            binding: "bounded".into(),
            expected_activation_revision: 1,
            entry: "main".into(),
            input: serde_json::Value::Null,
            authority: common::authority(),
        }),
        requested_at_ms,
        now_ms,
    }
}

async fn start_blocked_query(
    owner: &Owner,
    gate: &Gate,
) -> tokio::task::JoinHandle<Result<serde_json::Value, Error>> {
    let first = owner.clone();
    let blocked = tokio::spawn(async move {
        first
            .call(
                Request::Runs {
                    after: None,
                    limit: 1,
                },
                DEADLINE,
            )
            .await
    });
    while !gate.entered.load(Ordering::Acquire) {
        tokio::task::yield_now().await;
    }
    blocked
}

async fn wait_until_retired(owner: &Owner) {
    // The owner thread retires asynchronously; bound the wait by time, not by
    // a count of yields, so a loaded machine (nextest runs tests in parallel
    // processes) cannot exhaust it first.
    let retire_by = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < retire_by {
        if matches!(
            owner
                .call(
                    Request::Runs {
                        after: None,
                        limit: 1
                    },
                    DEADLINE
                )
                .await,
            Err(Error::Stopped)
        ) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("queued stop did not retire owner");
}

#[cfg(feature = "scoped_playbooks")]
#[tokio::test]
async fn scoped_run_output_survives_engine_settlement_in_history() {
    use aq_playbooks_runner::{InspectionKind, InspectionQuery};
    let owner = Owner::start("output".into(), HostLimits::default(), || {
        Ok(MemoryStorage::default())
    })
    .await
    .unwrap();
    let mut content = artifact().content;
    content
        .playbook
        .entries
        .get_mut("main")
        .unwrap()
        .outcomes
        .insert("ok".into(), Schema::string(32));
    content.playbook.steps.get_mut("done").unwrap().op = Operation::Return {
        outcome: "ok".into(),
        output: Expr::literal(serde_json::json!("finished")),
    };
    let a = Artifact::seal(content).unwrap();
    let digest = a.digest.clone();
    owner
        .call(
            Request::Install {
                artifact: Box::new(a),
            },
            DEADLINE,
        )
        .await
        .unwrap();
    owner
        .call(
            Request::Activate {
                binding: "test".into(),
                artifact: digest,
                authority: common::authority(),
            },
            DEADLINE,
        )
        .await
        .unwrap();
    let admitted = owner
        .call(
            Request::Admit {
                binding: "test".into(),
                entry: "main".into(),
                input: serde_json::Value::Null,
                authority: common::authority(),
                now_ms: 1,
            },
            DEADLINE,
        )
        .await
        .unwrap();
    let run = admitted.as_str().unwrap().to_owned();
    owner
        .call(Request::Tick { now_ms: 2 }, DEADLINE)
        .await
        .unwrap();
    let page = owner
        .call(
            Request::Inspect {
                query: InspectionQuery {
                    kind: InspectionKind::Runs,
                    run: Some(run),
                    after: None,
                    limit: 1,
                },
            },
            DEADLINE,
        )
        .await
        .unwrap();
    assert_eq!(page["items"][0]["status"], "completed");
    assert_eq!(page["items"][0]["outcome"], "ok");
    assert_eq!(page["items"][0]["output"], "finished");
    owner.call(Request::Stop, DEADLINE).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn bounded_drive_yields_between_transitions_for_queued_inspection() {
    use aq_playbook_host::runner::{CatalogKind, CatalogQuery};
    let gate = Gate::default();
    let backend = Observed {
        inner: MemoryStorage::default(),
        probe: gate.clone(),
    };
    let owner = Owner::start("yield".into(), HostLimits::default(), move || Ok(backend))
        .await
        .unwrap();
    install(&owner).await;
    owner
        .call(
            Request::Admit {
                binding: "test".into(),
                entry: "main".into(),
                input: serde_json::Value::Null,
                authority: common::authority(),
                now_ms: 1,
            },
            DEADLINE,
        )
        .await
        .unwrap();
    let drive = || {
        owner.call(
            Request::Drive {
                now_ms: 2,
                transitions: 8,
                budget_ms: 15_000,
            },
            DEADLINE,
        )
    };
    // The drive's first commit is held in storage: the drive is in progress.
    gate.commit.store(true, Ordering::Release);
    let driving = tokio::spawn({
        let owner = owner.clone();
        async move {
            let drive = Request::Drive {
                now_ms: 2,
                transitions: 8,
                budget_ms: 15_000,
            };
            owner.call(drive, DEADLINE).await
        }
    });
    while !gate.entered.load(Ordering::Acquire) {
        tokio::task::yield_now().await;
    }
    // The inspection is queued while the drive runs; the drive yields to it
    // after one transition.
    let (catalog, ()) = tokio::join!(biased;
        owner.inspect_catalog(CatalogQuery::first(CatalogKind::Activations, 25), DEADLINE),
        async { gate.release() },
    );
    let first = driving.await.unwrap().unwrap();
    assert_eq!(first["transitions"], 1);
    assert_eq!(first["more"], true);
    assert_eq!(catalog.unwrap().items.len(), 1);
    let rest = drive().await.unwrap();
    assert_eq!(rest["transitions"], 1);
    assert_eq!(rest["more"], false);
    owner.call(Request::Stop, DEADLINE).await.unwrap();
}
