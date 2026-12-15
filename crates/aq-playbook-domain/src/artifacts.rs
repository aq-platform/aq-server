//! D9 owner artifact API: install verified immutable bytes, validate (structure
//! + exact pinned-catalog compatibility), activate and roll back a binding.
//!
//! Every mutation carries a caller operation id. The ledger records each
//! operation once; a replay with the same id and the same request returns the
//! recorded result, a replay with a different request is a conflict. The
//! engine pins each run's artifact at admission, so activation and rollback
//! change only which artifact new runs admit.
//!
//! The engine disposes of artifacts older than its per-source rollback
//! window, so the ledger also keeps the verified bytes of every artifact a
//! recorded activation stack can roll back to ([`retained`]); rollback
//! installs a disposed target again from them.
use crate::{Error, Result};
use aq_playbook_host::model::{Artifact, Registry, canonical_bytes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, future::Future, sync::Mutex};
use uuid::Uuid;

mod retained;
pub use retained::keep_recorded;

const MAX_ID: usize = 128;
pub const MAX_ARTIFACT_BYTES: usize = 1_048_576;

/// The engine side of the API.
pub trait Catalog: Send + Sync {
    fn registry(&self) -> Registry;
    fn install(&self, artifact: Artifact) -> impl Future<Output = Result<()>> + Send;
    fn activate(&self, binding: &str, digest: &str) -> impl Future<Output = Result<()>> + Send;
    /// The binding's active artifact, `None` if the binding was never activated.
    fn current(&self, binding: &str) -> impl Future<Output = Result<Option<String>>> + Send;
    /// The installed artifact with this digest; `None` when the engine does
    /// not have it (never installed, or disposed of).
    fn artifact(&self, digest: &str) -> impl Future<Output = Result<Option<Artifact>>> + Send;
    /// Whether the engine has the artifact with this digest installed.
    fn installed(&self, digest: &str) -> impl Future<Output = Result<bool>> + Send;
    /// Install `artifacts` (verified, dependencies first) and activate
    /// `digest` for `binding` as one engine step, so the engine's cleanup
    /// cannot dispose of them between the install and the activation.
    fn restore(
        &self,
        binding: &str,
        digest: &str,
        artifacts: Vec<Artifact>,
    ) -> impl Future<Output = Result<()>> + Send;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Install,
    Activate,
    Rollback,
}
impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Install => "install",
            Kind::Activate => "activate",
            Kind::Rollback => "rollback",
        }
    }
    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "install" => Kind::Install,
            "activate" => Kind::Activate,
            "rollback" => Kind::Rollback,
            _ => return Err(Error::Unknown),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub op_id: String,
    pub kind: Kind,
    pub binding: String,
    pub artifact: String,
    /// Activate/rollback: the artifact that was active before this operation.
    pub previous: Option<String>,
}
impl Record {
    fn same_request(&self, other: &Record) -> bool {
        self.kind == other.kind
            && self.binding == other.binding
            && (self.kind == Kind::Rollback || self.artifact == other.artifact)
    }
    fn view(&self, duplicate: bool) -> Value {
        json!({"op_id": self.op_id, "kind": self.kind, "binding": self.binding,
               "artifact": self.artifact, "previous": self.previous,
               "duplicate": duplicate})
    }
}

/// Operation ledger. `insert` is first-writer-wins per op id and returns the
/// stored record; `history` is one binding's activate/rollback records in
/// commit order, `histories` every binding's.
///
/// The ledger also keeps rollback artifacts: verified canonical bytes by
/// digest, with the exact dependency digests each requires. `retained` lists
/// them; on a held binding it first takes the namespace's retention lock, so
/// keeping and forgetting serialize across the bindings of a namespace.
pub trait Ledger: Send + Sync {
    fn get(&self, op_id: &str) -> impl Future<Output = Result<Option<Record>>> + Send;
    fn insert(&self, record: Record) -> impl Future<Output = Result<Record>> + Send;
    fn history(&self, binding: &str) -> impl Future<Output = Result<Vec<Record>>> + Send;
    fn histories(&self) -> impl Future<Output = Result<Vec<Record>>> + Send;
    /// Kept rollback artifacts: digest to the digests it requires.
    fn retained(&self) -> impl Future<Output = Result<BTreeMap<String, Vec<String>>>> + Send;
    fn retained_bytes(
        &self,
        artifact: &str,
    ) -> impl Future<Output = Result<Option<Vec<u8>>>> + Send;
    /// Keep `bytes` for `artifact` (first writer wins).
    fn retain(
        &self,
        artifact: &str,
        bytes: &[u8],
        requires: &[String],
    ) -> impl Future<Output = Result<()>> + Send;
    fn forget(&self, artifacts: &[String]) -> impl Future<Output = Result<()>> + Send;
}

