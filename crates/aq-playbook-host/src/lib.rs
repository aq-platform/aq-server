//! AQ-owned bounded embedding. Not mounted by the daemon and no domain commands
//! are registered. Synchronous engine work runs only on one dedicated OS thread.
use aq_playbooks_model::{Artifact, CommandContract, EventEnvelope, Registry};
use aq_playbooks_runner::{
    Authority, CancellationResult, DispatchResult, EffectQueueKind, Engine, EngineConfig, Host,
    IndexQuery, Intent, IntentStatus, KeyedAdmissionRequest, Storage,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeSet, VecDeque},
    sync::{
        Arc, Condvar, Mutex, OnceLock, RwLock, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::oneshot;
use validation::validate_registry;

pub mod drive;
pub mod engine_retention;
mod operations;
pub mod plugins;
pub mod protected;
pub mod qualified_route;
pub mod retention;
mod validation;
mod worker;
pub use aq_playbooks_model as model;
pub use aq_playbooks_postgres as postgres_storage;
pub use aq_playbooks_runner as runner;
pub use postgres as postgres_client;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostMode {
    Dispatch,
    Reconcile,
    RetryPlugins,
    Cancel,
}
/// Recovery mode authorizes historical lookup only; implementations must never
/// let it renew a grant or authorize a fresh business effect.
/// Supplied only after this thread acquires the actual engine namespace. This
/// callback context is not a serializable credential or HTTP authority proof.
#[derive(Clone, Debug)]
pub struct AcquiredOwner {
    pub namespace: String,
    pub incarnation: String,
}

/// A catalog lookup that prevented a plugin dispatch from reaching its adapter.
#[derive(Clone, Copy, Debug)]
pub enum PluginLookupFailure {
    ArtifactPins,
    Run,
}

impl PluginLookupFailure {
    pub fn outcome(self) -> DispatchResult {
        DispatchResult::Unknown {
            reason: match self {
                Self::ArtifactPins => "cannot read plugin artifact pins",
                Self::Run => "cannot read plugin run",
            }
            .into(),
        }
    }
}

pub trait DomainHost: Host {
    fn plugin_lookup_failed(
        &self,
        _intent: &Intent,
        failure: PluginLookupFailure,
        _at: i64,
    ) -> DispatchResult {
        failure.outcome()
    }
    /// A hold following a command refusal in the same call tree.
    fn dispatch_hold(&mut self, intent: &Intent, _refusal: &Intent) -> DispatchResult {
        self.dispatch(intent)
    }
    fn set_mode(&mut self, mode: HostMode);
    #[cfg(feature = "scoped_playbooks")]
    fn set_run_root(&mut self, _root: &str) -> bool {
        true
    }
    /// Use the caller's logical time unless this host owns a live clock.
    fn transition_time(&self, now_ms: i64) -> i64 {
        now_ms
    }
    /// Resume an admitted decision, read an exact retained receipt, or prove
    /// that an expired asynchronous operation was never admitted.
    fn reconcile_delivery(&mut self, _intent: &Intent) -> Option<DispatchResult> {
        None
    }
    /// Read a matching sealed completion only. A finishing run has already
    /// selected its return edge and cannot accept a new admission or effect.
    #[cfg(feature = "scoped_playbooks")]
    fn retained_delivery_completion(
        &mut self,
        _root: &str,
        _intent: &Intent,
        _completion: &model::EventContract,
    ) -> Option<(String, Value)> {
        None
    }
    fn dispatch_unavailable_plugin(&mut self, _intent: &Intent) -> DispatchResult {
        DispatchResult::Unknown {
            reason: "plugin contract is unavailable".into(),
        }
    }
}
pub use aq_playbooks_runner::MemoryStorage;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingSet {
    pub artifacts: Vec<Artifact>,
    pub removed: Vec<String>,
    pub authority: Authority,
    pub now_ms: i64,
}

#[cfg(feature = "scoped_playbooks")]
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectActivation {
    pub artifact: String,
    pub authority: Authority,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid embedding request or limits")]
    Invalid,
    #[error("embedding queue full; request was not admitted")]
    Overloaded,
    #[error("owner stopped; request outcome may be unknown")]
    Stopped,
    #[error("response deadline elapsed; admitted operation outcome is unknown")]
    Unknown,
    #[error("engine refused: {0}")]
    Engine(String),
    /// The engine no longer remembers this event or admission key and its
    /// request time is older than the replay window. Nothing was written;
    /// the outcome belongs to this one request.
    #[error("{0}")]
    Stale(String),
    /// The engine does not hold what the request names (for an event:
    /// it has forgotten it).
    #[error("engine: not found: {0}")]
    NotFound(String),
    #[error("synchronous owner thread could not start")]
    Thread,
}

#[derive(Clone, Debug)]
pub struct Limits {
    pub work_queue: usize,
    pub control_queue: usize,
    /// Read-only requests (inspection, runs, bindings, installed artifacts,
    /// the catalog) wait on their own queue, served ahead of `work_queue`: a
    /// full work queue of admissions, events and drives never refuses a read
    /// as `Overloaded` (task 04507839).
    pub read_queue: usize,
    pub request_bytes: usize,
    pub response_bytes: usize,
    pub transitions: usize,
    pub engine: EngineConfig,
    /// Engine session deadlines; the owner-call deadlines derive from them.
    pub timeouts: protected::Timeouts,
    /// Rolling deletion of the server's finished bridge rows.
    pub retention: retention::Retention,
    /// The engine's replay windows and rolling sizes, applied at open.
    pub engine_retention: engine_retention::EngineRetention,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            work_queue: 32,
            control_queue: 8,
            read_queue: 8,
            request_bytes: 262_144,
            response_bytes: 262_144,
            transitions: 8,
            engine: EngineConfig::default(),
            timeouts: protected::Timeouts::default(),
            retention: retention::Retention::default(),
            engine_retention: engine_retention::EngineRetention::default(),
        }
    }
}
impl Limits {
    fn validate(&self) -> Result<(), Error> {
        let valid = self.queues_valid() && self.engine_valid() && self.policies_valid();
        valid.then_some(()).ok_or(Error::Invalid)
    }

    fn queues_valid(&self) -> bool {
        (1..=128).contains(&self.work_queue)
            && (1..=32).contains(&self.control_queue)
            && (1..=32).contains(&self.read_queue)
            && (1024..=1_048_576).contains(&self.request_bytes)
            && (1024..=1_048_576).contains(&self.response_bytes)
            && (1..=64).contains(&self.transitions)
    }

    fn engine_valid(&self) -> bool {
        (1..=10_000).contains(&self.engine.max_runs)
            && (1..=100_000).contains(&self.engine.max_events)
            && (1..=10_000).contains(&self.engine.max_queued_destinations)
            && (1..=1_000_000).contains(&self.engine.max_receipts)
            && (1024..=67_108_864).contains(&self.engine.max_state_bytes)
    }

