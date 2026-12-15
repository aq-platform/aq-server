//! Fake-peer conformance only. This fixture is never a daemon registration.
mod common;
use aq_playbook_host::{
    model::*,
    runner::{Authority, DispatchResult, Host, Intent, KeyedAdmissionRequest, Storage},
    *,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
    },
    time::Duration,
};
const DEADLINE: Duration = Duration::from_secs(5);
fn contract() -> CommandContract {
    CommandContract {
        name: "message.send".into(),
        version: "fixture-only".into(),
        input: Schema::Null,
        outcomes: BTreeMap::from([("queued".into(), Schema::Null)]),
        capabilities: BTreeSet::new(),
        scopes: BTreeSet::from(["project".into()]),
        effect: Effect::Mutation,
        recovery: Recovery::Reconcilable,
        asynchronous: None,
        cancellation: true,
        public_result_fields: BTreeSet::new(),
        sensitive_input_fields: BTreeSet::new(),
        sensitive_output_fields: BTreeSet::new(),
        max_payload_bytes: 1024,
        deadline_ms: 1000,
    }
}
#[derive(Clone, Default)]
struct Counts {
    dispatch: Arc<AtomicUsize>,
    reconcile: Arc<AtomicUsize>,
    revoked: Arc<AtomicBool>,
    clock: Arc<AtomicI64>,
    #[cfg(feature = "scoped_playbooks")]
    roots: Arc<std::sync::Mutex<Vec<String>>>,
}
struct Peer {
    counts: Counts,
    mode: HostMode,
}
impl Host for Peer {
    fn authorize(&self, _: &Authority, c: &CommandContract) -> bool {
        c == &contract()
            && (self.mode == HostMode::Reconcile || !self.counts.revoked.load(Ordering::SeqCst))
    }
    fn dispatch(&mut self, intent: &Intent) -> DispatchResult {
        if intent.step == "prepare" {
            self.counts.clock.store(12_000, Ordering::SeqCst);
            return DispatchResult::Completed {
                outcome: "queued".into(),
                output: Value::Null,
            };
        }
        assert_eq!(
            intent.deadline_at_ms,
            12_000 + contract().deadline_ms as i64
        );
        self.counts.dispatch.fetch_add(1, Ordering::SeqCst);
        DispatchResult::Unknown {
            reason: "synthetic response loss".into(),
        }
    }
    fn reconcile(&mut self, _: &Intent) -> DispatchResult {
        assert_eq!(self.mode, HostMode::Reconcile);
        self.counts.reconcile.fetch_add(1, Ordering::SeqCst);
        DispatchResult::Completed {
            outcome: "queued".into(),
            output: Value::Null,
        }
    }
}
impl DomainHost for Peer {
    #[cfg(feature = "scoped_playbooks")]
    fn set_run_root(&mut self, root: &str) -> bool {
        self.counts.roots.lock().unwrap().push(root.to_owned());
        true
    }
    fn transition_time(&self, now_ms: i64) -> i64 {
        now_ms.max(self.counts.clock.load(Ordering::SeqCst))
    }
    fn set_mode(&mut self, mode: HostMode) {
        self.mode = mode
    }
}
async fn registered(
    counts: &Counts,
    store: MemoryStorage,
    c: &CommandContract,
) -> (Owner, Registry) {
    let host_counts = counts.clone();
    let registry = Registry {
        commands: BTreeMap::from([(c.name.clone(), c.clone())]),
        events: BTreeMap::new(),
    };
    let owner = Owner::start_registered(
        aq_playbook_host::Registration::new(
            "registered".into(),
            aq_playbook_host::Limits::default(),
            registry.clone(),
        ),
        move || Ok(store),
        move |acquired| {
            assert_eq!(acquired.namespace, "registered");
            uuid::Uuid::parse_str(&acquired.incarnation).unwrap();
            Ok(Peer {
                counts: host_counts,
                mode: HostMode::Dispatch,
            })
        },
    )
    .await
    .unwrap();
    (owner, registry)
}