/// A ledger whose bindings can be locked. Activate and rollback run their
/// replay check, stack read, engine switch and ledger write through the held
/// lock, so concurrent operations on one binding each see the stack the
/// previous one committed.
pub trait LockingLedger: Ledger {
    type Held<'a>: Held
    where
        Self: 'a;
    fn lock(&self, binding: &str) -> impl Future<Output = Result<Self::Held<'_>>> + Send;
}
/// The ledger seen while holding one binding's lock.
pub trait Held: Ledger {
    /// Make this hold's writes durable and release the lock. Dropping the
    /// hold instead (cancellation, error) discards its writes and releases.
    fn release(self) -> impl Future<Output = Result<()>> + Send;
}

type Kept = BTreeMap<String, (Vec<u8>, Vec<String>)>;
#[derive(Default)]
pub struct MemoryLedger(Mutex<Vec<Record>>, tokio::sync::Mutex<()>, Mutex<Kept>);
impl MemoryLedger {
    fn kept(&self) -> Result<std::sync::MutexGuard<'_, Kept>> {
        self.2.lock().map_err(|_| Error::Unknown)
    }
}
impl Ledger for MemoryLedger {
    async fn get(&self, op_id: &str) -> Result<Option<Record>> {
        Ok(self
            .0
            .lock()
            .map_err(|_| Error::Unknown)?
            .iter()
            .find(|r| r.op_id == op_id)
            .cloned())
    }
    async fn insert(&self, record: Record) -> Result<Record> {
        let mut records = self.0.lock().map_err(|_| Error::Unknown)?;
        if let Some(old) = records.iter().find(|r| r.op_id == record.op_id) {
            return Ok(old.clone());
        }
        records.push(record.clone());
        Ok(record)
    }
    async fn history(&self, binding: &str) -> Result<Vec<Record>> {
        Ok(self
            .0
            .lock()
            .map_err(|_| Error::Unknown)?
            .iter()
            .filter(|r| r.binding == binding && r.kind != Kind::Install)
            .cloned()
            .collect())
    }
    async fn histories(&self) -> Result<Vec<Record>> {
        Ok(self
            .0
            .lock()
            .map_err(|_| Error::Unknown)?
            .iter()
            .filter(|r| r.kind != Kind::Install)
            .cloned()
            .collect())
    }
    async fn retained(&self) -> Result<BTreeMap<String, Vec<String>>> {
        Ok(self
            .kept()?
            .iter()
            .map(|(a, (_, requires))| (a.clone(), requires.clone()))
            .collect())
    }
    async fn retained_bytes(&self, artifact: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.kept()?.get(artifact).map(|(bytes, _)| bytes.clone()))
    }
    async fn retain(&self, artifact: &str, bytes: &[u8], requires: &[String]) -> Result<()> {
        self.kept()?
            .entry(artifact.into())
            .or_insert_with(|| (bytes.to_vec(), requires.to_vec()));
        Ok(())
    }
    async fn forget(&self, artifacts: &[String]) -> Result<()> {
        let mut kept = self.kept()?;
        for artifact in artifacts {
            kept.remove(artifact);
        }
        Ok(())
    }
}
/// One lock for every binding: coarser than needed, still correct. Writes
/// through the hold are immediate.
pub struct MemoryHeld<'a> {
    ledger: &'a MemoryLedger,
    _guard: tokio::sync::MutexGuard<'a, ()>,
}
impl LockingLedger for MemoryLedger {
    type Held<'a> = MemoryHeld<'a>;
    async fn lock(&self, _binding: &str) -> Result<MemoryHeld<'_>> {
        Ok(MemoryHeld {
            ledger: self,
            _guard: self.1.lock().await,
        })
    }
}
impl Ledger for MemoryHeld<'_> {
    async fn get(&self, op_id: &str) -> Result<Option<Record>> {
        self.ledger.get(op_id).await
    }
    async fn insert(&self, record: Record) -> Result<Record> {
        self.ledger.insert(record).await
    }
    async fn history(&self, binding: &str) -> Result<Vec<Record>> {
        self.ledger.history(binding).await
    }
    async fn histories(&self) -> Result<Vec<Record>> {
        self.ledger.histories().await
    }
    async fn retained(&self) -> Result<BTreeMap<String, Vec<String>>> {
        self.ledger.retained().await
    }
    async fn retained_bytes(&self, artifact: &str) -> Result<Option<Vec<u8>>> {
        self.ledger.retained_bytes(artifact).await
    }
    async fn retain(&self, artifact: &str, bytes: &[u8], requires: &[String]) -> Result<()> {
        self.ledger.retain(artifact, bytes, requires).await
    }
    async fn forget(&self, artifacts: &[String]) -> Result<()> {
        self.ledger.forget(artifacts).await
    }
}
impl Held for MemoryHeld<'_> {
    async fn release(self) -> Result<()> {
        Ok(())
    }
}