    fn policies_valid(&self) -> bool {
        self.timeouts.valid() && self.retention.valid() && self.engine_retention.valid()
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Install {
        artifact: Box<Artifact>,
    },
    /// Install and switch a whole authored set at one engine revision.
    PublishBindings {
        set: Box<BindingSet>,
    },
    /// Replace the server's project assignments at one engine revision.
    #[cfg(feature = "scoped_playbooks")]
    ReconcileProjects {
        artifacts: Vec<Artifact>,
        activations: std::collections::BTreeMap<String, ProjectActivation>,
        legacy: Vec<String>,
        now_ms: i64,
    },
    Activate {
        binding: String,
        artifact: String,
        authority: Authority,
    },
    ActivateAt {
        binding: String,
        artifact: String,
        authority: Authority,
        now_ms: i64,
    },
    ConfigureBinding {
        binding: String,
        artifact: String,
        authority: Authority,
        may_activate: bool,
        schedules: Vec<model::schedules::BindingSchedule>,
        interval_event: Option<model::ContractRef>,
        now_ms: i64,
    },
    DeactivateBinding {
        binding: String,
        revision: u64,
        now_ms: i64,
    },
    CollectIntervalEvents {
        now_ms: i64,
    },
    Admit {
        binding: String,
        entry: String,
        input: Value,
        authority: Authority,
        now_ms: i64,
    },
    /// A keyed run of a scoped artifact, without publishing a binding or schedules.
    #[cfg(feature = "scoped_playbooks")]
    AdmitScoped {
        request: Box<KeyedAdmissionRequest>,
        artifacts: Vec<Artifact>,
        now_ms: i64,
    },
    AdmitOnce {
        request: Box<KeyedAdmissionRequest>,
        /// When the host first created this admission (its own clock).
        #[serde(default)]
        requested_at_ms: Option<i64>,
        now_ms: i64,
    },
    Admission {
        key: String,
    },
    Event {
        authenticated_producer: String,
        epoch: u64,
        event: Box<EventEnvelope>,
        /// When the host first created this event (its own clock), not the
        /// event's business time.
        #[serde(default)]
        requested_at_ms: Option<i64>,
        now_ms: i64,
    },
    Fanout {
        event_key: String,
        limit: usize,
        now_ms: i64,
    },
    CancelEffects {
        now_ms: i64,
    },
    Inspect {
        query: runner::InspectionQuery,
    },
    EventStatus {
        event_key: String,
    },
    Recover {
        now_ms: i64,
    },
    ReconcileDelivery {
        intents: Vec<String>,
        scan_after: Option<String>,
        /// Where the previous page stopped in the engine's recovery queue
        /// (its dispatched and unknown operations): the answer's `queue_next`.
        #[serde(default)]
        queue_after: Option<String>,
        now_ms: i64,
    },
    Binding {
        binding: String,
    },
    /// Install `artifacts` and activate `artifact` for `binding` as one owner
    /// step, so the engine's cleanup cannot dispose of them in between (a
    /// binding rollback to an artifact the engine disposed of).
    RestoreActivate {
        artifacts: Vec<Artifact>,
        binding: String,
        artifact: String,
        authority: Authority,
        #[serde(default)]
        now_ms: Option<i64>,
    },
    /// The installed artifact with this digest, `null` when the engine does
    /// not have it (never installed, or disposed of).
    InstalledArtifact {
        digest: String,
    },
    Runs {
        after: Option<String>,
        limit: usize,
    },
    Tick {
        now_ms: i64,
    },
    /// [`Self::Tick`] with the caller's bounds: at most `transitions` run
    /// transitions, none started after `budget_ms` of the tick's own time.
    /// Every command a transition creates is handed to the host before the
    /// next transition, so its deadline is spent in the host call and not
    /// queued behind other runs. The reply says whether work is left.
    Drive {
        now_ms: i64,
        transitions: usize,
        budget_ms: u64,
    },
    Cancel {
        run: String,
        now_ms: i64,
    },
    Stop,
}
impl Request {
    fn control(&self) -> bool {
        matches!(
            self,
            Self::Cancel { .. }
                | Self::CancelEffects { .. }
                | Self::DeactivateBinding { .. }
                | Self::Stop
        )
    }
    /// Read-only requests: they change nothing and are served on the read
    /// queue, so they never take the capacity that admits work.
    fn read(&self) -> bool {
        matches!(
            self,
            Self::Inspect { .. }
                | Self::Runs { .. }
                | Self::Binding { .. }
                | Self::InstalledArtifact { .. }
        )
    }
}

enum Envelope {
    Operation {
        request: Request,
        reply: oneshot::Sender<Result<Value, Error>>,
    },
    ActiveArtifacts {
        bindings: Vec<String>,
        reply: oneshot::Sender<Result<std::collections::BTreeMap<String, Artifact>, Error>>,
    },
    Catalog {
        query: runner::CatalogQuery,
        reply: oneshot::Sender<Result<runner::CatalogPage, CatalogCallError>>,
    },
}
/// Additive typed read errors; legacy Request/Error wire shapes remain unchanged.
#[derive(Debug, thiserror::Error)]
pub enum CatalogCallError {
    #[error(transparent)]
    Host(#[from] Error),
    #[error(transparent)]
    Catalog(#[from] runner::CatalogError),
}
#[derive(Default)]
struct Queues {
    work: VecDeque<Envelope>,
    control: VecDeque<Envelope>,
    /// Read-only requests; see [`Limits::read_queue`].
    read: VecDeque<Envelope>,
    closing: bool,
}
impl Queues {
    fn clear(&mut self) {
        self.work.clear();
        self.control.clear();
        self.read.clear();
    }
}
struct Shared {
    queues: Mutex<Queues>,
    wake: Condvar,
    clients: AtomicUsize,
    limits: Limits,
    registry: Registry,
    declared_events: RwLock<BTreeSet<(String, String)>>,
    plugin_artifacts: AtomicBool,
    stale_artifacts: OnceLock<BTreeSet<String>>,
    catalog_supported: AtomicBool,
    /// How often the namespace was taken again on a new storage session.
    reacquired: AtomicU64,
}
impl Shared {
    fn catalog_supported(&self) -> bool {
        self.catalog_supported.load(Ordering::Acquire)
            && !self
                .queues
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .closing
    }
}
/// CPU-only live interface support; does not retain an Owner client or metadata.
#[derive(Clone)]
pub struct CatalogSupport {
    shared: Weak<Shared>,
}
impl CatalogSupport {
    pub fn available(&self) -> bool {
        self.shared
            .upgrade()
            .is_some_and(|shared| shared.catalog_supported())
    }
}
/// Cloning this handle never creates a second namespace owner. Drop does not join
/// the thread: a stuck storage call retains its ownership until it really returns.
pub struct Owner {
    shared: Arc<Shared>,
}
impl Clone for Owner {
    fn clone(&self) -> Self {
        self.shared.clients.fetch_add(1, Ordering::Relaxed);
        Self {
            shared: self.shared.clone(),
        }
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        if self.shared.clients.fetch_sub(1, Ordering::AcqRel) == 1 {
            let mut q = self.shared.queues.lock().unwrap_or_else(|e| e.into_inner());
            q.closing = true;
            self.shared.wake.notify_one();
        }
    }
}
struct ThreadExit(Arc<Shared>);
impl Drop for ThreadExit {
    fn drop(&mut self) {
        let mut q = self.0.queues.lock().unwrap_or_else(|e| e.into_inner());
        q.closing = true;
        q.clear();
        self.0.wake.notify_all();
    }
}
pub struct Registration {
    namespace: String,
    limits: Limits,
    registry: Registry,
}
impl Registration {
    pub fn new(namespace: String, limits: Limits, registry: Registry) -> Self {
        Self {
            namespace,
            limits,
            registry,
        }
    }
}

impl Owner {
    /// The storage factory, including connection establishment and schema work,
    /// executes on the dedicated thread. It must configure bounded I/O itself.
    pub async fn start<S, F>(namespace: String, limits: Limits, factory: F) -> Result<Self, Error>
    where
        S: Storage + 'static,
        F: FnOnce() -> Result<S, Error> + Send + 'static,
    {
        Self::start_registered(
            Registration::new(namespace, limits, Registry::default()),
            factory,
            |_| Ok(UnavailableHost),
        )
        .await
    }
    /// Explicit trusted host registration. Installation checks the full catalog.
    /// Restart reopens pinned artifacts and marks stale extension contracts for
    /// dispatch refusal. Callers supply the actual owning AQ service adapters.
    pub async fn start_registered<S, F, H, HF>(
        registration: Registration,
        factory: F,
        host_factory: HF,
    ) -> Result<Self, Error>
    where
        S: Storage + 'static,
        F: FnOnce() -> Result<S, Error> + Send + 'static,
        H: DomainHost + 'static,
        HF: FnOnce(AcquiredOwner) -> Result<H, Error> + Send + 'static,
    {
        let mut once = Some(factory);
        let factory = move || (once.take().ok_or(Error::Stopped)?)();
        Self::start_reacquiring(registration, factory, host_factory).await
    }
    /// [`Self::start_registered`] whose owner thread calls `factory` again
    /// when an operation fails and the storage session no longer answers
    /// (PostgreSQL restarted and ended it): it takes the namespace on the new
    /// session under the same owner, so the host and its fencing stay valid.
    /// The namespace's session lock admits the new session only once the old
    /// one has ended, so this never makes a second owner.
    pub async fn start_reacquiring<S, F, H, HF>(
        registration: Registration,
        factory: F,
        host_factory: HF,
    ) -> Result<Self, Error>
    where
        S: Storage + 'static,
        F: FnMut() -> Result<S, Error> + Send + 'static,
        H: DomainHost + 'static,
        HF: FnOnce(AcquiredOwner) -> Result<H, Error> + Send + 'static,
    {
        let Registration {
            namespace,
            limits,
            registry,
        } = registration;
        limits.validate()?;
        validate_registry(&registry)?;
        if !validation::valid(&namespace) {
            return Err(Error::Invalid);
        }
        let shared = Arc::new(Shared {
            queues: Mutex::new(Queues::default()),
            wake: Condvar::new(),
            clients: AtomicUsize::new(1),
            limits,
            registry,
            declared_events: RwLock::default(),
            plugin_artifacts: AtomicBool::default(),
            stale_artifacts: OnceLock::default(),
            catalog_supported: AtomicBool::new(false),
            reacquired: AtomicU64::new(0),
        });
        let owner = Self {
            shared: shared.clone(),
        };
        let (ready_tx, ready_rx) = oneshot::channel();
        // The host logs on this thread. Without a subscriber of its own it
        // uses the process's global one (the server's); a subscriber scoped
        // to the starting thread, as a test sets, is carried over so the
        // host's diagnostics reach it too.
        let trace = tracing::dispatcher::get_default(|current| {
            (!current.is::<tracing::subscriber::NoSubscriber>()).then(|| current.clone())
        });
        std::thread::Builder::new()
            .name("aq-playbook-owner".into())
            .spawn(move || {
                let _trace = trace.as_ref().map(tracing::dispatcher::set_default);
                let _exit = ThreadExit(shared.clone());
                let mut factory = factory;
                let result = factory().and_then(|store| worker::open(&shared, namespace, store));
                let mut engine = match result {
                    Ok(engine) => engine,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let mut host = match worker::host(&engine, &shared, host_factory) {
                    Ok(host) => host,
                    Err(error) => {
                        let _ = engine.release();
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                if ready_tx.send(Ok(())).is_err() {
                    let _ = engine.release();
                    return;
                }
                shared.serve(&mut engine, &mut host, &mut factory);
                let _ = engine.release();
            })
            .map_err(|_| Error::Thread)?;
        ready_rx.await.map_err(|_| Error::Stopped)??;
        Ok(owner)
    }
    /// How often the owner thread took the namespace again on a new storage
    /// session ([`Self::start_reacquiring`]).
    pub fn reacquired(&self) -> u64 {
        self.shared.reacquired.load(Ordering::Acquire)
    }
    pub fn has_plugin_artifacts(&self) -> bool {
        self.shared.plugin_artifacts.load(Ordering::Acquire)
    }
    pub fn declares_event(&self, name: &str, fingerprint: &str) -> bool {
        self.shared
            .declared_events
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(name.to_owned(), fingerprint.to_owned()))
    }
    /// A timeout does not cancel admitted work or relinquish namespace ownership.
    /// Callers must reconcile effects; blindly resubmitting Admit can duplicate runs.
    pub async fn call(&self, request: Request, deadline: Duration) -> Result<Value, Error> {
        request.validate()?;
        if let Request::Install { artifact } = &request
            && !accepts(&self.shared.registry, &artifact.content.registry)
        {
            return Err(Error::Invalid);
        }
        if let Request::RestoreActivate { artifacts, .. } = &request
            && !artifacts
                .iter()
                .all(|a| accepts(&self.shared.registry, &a.content.registry))
        {
            return Err(Error::Invalid);
        }
        let request_bytes = self.shared.limits.request_bytes;
        let bounded = match &request {
            #[cfg(feature = "scoped_playbooks")]
            Request::AdmitScoped {
                request, artifacts, ..
            } => {
                bounded_json(&request, request_bytes)
                    && artifacts.iter().all(|a| {
                        accepts(&self.shared.registry, &a.content.registry)
                            && bounded_json(a, request_bytes)
                    })
            }
            #[cfg(feature = "scoped_playbooks")]
            Request::ReconcileProjects {
                artifacts,
                activations,
                legacy,
                now_ms,
            } => {
                bounded_json(&(activations, legacy, now_ms), request_bytes)
                    && artifacts.iter().all(|a| {
                        accepts(&self.shared.registry, &a.content.registry)
                            && bounded_json(a, request_bytes)
                    })
            }
            Request::PublishBindings { set } => {
                bounded_json(&(&set.removed, &set.authority, set.now_ms), request_bytes)
                    && set.artifacts.iter().all(|artifact| {
                        accepts(&self.shared.registry, &artifact.content.registry)
                            && bounded_json(artifact, request_bytes)
                    })
            }
            _ => bounded_json(&request, request_bytes),
        };
        if !bounded {
            return Err(Error::Invalid);
        }
        let (reply, receiver) = oneshot::channel();
        {
            let mut q = self.shared.queues.lock().unwrap_or_else(|e| e.into_inner());
            if q.closing {
                return Err(Error::Stopped);
            }
            let (queue, bound) = if request.control() {
                (&mut q.control, self.shared.limits.control_queue)
            } else if request.read() {
                (&mut q.read, self.shared.limits.read_queue)
            } else {
                (&mut q.work, self.shared.limits.work_queue)
            };
            if queue.len() >= bound {
                return Err(Error::Overloaded);
            }
            queue.push_back(Envelope::Operation { request, reply });
            self.shared.wake.notify_one();
        }
        tokio::time::timeout(deadline, receiver)
            .await
            .map_err(|_| Error::Unknown)?
            .map_err(|_| Error::Stopped)?
    }
    /// Reads the artifacts selected by the requested bindings in one engine snapshot.
    pub async fn active_artifacts(
        &self,
        bindings: &[String],
        deadline: Duration,
    ) -> Result<std::collections::BTreeMap<String, Artifact>, Error> {
        if !bounded_json(&bindings, self.shared.limits.request_bytes) {
            return Err(Error::Invalid);
        }
        let (reply, receiver) = oneshot::channel();
        {
            let mut q = self.shared.queues.lock().unwrap_or_else(|e| e.into_inner());
            if q.closing {
                return Err(Error::Stopped);
            }
            if q.read.len() >= self.shared.limits.read_queue {
                return Err(Error::Overloaded);
            }
            q.read.push_back(Envelope::ActiveArtifacts {
                bindings: bindings.to_vec(),
                reply,
            });
            self.shared.wake.notify_one();
        }
        tokio::time::timeout(deadline, receiver)
            .await
            .map_err(|_| Error::Unknown)?
            .map_err(|_| Error::Stopped)?
    }

    /// Interface support established once by an actual acquired bounded query.
    /// It does not cache metadata or promise later profile/ownership availability.
    pub fn catalog_supported(&self) -> bool {
        self.shared.catalog_supported()
    }
    pub fn catalog_support(&self) -> CatalogSupport {
        CatalogSupport {
            shared: Arc::downgrade(&self.shared),
        }
    }
    pub async fn inspect_catalog(
        &self,
        query: runner::CatalogQuery,
        deadline: Duration,
    ) -> Result<runner::CatalogPage, CatalogCallError> {
        query.validate()?;
        if !self.catalog_supported() {
            return Err(runner::CatalogError::Unsupported.into());
        }
        if !serde_json::to_vec(&query)
            .is_ok_and(|bytes| bytes.len() <= self.shared.limits.request_bytes)
        {
            return Err(Error::Invalid.into());
        }
        let (reply, receiver) = oneshot::channel();
        {
            let mut queues = self.shared.queues.lock().unwrap_or_else(|e| e.into_inner());
            if queues.closing {
                return Err(Error::Stopped.into());
            }
            if queues.read.len() >= self.shared.limits.read_queue {
                return Err(Error::Overloaded.into());
            }
            queues.read.push_back(Envelope::Catalog { query, reply });
            self.shared.wake.notify_one();
        }
        tokio::time::timeout(deadline, receiver)
            .await
            .map_err(|_| CatalogCallError::Host(Error::Unknown))?
            .map_err(|_| CatalogCallError::Host(Error::Stopped))?
    }
}
fn runner_error(e: aq_playbooks_runner::Error) -> Error {
    match e {
        aq_playbooks_runner::Error::Exhausted(_) => Error::Overloaded,
        stale @ aq_playbooks_runner::Error::Stale { .. } => Error::Stale(stale.to_string()),
        aq_playbooks_runner::Error::NotFound(what) => Error::NotFound(what),
        // The commit failed in storage, or its outcome is not known: the
        // caller delivers the request again (the engine answers a duplicate).
        aq_playbooks_runner::Error::Storage(_) => Error::Unknown,
        other => Error::Engine(other.to_string()),
    }
}
fn engine_error(e: impl std::fmt::Display) -> Error {
    Error::Engine(e.to_string())
}
struct UnavailableHost;
impl DomainHost for UnavailableHost {
    fn set_mode(&mut self, _: HostMode) {}
}
impl Host for UnavailableHost {
    fn authorize(&self, _: &Authority, _: &CommandContract) -> bool {
        false
    }
    fn dispatch(&mut self, _: &Intent) -> DispatchResult {
        DispatchResult::Rejected {
            reason: "AQ domain adapter not registered".into(),
        }
    }
    fn reconcile(&mut self, _: &Intent) -> DispatchResult {
        DispatchResult::Unknown {
            reason: "AQ domain recovery adapter not registered".into(),
        }
    }
    fn cancel(&mut self, _: &Intent) -> CancellationResult {
        CancellationResult::Refused
    }
}

fn reconcile_delivery<S: Storage>(
    engine: &Engine<S>,
    host: &mut impl DomainHost,
    ids: &[String],
    (scan_after, queue_after): (Option<&str>, Option<&str>),
    now_ms: i64,
) -> Result<Value, Error> {
    use runner::transition::{TransitionOutcome, TransitionRequest};
    let cursors = (scan_after, queue_after);
    let mut page = RecoveryPage::default();
    let mut plan = |state: &mut runner::State| {
        page = delivery_recovery_page(state, ids, cursors, now_ms)?;
        Ok(false)
    };
    let request = &mut TransitionRequest {
        operation: "read_delivery_recovery_page",
        plan: &mut plan,
    };
    match engine
        .store
        .transition_v1(&engine.namespace, &engine.owner, request)
        .map_err(engine_error)?
    {
        TransitionOutcome::Unsupported => {
            page = delivery_recovery_page(
                &engine.snapshot().map_err(engine_error)?,
                ids,
                cursors,
                now_ms,
            )
            .map_err(engine_error)?;
        }
        TransitionOutcome::Unchanged => {}
        TransitionOutcome::Committed { .. } => return Err(Error::Unknown),
    }
    let RecoveryPage {
        candidates,
        next_after,
        queue_next,
        queued,
    } = page;
    let mut count = 0;
    // The tasks whose routing run was retired for an unissued command: the
    // caller asks about them again.
    let mut retired = Vec::new();
    for intent in candidates {
        if routing_expired_before_dispatch(&intent) {
            let at = host.transition_time(now_ms).max(now_ms);
            engine.cancel(&intent.run, at).map_err(engine_error)?;
            if let Some(task) = intent.input["subject"]["id"].as_str() {
                retired.push(task.to_owned());
            }
            count += 1;
            continue;
        }
        #[cfg(feature = "scoped_playbooks")]
        {
            let snapshot = engine.snapshot().map_err(engine_error)?;
            let Some(run) = snapshot
                .runs
                .get(&intent.run)
                .filter(|run| host.set_run_root(&run.root))
            else {
                continue;
            };
            if run.status == runner::RunStatus::Finishing {
                // Never run normal reconciliation (which may resume a decision
                // or close an unadmitted request) for a finishing run.
                if finishing_delivery(run, &intent)
                    && let Some(contract) = snapshot
                        .artifacts
                        .get(&run.artifact)
                        .and_then(|a| a.content.registry.events.get("aq.delivery.completed"))
                    && let Some((outcome, output)) =
                        host.retained_delivery_completion(&run.root, &intent, contract)
                {
                    let at = host.transition_time(now_ms).max(now_ms);
                    engine
                        .record_result(
                            &intent.id,
                            DispatchResult::Completed { outcome, output },
                            at,
                        )
                        .map_err(engine_error)?;
                    count += 1;
                }
                continue;
            }
        }
        let Some(answer) = host.reconcile_delivery(&intent) else {
            continue;
        };
        // An operation the host still runs under the handle the engine holds:
        // its completion event answers it. Recording the same acceptance again
        // would only expire it again at the next drive, every quantum.
        if queued.contains(&intent.id)
            && matches!(&answer, DispatchResult::Accepted { handle } if intent.handle.as_ref() == Some(handle))
        {
            continue;
        }
        let closure = match &answer {
            DispatchResult::Rejected { reason } if delivery_closed(&intent, reason) => Some(reason),
            _ => None,
        };
        if closure.is_none()
            && !matches!(
                answer,
                DispatchResult::Accepted { .. } | DispatchResult::Completed { .. }
            )
        {
            continue;
        }
        let at = host.transition_time(now_ms).max(now_ms);
        let close = closure.is_some();
        if closure.is_none_or(|reason| intent.reason.as_ref() != Some(reason)) {
            engine
                .record_result(&intent.id, answer, at)
                .map_err(engine_error)?;
        }
        if close {
            // A rejected reply leaves an already blocked run blocked in the
            // engine. Retire this exact run after sealing its no-effect result.
            // A later page also finds the rejected intent if the process stops
            // between these two engine commits.
            engine.cancel(&intent.run, at).map_err(engine_error)?;
        }
        count += 1;
    }
    Ok(
        serde_json::json!({"reconciled":count,"next_after":next_after,
        "queue_next":queue_next,"retired_tasks":retired}),
    )
}

pub const DELIVERY_ADMISSION_EXPIRED: &str = "delivery_request_expired_before_admission";

/// Recovery found a definite refusal in the host ledger for this read.
pub const DELIVERY_READ_REFUSED: &str = "delivery_read_refused";

fn delivery_closed(intent: &Intent, reason: &str) -> bool {
    reason == DELIVERY_ADMISSION_EXPIRED
        || (intent.command.name == "work.read" && reason == DELIVERY_READ_REFUSED)
}

/// The reason a host gives when it refuses a command because the command's
/// deadline had passed before the host started it. Nothing was done, so a
/// routing run blocked by this answer is retired like one the engine expired.
pub const HOST_DEADLINE_EXPIRED: &str = "command deadline expired before host dispatch";

/// The reason a host gives when a mutation's deadline passed while the host
/// was carrying it out, before its final row committed. Unlike
/// [`HOST_DEADLINE_EXPIRED`] the host had started: a change outside its own
/// transaction may have been made, so nothing may be retired on this reason.
pub const HOST_DEADLINE_ELAPSED: &str = "command deadline elapsed during host dispatch";

/// One page of delivery operations to reconcile, and where the next page
/// continues the engine scan and the recovery queue.
#[derive(Default)]
struct RecoveryPage {
    candidates: Vec<Intent>,
    next_after: Option<String>,
    queue_next: Option<String>,
    /// The candidates only the recovery queue named.
    queued: BTreeSet<String>,
}

/// The most operations one page takes from the engine's recovery queue.
const QUEUED_PER_PAGE: usize = 4;

/// The delivery operations to reconcile: the ledger's `ids`, then the
/// dispatched or unknown operations in the engine's own recovery queue, then
/// expired ones from a bounded scan of every intent. The recovery queue holds
/// exactly the operations whose outcome the engine lost (a publication whose
/// reply was lost or whose deadline elapsed while it ran), so they are found
/// in the next quantum. Before task 5d1e2f30 they were found only when the
/// ledger's rotation or the scan of every intent reached them, which can take
/// hours, and the result waited for a manual `playbook.driver.recover`.
fn delivery_recovery_page(
    state: &runner::State,
    ids: &[String],
    (after, queue_after): (Option<&str>, Option<&str>),
    now_ms: i64,
) -> runner::Result<RecoveryPage> {
    const SCAN: usize = 32;
    let mut candidates = reconcilable_delivery(state, ids)?;
    let ledger = candidates.len();
    let queue_next = queued_delivery(state, &mut candidates, queue_after)?;
    let queued = candidates[ledger..].iter().map(|i| i.id.clone()).collect();
    let keys = state.intents.keys_after(after, SCAN);
    let mut expired = 0;
    for key in &keys {
        if candidates.iter().any(|taken| &taken.id == key) {
            continue;
        }
        if let Some(intent) = reconcilable_delivery(state, std::slice::from_ref(key))?.pop()
            && intent.deadline_at_ms <= now_ms
        {
            candidates.push(intent);
            expired += 1;
            if expired == 4 {
                return Ok(RecoveryPage {
                    candidates,
                    next_after: Some(key.clone()),
                    queue_next,
                    queued,
                });
            }
        }
    }
    let next = (keys.len() == SCAN).then(|| keys.last().cloned()).flatten();
    Ok(RecoveryPage {
        candidates,
        next_after: next,
        queue_next,
        queued,
    })
}

/// Adds up to [`QUEUED_PER_PAGE`] reconcilable delivery operations from the
/// engine's recovery queue after `after` to `candidates`; the cursor where the
/// next page continues (`None`: the queue's end, start again).
fn queued_delivery(
    state: &runner::State,
    candidates: &mut Vec<Intent>,
    after: Option<&str>,
) -> runner::Result<Option<String>> {
    let Some(scopes) = state.indexes.effects.get(EffectQueueKind::Recovery.key()) else {
        return Ok(None);
    };
    let queued: BTreeSet<&String> = scopes
        .values()
        .flatten()
        .filter(|id| after.is_none_or(|after| id.as_str() > after))
        .collect();
    let mut taken = 0;
    for id in queued {
        if candidates.iter().any(|taken| &taken.id == id) {
            continue;
        }
        if let Some(intent) = reconcilable_delivery(state, std::slice::from_ref(id))?.pop() {
            candidates.push(intent);
            taken += 1;
            if taken == QUEUED_PER_PAGE {
                return Ok(Some(id.clone()));
            }
        }
    }
    Ok(None)
}

/// Commands that durably admit an asynchronous delivery operation before doing any external work.
pub const ASYNC_DELIVERY_COMMANDS: [&str; 7] = [
    "main.sync",
    "branch.publish",
    "pull_request.open",
    "pull_request.await_checks",
    "pull_request.merge",
    "pull_request.close",
    // Catalog 2.10.0 (task e8fd200b).
    RENUMBER_MIGRATIONS,
];
/// Catalog 2.10.0's renumbering of a result's migrations after main's newest.
pub const RENUMBER_MIGRATIONS: &str = "branch.renumber_migrations";
/// Catalog 2.14.0's synchronous rerun of a pull request head's failed jobs.
pub const RERUN_CHECKS: &str = "pull_request.rerun_checks";

/// Catalog 2.11.0 (epic research-loops): starts a batch of tasks; long-running.
#[cfg(feature = "research_loops")]
pub const RESEARCH_BATCH_START: &str = "research.batch.start";
/// Catalog 2.11.0: starts the loop's next round and sends [`RESEARCH_ROUND_STARTED`].
#[cfg(feature = "research_loops")]
pub const RESEARCH_ROUND_START: &str = "research.round.start";
/// Catalog 2.11.0: stops a research loop.
#[cfg(feature = "research_loops")]
pub const RESEARCH_LOOP_STOP: &str = "research.loop.stop";
/// Catalog 2.11.0: submits a revised policy document from a review task.
#[cfg(feature = "research_loops")]
pub const RESEARCH_POLICY_REVISE: &str = "research.policy.revise";
/// The commands catalog 2.11.0 adds to 2.10.0.
#[cfg(feature = "research_loops")]
pub const RESEARCH_COMMANDS: [&str; 4] = [
    RESEARCH_BATCH_START,
    RESEARCH_ROUND_START,
    RESEARCH_LOOP_STOP,
    RESEARCH_POLICY_REVISE,
];
/// The research commands that answer `accepted {handle}` and complete later
/// on [`RESEARCH_BATCH_COMPLETED`], as [`ASYNC_DELIVERY_COMMANDS`] do on
/// `aq.delivery.completed`: one handle stands for the whole batch.
#[cfg(feature = "research_loops")]
pub const ASYNC_RESEARCH_COMMANDS: [&str; 1] = [RESEARCH_BATCH_START];
/// Catalog 2.11.0's trigger of a research policy: one run is one round.
#[cfg(feature = "research_loops")]
pub const RESEARCH_ROUND_STARTED: &str = "aq.research.round_started";
/// Catalog 2.11.0's completion event of `research.batch.start`.
#[cfg(feature = "research_loops")]
pub const RESEARCH_BATCH_COMPLETED: &str = "aq.research.batch_completed";
/// The events catalog 2.11.0 adds to 2.10.0.
#[cfg(feature = "research_loops")]
pub const RESEARCH_EVENTS: [&str; 2] = [RESEARCH_ROUND_STARTED, RESEARCH_BATCH_COMPLETED];

/// Host catalog 2.11.0, vendored (epic research-loops).
#[cfg(feature = "research_loops")]
pub fn catalog_2_11() -> &'static Registry {
    static CATALOG: OnceLock<Registry> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../vendor/aq-host-catalog-2.11.0/registry.json"
        ))
        .expect("vendored AQ host catalog parses")
    })
}