fn artifact(registry: Registry, c: &CommandContract) -> Artifact {
    let mut a = common::artifact();
    a.content.registry = registry;
    a.content.playbook.entries.get_mut("main").unwrap().start = "prepare".into();
    a.content.playbook.steps.insert(
        "send".into(),
        Step {
            op: Operation::Invoke {
                command: ContractRef {
                    name: c.name.clone(),
                    fingerprint: c.fingerprint().unwrap(),
                },
                input: Expr::literal(Value::Null),
                bind: "result".into(),
                retry: None,
            },
            edges: BTreeMap::from([("queued".into(), "done".into())]),
            on_error: Some("done".into()),
        },
    );
    // The first host call takes longer than the following command's entire
    // timeout. The second intent must still get its full dispatch window.
    let mut prepare = a.content.playbook.steps["send"].clone();
    let Operation::Invoke { bind, .. } = &mut prepare.op else {
        unreachable!()
    };
    *bind = "prepared".into();
    prepare.edges.insert("queued".into(), "send".into());
    a.content.playbook.steps.insert("prepare".into(), prepare);
    Artifact::seal(a.content).unwrap()
}

async fn activate(owner: &Owner, a: Artifact) {
    let digest = a.digest.clone();
    let mut altered = a.clone();
    altered
        .content
        .registry
        .commands
        .get_mut("message.send")
        .unwrap()
        .deadline_ms += 1;
    assert!(matches!(
        owner
            .call(
                Request::Install {
                    artifact: Box::new(altered)
                },
                DEADLINE
            )
            .await,
        Err(Error::Invalid)
    ));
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
}

async fn replay(owner: &Owner) {
    let activation = owner
        .call(
            Request::Binding {
                binding: "test".into(),
            },
            DEADLINE,
        )
        .await
        .unwrap();
    let request = KeyedAdmissionRequest {
        key: "opaque-operation".into(),
        binding: "test".into(),
        expected_activation_revision: activation["revision"].as_u64().unwrap(),
        entry: "main".into(),
        input: Value::Null,
        authority: common::authority(),
    };
    let first = owner
        .call(
            Request::AdmitOnce {
                request: Box::new(request.clone()),
                requested_at_ms: None,
                now_ms: 1,
            },
            DEADLINE,
        )
        .await
        .unwrap();
    let replay = owner
        .call(
            Request::AdmitOnce {
                request: Box::new(request),
                requested_at_ms: None,
                now_ms: 2,
            },
            DEADLINE,
        )
        .await
        .unwrap();
    assert_eq!(first["receipt"], replay["receipt"]);
    assert_eq!(replay["duplicate"], true);
}