/// Durable ledger, one per playbook owner namespace.
pub struct PgLedger {
    pub pool: sqlx::PgPool,
    pub namespace_id: Uuid,
}
fn row(r: sqlx::postgres::PgRow) -> Result<Record> {
    use sqlx::Row;
    Ok(Record {
        op_id: r.try_get("op_id")?,
        kind: Kind::parse(r.try_get::<&str, _>("kind")?)?,
        binding: r.try_get("binding")?,
        artifact: r.try_get("artifact")?,
        previous: r.try_get("previous")?,
    })
}
const COLUMNS: &str = "op_id,kind,binding,artifact,previous";
async fn pg_get(c: &mut sqlx::PgConnection, ns: Uuid, op_id: &str) -> Result<Option<Record>> {
    sqlx::query(&format!(
        "SELECT {COLUMNS} FROM playbook_activations WHERE namespace_id=$1 AND op_id=$2"
    ))
    .bind(ns)
    .bind(op_id)
    .fetch_optional(&mut *c)
    .await?
    .map(row)
    .transpose()
}
async fn pg_insert(c: &mut sqlx::PgConnection, ns: Uuid, r: Record) -> Result<Record> {
    sqlx::query(
        "INSERT INTO playbook_activations(namespace_id,op_id,kind,binding,artifact,previous,created_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,(extract(epoch from clock_timestamp())*1000)::BIGINT)
         ON CONFLICT(namespace_id,op_id) DO NOTHING",
    )
    .bind(ns)
    .bind(&r.op_id)
    .bind(r.kind.as_str())
    .bind(&r.binding)
    .bind(&r.artifact)
    .bind(&r.previous)
    .execute(&mut *c)
    .await?;
    pg_get(c, ns, &r.op_id).await?.ok_or(Error::Unknown)
}
/// One binding's activate/rollback rows, or every binding's (`None`).
async fn pg_history(
    c: &mut sqlx::PgConnection,
    ns: Uuid,
    binding: Option<&str>,
) -> Result<Vec<Record>> {
    sqlx::query(&format!(
        "SELECT {COLUMNS} FROM playbook_activations
         WHERE namespace_id=$1 AND ($2::TEXT IS NULL OR binding=$2) AND kind<>'install'
         ORDER BY seq"
    ))
    .bind(ns)
    .bind(binding)
    .fetch_all(&mut *c)
    .await?
    .into_iter()
    .map(row)
    .collect()
}
impl Ledger for PgLedger {
    async fn get(&self, op_id: &str) -> Result<Option<Record>> {
        pg_get(&mut *self.pool.acquire().await?, self.namespace_id, op_id).await
    }
    async fn insert(&self, r: Record) -> Result<Record> {
        pg_insert(&mut *self.pool.acquire().await?, self.namespace_id, r).await
    }
    async fn history(&self, binding: &str) -> Result<Vec<Record>> {
        pg_history(
            &mut *self.pool.acquire().await?,
            self.namespace_id,
            Some(binding),
        )
        .await
    }
    async fn histories(&self) -> Result<Vec<Record>> {
        pg_history(&mut *self.pool.acquire().await?, self.namespace_id, None).await
    }
    async fn retained(&self) -> Result<BTreeMap<String, Vec<String>>> {
        retained::pg_retained(&mut *self.pool.acquire().await?, self.namespace_id).await
    }
    async fn retained_bytes(&self, artifact: &str) -> Result<Option<Vec<u8>>> {
        retained::pg_bytes(
            &mut *self.pool.acquire().await?,
            self.namespace_id,
            artifact,
        )
        .await
    }
    async fn retain(&self, artifact: &str, bytes: &[u8], requires: &[String]) -> Result<()> {
        let mut c = self.pool.acquire().await?;
        retained::pg_retain(&mut c, self.namespace_id, (artifact, bytes, requires)).await
    }
    async fn forget(&self, artifacts: &[String]) -> Result<()> {
        retained::pg_forget(
            &mut *self.pool.acquire().await?,
            self.namespace_id,
            artifacts,
        )
        .await
    }
}
/// One transaction holding a transaction-scoped advisory lock per
/// (namespace, binding). Every ledger read and write of the hold runs on that
/// transaction. Dropping the hold rolls back (the pool flushes it on
/// release), which also releases the lock.
///
/// Within this process a hold first takes its namespace's gate, without a
/// connection: activate and rollback use the server's pool for the engine
/// switch while they hold, and a local waiter blocked in PostgreSQL would
/// hold a pool connection the holder may need. The namespace's operations
/// already serialize on its retention lock, so the gate costs no
/// parallelism; the advisory locks still serialize other processes.
pub struct PgHeld {
    tx: tokio::sync::Mutex<sqlx::Transaction<'static, sqlx::Postgres>>,
    namespace_id: Uuid,
    _gate: tokio::sync::OwnedMutexGuard<()>,
}
fn namespace_gate(namespace: Uuid) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    static GATES: Mutex<BTreeMap<Uuid, std::sync::Arc<tokio::sync::Mutex<()>>>> =
        Mutex::new(BTreeMap::new());
    let mut gates = GATES.lock().unwrap_or_else(|e| e.into_inner());
    gates.entry(namespace).or_default().clone()
}
impl LockingLedger for PgLedger {
    type Held<'a> = PgHeld;
    async fn lock(&self, binding: &str) -> Result<PgHeld> {
        let gate = namespace_gate(self.namespace_id).lock_owned().await;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
            .bind(format!(
                "aq.playbook.activation/{}/{binding}",
                self.namespace_id
            ))
            .execute(&mut *tx)
            .await?;
        Ok(PgHeld {
            tx: tokio::sync::Mutex::new(tx),
            namespace_id: self.namespace_id,
            _gate: gate,
        })
    }
}
impl Ledger for PgHeld {
    async fn get(&self, op_id: &str) -> Result<Option<Record>> {
        pg_get(&mut **self.tx.lock().await, self.namespace_id, op_id).await
    }
    async fn insert(&self, r: Record) -> Result<Record> {
        pg_insert(&mut **self.tx.lock().await, self.namespace_id, r).await
    }
    async fn history(&self, binding: &str) -> Result<Vec<Record>> {
        pg_history(
            &mut **self.tx.lock().await,
            self.namespace_id,
            Some(binding),
        )
        .await
    }
    async fn histories(&self) -> Result<Vec<Record>> {
        pg_history(&mut **self.tx.lock().await, self.namespace_id, None).await
    }
    async fn retained(&self) -> Result<BTreeMap<String, Vec<String>>> {
        let mut tx = self.tx.lock().await;
        retained::pg_lock(&mut tx, self.namespace_id).await?;
        retained::pg_retained(&mut tx, self.namespace_id).await
    }
    async fn retained_bytes(&self, artifact: &str) -> Result<Option<Vec<u8>>> {
        retained::pg_bytes(&mut **self.tx.lock().await, self.namespace_id, artifact).await
    }
    async fn retain(&self, artifact: &str, bytes: &[u8], requires: &[String]) -> Result<()> {
        let mut tx = self.tx.lock().await;
        retained::pg_retain(&mut tx, self.namespace_id, (artifact, bytes, requires)).await
    }
    async fn forget(&self, artifacts: &[String]) -> Result<()> {
        retained::pg_forget(&mut **self.tx.lock().await, self.namespace_id, artifacts).await
    }
}
impl Held for PgHeld {
    async fn release(self) -> Result<()> {
        let PgHeld { tx, _gate, .. } = self;
        // Commit before the gate opens for the next local hold.
        Ok(tx.into_inner().commit().await?)
    }
}