/// A namespace pinned to a catalog older than 2.11.0 takes its research
/// commands and events when it can reconcile an asynchronous operation:
/// it has `operation.get`, as every host catalog does (not the mail and
/// review profiles).
#[cfg(feature = "research_loops")]
fn research_namespace(registry: &Registry) -> bool {
    registry.commands.contains_key("operation.get")
}

/// Catalog 2.11.0's research command `name`, when `registry`'s namespace
/// takes it ([`accepts_command`]).
#[cfg(feature = "research_loops")]
pub fn research_command(registry: &Registry, name: &str) -> Option<&'static CommandContract> {
    if !RESEARCH_COMMANDS.contains(&name) || !research_namespace(registry) {
        return None;
    }
    catalog_2_11().commands.get(name)
}

/// Catalog 2.11.0's research event `name`, when `registry`'s namespace takes
/// it: the trigger `aq.research.round_started` and the batch completion.
#[cfg(feature = "research_loops")]
pub fn research_event(registry: &Registry, name: &str) -> Option<&'static model::EventContract> {
    if !RESEARCH_EVENTS.contains(&name) || !research_namespace(registry) {
        return None;
    }
    catalog_2_11().events.get(name)
}

/// Catalog 2.15.0 (task 3924b7cf): deploys a commit of main through the host.
pub const SERVER_DEPLOY: &str = "server.deploy";
/// Catalog 2.15.0: starts a worker revision rollout, canary first.
pub const WORKER_ROLLOUT_START: &str = "worker.rollout.start";
/// Catalog 2.15.0: archives a held slot's state and frees the slot.
pub const WORKER_SLOT_RELEASE: &str = "worker.slot.release";
/// Catalog 2.15.0: recovers held work from a reconciliation archive.
pub const WORKER_SLOT_RECOVER: &str = "worker.slot.recover";
/// Catalog 2.15.0: asks the owner for a decision with choices.
pub const OWNER_ESCALATE: &str = "owner.escalate";
/// The self-healing commands catalog 2.15.0 adds to 2.14.0. Each answers at
/// once and needs its own capability and owner Setting.
pub const SELF_HEALING_COMMANDS: [&str; 5] = [
    SERVER_DEPLOY,
    WORKER_ROLLOUT_START,
    WORKER_SLOT_RELEASE,
    WORKER_SLOT_RECOVER,
    OWNER_ESCALATE,
];
/// Catalog 2.15.0: a failure signature reached the owner's repair threshold.
pub const FAILURE_SIGNATURE: &str = "aq.recovery.failure_signature";
/// Catalog 2.15.0: a recovery episode made no progress in the owner's time.
pub const NO_PROGRESS: &str = "aq.recovery.no_progress";
/// The events catalog 2.15.0 adds to 2.14.0.
pub const SELF_HEALING_EVENTS: [&str; 2] = [FAILURE_SIGNATURE, NO_PROGRESS];

