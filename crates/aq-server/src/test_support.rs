//! Per-test PostgreSQL databases. Needs `DATABASE_URL` (see `scripts/test-db`).

use crate::store::Store;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Connection, PgConnection, PgPool};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

#[cfg(feature = "test-support")]
pub mod control_diagnostics;

#[cfg(feature = "test-support")]
pub async fn recheck_workspace_pins(state: &crate::AppState) {
    crate::project_bindings::workspace::repin::recheck(state, None).await;
}

/// One pass of the recovery repair loop, as the row-retention task makes it
/// each minute: observe failures, file or attach repairs, land merged fixes.
#[cfg(feature = "test-support")]
pub async fn recovery_repair_tick(state: &crate::AppState) -> Result<(), crate::error::AppError> {
    crate::recovery_repairs::tick(state).await
}

/// One pass of the worker rollout playbook, as `server_control::run` makes it.
#[cfg(feature = "test-support")]
pub async fn worker_rollout_tick(state: &crate::AppState) -> Result<(), sqlx::Error> {
    crate::server_control::worker_rollout_tick(state).await
}

#[cfg(feature = "test-support")]
pub fn hold_source_bulk(state: &crate::AppState) -> tokio::sync::SemaphorePermit<'_> {
    state
        .source_retention
        .as_ref()
        .unwrap()
        .bulk()
        .try_acquire()
        .unwrap()
}

/// The LFS acknowledgement gate a pushed result report passes before its
/// task ref is confirmed: `(attempt, report, operation)` IDs and headers.
#[cfg(feature = "test-support")]
pub async fn lfs_require_pushed(
    state: &crate::AppState,
    node: &crate::worker_api::AuthenticatedNode,
    report: (Uuid, Uuid, Uuid),
    headers: &axum::http::HeaderMap,
) -> Result<(), crate::error::AppError> {
    crate::profiled_execution::git_grant::workspaces::extensions::checkpoint::require_pushed(
        state, node, report, headers,
    )
    .await
}

/// The LFS gate a writable sibling's pushed workspace result passes before
/// its head is recorded: the sibling of `repository`, the report's
/// `checkpoint_operation_id` and its pushed head.
#[cfg(feature = "test-support")]
pub async fn lfs_require_workspace(
    state: &crate::AppState,
    node: &crate::worker_api::AuthenticatedNode,
    attempt: Uuid,
    repository: Uuid,
    operation: Option<Uuid>,
    head: &str,
) -> Result<(), crate::error::AppError> {
    use crate::profiled_execution::git_grant::workspaces::{extensions, live_grant_locked};
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    crate::worker_api::lock_current_node(&mut tx, node).await?;
    let project: Uuid = sqlx::query_scalar(
        "SELECT s.target_project_id FROM task_workspace_sources s JOIN execution_attempts a
           ON a.task_id=s.task_id WHERE a.attempt_id=$1 AND s.repository_id=$2",
    )
    .bind(attempt)
    .bind(repository)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    let grant = live_grant_locked(&mut tx, attempt, node.id(), project)
        .await
        .map_err(crate::error::db)?
        .ok_or(crate::error::AppError::Forbidden(
            "no live workspace grant".into(),
        ))?;
    extensions::checkpoint::require_workspace(
        state, &mut tx, node, attempt, &grant, operation, head,
    )
    .await?;
    tx.commit().await.map_err(crate::error::db)
}

/// Git submodules M9b: create (or replay) the trusted pin candidate of one
/// result from its transport source; `(candidate_id, source, head)`.
#[cfg(feature = "test-support")]
pub async fn pin_candidate(
    state: &crate::AppState,
    attempt: Uuid,
    report: Uuid,
    source: Option<&str>,
) -> Result<Option<(Uuid, String, String)>, crate::error::AppError> {
    use crate::profiled_execution::git_grant::workspaces::submodules::pin_update::candidate;
    let source = source.map_or(candidate::Source::Unchanged, candidate::Source::Head);
    Ok(candidate::prepare(state, attempt, report, source)
        .await?
        .map(|p| (p.candidate_id, p.source_head, p.head)))
}

/// Git submodules M9b: the transition the central automatic candidate path
/// sends for a candidate of `attempt`'s result built on `base`.
#[cfg(feature = "test-support")]
pub async fn pin_for_base(
    state: &crate::AppState,
    attempt: Uuid,
    task: Uuid,
    base: &str,
) -> Result<Option<aq_delivery::PinUpdate>, String> {
    use crate::profiled_execution::git_grant::workspaces::submodules::pin_update::candidate;
    candidate::for_base(state, attempt, task, base).await
}