fn valid_id(s: &str) -> Result<()> {
    if s.is_empty() || s.len() > MAX_ID || s.chars().any(char::is_control) {
        return Err(Error::Invalid);
    }
    Ok(())
}

/// Decode verified immutable bytes and check every contract is exactly the
/// owner's pinned catalog contract or the one additional Host10 route pin.
pub fn validate(registry: &Registry, bytes: &[u8]) -> Result<Artifact> {
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(Error::Invalid);
    }
    let artifact = Artifact::from_canonical_bytes(bytes).map_err(|_| Error::Invalid)?;
    let r = &artifact.content.registry;
    let commands = r.commands.iter().all(|(n, c)| {
        registry.commands.get(n) == Some(c)
            || (n == "work.route" && aq_playbook_host::qualified_route::accepts(registry, c))
    });
    let events = r
        .events
        .iter()
        .all(|(n, e)| registry.events.get(n) == Some(e));
    if !commands || !events {
        return Err(Error::Invalid);
    }
    valid_id(&artifact.content.playbook.id)?;
    Ok(artifact)
}
/// Canonical bytes of an artifact given as JSON (the HTTP body form).
pub fn bytes_of(artifact: &Value) -> Result<Vec<u8>> {
    canonical_bytes(artifact).map_err(|_| Error::Invalid)
}
pub fn summary(artifact: &Artifact) -> Value {
    let r = &artifact.content.registry;
    json!({"digest": artifact.digest, "binding": artifact.content.playbook.id,
           "commands": r.commands.keys().collect::<Vec<_>>(),
           "events": r.events.keys().collect::<Vec<_>>(),
           "dependencies": artifact.content.dependencies.keys().collect::<Vec<_>>()})
}