#[tokio::test]
async fn explicit_registry_keyed_replay_and_reconcile_mode_do_not_redispatch() {
    let counts = Counts::default();
    let store = MemoryStorage::default();
    let contract = contract();
    let (owner, registry) = registered(&counts, store.clone(), &contract).await;
    activate(&owner, artifact(registry, &contract)).await;
    replay(&owner).await;
    owner
        .call(Request::Tick { now_ms: 3 }, DEADLINE)
        .await
        .unwrap();
    assert_eq!(counts.dispatch.load(Ordering::SeqCst), 1);
    counts.revoked.store(true, Ordering::SeqCst);
    let recovered = owner
        .call(Request::Recover { now_ms: 12_001 }, DEADLINE)
        .await
        .unwrap();
    assert_eq!(counts.reconcile.load(Ordering::SeqCst), 1);
    // Task 5d1e2f30: the reconciled answer moved the run on, so it counts.
    assert_eq!(recovered["reconciled"], 1, "{recovered}");
    assert_eq!(recovered["unresolved"], serde_json::json!([]));
    assert_eq!(counts.dispatch.load(Ordering::SeqCst), 1);
    assert_eq!(store.load("registered").unwrap().state.runs.len(), 1);
}
#[tokio::test]
async fn generic_command_and_unsafe_recovery_catalogs_refuse_before_factory() {
    for name in ["wildcard.proxy", "message.send"] {
        let mut c = contract();
        c.name = name.into();
        if name == "message.send" {
            c.recovery = Recovery::Unsafe;
        }
        let counts = Counts::default();
        let observed = counts.dispatch.clone();
        let factory_counts = counts.clone();
        let result = Owner::start_registered(
            aq_playbook_host::Registration::new(
                "invalid".into(),
                aq_playbook_host::Limits::default(),
                Registry {
                    commands: BTreeMap::from([(c.name.clone(), c)]),
                    events: BTreeMap::new(),
                },
            ),
            move || {
                factory_counts.dispatch.fetch_add(1, Ordering::SeqCst);
                Ok(MemoryStorage::default())
            },
            move |_| {
                Ok(Peer {
                    counts,
                    mode: HostMode::Dispatch,
                })
            },
        )
        .await;
        assert!(matches!(result, Err(Error::Invalid)));
        assert_eq!(observed.load(Ordering::SeqCst), 0);
    }
}
#[tokio::test]
async fn d4_host_catalog_recovery_classes_are_admitted() {
    let registry: Registry = serde_json::from_str(include_str!(
        "../../../vendor/aq-host-catalog-1.0.0/registry.json"
    ))
    .unwrap();
    assert_eq!(
        digest(&("1.0.0", &registry)).unwrap(),
        "sha256:627125cc393d8274bfaa9ffc785c338e566cc69af362ac027a3daa355c3509e1"
    );
    assert!(open("d4-catalog", registry).await.is_ok());
    // Host catalog 2.2.0 (sixteen commands) is admitted whole.
    let registry: Registry = serde_json::from_str(include_str!(
        "../../../vendor/aq-host-catalog-2.2.0/registry.json"
    ))
    .unwrap();
    assert_eq!(registry.commands.len(), 16);
    assert!(open("host-2-2-0", registry).await.is_ok());
    // Host catalog 2.3.0 (twenty-six commands, Epic 0) is admitted whole.
    {
        let registry: Registry = serde_json::from_str(include_str!(
            "../../../vendor/aq-host-catalog-2.3.0/registry.json"
        ))
        .unwrap();
        assert_eq!(registry.commands.len(), 26);
        assert!(open("host-2-3-0", registry).await.is_ok());
    }
    for refused in [Recovery::Unsafe, Recovery::NaturallyIdempotent] {
        let mut c = contract();
        c.recovery = refused;
        let registry = Registry {
            commands: BTreeMap::from([(c.name.clone(), c)]),
            events: BTreeMap::new(),
        };
        let result = open("d4-refused", registry).await;
        assert!(matches!(result, Err(Error::Invalid)));
    }
}

async fn open(name: &str, registry: Registry) -> Result<Owner, Error> {
    Owner::start_registered(
        Registration::new(name.into(), aq_playbook_host::Limits::default(), registry),
        || Ok(MemoryStorage::default()),
        |_| {
            Ok(Peer {
                counts: Counts::default(),
                mode: HostMode::Dispatch,
            })
        },
    )
    .await
}