/// Record one custody receipt per inventory the attempt's plan admitted, as
/// the terminal result owner does before acknowledging the parent.
#[cfg(feature = "test-support")]
pub async fn lfs_retain_inventories(
    state: &crate::AppState,
    attempt: Uuid,
) -> Result<(), crate::error::AppError> {
    let mut db = state.store.pool.acquire().await.map_err(crate::error::db)?;
    let plan =
        crate::profiled_execution::git_grant::workspaces::extensions::stored(&mut db, attempt)
            .await?;
    drop(db);
    plan.retain_inventories(state, attempt).await
}

/// Git LFS L9d: the shared preparation AQ runs before a first export or a
/// grant. `reference` is the allowed upstream ref, or `None` for local
/// custody only. Returns the exact refusal text on failure.
#[cfg(feature = "test-support")]
pub async fn lfs_prepare(
    state: &crate::AppState,
    repository: (Uuid, u64),
    head: &str,
    handle: Uuid,
    operation: Uuid,
    reference: Option<&str>,
) -> Result<(), String> {
    use crate::profiled_execution::git_grant::workspaces::extensions::registered;
    registered::prepare(
        state,
        registered::Custody {
            repo: aq_delivery::source_checks::Repository {
                id: repository.0,
                generation: repository.1,
            },
            head,
            handle,
            operation,
            upstream: reference.map_or(registered::Upstream::Local, registered::Upstream::Ref),
        },
    )
    .await
    .map_err(|error| match error {
        crate::error::AppError::WorkspaceSource(detail) => detail,
        other => format!("{other:?}"),
    })
}

/// One `lfs.fetch` exactly as preparation sends it, with a caller-chosen
/// inventory digest: the aq-git error code on refusal.
#[cfg(feature = "test-support")]
pub async fn lfs_fetch_inventory(
    state: &crate::AppState,
    repository: (Uuid, u64),
    head: &str,
    handle: Uuid,
    inventory_sha256: &str,
) -> Result<(), String> {
    crate::profiled_execution::git_grant::workspaces::extensions::registered::fetch_with_inventory(
        state,
        repository,
        head,
        handle,
        inventory_sha256,
    )
    .await
}

/// One central LFS release pass of the source-retention sweep.
#[cfg(feature = "test-support")]
pub async fn lfs_collect(state: &crate::AppState) -> Result<usize, crate::error::AppError> {
    crate::source_retention::lfs::collect(state).await
}

/// The production delivery wait gate, with an exact frozen publication.
#[cfg(feature = "test-support")]
pub async fn lfs_publication_wait(
    pool: &PgPool,
    socket: &std::path::Path,
    target: &aq_delivery::commands::DeliveryTarget,
    frozen: aq_delivery::commands::FrozenCommand<'_>,
    failure: Option<&str>,
    now_ms: i64,
) -> aq_playbook_domain::Result<bool> {
    crate::playbooks::host_adapters::delivery_lfs::retain_wait(
        pool, socket, target, frozen, failure, now_ms, 5000,
    )
    .await
}

#[cfg(feature = "test-support")]
tokio::task_local! { static STORE_PROFILE: u32; }

/// Build a fixture with a real registered migration prefix. The scope affects
/// construction only; the Store keeps its profile across router/spawn boundaries.
#[cfg(feature = "test-support")]
pub fn with_store_profile<F: std::future::Future>(
    version: u32,
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    STORE_PROFILE.scope(version, Box::pin(future))
}

/// Scope a fixture to a real frozen32 migration prefix. It does not relabel a
/// database and does not alter normal Store startup or inherited spawned tasks.
#[cfg(feature = "test-support")]
pub fn with_state32_store<F: std::future::Future>(
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    // Keep large async fixture state on the heap rather than embedding another
    // complete copy in this wrapper's async state machine.
    with_store_profile(32, future)
}
/// Expected actual fixture format; ordinary fixtures always use current Store.
pub fn fixture_store_state_version() -> u32 {
    #[cfg(feature = "test-support")]
    if let Ok(version) = STORE_PROFILE.try_with(|version| *version) {
        return version;
    }
    crate::STATE_FORMAT_VERSION
}

