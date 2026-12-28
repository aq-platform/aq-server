//! PostgreSQL foundation store. All timestamps are supplied by the caller.

use crate::STATE_FORMAT_VERSION;
use crate::migration_catalog::MIGRATIONS;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgRow};
use sqlx::{FromRow, PgPool, Postgres, Row, Transaction};
use std::time::Duration;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(
        "state format version {found} is newer than this server supports ({supported}); upgrade the server"
    )]
    IncompatibleState { found: u32, supported: u32 },
    #[error("a user with that email already exists")]
    EmailTaken,
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("corrupt data: {0}")]
    Corrupt(String),
}

pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Owner,
    Viewer,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::Owner => "owner",
            Role::Viewer => "viewer",
        }
    }
}

impl std::str::FromStr for Role {
    type Err = StoreError;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "owner" => Ok(Role::Owner),
            "viewer" => Ok(Role::Viewer),
            other => Err(StoreError::Corrupt(format!("unknown role {other:?}"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: Uuid,
    pub email: String,
    pub role: Role,
    pub issuer: Option<String>,
    pub subject: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewNode {
    pub name: String,
    pub credential_hash: String,
    pub worker_version: String,
    pub protocol_version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub id: Uuid,
    pub name: String,
    pub worker_version: String,
    pub protocol_version: u32,
    pub enrolled_at: DateTime<Utc>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

struct UserRow {
    id: Uuid,
    email: String,
    role: String,
    issuer: Option<String>,
    subject: Option<String>,
}

impl<'r> FromRow<'r, PgRow> for UserRow {
    fn from_row(row: &'r PgRow) -> sqlx::Result<Self> {
        Ok(UserRow {
            id: row.try_get("id")?,
            email: row.try_get("email")?,
            role: row.try_get("role")?,
            issuer: row.try_get("issuer")?,
            subject: row.try_get("subject")?,
        })
    }
}

impl TryFrom<UserRow> for User {
    type Error = StoreError;
    fn try_from(r: UserRow) -> Result<Self> {
        Ok(User {
            id: r.id,
            email: r.email,
            role: r.role.parse()?,
            issuer: r.issuer,
            subject: r.subject,
        })
    }
}

struct NodeRow {
    id: Uuid,
    name: String,
    worker_version: String,
    protocol_version: i32,
    enrolled_at: DateTime<Utc>,
    last_seen_at: Option<DateTime<Utc>>,
    revoked_at: Option<DateTime<Utc>>,
}

impl<'r> FromRow<'r, PgRow> for NodeRow {
    fn from_row(row: &'r PgRow) -> sqlx::Result<Self> {
        Ok(NodeRow {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            worker_version: row.try_get("worker_version")?,
            protocol_version: row.try_get("protocol_version")?,
            enrolled_at: row.try_get("enrolled_at")?,
            last_seen_at: row.try_get("last_seen_at")?,
            revoked_at: row.try_get("revoked_at")?,
        })
    }
}

impl From<NodeRow> for Node {
    fn from(r: NodeRow) -> Self {
        Node {
            id: r.id,
            name: r.name,
            worker_version: r.worker_version,
            protocol_version: r.protocol_version.max(0) as u32,
            enrolled_at: r.enrolled_at,
            last_seen_at: r.last_seen_at,
            revoked_at: r.revoked_at,
        }
    }
}

const USER_COLS: &str = "id, email, role, issuer, subject";
const NODE_COLS: &str =
    "id, name, worker_version, protocol_version, enrolled_at, last_seen_at, revoked_at";

fn map_user_insert_err(e: sqlx::Error) -> StoreError {
    if let sqlx::Error::Database(db) = &e
        && db.is_unique_violation()
        && db.constraint() == Some("users_email_lower")
    {
        return StoreError::EmailTaken;
    }
    StoreError::Database(e)
}

/// Applies missing migrations in one transaction under an advisory lock.
/// Refuses, changing nothing, when the database is from a newer server.
async fn migrate(pool: &PgPool) -> Result<()> {
    migrate_known(pool, MIGRATIONS, STATE_FORMAT_VERSION).await
}
/// Same migration/refusal implementation with an explicitly older SQL profile.
/// Exported only through the disposable test-support boundary, never a route.
#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn migrate_fixture_profile(pool: &PgPool, supported: u32) -> Result<()> {
    let last = MIGRATIONS
        .iter()
        .position(|(n, _)| *n as u32 == supported)
        .ok_or_else(|| StoreError::Corrupt("unknown fixture migration profile".into()))?;
    migrate_known(pool, &MIGRATIONS[..=last], supported).await
}
async fn migrate_known(pool: &PgPool, migrations: &[(i32, &str)], supported: u32) -> Result<()> {
    // Test builds only: one fresh migration at a time per PostgreSQL server
    // (see `test_support::migration_slot`). Production migrates once.
    #[cfg(any(test, feature = "test-support"))]
    let _slot = crate::test_support::migration_slot().await;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(x'6167656e7471'::bigint)")
        .execute(&mut *tx)
        .await?;

    refuse_newer_state(&mut tx, supported).await?;
    apply_missing_migrations(&mut tx, migrations, supported).await?;
    validate_storage(&mut tx, supported).await?;
    tx.commit().await?;
    Ok(())
}

async fn refuse_newer_state(tx: &mut Transaction<'_, Postgres>, supported: u32) -> Result<()> {
    let has_meta: bool = sqlx::query_scalar("SELECT to_regclass('meta') IS NOT NULL")
        .fetch_one(&mut **tx)
        .await?;
    if has_meta {
        let value: Option<String> =
            sqlx::query_scalar("SELECT value FROM meta WHERE key = 'state_format_version'")
                .fetch_optional(&mut **tx)
                .await?;
        if let Some(value) = value {
            let found: u32 = value
                .parse()
                .map_err(|_| StoreError::Corrupt(format!("state_format_version {value:?}")))?;
            if found > supported {
                return Err(StoreError::IncompatibleState { found, supported });
            }
        }
    }

    Ok(())
}

async fn apply_missing_migrations(
    tx: &mut Transaction<'_, Postgres>,
    migrations: &[(i32, &str)],
    supported: u32,
) -> Result<()> {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS schema_migrations (\
         version INTEGER PRIMARY KEY, \
         applied_at TIMESTAMPTZ NOT NULL DEFAULT now())",
    )
    .execute(&mut **tx)
    .await?;

    let applied: Vec<i32> = sqlx::query_scalar("SELECT version FROM schema_migrations")
        .fetch_all(&mut **tx)
        .await?;
    let newest_known = migrations.iter().map(|m| m.0).max().unwrap_or(0);
    if let Some(&found) = applied.iter().filter(|v| **v > newest_known).max() {
        return Err(StoreError::IncompatibleState {
            found: found as u32,
            supported,
        });
    }

    for (version, sql) in migrations {
        if applied.contains(version) {
            continue;
        }
        sqlx::raw_sql(sql).execute(&mut **tx).await?;
        sqlx::query("INSERT INTO schema_migrations (version) VALUES ($1)")
            .bind(version)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

mod migration_guards;

async fn validate_storage(tx: &mut Transaction<'_, Postgres>, supported: u32) -> Result<()> {
    let format: Option<String> =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_optional(&mut **tx)
            .await?;
    if format.as_deref() != Some(supported.to_string().as_str()) {
        return Err(StoreError::Corrupt(
            "state format metadata does not match applied migrations".into(),
        ));
    }
    migration_guards::validate(tx, supported).await?;
    if supported >= 36 {
        media36_storage_guard(tx, supported).await?;
    }
    if supported == 38 {
        result38::validate(tx).await?;
    }
    if supported >= 41 {
        settlement39::validate_compute_reuse(tx, supported).await?;
    } else if supported >= 40 {
        settlement39::validate_phase_absence(tx).await?;
    } else if supported >= 39 {
        settlement39::validate(tx).await?;
    }
    if supported >= 43 {
        never_granted40::validate_native_cancellation(tx, supported).await?;
        compute41::validate(tx, supported).await?;
        cancellation43::validate(tx, supported).await?;
    } else if supported >= 41 {
        never_granted40::validate_compute_reuse(tx).await?;
        compute41::validate(tx, supported).await?;
    } else if supported >= 40 {
        never_granted40::validate(tx).await?;
    }
    if supported >= 52 {
        replacement52::validate(tx).await?;
    }
    if supported >= 53 {
        retained_source53::validate(tx, supported).await?;
    }
    if supported >= 59 {
        auto56::validate(tx, supported).await?;
    }
    if supported >= 66 {
        stopped66::validate(tx, supported).await?;
    }
    Ok(())
}

#[derive(Clone)]
pub struct Store {
    pub(crate) scheduling_diagnostics: Option<crate::scheduling_diagnostics::Capture>,
    pub(crate) inventory_diagnostics: aq_swarm::inventory_diagnostics::Diagnostics,
    pub(crate) admission_wake_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub(crate) manual_runtime: aq_manual_sessions::Runtime,
    // Explicit constructor provenance, never inferred from missing SQL objects.
    #[cfg(feature = "test-support")]
    pub(crate) fixture_profile: Option<u32>,
    #[cfg(feature = "test-support")]
    pub(crate) pause_before_claim: Option<std::sync::Arc<crate::test_support::ClaimPause>>,
    pub(crate) pool: PgPool,
    control_pool: PgPool,
    /// Readiness only: never shared with request or background work.
    probe_pool: PgPool,
    pub(crate) offer_export_owners: std::sync::Arc<tokio::sync::Semaphore>,
    renewal_pool: PgPool,
    presence_pool: PgPool,
    pub(crate) report_pool: PgPool,
    pub(crate) notification_pool: PgPool,
    pub(crate) observation_pool: PgPool,
    observation_read_pool: PgPool,
    terminal_pool: PgPool,
    terminal_data_pool: PgPool,
    terminal_upload_pool: PgPool,
    pub(crate) admission: std::sync::Arc<crate::admission::Admission>,
    pub(crate) verified_profiled_facts:
        std::sync::Arc<std::sync::Mutex<crate::execution::authority::cache::VerifiedCache>>,
    #[cfg(feature = "recovery-test-support")]
    pub(crate) recovery_test: std::sync::Arc<crate::execution::testing::Controls>,
}

/// A small pool over `pool`'s server whose sessions set their statement and lock
/// timeouts; a named pool also ends transactions left idle for 2 s.
/// Waits of a timed pool, as PostgreSQL setting values.
struct Waits {
    acquire: Duration,
    statement: String,
    lock: String,
    idle: String,
}
impl Waits {
    fn of(acquire: Duration, statement: &str, lock: &str, idle: &str) -> Self {
        let (statement, lock, idle) = (statement.into(), lock.into(), idle.into());
        Self {
            acquire,
            statement,
            lock,
            idle,
        }
    }
}
fn timed(pool: &PgPool, max: u32, waits: Waits, name: Option<&'static str>) -> PgPool {
    let options = pool.connect_options().as_ref().clone();
    let options = name.map_or(options.clone(), |n| options.application_name(n));
    let Waits {
        acquire,
        statement,
        lock,
        idle,
    } = waits;
    PgPoolOptions::new()
        .max_connections(max)
        .acquire_timeout(acquire)
        .idle_timeout(aq_machine_control::connections::SECONDARY_IDLE)
        .after_connect(move |connection, _| {
            let (statement, lock, idle) = (statement.clone(), lock.clone(), idle.clone());
            Box::pin(async move {
                let sql = "SELECT set_config('statement_timeout',$1,false),set_config('lock_timeout',$2,false),set_config('idle_in_transaction_session_timeout',$3,false)";
                let set = sqlx::query(sql).bind(statement).bind(lock).bind(idle);
                set.execute(&mut *connection).await.map(|_| ())
            })
        })
        .connect_lazy_with(options)
}

impl Store {
    /// Terminal authentication and data use independent connections; never the
    /// execution renewal/cancellation pool. Held polls release SQL before wait.
    pub(crate) fn terminal_read_view(&self) -> Self {
        Self {
            pool: self.terminal_data_pool.clone(),
            ..self.clone()
        }
    }
    #[cfg(feature = "test-support")]
    pub fn terminal_control_pool_for_testing(&self) -> PgPool {
        self.terminal_pool.clone()
    }
    /// This store over `pool` (a test bounds the connections an owner may use).
    #[cfg(feature = "test-support")]
    pub fn with_pool_for_testing(mut self, pool: PgPool) -> Self {
        self.pool = pool;
        self
    }
    #[cfg(feature = "test-support")]
    pub fn terminal_data_pool_for_testing(&self) -> PgPool {
        self.terminal_data_pool.clone()
    }
    #[cfg(feature = "test-support")]
    pub fn terminal_upload_pool_for_testing(&self) -> PgPool {
        self.terminal_upload_pool.clone()
    }
    pub(crate) fn terminal_upload_view(&self) -> Self {
        Self {
            pool: self.terminal_upload_pool.clone(),
            ..self.clone()
        }
    }
    #[cfg(feature = "test-support")]
    pub fn admission_for_testing(&self) -> std::sync::Arc<crate::admission::Admission> {
        self.admission.clone()
    }
    pub(crate) fn terminal_view(&self) -> Self {
        Self {
            pool: self.terminal_pool.clone(),
            ..self.clone()
        }
    }

    pub(crate) fn observation_view(&self) -> Self {
        Self {
            pool: self.observation_pool.clone(),
            ..self.clone()
        }
    }
    pub(crate) fn report_view(&self) -> Self {
        Self {
            pool: self.report_pool.clone(),
            ..self.clone()
        }
    }
    #[cfg(feature = "test-support")]
    pub async fn hold_report_connections_for_testing(
        &self,
    ) -> Vec<sqlx::pool::PoolConnection<Postgres>> {
        let mut held = Vec::new();
        for _ in 0..self.report_pool.options().get_max_connections() {
            held.push(self.report_pool.acquire().await.unwrap());
        }
        held
    }
    pub(crate) fn observation_read_view(&self) -> Self {
        Self {
            pool: self.observation_read_pool.clone(),
            ..self.clone()
        }
    }
    /// A view over the same database with reserved control connections. Private
    /// route wiring selects this; credentials cannot choose their own class.
    pub(crate) fn notification_view(&self) -> Self {
        Self {
            pool: self.notification_pool.clone(),
            ..self.clone()
        }
    }

    /// Dedicated permit-maintenance connections; initial admission/bulk never use them.
    pub(crate) fn presence_view(&self) -> Self {
        Self {
            pool: self.presence_pool.clone(),
            ..self.clone()
        }
    }
    #[cfg(feature = "test-support")]
    pub fn presence_pool_for_testing(&self) -> PgPool {
        self.presence_pool.clone()
    }
    pub(crate) fn renewal_view(&self) -> Self {
        Self {
            pool: self.renewal_pool.clone(),
            ..self.clone()
        }
    }
    #[cfg(feature = "test-support")]
    pub fn renewal_pool_for_testing(&self) -> PgPool {
        self.renewal_pool.clone()
    }
    pub(crate) fn control_view(&self) -> Self {
        Self {
            pool: self.control_pool.clone(),
            ..self.clone()
        }
    }
    /// The readiness probe's own sessions. A saturated control or general
    /// pool is load, not an unavailable database, so `/readyz` must not wait
    /// behind it (task d71e4a92).
    pub(crate) fn probe_view(&self) -> Self {
        Self {
            pool: self.probe_pool.clone(),
            ..self.clone()
        }
    }
    #[cfg(feature = "test-support")]
    pub fn control_pool_for_testing(&self) -> PgPool {
        self.control_pool.clone()
    }

    #[cfg(feature = "test-support")]
    pub fn profiled_cache_stats(&self) -> Option<(usize, usize, u64, u64)> {
        self.verified_profiled_facts
            .lock()
            .ok()
            .map(|cache| cache.stats())
    }

    /// Empties the verified-facts cache, as a restart of the server does.
    #[cfg(feature = "test-support")]
    pub fn forget_verified_profiled_facts(&self) {
        *self.verified_profiled_facts.lock().unwrap() = Default::default();
    }

    /// `SELECT 1`: true when the database answers within `limit`.
    pub async fn ping(&self, limit: std::time::Duration) -> bool {
        matches!(
            tokio::time::timeout(limit, sqlx::query("SELECT 1").execute(&self.pool)).await,
            Ok(Ok(_))
        )
    }

    /// Closes the pool; later queries fail. Used by tests to simulate an outage.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn close(&self) {
        self.pool.close().await;
        self.control_pool.close().await;
        self.probe_pool.close().await;
        self.renewal_pool.close().await;
        self.presence_pool.close().await;
        self.report_pool.close().await;
        self.notification_pool.close().await;
        self.observation_pool.close().await;
        self.observation_read_pool.close().await;
        self.terminal_pool.close().await;
        self.terminal_data_pool.close().await;
        self.terminal_upload_pool.close().await;
    }

    pub async fn connect(database_url: &str) -> Result<Store> {
        Self::connect_with(database_url.parse::<PgConnectOptions>()?).await
    }

    pub async fn connect_with(options: PgConnectOptions) -> Result<Store> {
        let pool = PgPoolOptions::new()
            .max_connections(aq_machine_control::limits::current().connections as u32)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await?;
        Self::from_pool(pool).await
    }

    /// Open the installed schema for the host's pre-upgrade source backup.
    /// The candidate may run this before it is allowed to migrate the database.
    pub async fn connect_for_source_backup(options: PgConnectOptions) -> Result<Store> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await?;
        Self::initialize_pools(pool).await
    }

    /// A Store for read-only operator checks run before a release
    /// (`aq-server observation-preflight`): it never migrates, refuses a
    /// database newer than this build, and every session it opens defaults
    /// to read-only transactions, so the check cannot write a row.
    pub async fn connect_read_only(options: PgConnectOptions) -> Result<Store> {
        let options = options.options([("default_transaction_read_only", "on")]);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await?;
        let mut tx = pool.begin().await?;
        refuse_newer_state(&mut tx, STATE_FORMAT_VERSION).await?;
        tx.rollback().await?;
        Self::initialize_pools(pool).await
    }

    pub async fn from_pool(pool: PgPool) -> Result<Store> {
        migrate(&pool).await?;
        Self::initialize_pools(pool).await
    }

    /// Unit-test Store over a registered historical prefix, with normal guards
    /// and connection pools. Never upgrade it through the current Store startup.
    #[cfg(test)]
    pub(crate) async fn from_fixture_pool(pool: PgPool, supported: u32) -> Result<Store> {
        migrate_fixture_profile(&pool, supported).await?;
        Self::initialize_pools(pool).await
    }

    /// Test-only actual frozen migration prefix; never a production fallback.
    #[cfg(feature = "test-support")]
    pub(crate) async fn connect_profile_for_testing(
        options: PgConnectOptions,
        supported: u32,
    ) -> Result<Store> {
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await?;
        migrate_fixture_profile(&pool, supported).await?;
        let mut store = Self::initialize_pools(pool).await?;
        store.fixture_profile = Some(supported);
        Ok(store)
    }

    async fn initialize_pools(pool: PgPool) -> Result<Store> {
        let limits = aq_machine_control::limits::current();
        let control_pool = PgPoolOptions::new()
            .max_connections(limits.control_connections as u32)
            .acquire_timeout(Duration::from_secs(2))
            .idle_timeout(aq_machine_control::connections::SECONDARY_IDLE)
            .connect_lazy_with(pool.connect_options().as_ref().clone());
        let ms = Duration::from_millis;
        let (renewals, presences) = (limits.renewal_connections, limits.presence_connections);
        // The renewal and presence pools: `reserved_*` Settings.
        let pg = aq_machine_control::limits::pg_ms;
        let reserved = || Waits {
            acquire: ms(limits.reserved_acquire_timeout_ms),
            statement: pg(limits.reserved_statement_timeout_ms),
            lock: pg(limits.reserved_lock_timeout_ms),
            idle: pg(limits.reserved_idle_timeout_ms),
        };
        let name = Some("aq-native-renewal");
        let renewal_pool = timed(&pool, renewals as u32, reserved(), name);
        let name = Some("aq-material-presence");
        let presence_pool = timed(&pool, presences as u32, reserved(), name);
        let report_pool = timed(
            &pool,
            aq_machine_control::connections::REPORT_POOL,
            Waits::of(ms(1000), "2s", "250ms", "2s"),
            Some("aq-background-reports"),
        );
        let probe_pool = timed(
            &pool,
            aq_machine_control::connections::READINESS_POOL,
            Waits::of(ms(1000), "1s", "500ms", "1s"),
            Some("aq-readiness"),
        );
        let notification_pool = timed(&pool, 4, Waits::of(ms(2000), "3s", "2s", "0"), None);
        let observation = || Waits::of(ms(2000), "3s", "2s", "0");
        let observation_pool = timed(&pool, 4, observation(), Some("aq-observation"));
        let observation_read_pool = timed(&pool, 4, observation(), Some("aq-observation-read"));
        let terminal = || Waits::of(ms(1000), "750ms", "100ms", "2s");
        let terminal_pool = timed(&pool, 4, terminal(), Some("aq-terminal"));
        // Human tail/info/output reads use separate connections from upload ingress.
        let terminal_data_pool = timed(&pool, 4, terminal(), Some("aq-terminal-data"));
        // Upload transactions row-lock the attempt, which an observation batch of
        // the node also holds while it waits for `observation_nodes` (up to its 2 s
        // lock timeout). A 100 ms wait refused ordinary uploads with 503 at fleet
        // load (task e7a3c915), so uploads wait within their 3.75 s budget instead.
        let terminal_upload_pool = timed(
            &pool,
            crate::admission::TERMINAL_UPLOAD_LIMIT,
            Waits::of(ms(1000), "2500ms", "1500ms", "2s"),
            Some("aq-terminal-upload"),
        );
        Ok(Store {
            scheduling_diagnostics: None,
            inventory_diagnostics: Default::default(),
            admission_wake_ms: Default::default(),
            manual_runtime: Default::default(),
            #[cfg(feature = "test-support")]
            fixture_profile: None,
            #[cfg(feature = "test-support")]
            pause_before_claim: None,
            terminal_pool,
            terminal_data_pool,
            terminal_upload_pool,
            observation_pool,
            observation_read_pool,
            notification_pool,
            report_pool,
            pool,
            control_pool,
            probe_pool,
            // Each export owner holds one control connection while its assembler
            // uses other connections for reads and publication.
            offer_export_owners: tokio::sync::Semaphore::new(
                (limits.control_connections / 2).max(1),
            )
            .into(),
            renewal_pool,
            presence_pool,
            admission: crate::admission::Admission::new(&aq_machine_control::limits::current())
                .into(),
            verified_profiled_facts: Default::default(),
            #[cfg(feature = "recovery-test-support")]
            recovery_test: std::sync::Arc::new(crate::execution::testing::Controls::default()),
        })
    }

    pub async fn find_user(&self, id: Uuid) -> Result<Option<User>> {
        sqlx::query_as::<_, UserRow>(&format!("SELECT {USER_COLS} FROM users WHERE id = $1"))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .map(User::try_from)
            .transpose()
    }

    pub async fn find_user_by_binding(&self, issuer: &str, subject: &str) -> Result<Option<User>> {
        sqlx::query_as::<_, UserRow>(&format!(
            "SELECT {USER_COLS} FROM users WHERE issuer = $1 AND subject = $2"
        ))
        .bind(issuer)
        .bind(subject)
        .fetch_optional(&self.pool)
        .await?
        .map(User::try_from)
        .transpose()
    }

    /// Binds an invited (unbound) user, matched by email case-insensitively.
    pub async fn bind_invited_user(
        &self,
        email: &str,
        issuer: &str,
        subject: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<User>> {
        sqlx::query_as::<_, UserRow>(&format!(
            "UPDATE users SET issuer = $2, subject = $3, bound_at = $4 \
             WHERE lower(email) = lower($1) AND issuer IS NULL RETURNING {USER_COLS}"
        ))
        .bind(email)
        .bind(issuer)
        .bind(subject)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?
        .map(User::try_from)
        .transpose()
    }

    /// Creates the first owner exactly once; later calls return `None`.
    pub async fn bootstrap_owner(
        &self,
        email: &str,
        issuer: &str,
        subject: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<User>> {
        let mut tx = self.pool.begin().await?;
        let claimed = sqlx::query(
            "INSERT INTO meta (key, value) VALUES ('owner_bootstrap_completed_at', $1) \
             ON CONFLICT DO NOTHING",
        )
        .bind(now.to_rfc3339())
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() == 0 {
            return Ok(None);
        }
        let row = sqlx::query_as::<_, UserRow>(&format!(
            "INSERT INTO users (id, email, role, issuer, subject, created_at, bound_at) \
             VALUES ($1, $2, 'owner', $3, $4, $5, $5) RETURNING {USER_COLS}"
        ))
        .bind(Uuid::new_v4())
        .bind(email)
        .bind(issuer)
        .bind(subject)
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_user_insert_err)?;
        tx.commit().await?;
        Ok(Some(row.try_into()?))
    }

    pub async fn invite_user(&self, email: &str, role: Role, now: DateTime<Utc>) -> Result<User> {
        sqlx::query_as::<_, UserRow>(&format!(
            "INSERT INTO users (id, email, role, created_at) VALUES ($1, $2, $3, $4) \
             RETURNING {USER_COLS}"
        ))
        .bind(Uuid::new_v4())
        .bind(email)
        .bind(role.as_str())
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .map_err(map_user_insert_err)?
        .try_into()
    }

    pub async fn list_users(&self) -> Result<Vec<User>> {
        sqlx::query_as::<_, UserRow>(&format!(
            "SELECT {USER_COLS} FROM users ORDER BY created_at, email"
        ))
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(User::try_from)
        .collect()
    }

    pub async fn create_enrollment(
        &self,
        code_hash: &str,
        created_by: Uuid,
        now: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Result<Uuid> {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO enrollment_codes (id, code_hash, created_by, created_at, expires_at) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(id)
        .bind(code_hash)
        .bind(created_by)
        .bind(now)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    /// Atomically consumes a valid code and registers the node.
    pub async fn redeem_enrollment(
        &self,
        code_hash: &str,
        node: NewNode,
        now: DateTime<Utc>,
    ) -> Result<Option<Node>> {
        let node_id = Uuid::new_v4();
        let mut tx = self.pool.begin().await?;
        let claimed = sqlx::query(
            "UPDATE enrollment_codes SET used_at = $1, node_id = $2 \
             WHERE code_hash = $3 AND used_at IS NULL AND expires_at > $1",
        )
        .bind(now)
        .bind(node_id)
        .bind(code_hash)
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() != 1 {
            return Ok(None);
        }
        let row = sqlx::query_as::<_, NodeRow>(&format!(
            "INSERT INTO nodes (id, name, credential_hash, worker_version, protocol_version, \
             enrolled_at) VALUES ($1, $2, $3, $4, $5, $6) RETURNING {NODE_COLS}"
        ))
        .bind(node_id)
        .bind(&node.name)
        .bind(&node.credential_hash)
        .bind(&node.worker_version)
        .bind(node.protocol_version as i32)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(row.into()))
    }

    pub async fn find_node_by_id(&self, node_id: Uuid) -> Result<Option<Node>> {
        Ok(
            sqlx::query_as::<_, NodeRow>(&format!("SELECT {NODE_COLS} FROM nodes WHERE id=$1"))
                .bind(node_id)
                .fetch_optional(&self.pool)
                .await?
                .map(Node::from),
        )
    }

    /// Returns revoked nodes too so callers can tell revoked from unknown.
    pub async fn find_node_by_credential(&self, credential_hash: &str) -> Result<Option<Node>> {
        Ok(sqlx::query_as::<_, NodeRow>(&format!(
            "SELECT {NODE_COLS} FROM nodes WHERE credential_hash = $1"
        ))
        .bind(credential_hash)
        .fetch_optional(&self.pool)
        .await?
        .map(Node::from))
    }

    pub async fn record_heartbeat(
        &self,
        node_id: Uuid,
        worker_version: &str,
        protocol_version: u32,
        now: DateTime<Utc>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE nodes SET last_seen_at = $2, worker_version = $3, protocol_version = $4 \
             WHERE id = $1",
        )
        .bind(node_id)
        .bind(now)
        .bind(worker_version)
        .bind(protocol_version as i32)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Returns true if the node was newly revoked. The update does not wait
    /// for worker credential checks (FOR KEY SHARE); once it commits no new
    /// check passes, and it returns after the ones already passed have ended.
    pub async fn revoke_node(&self, node_id: Uuid, now: DateTime<Utc>) -> Result<bool> {
        let r =
            sqlx::query("UPDATE nodes SET revoked_at = $2 WHERE id = $1 AND revoked_at IS NULL")
                .bind(node_id)
                .bind(now)
                .execute(&self.pool)
                .await?;
        aq_machine_control::drain_revoked(&self.pool, &[node_id], now)
            .await
            .map_err(|e| match e {
                aq_machine_control::Error::Db(e) => StoreError::Database(e),
                e => StoreError::Corrupt(e.to_string()),
            })?;
        Ok(r.rows_affected() == 1)
    }

    pub async fn list_nodes(&self) -> Result<Vec<Node>> {
        Ok(sqlx::query_as::<_, NodeRow>(&format!(
            "SELECT {NODE_COLS} FROM nodes ORDER BY enrolled_at, name"
        ))
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(Node::from)
        .collect())
    }
}

#[path = "store/media36.rs"]
mod media36;
use media36::media36_storage_guard;

#[path = "store/result38.rs"]
mod result38;
#[cfg(test)]
#[path = "store/result38_tests.rs"]
mod result38_tests;

#[path = "store/settlement39.rs"]
mod settlement39;
#[cfg(test)]
#[path = "store/settlement39_tests.rs"]
mod settlement39_tests;

#[path = "store/auto56.rs"]
mod auto56;
#[path = "store/compute41.rs"]
mod compute41;
#[path = "store/never_granted40.rs"]
mod never_granted40;

#[path = "store/cancellation43.rs"]
mod cancellation43;
#[path = "store/replacement52.rs"]
mod replacement52;
#[path = "store/retained_source53.rs"]
mod retained_source53;
#[path = "store/stopped66.rs"]
mod stopped66;