/// Host catalog 2.15.0, vendored: 2.14.0 with the self-healing commands and
/// recovery events.
pub fn catalog_2_15() -> &'static Registry {
    static CATALOG: OnceLock<Registry> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../vendor/aq-host-catalog-2.15.0/registry.json"
        ))
        .expect("vendored AQ host catalog parses")
    })
}

/// A namespace pinned to a catalog older than 2.15.0 takes its self-healing
/// commands and events when it is a host catalog namespace: it has
/// `operation.get`, as for the research commands.
fn self_healing_namespace(registry: &Registry) -> bool {
    registry.commands.contains_key("operation.get")
}

/// Catalog 2.15.0's self-healing command `name`, when `registry`'s namespace
/// takes it ([`accepts_command`]).
pub fn self_healing_command(
    registry: &Registry,
    name: &str,
) -> Option<&'static CommandContract> {
    if !SELF_HEALING_COMMANDS.contains(&name) || !self_healing_namespace(registry) {
        return None;
    }
    catalog_2_15().commands.get(name)
}

/// Catalog 2.15.0's recovery event `name`, when `registry`'s namespace takes it.
pub fn self_healing_event(
    registry: &Registry,
    name: &str,
) -> Option<&'static model::EventContract> {
    if !SELF_HEALING_EVENTS.contains(&name) || !self_healing_namespace(registry) {
        return None;
    }
    catalog_2_15().events.get(name)
}