pub struct TestDb {
    admin_url: String,
    name: String,
    options: PgConnectOptions,
    /// No connection to this database has been handed out yet, so the first
    /// `store()` may replace it with a copy of a migrated template.
    pristine: AtomicBool,
    clone_gate: tokio::sync::Mutex<()>,
}

/// One migration transaction at a time per process, and per PostgreSQL server
/// across processes. A fresh full migration holds ~2.5k locks until commit, and
/// PostgreSQL's shared lock table is only `max_locks_per_transaction` (64) x
/// backends (~8k slots), so a few concurrent fresh test databases overflow it
/// (53200 out of shared memory). nextest runs every test in its own process, so
/// the in-process semaphore alone no longer bounds concurrency: the slot also
/// holds a session advisory lock in the `DATABASE_URL` database, which every
/// test process shares. Release builds never compile this.
static MIGRATION_SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
/// Advisory lock key (in the shared admin database) for `migration_slot`.
const MIGRATION_LOCK: i64 = 0x6171_7465_7374_6d67; // "aqtestmg"
/// Advisory lock key serializing template builds (see `template`).
const TEMPLATE_LOCK: i64 = 0x6171_7465_7374_7470; // "aqtesttp"

pub(crate) struct MigrationSlot {
    _permit: tokio::sync::SemaphorePermit<'static>,
    // Dropping the session releases its advisory lock.
    _lock: Option<PgConnection>,
}

pub(crate) async fn migration_slot() -> MigrationSlot {
    let permit = MIGRATION_SLOT
        .acquire()
        .await
        .expect("test migration semaphore is never closed");
    let lock = match std::env::var("DATABASE_URL") {
        Ok(url) => advisory_lock(&url, MIGRATION_LOCK).await,
        Err(_) => None,
    };
    MigrationSlot {
        _permit: permit,
        _lock: lock,
    }
}

/// A session holding advisory lock `key` in the `url` database; `None` (and
/// in-process serialization only) when that database is unreachable.
async fn advisory_lock(url: &str, key: i64) -> Option<PgConnection> {
    let mut conn = PgConnection::connect(url).await.ok()?;
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut conn)
        .await
        .ok()?;
    Some(conn)
}

/// Migrated template databases built by this process, by schema version.
static TEMPLATES: tokio::sync::Mutex<Option<HashMap<u32, String>>> =
    tokio::sync::Mutex::const_new(None);

fn template_name(version: u32) -> String {
    use sha2::{Digest as _, Sha256};
    let mut digest = Sha256::new();
    for (number, sql) in crate::migration_catalog::MIGRATIONS {
        if *number as u32 > version {
            break;
        }
        digest.update(number.to_be_bytes());
        digest.update(sql.as_bytes());
    }
    format!("aq_tpl_{}_{version}", &hex::encode(digest.finalize())[..16])
}

/// A database migrated to `version`, cloned by `CREATE DATABASE ... TEMPLATE`.
/// A fresh migration takes ~2.5k locks in one transaction and PostgreSQL's
/// shared lock table holds ~8k at default settings, so concurrent fresh test
/// migrations overflow it (53200). Building each version once and copying it
/// avoids that and the per-test migration cost. Names hash the migration SQL,
/// so concurrent and later test processes on the same server reuse them.
async fn template(admin_url: &str, version: u32) -> Result<String, String> {
    let mut templates = TEMPLATES.lock().await;
    let templates = templates.get_or_insert_with(HashMap::new);
    if let Some(name) = templates.get(&version) {
        return Ok(name.clone());
    }
    let name = template_name(version);
    let fail = |step: &str, e: &dyn std::fmt::Display| format!("template {name}: {step}: {e}");
    let mut admin = PgConnection::connect(admin_url)
        .await
        .map_err(|e| fail("connect", &e))?;
    let lookup = "SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname=$1)";
    let mut exists: bool = sqlx::query_scalar(lookup)
        .bind(&name)
        .fetch_one(&mut admin)
        .await
        .map_err(|e| fail("lookup", &e))?;
    // Test processes starting together would otherwise each build the same
    // template: one builds it while the others wait, then reuse it.
    let mut _building = None;
    if !exists {
        _building = advisory_lock(admin_url, TEMPLATE_LOCK).await;
        exists = sqlx::query_scalar(lookup)
            .bind(&name)
            .fetch_one(&mut admin)
            .await
            .map_err(|e| fail("lookup", &e))?;
    }
    if !exists {
        build_template(&mut admin, admin_url, &name, version).await?;
    }
    let _ = admin.close().await;
    templates.insert(version, name.clone());
    Ok(name)
}