async fn replay<L: Ledger>(ledger: &L, wanted: &Record) -> Result<Option<Value>> {
    match ledger.get(&wanted.op_id).await? {
        Some(old) if old.same_request(wanted) => Ok(Some(old.view(true))),
        Some(_) => Err(Error::Conflict),
        None => Ok(None),
    }
}
async fn commit<L: Ledger>(ledger: &L, record: Record) -> Result<Value> {
    let stored = ledger.insert(record.clone()).await?;
    if !stored.same_request(&record) {
        return Err(Error::Conflict);
    }
    Ok(stored.view(stored != record))
}

pub async fn install<C: Catalog, L: Ledger>(
    catalog: &C,
    ledger: &L,
    op_id: &str,
    bytes: &[u8],
) -> Result<Value> {
    valid_id(op_id)?;
    let artifact = validate(&catalog.registry(), bytes)?;
    let record = Record {
        op_id: op_id.into(),
        kind: Kind::Install,
        binding: artifact.content.playbook.id.clone(),
        artifact: artifact.digest.clone(),
        previous: None,
    };
    if let Some(v) = replay(ledger, &record).await? {
        return Ok(v);
    }
    retained::keep_installed(ledger, &artifact, bytes).await?;
    // Content-addressed: re-installing identical bytes is a no-op.
    catalog.install(artifact).await?;
    commit(ledger, record).await
}

/// Activation stack from the ledger: activate pushes, rollback pops. The
/// bottom is the artifact active before the first ledgered activation.
fn stack(history: &[Record]) -> Vec<String> {
    let mut s: Vec<String> = history
        .first()
        .and_then(|r| r.previous.clone())
        .into_iter()
        .collect();
    for r in history {
        match r.kind {
            Kind::Activate => s.push(r.artifact.clone()),
            Kind::Rollback => {
                s.pop();
            }
            Kind::Install => {}
        }
    }
    s
}