/// The async delivery operations and the locally fenced delivery effects.
/// A receipt or pending record commits before any change outside that transaction.
pub const DELIVERY_RECOVERY_COMMANDS: [&str; 12] = [
    ASYNC_DELIVERY_COMMANDS[0],
    ASYNC_DELIVERY_COMMANDS[1],
    ASYNC_DELIVERY_COMMANDS[2],
    ASYNC_DELIVERY_COMMANDS[3],
    ASYNC_DELIVERY_COMMANDS[4],
    ASYNC_DELIVERY_COMMANDS[5],
    ASYNC_DELIVERY_COMMANDS[6],
    "work.read",
    "work.complete",
    "work.return",
    "work.hold",
    "supervisor.notify",
];

/// Rejected routing commands can have external effects. Retire only an expiry
/// the engine recorded before ever handing the command to the host, or one the
/// host recorded before doing anything ([`HOST_DEADLINE_EXPIRED`]).
fn routing_expired_before_dispatch(intent: &Intent) -> bool {
    matches!(
        intent.command.name.as_str(),
        "work.route" | "work.unroutable"
    ) && intent.status == IntentStatus::Rejected
        && match intent.reason.as_deref() {
            Some("command deadline expired before dispatch") => intent.dispatch_sequence.is_none(),
            Some(HOST_DEADLINE_EXPIRED) => true,
            _ => false,
        }
}