async fn build_template(
    admin: &mut PgConnection,
    admin_url: &str,
    name: &str,
    version: u32,
) -> Result<(), String> {
    let fail = |step: &str, e: &dyn std::fmt::Display| format!("template {name}: {step}: {e}");
    // Build under a private name; only a completely migrated database is
    // ever renamed to the shared template name. The caller keeps any template
    // advisory lock alive through publication.
    let building = format!("aq_tplb_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {building}"))
        .execute(&mut *admin)
        .await
        .map_err(|e| fail("create", &e))?;
    let options = PgConnectOptions::from_str(admin_url)
        .map_err(|e| fail("url", &e))?
        .database(&building);
    let built = async {
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(|e| fail("connect build", &e))?;
        let migrated = crate::store::migrate_fixture_profile(&pool, version).await;
        pool.close().await;
        migrated.map_err(|e| fail("migrate", &e))?;
        sqlx::query(&format!(
            "ALTER DATABASE {building} WITH ALLOW_CONNECTIONS false"
        ))
        .execute(&mut *admin)
        .await
        .map_err(|e| fail("seal", &e))?;
        sqlx::query(&format!("ALTER DATABASE {building} RENAME TO {name}"))
            .execute(&mut *admin)
            .await
            .map_err(|e| fail("publish", &e))
    }
    .await;
    if let Err(error) = built {
        // Another process may have published the same template first.
        let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS {building} WITH (FORCE)"))
            .execute(&mut *admin)
            .await;
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname=$1)")
                .bind(name)
                .fetch_one(&mut *admin)
                .await
                .map_err(|e| fail("lookup", &e))?;
        if !exists {
            return Err(error);
        }
    }
    Ok(())
}

impl TestDb {
    pub async fn create() -> TestDb {
        let admin_url =
            std::env::var("DATABASE_URL").expect("set DATABASE_URL via scripts/test-db");
        let name = format!("aq_test_{}", Uuid::new_v4().simple());
        let mut conn = PgConnection::connect(&admin_url)
            .await
            .expect("connect to DATABASE_URL");
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&mut conn)
            .await
            .expect("create test database");
        let _ = conn.close().await;
        let options = PgConnectOptions::from_str(&admin_url)
            .expect("DATABASE_URL is a valid PostgreSQL URL")
            .database(&name);
        TestDb {
            admin_url,
            name,
            options,
            pristine: AtomicBool::new(true),
            clone_gate: tokio::sync::Mutex::new(()),
        }
    }

    /// Connect options (host, credentials, query parameters of `DATABASE_URL`)
    /// pointing at this test's database.
    pub fn options(&self) -> PgConnectOptions {
        self.pristine.store(false, Ordering::SeqCst);
        self.options.clone()
    }

    /// Before anything has connected, swap this empty database for a copy of
    /// the migrated `version` template. Store startup then only verifies it.
    /// Any failure leaves an empty database, which startup migrates in place.
    async fn clone_template(&self, version: u32) {
        let _gate = self.clone_gate.lock().await;
        if !self.pristine.swap(false, Ordering::SeqCst) {
            return;
        }
        let template = match template(&self.admin_url, version).await {
            Ok(template) => template,
            Err(error) => {
                eprintln!("TestDb: migrating in place: {error}");
                return;
            }
        };
        let mut conn = PgConnection::connect(&self.admin_url)
            .await
            .expect("connect to DATABASE_URL");
        let name = &self.name;
        sqlx::query(&format!("DROP DATABASE {name}"))
            .execute(&mut conn)
            .await
            .expect("drop unused test database");
        if let Err(error) = sqlx::query(&format!("CREATE DATABASE {name} TEMPLATE {template}"))
            .execute(&mut conn)
            .await
        {
            eprintln!("TestDb: migrating in place: clone {template}: {error}");
            sqlx::query(&format!("CREATE DATABASE {name}"))
                .execute(&mut conn)
                .await
                .expect("create test database");
        }
        let _ = conn.close().await;
    }

    /// Connects (and migrates) a fresh `Store` to this database.
    pub async fn store(&self) -> Store {
        #[cfg(feature = "test-support")]
        if let Ok(version) = STORE_PROFILE.try_with(|version| *version) {
            self.clone_template(version).await;
            return Store::connect_profile_for_testing(self.options.clone(), version)
                .await
                .expect("connect actual historical store");
        }
        self.clone_template(crate::STATE_FORMAT_VERSION).await;
        let store = Store::connect_with(self.options.clone())
            .await
            .expect("connect store");
        // As after server start (`role_settings::install`): the shipped roles
        // and profiles are installed and their snapshot is active.
        aq_role_settings::startup(&store.pool, 0)
            .await
            .expect("install the shipped roles and profiles");
        store
    }

    /// A Store using an actual registered historical migration prefix, without
    /// the implicit upgrade performed by `store()`.
    #[cfg(test)]
    pub async fn store_at_version(&self, supported: u32) -> Store {
        self.clone_template(supported).await;
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect_with(self.options.clone())
            .await
            .expect("connect historical fixture pool");
        Store::from_fixture_pool(pool, supported)
            .await
            .expect("connect historical fixture store")
    }

    /// A raw pool for tests that poke at tables directly.
    pub async fn pool(&self) -> PgPool {
        PgPoolOptions::new()
            .max_connections(2)
            .connect_with(self.options())
            .await
            .expect("connect pool")
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let admin_url = self.admin_url.clone();
        let name = self.name.clone();
        let _ = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async {
                if let Ok(mut conn) = PgConnection::connect(&admin_url).await {
                    let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
                        .execute(&mut conn)
                        .await;
                }
            });
        })
        .join();
    }
}