#[tokio::test]
async fn recovery_retires_a_routing_deadline_only_before_any_dispatch() {
    use aq_playbook_host::runner::{Engine, IntentStatus, RunStatus};

    let store = MemoryStorage::default();
    let seed = Engine::new(store.clone(), "routing-deadline", "fixture").unwrap();
    let command = CommandContract {
        name: "work.route".into(),
        ..contract()
    };
    let registry = Registry {
        commands: BTreeMap::from([(command.name.clone(), command.clone())]),
        events: BTreeMap::new(),
    };
    let mut content = common::artifact().content;
    content.registry = registry.clone();
    content.playbook.entries.get_mut("main").unwrap().start = "route".into();
    content.playbook.steps.insert(
        "route".into(),
        Step {
            op: Operation::Invoke {
                command: ContractRef {
                    name: command.name.clone(),
                    fingerprint: command.fingerprint().unwrap(),
                },
                input: Expr::literal(Value::Null),
                bind: "result".into(),
                retry: None,
            },
            edges: BTreeMap::from([("queued".into(), "done".into())]),
            on_error: Some("done".into()),
        },
    );
    let artifact = Artifact::seal(content).unwrap();
    let digest = artifact.digest.clone();
    seed.install(artifact).unwrap();
    seed.activate("test", &digest, common::authority()).unwrap();
    let admit = || {
        seed.admit("test", "main", Value::Null, common::authority(), 1)
            .unwrap()
    };
    let unissued = admit();
    let disputed = admit();
    let refused = admit();
    seed.advance(&unissued, 2).unwrap();
    seed.advance(&disputed, 2).unwrap();
    seed.advance(&refused, 2).unwrap();

    // Reproduce the durable states left when an old blocked run was recovered
    // and the next dispatch deadline expired. One had an earlier dispatch.
    let mut snapshot = store.load("routing-deadline").unwrap();
    for run in [&unissued, &disputed, &refused] {
        snapshot.state.runs.get_mut(run).unwrap().status = RunStatus::Blocked;
        let id = snapshot
            .state
            .intents
            .values()
            .find(|intent| &intent.run == run)
            .unwrap()
            .id
            .clone();
        let intent = snapshot.state.intents.get_mut(&id).unwrap();
        intent.status = IntentStatus::Rejected;
        intent.reason = Some("command deadline expired before dispatch".into());
        intent.dispatch_sequence = (run == &disputed).then_some(1);
        if run == &refused {
            // The host looked at the command, found its deadline gone and
            // did nothing: the engine did dispatch it, but it is unissued.
            intent.reason = Some(HOST_DEADLINE_EXPIRED.into());
            intent.input = serde_json::json!({"subject": {"id": "task-1"}});
        }
    }
    store
        .compare_and_swap(
            "routing-deadline",
            "fixture",
            snapshot.revision,
            &snapshot.state,
        )
        .unwrap();
    seed.release().unwrap();

    let inspect = store.clone();
    let owner = Owner::start_registered(
        Registration::new(
            "routing-deadline".into(),
            aq_playbook_host::Limits::default(),
            registry,
        ),
        move || Ok(store),
        |_| {
            Ok(Peer {
                counts: Counts::default(),
                mode: HostMode::Dispatch,
            })
        },
    )
    .await
    .unwrap();
    let result = owner
        .call(
            Request::ReconcileDelivery {
                intents: vec![],
                scan_after: None,
                queue_after: None,
                now_ms: 2_000,
            },
            DEADLINE,
        )
        .await
        .unwrap();
    assert_eq!(result["reconciled"], 2);
    assert_eq!(result["retired_tasks"], serde_json::json!(["task-1"]));
    let snapshot = inspect.load("routing-deadline").unwrap().state;
    for retired in [&unissued, &refused] {
        assert!(snapshot.runs.get(retired).is_none_or(|run| {
            matches!(run.status, RunStatus::Cancelling | RunStatus::Cancelled)
        }));
    }
    assert_eq!(
        snapshot.runs.get(&disputed).unwrap().status,
        RunStatus::Blocked
    );
    owner.call(Request::Stop, DEADLINE).await.unwrap();
}