/// The call has timed out after accepting a handle. Its chosen return
/// still waits for the external effect to settle. Leave live joins alone.
fn finishing_delivery(run: &runner::Run, intent: &Intent) -> bool {
    cfg!(feature = "scoped_playbooks")
        && run.status == runner::RunStatus::Finishing
        && intent.status == IntentStatus::Unknown
        && intent.authority.scope.starts_with("project:")
        && intent.handle.is_some()
        && !intent.cancel_requested
        && !intent.cancel_dispatched
        && intent.result.is_none()
        && intent.completion_event.is_none()
        && intent.command.asynchronous.is_some()
        && ASYNC_DELIVERY_COMMANDS.contains(&intent.command.name.as_str())
}

fn reconcilable_delivery(state: &runner::State, ids: &[String]) -> runner::Result<Vec<Intent>> {
    let mut found = Vec::new();
    for id in ids {
        let Some(intent) = state
            .intents
            .get(id)
            .filter(|intent| !intent.cancel_requested)
        else {
            continue;
        };
        let Some(run) = state.runs.get(&intent.run) else {
            continue;
        };
        if run.status.terminal()
            || !(matches!(&run.pending, Some(runner::Pending::Effect { intent: pending }) if pending == &intent.id)
                || finishing_delivery(run, intent))
        {
            continue;
        }
        let blocked_rejection =
            run.status == runner::RunStatus::Blocked && intent.status == IntentStatus::Rejected;
        if blocked_rejection && routing_expired_before_dispatch(intent) {
            found.push(intent.clone());
            continue;
        }
        if !DELIVERY_RECOVERY_COMMANDS.contains(&intent.command.name.as_str())
            || !(blocked_rejection
                || (intent.status == IntentStatus::Rejected
                    && intent
                        .reason
                        .as_deref()
                        .is_some_and(|reason| delivery_closed(intent, reason)))
                || matches!(
                    intent.status,
                    IntentStatus::Dispatched | IntentStatus::Unknown
                )
                || (intent.status == IntentStatus::Prepared && intent.dispatch_sequence.is_some()))
        {
            continue;
        }
        let authority = &intent.authority;
        let scope = model::digest(&(&authority.actor, &authority.scope))?;
        if state.execution_denied.contains(&run.artifact)
            || state
                .authority_revocations
                .get(&scope)
                .is_some_and(|revoked| !revoked.is_disjoint(&intent.command.capabilities))
        {
            continue;
        }
        found.push(intent.clone());
    }
    Ok(found)
}

/// Run-local pins remain available to the owner even after an extension
/// changes. Unknown lookup results must never authorize a new plugin call.
struct PluginCatalogHost<'a, S: Storage, H> {
    engine: &'a Engine<S>,
    host: &'a mut H,
    stale_artifacts: Option<&'a BTreeSet<String>>,
}

impl<S: Storage, H: DomainHost> Host for PluginCatalogHost<'_, S, H> {
    fn authorize(&self, authority: &Authority, contract: &CommandContract) -> bool {
        self.host.authorize(authority, contract)
    }

    fn dispatch(&mut self, intent: &Intent) -> DispatchResult {
        #[cfg(feature = "scoped_playbooks")]
        if !self
            .engine
            .snapshot()
            .ok()
            .and_then(|state| state.runs.get(&intent.run).map(|run| run.root.clone()))
            .is_some_and(|root| self.host.set_run_root(&root))
        {
            return DispatchResult::Unknown {
                reason: "run project unavailable".into(),
            };
        }

        if let Some(stale) = self.stale_artifacts
            && plugins::command_plugin(&intent.command.name).is_some()
        {
            let at = self.host.transition_time(0);
            let Ok(state) = self.engine.snapshot() else {
                return self.host.plugin_lookup_failed(
                    intent,
                    PluginLookupFailure::ArtifactPins,
                    at,
                );
            };
            let Some(run) = state.runs.get(&intent.run) else {
                return self
                    .host
                    .plugin_lookup_failed(intent, PluginLookupFailure::Run, at);
            };
            if stale.contains(&run.artifact)
                || state
                    .runs
                    .get(&run.root)
                    .is_some_and(|root| stale.contains(&root.artifact))
            {
                return self.host.dispatch_unavailable_plugin(intent);
            }
        }
        // The engine keeps the entire call tree until the root settles.
        // Use its durable rejection, including after a driver restart.
        if intent.command.name == "work.hold"
            && let Ok(state) = self.engine.snapshot()
            && let Some(run) = state.runs.get(&intent.run)
            && let Some(refusal) = state
                .intents
                .values()
                .filter(|other| {
                    other.status == IntentStatus::Rejected
                        && state
                            .runs
                            .get(&other.run)
                            .is_some_and(|r| r.root == run.root)
                })
                .max_by_key(|other| other.dispatch_sequence)
        {
            return self.host.dispatch_hold(intent, refusal);
        }
        self.host.dispatch(intent)
    }

    fn reconcile(&mut self, intent: &Intent) -> DispatchResult {
        #[cfg(feature = "scoped_playbooks")]
        if !self
            .engine
            .snapshot()
            .ok()
            .and_then(|state| state.runs.get(&intent.run).map(|run| run.root.clone()))
            .is_some_and(|root| self.host.set_run_root(&root))
        {
            return DispatchResult::Unknown {
                reason: "run project unavailable".into(),
            };
        }

        self.host.reconcile(intent)
    }

    fn cancel(&mut self, intent: &Intent) -> CancellationResult {
        #[cfg(feature = "scoped_playbooks")]
        if !self
            .engine
            .snapshot()
            .ok()
            .and_then(|state| state.runs.get(&intent.run).map(|run| run.root.clone()))
            .is_some_and(|root| self.host.set_run_root(&root))
        {
            return CancellationResult::Unknown;
        }

        self.host.cancel(intent)
    }
}

// Count through a capped writer rather than allocating an unbounded serialized
// copy merely to decide that a request is too large.
fn bounded_json(value: &impl Serialize, limit: usize) -> bool {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.0 {
                return Err(std::io::Error::other("embedding envelope bound"));
            }
            self.0 -= bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Counter(limit), value).is_ok()
}

fn remember_contracts(shared: &Shared, registry: &Registry) {
    if registry
        .commands
        .keys()
        .any(|name| plugins::command_plugin(name).is_some())
    {
        shared.plugin_artifacts.store(true, Ordering::Release);
    }
    shared
        .declared_events
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .extend(registry.events.values().flat_map(event_keys));
}

// The driver checks an outbox fingerprint before assigning project scope.
// Remember the exact source contract alongside its installed specialization.
fn event_keys(contract: &model::EventContract) -> impl Iterator<Item = (String, String)> + '_ {
    let installed = contract.fingerprint().ok();
    #[cfg(feature = "scoped_playbooks")]
    let original = project_scopes::legacy_fingerprint(contract).ok().flatten();
    #[cfg(not(feature = "scoped_playbooks"))]
    let original = None;
    installed
        .into_iter()
        .chain(original)
        .map(|pin| (contract.name.clone(), pin))
}

fn accepts(registry: &Registry, artifact: &Registry) -> bool {
    accepts_base(registry, artifact) && plugins_match(registry, artifact)
}