/// The number of the migration named `name` (its file name without the number
/// and `.sql`). Tests use it instead of a literal, so renumbering a branch's
/// migration at merge time does not break them.
pub fn migration(name: &str) -> u32 {
    crate::migration_catalog::MIGRATION_NAMES
        .iter()
        .find(|(_, known)| *known == name)
        .unwrap_or_else(|| panic!("no migration named {name}"))
        .0
}

/// Execute an actual frozen SQL prefix through the production migration/guard
/// implementation. This fixture does not activate a runtime or bypass checks.
pub async fn migrate_profile(
    pool: &PgPool,
    supported: u32,
) -> Result<(), crate::store::StoreError> {
    crate::store::migrate_fixture_profile(pool, supported).await
}

/// Shared request admission instance for reserved-lane saturation fixtures.
/// Available only with the existing test-support module.
pub fn admission(store: &Store) -> std::sync::Arc<crate::admission::Admission> {
    store.admission.clone()
}

/// The store's main pool, for tests that poke at tables beside a store.
pub fn store_pool(store: &Store) -> &PgPool {
    &store.pool
}

/// Whether the node's compute is busy (`compute::busy_locked`, as a native poll sees it).
pub async fn node_busy(
    state: &crate::AppState,
    node: &crate::worker_api::AuthenticatedNode,
) -> Result<bool, crate::error::AppError> {
    let internal = |_| crate::error::AppError::Internal;
    let mut tx = state.store.pool.begin().await.map_err(internal)?;
    crate::worker_api::lock_current_node(&mut tx, node).await?;
    crate::profiled_execution::compute::busy_locked(
        &mut tx,
        node.id(),
        crate::profiled_execution::compute::Pins::All,
    )
    .await
}

/// A slot poll's `compute::free_locked`, its transaction left open so a test
/// can probe the row locks and the stop witnesses that poll holds.
pub async fn slot_poll_open(
    state: &crate::AppState,
    node: &crate::worker_api::AuthenticatedNode,
    slot: u32,
) -> Result<(sqlx::Transaction<'static, sqlx::Postgres>, bool), crate::error::AppError> {
    let internal = |_| crate::error::AppError::Internal;
    let mut tx = state.store.pool.begin().await.map_err(internal)?;
    crate::worker_api::lock_current_node(&mut tx, node).await?;
    let free = crate::profiled_execution::compute::free_locked(&mut tx, node.id(), slot).await?;
    Ok((tx, free))
}

/// Park one synthetic poll after it chose a task but before claiming it.
#[cfg(feature = "test-support")]
#[derive(Default)]
pub struct ClaimPause {
    taken: AtomicBool,
    pub assessed: tokio::sync::Notify,
    pub resume: tokio::sync::Notify,
}

#[cfg(feature = "test-support")]
impl ClaimPause {
    pub fn install(state: &mut crate::AppState) -> std::sync::Arc<Self> {
        let pause = std::sync::Arc::new(Self::default());
        state.store.pause_before_claim = Some(pause.clone());
        pause
    }
    pub(crate) async fn once(&self) {
        if !self.taken.swap(true, Ordering::Relaxed) {
            self.assessed.notify_one();
            self.resume.notified().await;
        }
    }
}