/// A host that spends 200 ms of its own clock on every command.
struct Paced {
    clock: Arc<AtomicI64>,
    dispatched: Arc<AtomicUsize>,
    shortest_window: Arc<AtomicI64>,
}
impl Host for Paced {
    fn authorize(&self, _: &Authority, c: &CommandContract) -> bool {
        c == &contract()
    }
    fn dispatch(&mut self, intent: &Intent) -> DispatchResult {
        let window = intent.deadline_at_ms - self.clock.load(Ordering::SeqCst);
        self.shortest_window.fetch_min(window, Ordering::SeqCst);
        self.dispatched.fetch_add(1, Ordering::SeqCst);
        self.clock.fetch_add(200, Ordering::SeqCst);
        DispatchResult::Completed {
            outcome: "queued".into(),
            output: Value::Null,
        }
    }
    fn reconcile(&mut self, _: &Intent) -> DispatchResult {
        DispatchResult::Unknown {
            reason: "not used".into(),
        }
    }
}
impl DomainHost for Paced {
    fn transition_time(&self, now_ms: i64) -> i64 {
        now_ms.max(self.clock.load(Ordering::SeqCst))
    }
    fn set_mode(&mut self, _: HostMode) {}
}
struct PacedFixture {
    owner: Owner,
    store: MemoryStorage,
    dispatched: Arc<AtomicUsize>,
    shortest_window: Arc<AtomicI64>,
}
async fn paced(name: &str, runs: usize) -> PacedFixture {
    let (clock, dispatched) = (Arc::new(AtomicI64::new(1)), Arc::new(AtomicUsize::new(0)));
    let shortest_window = Arc::new(AtomicI64::new(i64::MAX));
    let store = MemoryStorage::default();
    let contract = contract();
    let registry = Registry {
        commands: BTreeMap::from([(contract.name.clone(), contract.clone())]),
        events: BTreeMap::new(),
    };
    let host = (clock, dispatched.clone(), shortest_window.clone());
    let owner = Owner::start_registered(
        Registration::new(
            name.into(),
            aq_playbook_host::Limits::default(),
            registry.clone(),
        ),
        {
            let store = store.clone();
            move || Ok(store)
        },
        move |_| {
            Ok(Paced {
                clock: host.0,
                dispatched: host.1,
                shortest_window: host.2,
            })
        },
    )
    .await
    .unwrap();
    let mut artifact = artifact(registry, &contract);
    // `prepare` of the shared fixture moves the fixture peer's clock, not ours.
    artifact
        .content
        .playbook
        .entries
        .get_mut("main")
        .unwrap()
        .start = "prepare".into();
    let digest = artifact.digest.clone();
    owner
        .call(
            Request::Install {
                artifact: Box::new(artifact),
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
    for _ in 0..runs {
        let admit = Request::Admit {
            binding: "test".into(),
            entry: "main".into(),
            input: Value::Null,
            authority: common::authority(),
            now_ms: 1,
        };
        owner.call(admit, DEADLINE).await.unwrap();
    }
    PacedFixture {
        owner,
        store,
        dispatched,
        shortest_window,
    }
}

#[tokio::test]
async fn a_bounded_drive_hands_the_command_it_created_to_the_host_before_it_returns() {
    let f = paced("drive-one", 1).await;
    let drive = |transitions| Request::Drive {
        now_ms: 1,
        transitions,
        budget_ms: 60_000,
    };
    let first = f.owner.call(drive(1), DEADLINE).await.unwrap();
    assert_eq!(first["transitions"], 1);
    assert_eq!(first["dispatched"], 1);
    assert_eq!(first["more"], true);
    assert_eq!(f.dispatched.load(Ordering::SeqCst), 1);
    // Nothing is queued between ticks: the command had its whole window.
    assert_eq!(f.shortest_window.load(Ordering::SeqCst), 1000);
    let rest = f.owner.call(drive(100), DEADLINE).await.unwrap();
    assert_eq!(rest["more"], false);
    assert_eq!(f.dispatched.load(Ordering::SeqCst), 2);
    assert!(f.store.load("drive-one").unwrap().state.runs.is_empty());
    for invalid in [0, 4097] {
        let refused = f.owner.call(drive(invalid), DEADLINE).await;
        assert!(matches!(refused, Err(Error::Invalid)), "{invalid}");
    }
}

#[tokio::test]
async fn bounded_drive_does_not_commit_empty_dispatches_after_a_pure_step() {
    let store = MemoryStorage::default();
    let counts = Counts::default();
    let (owner, _) = registered(&counts, store.clone(), &contract()).await;
    common::install(&owner).await;
    let before = store.load("registered").unwrap().revision;
    let done = owner
        .call(
            Request::Drive {
                now_ms: 1,
                transitions: 1,
                budget_ms: 60_000,
            },
            DEADLINE,
        )
        .await
        .unwrap();
    assert_eq!(done["transitions"], 1);
    assert_eq!(done["dispatched"], 0);
    assert_eq!(store.load("registered").unwrap().revision, before + 1);
}

#[tokio::test]
async fn seventy_runs_are_driven_to_the_end_with_every_command_inside_its_deadline() {
    let f = paced("drive-wave", 70).await;
    // Two commands per run, 200 ms of host time each: 28 s of host time
    // against a command deadline of 1 s.
    let mut ticks = 0;
    loop {
        let drive = Request::Drive {
            now_ms: 1,
            transitions: 100,
            budget_ms: 60_000,
        };
        let tick = f.owner.call(drive, DEADLINE).await.unwrap();
        ticks += 1;
        if tick["more"] == false {
            break;
        }
        assert!(ticks < 20, "the wave is not draining");
    }
    assert!(ticks > 1, "the bound of 100 transitions was reached");
    assert_eq!(f.dispatched.load(Ordering::SeqCst), 140);
    assert_eq!(f.shortest_window.load(Ordering::SeqCst), 1000);
    assert!(f.store.load("drive-wave").unwrap().state.runs.is_empty());
}

/// Counts the events it receives.
struct Counted(Arc<AtomicUsize>);
impl tracing::Subscriber for Counted {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, _: &tracing::Event<'_>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Task f2779dda: what the host logs on the owner thread reaches the
/// subscriber of the thread that started the owner, so a fixture that
/// captures the server's log also captures the host's dispatch diagnostics.
#[tokio::test]
async fn the_owner_thread_logs_to_the_starting_threads_subscriber() {
    let events = Arc::new(AtomicUsize::new(0));
    let _trace = tracing::subscriber::set_default(Counted(events.clone()));
    let owner = Owner::start_registered(
        Registration::new(
            "traced".into(),
            aq_playbook_host::Limits::default(),
            Registry::default(),
        ),
        || Ok(MemoryStorage::default()),
        |_| {
            assert_eq!(std::thread::current().name(), Some("aq-playbook-owner"));
            tracing::warn!("host logged on the owner thread");
            Ok(Peer {
                counts: Counts::default(),
                mode: HostMode::Dispatch,
            })
        },
    )
    .await
    .unwrap();
    assert_eq!(events.load(Ordering::SeqCst), 1);
    owner.call(Request::Stop, DEADLINE).await.unwrap();
}

/// A delivery peer whose `branch.publish` reply is always lost: what the
/// retained lookup answers is set by the test.
struct Publisher {
    mode: HostMode,
    dispatched: Arc<AtomicUsize>,
    retained: Arc<std::sync::Mutex<DispatchResult>>,
}
fn publish_contract() -> CommandContract {
    CommandContract {
        name: "branch.publish".into(),
        recovery: Recovery::KeyedIdempotent,
        ..contract()
    }
}
impl Host for Publisher {
    fn authorize(&self, _: &Authority, c: &CommandContract) -> bool {
        c == &publish_contract()
    }
    fn dispatch(&mut self, _: &Intent) -> DispatchResult {
        self.dispatched.fetch_add(1, Ordering::SeqCst);
        DispatchResult::Unknown {
            reason: "synthetic lost publication reply".into(),
        }
    }
    fn reconcile(&mut self, _: &Intent) -> DispatchResult {
        assert_eq!(self.mode, HostMode::Reconcile);
        self.retained.lock().unwrap().clone()
    }
}
impl DomainHost for Publisher {
    fn transition_time(&self, now_ms: i64) -> i64 {
        now_ms
    }
    fn set_mode(&mut self, mode: HostMode) {
        self.mode = mode
    }
    fn reconcile_delivery(&mut self, intent: &Intent) -> Option<DispatchResult> {
        Some(self.reconcile(intent))
    }
}
struct Publication {
    owner: Owner,
    store: MemoryStorage,
    dispatched: Arc<AtomicUsize>,
    retained: Arc<std::sync::Mutex<DispatchResult>>,
}
/// One run whose `branch.publish` was dispatched at 1 ms (deadline 1001 ms)
/// and whose reply was lost: the engine holds it as unknown.
async fn lost_publication(name: &str) -> Publication {
    let store = MemoryStorage::default();
    let dispatched = Arc::new(AtomicUsize::new(0));
    let retained = Arc::new(std::sync::Mutex::new(DispatchResult::Unknown {
        reason: "no retained host result; no new effect admitted".into(),
    }));
    let command = publish_contract();
    let registry = Registry {
        commands: BTreeMap::from([(command.name.clone(), command.clone())]),
        events: BTreeMap::new(),
    };
    let host = (dispatched.clone(), retained.clone());
    let owner = Owner::start_registered(
        Registration::new(
            name.into(),
            aq_playbook_host::Limits::default(),
            registry.clone(),
        ),
        {
            let store = store.clone();
            move || Ok(store)
        },
        move |_| {
            Ok(Publisher {
                mode: HostMode::Dispatch,
                dispatched: host.0,
                retained: host.1,
            })
        },
    )
    .await
    .unwrap();
    let mut content = common::artifact().content;
    content.registry = registry;
    content.playbook.entries.get_mut("main").unwrap().start = "publish".into();
    content.playbook.steps.insert(
        "publish".into(),
        Step {
            op: Operation::Invoke {
                command: ContractRef {
                    name: command.name.clone(),
                    fingerprint: command.fingerprint().unwrap(),
                },
                input: Expr::literal(Value::Null),
                bind: "result".into(),
                retry: None,
            },
            edges: BTreeMap::from([("queued".into(), "done".into())]),
            on_error: Some("done".into()),
        },
    );
    let artifact = Artifact::seal(content).unwrap();
    let digest = artifact.digest.clone();
    let install = Request::Install {
        artifact: Box::new(artifact),
    };
    owner.call(install, DEADLINE).await.unwrap();
    let activate = Request::Activate {
        binding: "test".into(),
        artifact: digest,
        authority: common::authority(),
    };
    owner.call(activate, DEADLINE).await.unwrap();
    let admit = Request::Admit {
        binding: "test".into(),
        entry: "main".into(),
        input: Value::Null,
        authority: common::authority(),
        now_ms: 1,
    };
    owner.call(admit, DEADLINE).await.unwrap();
    drive(&owner, 1).await;
    assert_eq!(dispatched.load(Ordering::SeqCst), 1);
    let state = store.load(name).unwrap().state;
    let intent = state.intents.values().next().unwrap();
    assert_eq!(intent.status, runner::IntentStatus::Unknown);
    assert_eq!(intent.deadline_at_ms, 1_001);
    Publication {
        owner,
        store,
        dispatched,
        retained,
    }
}
async fn drive(owner: &Owner, now_ms: i64) {
    let drive = Request::Drive {
        now_ms,
        transitions: 16,
        budget_ms: 60_000,
    };
    owner.call(drive, DEADLINE).await.unwrap();
}
fn reconcile_page(now_ms: i64, scan_after: Option<&str>) -> Request {
    Request::ReconcileDelivery {
        intents: vec![],
        scan_after: scan_after.map(str::to_owned),
        queue_after: None,
        now_ms,
    }
}

/// Task 5d1e2f30: a publication whose reply was lost is reconciled by the
/// driver's own delivery recovery, without `Recover`, whether or not its
/// deadline has passed and wherever the scan of every intent stands. Before,
/// only the ledger's rotation or the scan reached it, and the result waited
/// at `publication_in_flight` for a manual `playbook.driver.recover`.
#[tokio::test]
async fn delivery_recovery_reconciles_a_lost_publication_from_the_recovery_queue() {
    for (name, now_ms) in [("queued-live", 500), ("queued-expired", 5_000)] {
        let f = lost_publication(name).await;
        // Nothing retained yet: the publication stays unknown, nothing counts.
        let page = f.owner.call(reconcile_page(now_ms, Some("~")), DEADLINE);
        let page = page.await.unwrap();
        assert_eq!(page["reconciled"], 0, "{name}: {page}");
        assert_eq!(page["queue_next"], Value::Null, "{name}: {page}");
        *f.retained.lock().unwrap() = DispatchResult::Completed {
            outcome: "queued".into(),
            output: Value::Null,
        };
        let page = f.owner.call(reconcile_page(now_ms, Some("~")), DEADLINE);
        let page = page.await.unwrap();
        assert_eq!(page["reconciled"], 1, "{name}: {page}");
        drive(&f.owner, now_ms).await;
        // The run reached its decision (here: its end) and nothing was sent
        // again.
        let state = f.store.load(name).unwrap().state;
        assert!(state.runs.is_empty(), "{name}: run still waits");
        assert_eq!(f.dispatched.load(Ordering::SeqCst), 1, "{name}");
        f.owner.call(Request::Stop, DEADLINE).await.unwrap();
    }
}

/// Task 5d1e2f30: `Recover` counts only operations it moved on. An expired
/// publication whose outcome stays unknown is reported with its reason, not
/// as reconciled.
#[tokio::test]
async fn recover_reports_reconciled_only_when_the_operation_moved_on() {
    let f = lost_publication("recover-report").await;
    let recover = |now_ms| Request::Recover { now_ms };
    let report = f.owner.call(recover(5_000), DEADLINE).await.unwrap();
    assert_eq!(report["attempted"], 1, "{report}");
    assert_eq!(report["reconciled"], 0, "{report}");
    assert_eq!(report["unresolved_count"], 1, "{report}");
    let unresolved = &report["unresolved"][0];
    assert_eq!(unresolved["command"], "branch.publish", "{report}");
    assert_eq!(unresolved["status"], "unknown", "{report}");
    assert!(
        unresolved["reason"].as_str().unwrap().contains("expired"),
        "{report}"
    );
    // Before its deadline a keyed publication is dispatched again by the
    // next drive: requeued, not reconciled.
    let f = lost_publication("recover-requeue").await;
    let report = f.owner.call(recover(500), DEADLINE).await.unwrap();
    assert_eq!(report["reconciled"], 0, "{report}");
    assert_eq!(report["requeued"], 1, "{report}");
    assert_eq!(report["unresolved"], serde_json::json!([]), "{report}");
}

#[cfg(feature = "scoped_playbooks")]
#[tokio::test]
async fn scoped_root_context_is_set_for_dispatch_and_recovery() {
    let counts = Counts::default();
    let store = MemoryStorage::default();
    let contract = contract();
    let (owner, registry) = registered(&counts, store.clone(), &contract).await;
    activate(&owner, artifact(registry, &contract)).await;
    replay(&owner).await;
    owner
        .call(Request::Tick { now_ms: 3 }, DEADLINE)
        .await
        .unwrap();
    let snapshot = store.load("registered").unwrap();
    let root = snapshot.state.runs.values().next().unwrap().root.clone();
    assert_eq!(
        *counts.roots.lock().unwrap(),
        vec![root.clone(), root.clone()]
    );
    owner
        .call(Request::Recover { now_ms: 12_001 }, DEADLINE)
        .await
        .unwrap();
    assert_eq!(
        *counts.roots.lock().unwrap(),
        vec![root.clone(), root.clone(), root]
    );
    owner.call(Request::Stop, DEADLINE).await.unwrap();
}

#[cfg(feature = "scoped_playbooks")]
#[path = "registered/legacy_completion.rs"]
mod legacy_completion;