// Existing runs keep their pinned extension contracts across plugin upgrades
// or removal. Only base-profile changes prevent reopening a namespace.
fn accepts_base(registry: &Registry, artifact: &Registry) -> bool {
    artifact.commands.iter().all(|(name, contract)| {
        plugins::extension_command(name, contract) || accepts_command(registry, contract)
    }) && artifact.events.iter().all(|(name, contract)| {
        plugins::command_plugin(name).is_some() || accepts_event(registry, contract)
    })
}

/// Exact host events: the namespace's catalog's, and (with the feature
/// `research_loops`) on a namespace pinned to an older catalog, catalog
/// 2.11.0's `aq.research.round_started` and `aq.research.batch_completed`,
/// and on a host catalog namespace catalog 2.15.0's recovery events
/// ([`self_healing_event`]).
pub fn accepts_event(registry: &Registry, contract: &model::EventContract) -> bool {
    let same = |current: &model::EventContract| {
        #[cfg(feature = "scoped_playbooks")]
        {
            project_scopes::event(current.clone()) == project_scopes::event(contract.clone())
        }
        #[cfg(not(feature = "scoped_playbooks"))]
        {
            current == contract
        }
    };
    let current = registry.events.get(&contract.name);
    if current.is_some_and(same) {
        return true;
    }
    #[cfg(feature = "research_loops")]
    if current.is_none() && research_event(registry, &contract.name).is_some() {
        return research_event(registry, &contract.name).is_some_and(same);
    }
    current.is_none() && self_healing_event(registry, &contract.name).is_some_and(same)
}

/// The contract a namespace on `registry` serves under the command `name`:
/// its catalog's, or on a delivery namespace (2.3.0, or 2.5.0 with
/// environments) catalog 2.10.0's `branch.renumber_migrations`, which its
/// catalog does not have, and (with the feature `research_loops`) catalog
/// 2.11.0's research commands ([`research_command`]). Dispatch and completion
/// look commands up here, not in `registry` alone, or that command is never
/// routed to the host.
pub fn served_command<'a>(registry: &'a Registry, name: &str) -> Option<&'a CommandContract> {
    if let Some(contract) = registry.commands.get(name) {
        return Some(contract);
    }
    #[cfg(feature = "research_loops")]
    if let Some(contract) = research_command(registry, name) {
        return Some(contract);
    }
    if let Some(contract) = self_healing_command(registry, name) {
        return Some(contract);
    }
    if name != RENUMBER_MIGRATIONS && name != RERUN_CHECKS {
        return None;
    }
    let delivery =
        registry
            .commands
            .get("work.read")
            .is_some_and(|read| match read.version.as_str() {
                "2.3.0" => registry.commands.contains_key("branch.publish"),
                "2.5.0" => cfg!(feature = "project_environments"),
                _ => false,
            });
    if !delivery {
        return None;
    }
    if name == RERUN_CHECKS {
        return catalog_2_14().commands.get(name);
    }
    static DELIVERY_2_10: OnceLock<Registry> = OnceLock::new();
    let v2_10 = include_str!("../../../vendor/aq-host-catalog-2.10.0/registry.json");
    DELIVERY_2_10
        .get_or_init(|| serde_json::from_str(v2_10).expect("vendored AQ host catalog parses"))
        .commands
        .get(name)
}

/// The event contract a namespace on `registry` serves under `name`: its
/// catalog's, or (with the feature `research_loops`) catalog 2.11.0's
/// research events ([`research_event`]). The host seals and queues events
/// against this, as the engine accepts them ([`accepts_event`]).
pub fn served_event<'a>(registry: &'a Registry, name: &str) -> Option<&'a model::EventContract> {
    if let Some(contract) = registry.events.get(name) {
        return Some(contract);
    }
    #[cfg(feature = "research_loops")]
    if let Some(contract) = research_event(registry, name) {
        return Some(contract);
    }
    self_healing_event(registry, name)
}

/// [`model::validate_event`] against the contract [`served_event`] finds.
pub fn validate_served_event(
    event: &EventEnvelope,
    registry: &Registry,
) -> Result<(), model::ModelError> {
    #[cfg(feature = "research_loops")]
    if !registry.events.contains_key(&event.contract.name)
        && research_event(registry, &event.contract.name).is_some()
    {
        return model::validate_event(event, catalog_2_11());
    }
    if !registry.events.contains_key(&event.contract.name)
        && self_healing_event(registry, &event.contract.name).is_some()
    {
        return model::validate_event(event, catalog_2_15());
    }
    model::validate_event(event, registry)
}

#[cfg(feature = "scoped_playbooks")]
pub mod project_facts;
#[cfg(feature = "scoped_playbooks")]
pub mod project_scopes;

/// Exact host contracts, including the pinned Host9 work.read on Host10 so
/// the existing routing artifact can be installed in the new namespace, and
/// the milestone 2.12.0 work.read and catalog 2.9.0's (and
/// 2.8.0's, 2.7.0's and 2.6.0's, which artifacts sealed before 2.9.0 keep).
/// A delivery namespace (2.3.0, or 2.5.0 with environments) also takes catalog
/// 2.10.0's `branch.renumber_migrations`, the one command 2.10.0 adds. With
/// the feature `research_loops`, a namespace that has `operation.get` takes
/// catalog 2.11.0's research commands ([`research_command`]), and every host
/// catalog namespace takes catalog 2.15.0's self-healing commands
/// ([`self_healing_command`]).
pub fn accepts_command(registry: &Registry, contract: &CommandContract) -> bool {
    #[cfg(feature = "scoped_playbooks")]
    if let Some(legacy) = project_scopes::legacy_command(contract) {
        let mut registry = registry.clone();
        for current in registry.commands.values_mut() {
            if let Some(legacy) = project_scopes::legacy_command(current) {
                *current = legacy;
            }
        }
        return accepts_command(&registry, &legacy);
    }
    let current = registry.commands.get(&contract.name);
    if current == Some(contract) || (delivery_host(registry) && delivery_2_13(contract)) {
        return true;
    }
    #[cfg(feature = "scoped_playbooks")]
    {
        if contract.name == "work.hold"
            && let Some(current) = current
        {
            return project_facts::hold_compatible(current, contract);
        }
        if current.and_then(project_facts::without_facts).as_ref() == Some(contract) {
            return true;
        }
        if let Some(legacy) = project_facts::without_facts(contract) {
            let mut registry = registry.clone();
            if let Some(current) = registry.commands.get_mut("work.read")
                && let Some(clean) = project_facts::without_facts(current)
            {
                *current = clean;
            }
            return accepts_command(&registry, &legacy);
        }
    }
    if contract.name == "work.route" {
        return qualified_route::accepts(registry, contract);
    }
    if contract.name == RENUMBER_MIGRATIONS || contract.name == RERUN_CHECKS {
        return served_command(registry, &contract.name) == Some(contract);
    }
    #[cfg(feature = "research_loops")]
    if RESEARCH_COMMANDS.contains(&contract.name.as_str()) {
        return research_command(registry, &contract.name) == Some(contract);
    }
    if SELF_HEALING_COMMANDS.contains(&contract.name.as_str()) {
        return self_healing_command(registry, &contract.name) == Some(contract);
    }
    if contract.name == "work.read" {
        let pinned = |catalog: &'static OnceLock<Registry>, json: &str| {
            catalog
                .get_or_init(|| {
                    serde_json::from_str(json).expect("vendored AQ host catalog parses")
                })
                .commands
                .get(&contract.name)
                == Some(contract)
        };
        static HOST9: OnceLock<Registry> = OnceLock::new();
        static DELIVERY_2_6: OnceLock<Registry> = OnceLock::new();
        static DELIVERY_2_7: OnceLock<Registry> = OnceLock::new();
        static DELIVERY_2_8: OnceLock<Registry> = OnceLock::new();
        static DELIVERY_2_9: OnceLock<Registry> = OnceLock::new();
        let host9 = include_str!("../../../vendor/aq-host-catalog-2.2.0/registry.json");
        let v2_6 = include_str!("../../../vendor/aq-host-catalog-2.6.0/registry.json");
        let v2_7 = include_str!("../../../vendor/aq-host-catalog-2.7.0/registry.json");
        let v2_8 = include_str!("../../../vendor/aq-host-catalog-2.8.0/registry.json");
        let v2_9 = include_str!("../../../vendor/aq-host-catalog-2.9.0/registry.json");
        let delivery = || {
            pinned(&DELIVERY_2_9, v2_9)
                || milestone_work_read() == contract
                || pinned(&DELIVERY_2_8, v2_8)
                || pinned(&DELIVERY_2_7, v2_7)
                || pinned(&DELIVERY_2_6, v2_6)
        };
        return match current.map(|c| c.version.as_str()) {
            Some("2.3.0") => pinned(&HOST9, host9) || delivery(),
            // Catalog 2.5.0 (spec 0017): the delivery source keeps its delivery work.read.
            Some("2.5.0") if cfg!(feature = "project_environments") => delivery(),
            _ => false,
        };
    }
    false
}