/// Capture poll decisions synchronously in a fixture, without a timed SQL flush.
pub fn scheduling_reasons(state: &mut crate::AppState) -> impl FnMut() -> Vec<String> + use<> {
    use crate::scheduling_diagnostics::{Capture, Observation};
    let (capture, mut receiver) = Capture::channel(256);
    state.store.scheduling_diagnostics = Some(capture);
    move || {
        let mut reasons = Vec::new();
        while let Ok(observation) = receiver.try_recv() {
            if let Observation::Decision { reason, .. } = observation {
                reasons.push(reason.to_owned());
            }
        }
        reasons
    }
}

/// Like [`scheduling_reasons`], with the task each decision names.
pub fn scheduling_decisions(
    state: &mut crate::AppState,
) -> impl FnMut() -> Vec<(Option<Uuid>, String)> + use<> {
    use crate::scheduling_diagnostics::{Capture, Observation};
    let (capture, mut receiver) = Capture::channel(256);
    state.store.scheduling_diagnostics = Some(capture);
    move || {
        let mut decisions = Vec::new();
        while let Ok(observation) = receiver.try_recv() {
            if let Observation::Decision {
                task_id, reason, ..
            } = observation
            {
                decisions.push((task_id, reason.to_owned()));
            }
        }
        decisions
    }
}

/// Write one poll's decision per entry (task, reason, cause) at `at_ms`, as
/// the diagnostics flush writes a batch.
pub async fn write_scheduling_decisions(
    pool: &PgPool,
    decisions: &[(Option<Uuid>, &'static str, Option<&str>)],
    at_ms: i64,
) -> anyhow::Result<()> {
    use crate::scheduling_diagnostics::{Observation, write};
    let batch: Vec<_> = decisions
        .iter()
        .map(|(task_id, reason, cause)| Observation::Decision {
            operation_id: Uuid::new_v4(),
            task_id: *task_id,
            reason,
            cause: cause.map(str::to_owned),
            observed_at_ms: at_ms,
            assembly: None,
        })
        .collect();
    write(pool, &batch, 0, at_ms).await
}

#[cfg(feature = "test-support")]
pub use crate::owner_gates::{
    discord_fixture_dispatch, discord_fixture_prompt, discord_fixture_publish,
    owner_gate_fixture_startup,
};

/// Inject an already composed startup result, including deliberately refused overlays.
#[cfg(feature = "test-support")]
pub fn install_plugin_discovery(
    config: &crate::config::Config,
    (plugins, registry): (
        aq_playbook_host::plugins::Plugins,
        aq_playbook_host::model::Registry,
    ),
) {
    config
        .server
        .plugins
        .set(crate::plugin_assets::Startup::new(
            &config.server.plugins_dir,
            plugins,
            registry,
        ))
        .expect("plugin discovery installed once");
}

/// Exercise the checkpoint custody owner with disposable real repositories.
#[cfg(feature = "test-support")]
pub async fn checkpoint_child_receipts(
    state: &crate::AppState,
    project: Uuid,
    task: Uuid,
    repository: aq_delivery::source_checks::Repository,
    commit: &str,
    retain: bool,
) -> Result<Vec<serde_json::Value>, crate::error::AppError> {
    use crate::profiled_execution::git_grant::workspaces::extensions::checkpoint_children;
    use crate::source_retention::profiled_base::workspace::children::Parent;
    checkpoint_children(
        state,
        Parent {
            project,
            task,
            repository,
            commit,
        },
        retain,
    )
    .await
}

/// The retention handle a successor's lease of `commit` uses for its LFS custody.
#[cfg(feature = "test-support")]
pub async fn lfs_parent_handle(
    state: &crate::AppState,
    project: Uuid,
    task: Uuid,
    repository: aq_delivery::source_checks::Repository,
    commit: &str,
) -> Result<Uuid, crate::error::AppError> {
    use crate::source_retention::profiled_base::workspace::children::{Parent, parent_handle};
    parent_handle(
        state,
        Parent {
            project,
            task,
            repository,
            commit,
        },
    )
    .await
}

#[cfg(feature = "test-support")]
pub async fn release_settled_child_receipts(
    state: &crate::AppState,
    task: Uuid,
) -> Result<(), crate::error::AppError> {
    use crate::source_retention::profiled_base::workspace::children;
    children::collect(state, task).await?;
    children::reconcile(state).await
}