pub async fn activate<C: Catalog, L: LockingLedger>(
    catalog: &C,
    ledger: &L,
    op_id: &str,
    binding: &str,
    digest: &str,
) -> Result<Value> {
    valid_id(op_id)?;
    valid_id(binding)?;
    let wanted = Record {
        op_id: op_id.into(),
        kind: Kind::Activate,
        binding: binding.into(),
        artifact: digest.into(),
        previous: None,
    };
    // Replay, stack read, engine switch and ledger write run under the
    // binding's lock, so a concurrent activate/rollback (or a concurrent
    // retry of this op id) cannot read a stale stack.
    let held = ledger.lock(binding).await?;
    if let Some(v) = replay(&held, &wanted).await? {
        held.release().await?;
        return Ok(v);
    }
    // Previous comes from the ledger first: a crash after the engine commit
    // and before the ledger write replays to the same recorded previous.
    let mut s = stack(&held.history(binding).await?);
    let previous = match s.last() {
        Some(top) => Some(top.clone()),
        None => catalog.current(binding).await?,
    };
    // Keep every rollback target, the new one included, before the switch
    // can move an older one out of the engine's rollback window.
    s.extend(previous.iter().cloned());
    s.push(digest.into());
    retained::keep(catalog, &held, s).await?;
    catalog.activate(binding, digest).await?;
    let out = commit(&held, Record { previous, ..wanted }).await?;
    held.release().await?;
    Ok(out)
}

pub async fn rollback<C: Catalog, L: LockingLedger>(
    catalog: &C,
    ledger: &L,
    op_id: &str,
    binding: &str,
) -> Result<Value> {
    valid_id(op_id)?;
    valid_id(binding)?;
    let wanted = Record {
        op_id: op_id.into(),
        kind: Kind::Rollback,
        binding: binding.into(),
        artifact: String::new(),
        previous: None,
    };
    // Under the binding's lock: two concurrent rollbacks pop two entries,
    // and a concurrent retry of this op id replays instead of popping again.
    let held = ledger.lock(binding).await?;
    if let Some(v) = replay(&held, &wanted).await? {
        held.release().await?;
        return Ok(v);
    }
    let s = stack(&held.history(binding).await?);
    let [.., target, current] = s.as_slice() else {
        // Nothing recorded to roll back to: refuse explicitly.
        return Err(Error::Conflict);
    };
    let (target, current) = (target.clone(), current.clone());
    retained::keep(catalog, &held, s).await?;
    // A target the engine disposed of is installed again from its kept,
    // re-verified bytes, with its activation. If that is impossible,
    // dropping the hold discards this operation: the binding and its stack
    // stay as they were.
    let missing = retained::missing(catalog, &held, &target).await?;
    if missing.is_empty() {
        catalog.activate(binding, &target).await?;
    } else {
        catalog.restore(binding, &target, missing).await?;
    }
    let record = Record {
        artifact: target,
        previous: Some(current),
        ..wanted
    };
    let out = commit(&held, record).await?;
    retained::prune(&held).await?;
    held.release().await?;
    Ok(out)
}

/// Make the D9 coding policy the binding default: install its four artifacts
/// and activate `aq.coding`, each under a derived operation id.
pub async fn install_coding_default<C: Catalog, L: LockingLedger>(
    catalog: &C,
    ledger: &L,
    op_id: &str,
    policy: &super::coding::CodingPolicy,
) -> Result<Value> {
    if op_id.len() > MAX_ID - 16 {
        return Err(Error::Invalid);
    }
    let artifacts = policy.build().map_err(|_| Error::Invalid)?;
    for (i, a) in artifacts.install_order().into_iter().enumerate() {
        let bytes = canonical_bytes(a).map_err(|_| Error::Invalid)?;
        install(catalog, ledger, &format!("{op_id}/install/{i}"), &bytes).await?;
    }
    let digest = &artifacts.root.digest;
    let activation = activate(
        catalog,
        ledger,
        &format!("{op_id}/activate"),
        super::coding::ROOT,
        digest,
    )
    .await?;
    Ok(json!({"binding": super::coding::ROOT, "artifact": digest,
              "activation": activation, "input_keys": policy.max_repairs + 1}))
}