/// Catalog 2.13.0 (blocked is an answer), the delivery source's: its
/// `work.read`, `work.return` and `work.hold`. A delivery host's namespace
/// takes them; the host serves each under its name. With `scoped_playbooks` the read may ask
/// the project facts and the hold may carry its `detail`.
pub fn catalog_2_13() -> &'static Registry {
    static CATALOG: OnceLock<Registry> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../vendor/aq-host-catalog-2.13.0/registry.json"
        ))
        .expect("vendored AQ host catalog parses")
    })
}

/// Catalog 2.14.0 (agent-run checks): 2.13.0 with `pull_request.rerun_checks`
/// and the `work.read` whose facts add `check_runs` and `checks_log`.
pub fn catalog_2_14() -> &'static Registry {
    static CATALOG: OnceLock<Registry> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../vendor/aq-host-catalog-2.14.0/registry.json"
        ))
        .expect("vendored AQ host catalog parses")
    })
}

/// A namespace that serves the delivery source: the same hosts that take the
/// historical delivery reads below.
fn delivery_host(registry: &Registry) -> bool {
    let served = registry
        .commands
        .get("work.read")
        .map(|c| c.version.as_str());
    served == Some("2.3.0") || (served == Some("2.5.0") && cfg!(feature = "project_environments"))
}

fn delivery_2_13(contract: &CommandContract) -> bool {
    let catalog = match contract.version.as_str() {
        "2.13.0" => catalog_2_13(),
        "2.14.0" => catalog_2_14(),
        _ => return false,
    };
    #[allow(unused_mut)]
    let mut contract = contract.clone();
    #[cfg(feature = "scoped_playbooks")]
    {
        if let Some(clean) = project_facts::without_facts(&contract) {
            contract = clean;
        }
        contract = project_facts::without_detail(contract);
    }
    catalog.commands.get(&contract.name) == Some(&contract)
}

/// The installation's milestone read extends only the delivery facts. Match
/// the whole contract, as for the vendored historical reads above.
fn milestone_work_read() -> &'static CommandContract {
    static CONTRACT: OnceLock<CommandContract> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        let registry: Registry = serde_json::from_str(include_str!(
            "../../../vendor/aq-host-catalog-2.9.0/registry.json"
        ))
        .expect("vendored AQ host catalog parses");
        let mut value = serde_json::to_value(&registry.commands["work.read"])
            .expect("delivery read serializes");
        value["version"] = serde_json::json!("2.12.0");
        value["outcomes"]["observed"]["properties"]["facts"]["properties"]["milestone_handin_complete"] =
            serde_json::json!({"type":"boolean"});
        serde_json::from_value(value).expect("milestone delivery read parses")
    })
}

pub fn plugins_match(registry: &Registry, artifact: &Registry) -> bool {
    #[cfg(feature = "scoped_playbooks")]
    let (registry, artifact) = {
        let mut registry = registry.clone();
        let mut artifact = artifact.clone();
        project_scopes::registry(&mut registry);
        project_scopes::registry(&mut artifact);
        (registry, artifact)
    };
    artifact.commands.iter().all(|(name, contract)| {
        plugins::command_plugin(name).is_none() || registry.commands.get(name) == Some(contract)
    }) && artifact.events.iter().all(|(name, contract)| {
        plugins::command_plugin(name).is_none() || registry.events.get(name) == Some(contract)
    })
}

fn effect_queued<S: Storage>(engine: &Engine<S>, kind: EffectQueueKind) -> Result<bool, Error> {
    let page = engine
        .query(&IndexQuery::Effects {
            kind,
            scope_after: None,
            limit: 1,
        })
        .map_err(engine_error)?;
    Ok(!page.items.is_empty())
}

fn cancel_effect<S: Storage>(
    engine: &Engine<S>,
    host: &mut impl DomainHost,
    now_ms: i64,
) -> Result<bool, Error> {
    if !effect_queued(engine, EffectQueueKind::Cancel)? {
        return Ok(false);
    }
    // This owner serializes all engine calls. Do not invoke dispatch_next in
    // cancellation mode unless its cancellation queue is known nonempty.
    Ok(engine
        .dispatch_next(
            &mut PluginCatalogHost {
                engine,
                host,
                stale_artifacts: None,
            },
            now_ms,
        )
        .map_err(engine_error)?
        .is_some())
}

#[cfg(test)]
mod self_healing_tests {
    use super::*;

    fn vendored(version: &str) -> Registry {
        let path = format!(
            "{}/../../vendor/aq-host-catalog-{version}/registry.json",
            env!("CARGO_MANIFEST_DIR")
        );
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// Catalog 2.15.0 is pinned byte for byte, and a host catalog namespace
    /// (one that has `operation.get`) takes exactly its seven added contracts.
    #[test]
    fn catalog_2_15_0_is_pinned_and_a_host_namespace_takes_its_additions() {
        let root = format!("{}/../../vendor", env!("CARGO_MANIFEST_DIR"));
        let pin: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(format!("{root}/aq-host-catalog-2.15.0-source.json"))
                .unwrap(),
        )
        .unwrap();
        let files = pin["files"].as_array().unwrap();
        let dir = format!("{root}/aq-host-catalog-2.15.0");
        assert_eq!(files.len(), std::fs::read_dir(&dir).unwrap().count());
        for file in files {
            let bytes = std::fs::read(format!("{dir}/{}", file["path"].as_str().unwrap())).unwrap();
            assert_eq!(file["bytes"], bytes.len());
            assert_eq!(
                format!("sha256:{}", file["sha256"].as_str().unwrap()),
                model::hash_bytes(&bytes)
            );
        }
        let catalog = catalog_2_15();
        assert_eq!(
            model::digest(&("2.15.0", catalog)).unwrap(),
            pin["catalog_fingerprint"].as_str().unwrap()
        );
        // Every 2.14.0 contract is unchanged; only the self-healing ones are new.
        let v2_14 = catalog_2_14();
        for (name, contract) in &catalog.commands {
            match v2_14.commands.get(name) {
                Some(old) => assert_eq!(old, contract, "{name}"),
                None => assert!(SELF_HEALING_COMMANDS.contains(&name.as_str()), "{name}"),
            }
        }
        for (name, contract) in &catalog.events {
            match v2_14.events.get(name) {
                Some(old) => assert_eq!(old, contract, "{name}"),
                None => assert!(SELF_HEALING_EVENTS.contains(&name.as_str()), "{name}"),
            }
        }
        assert_eq!(catalog.commands.len(), v2_14.commands.len() + 5);
        assert_eq!(catalog.events.len(), v2_14.events.len() + 2);
        // Each command answers at once and needs exactly its own capability.
        for name in SELF_HEALING_COMMANDS {
            let contract = &catalog.commands[name];
            assert!(contract.asynchronous.is_none(), "{name}");
            assert_eq!(contract.capabilities, [name.to_string()].into(), "{name}");
            assert!(contract.outcomes.contains_key("refused"), "{name}");
        }
        // Older host catalogs (2.2.0, the delivery 2.3.0) take them; a
        // registry without operation.get (catalog 1.0.0) does not.
        for version in ["2.2.0", "2.3.0", "2.14.0"] {
            let registry = vendored(version);
            for name in SELF_HEALING_COMMANDS {
                let contract = &catalog.commands[name];
                assert!(accepts_command(&registry, contract), "{version} {name}");
                assert_eq!(served_command(&registry, name), Some(contract));
                let mut altered = contract.clone();
                altered.capabilities.clear();
                assert!(!accepts_command(&registry, &altered), "{version} {name}");
            }
            for name in SELF_HEALING_EVENTS {
                let contract = &catalog.events[name];
                assert!(accepts_event(&registry, contract), "{version} {name}");
                assert_eq!(served_event(&registry, name), Some(contract));
            }
        }
        let host5 = vendored("1.0.0");
        assert!(!host5.commands.contains_key("operation.get"));
        for name in SELF_HEALING_COMMANDS {
            assert!(!accepts_command(&host5, &catalog.commands[name]), "{name}");
            assert!(served_command(&host5, name).is_none());
        }
        for name in SELF_HEALING_EVENTS {
            assert!(!accepts_event(&host5, &catalog.events[name]), "{name}");
        }
    }
}
