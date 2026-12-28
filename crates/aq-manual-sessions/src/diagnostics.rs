//! Fixed remote checks and pinned receiver updates, requested by the owner.
use super::*;
use axum::{
    Router,
    extract::{DefaultBodyLimit, Path, State},
    routing::{get, post},
};
use sqlx::Row;
pub mod checks;
pub mod held_slot;
mod receiver;
mod release;
use receiver::Receiver;

const SANDBOX_STARTUP: &str = "sandbox_startup_v1";
const RECEIVER_UPDATE: &str = "receiver_update_v1";
const SERVICE_RESTART: &str = "service_restart_v1";

pub(super) fn human_routes() -> Router<Service> {
    Router::new()
        .route("/api/worker-diagnostics", get(list))
        .route("/api/worker-diagnostics/{node}", post(request))
        .merge(checks::routes())
        .layer(DefaultBodyLimit::max(4096))
}
pub(super) fn worker_routes() -> Router<Service> {
    Router::new()
        .route("/v1/worker/diagnostics", post(poll))
        .layer(DefaultBodyLimit::max(24576))
}
async fn list(State(s): State<Service>, headers: HeaderMap) -> Result<Json<Value>> {
    (s.owner)(headers).await?;
    let jobs:Vec<Value>=sqlx::query_scalar("SELECT DISTINCT ON (j.node_id) to_jsonb(j)-'actor_id'-'slot_release_target' FROM worker_diagnostic_jobs j JOIN nodes n ON n.id=j.node_id WHERE n.revoked_at IS NULL ORDER BY j.node_id,j.created_at_ms DESC,j.id DESC").fetch_all(&s.pool).await?;
    let receivers:Vec<Value>=sqlx::query_scalar("SELECT to_jsonb(r) FROM worker_diagnostic_receivers r JOIN nodes n ON n.id=r.node_id WHERE n.revoked_at IS NULL").fetch_all(&s.pool).await?;
    Ok(Json(
        json!({"jobs":jobs,"receivers":receivers,"server_time_ms":now()}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    operation_id: Uuid,
    #[serde(default = "default_kind")]
    kind: String,
    installer_sha256: Option<String>,
    /// The held slot a `slot_release_v1` frees.
    slot: Option<u32>,
    archive_id: Option<Uuid>,
}
/// Orders the worker to free one slot it reports held: its receiver leaves the order in the
/// slot's state and the worker archives that state instead of holding or retrying it.
const SLOT_RELEASE: &str = "slot_release_v1";
const SLOT_RECOVER: &str = "slot_recover_archive_v1";
/// `worker.capabilities.refresh` for the node: its polling slots reprobe and report afresh.
const CAPABILITIES_REFRESH: &str = "capabilities_refresh_v1";
fn default_kind() -> String {
    SANDBOX_STARTUP.into()
}
impl Request {
    fn valid(&self) -> bool {
        match (
            self.kind.as_str(),
            self.installer_sha256.as_deref(),
            self.slot,
            self.archive_id,
        ) {
            (SANDBOX_STARTUP | SERVICE_RESTART, None, None, None) => true,
            (SLOT_RELEASE, None, Some(slot), None) => (1..=1024).contains(&slot),
            (SLOT_RECOVER, None, Some(slot), Some(archive)) => {
                (1..=1024).contains(&slot) && !archive.is_nil()
            }
            (RECEIVER_UPDATE, Some(hash), None, None) => {
                hash.len() == 64
                    && hash
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            }
            _ => false,
        }
    }
    fn matches(&self, row: &sqlx::postgres::PgRow, actor: Uuid, node: Uuid) -> bool {
        row.get::<Uuid, _>("actor_id") == actor
            && row.get::<Uuid, _>("node_id") == node
            && row.get::<String, _>("kind") == self.kind
            && row.get::<Option<String>, _>("installer_sha256") == self.installer_sha256
            && row.get::<Option<i32>, _>("slot") == self.slot.map(|s| s as i32)
            && row.get::<Option<Uuid>, _>("archive_id") == self.archive_id
    }
}
/// A worker job a sealed playbook orders (host catalog 2.15.0): a slot
/// release, which archives the slot's state, or a recovery from a
/// reconciliation archive. The same admission as the owner's request applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerJob {
    /// `slot_release_v1` for a slot the worker reports held.
    SlotRelease { slot: u32 },
    /// `slot_recover_archive_v1` of one archive on its original slot.
    SlotRecover { slot: u32, archive_id: Uuid },
}

/// Queues `job` on `node` for `actor` under `operation_id`, as the owner's
/// `POST /api/worker-diagnostics/{node}` does. A repeat with the same
/// operation answers the same job. The error is the owner route's.
pub async fn order_worker_job(
    pool: &sqlx::PgPool,
    actor: Uuid,
    node: Uuid,
    operation_id: Uuid,
    job: WorkerJob,
) -> Result<Uuid> {
    let (kind, slot, archive_id) = match job {
        WorkerJob::SlotRelease { slot } => (SLOT_RELEASE, slot, None),
        WorkerJob::SlotRecover { slot, archive_id } => (SLOT_RECOVER, slot, Some(archive_id)),
    };
    let req = Request {
        operation_id,
        kind: kind.into(),
        installer_sha256: None,
        slot: Some(slot),
        archive_id,
    };
    // A playbook runs as its namespace owner, so the job is the owner's.
    order(pool, actor, None, node, req).await?;
    Ok(operation_id)
}

async fn request(
    State(s): State<Service>,
    headers: HeaderMap,
    Path(node): Path<Uuid>,
    Json(req): Json<Request>,
) -> Result<Json<Value>> {
    let actor = (s.owner)(headers).await?;
    let supervisor = s.supervisor().map(|(id, _)| id);
    let operation_id = order(&s.pool, actor, supervisor, node, req).await?;
    Ok(Json(json!({"operation_id":operation_id})))
}

/// `supervisor` is the global supervisor acting for the owner, if one is.
async fn order(
    pool: &sqlx::PgPool,
    actor: Uuid,
    supervisor: Option<Uuid>,
    node: Uuid,
    req: Request,
) -> Result<Uuid> {
    valid_id(req.operation_id)?;
    if !req.valid() {
        return Err(bad(
            "Choose a supported worker check, pinned receiver update, service restart or slot release",
        ));
    }
    let mut tx = pool.begin().await?;
    lock_operation(&mut tx, req.operation_id).await?;
    aq_machine_control::allocation::lock(&mut tx, node)
        .await
        .map_err(management::storage)?;
    super::logins::live(&mut tx, node).await?;
    match prior(&mut tx, &req, actor, node).await? {
        Some(true) => return Ok(req.operation_id),
        Some(false) => {
            return Err(conflict(
                "Operation was used for a different worker request",
            ));
        }
        None => {}
    }
    // A check past its deadline or boot no longer blocks this one.
    checks::expire(&mut tx, Some(node), now()).await?;
    if active(&mut tx, node).await? {
        return Err(conflict("A worker check is already queued or running"));
    }
    let target = match (req.kind.as_str(), req.slot) {
        (SLOT_RELEASE, Some(slot)) => Some(release::target(&mut tx, node, slot).await?),
        _ => None,
    };
    let operation_id = req.operation_id;
    insert(&mut tx, req, actor, supervisor, node, target).await?;
    tx.commit().await?;
    Ok(operation_id)
}

/// Whether `worker.capabilities.refresh` queued its [`CAPABILITIES_REFRESH`] job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilitiesRefreshJob {
    /// Queued now, or by an earlier try of the same operation.
    Queued,
    /// No receiver of the node advertises `capabilities_refresh_v1`: nothing is sent to it.
    ReceiverUnsupported,
    /// The node runs another worker check; it runs one at a time.
    CheckActive,
    /// The node is not an enrolled worker.
    NodeNotEnrolled,
    /// Another worker request already uses this operation ID.
    OperationInUse,
    /// The job could not be stored.
    NotQueued,
}

impl CapabilitiesRefreshJob {
    /// Why the job was not queued, if it was not.
    pub fn reason_code(self) -> Option<&'static str> {
        match self {
            Self::Queued => None,
            Self::ReceiverUnsupported => Some("receiver_unsupported"),
            Self::CheckActive => Some("worker_check_active"),
            Self::NodeNotEnrolled => Some("node_not_enrolled"),
            Self::OperationInUse => Some("operation_in_use"),
            Self::NotQueued => Some("not_queued"),
        }
    }
}

/// `worker.capabilities.refresh` reached a live node: queue a [`CAPABILITIES_REFRESH`] job
/// (`{kind, operation_id}`, the refresh's operation ID) when one of the node's receivers
/// advertises that kind in `X-AQ-Receiver-Features`. The receiver leaves the order in each
/// polling slot, which reprobes its environment requirements and reports a fresh inventory
/// at once. A node without such a receiver gets nothing new; its worker reports on its own
/// schedule. Not queueing is an answer, not an error: the refresh goes on either way.
pub async fn order_capabilities_refresh(
    pool: &sqlx::PgPool,
    actor: Uuid,
    supervisor: Option<Uuid>,
    node: Uuid,
    operation_id: Uuid,
) -> Result<CapabilitiesRefreshJob> {
    use CapabilitiesRefreshJob as Job;
    valid_id(operation_id)?;
    let req = Request {
        operation_id,
        kind: CAPABILITIES_REFRESH.into(),
        installer_sha256: None,
        slot: None,
        archive_id: None,
    };
    let mut tx = pool.begin().await?;
    lock_operation(&mut tx, operation_id).await?;
    aq_machine_control::allocation::lock(&mut tx, node)
        .await
        .map_err(management::storage)?;
    if super::logins::live(&mut tx, node).await.is_err() {
        return Ok(Job::NodeNotEnrolled);
    }
    match prior(&mut tx, &req, actor, node).await? {
        Some(true) => return Ok(Job::Queued),
        Some(false) => return Ok(Job::OperationInUse),
        None => {}
    }
    let advertised: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM worker_diagnostic_receivers
         WHERE node_id=$1 AND features @> jsonb_build_array($2::text))",
    )
    .bind(node)
    .bind(CAPABILITIES_REFRESH)
    .fetch_one(&mut *tx)
    .await?;
    if !advertised {
        return Ok(Job::ReceiverUnsupported);
    }
    checks::expire(&mut tx, Some(node), now()).await?;
    if active(&mut tx, node).await? {
        tx.commit().await?;
        return Ok(Job::CheckActive);
    }
    insert(&mut tx, req, actor, supervisor, node, None).await?;
    tx.commit().await?;
    Ok(Job::Queued)
}

/// An earlier request under this operation ID: `Some(true)` when it is this one.
async fn prior(
    conn: &mut sqlx::PgConnection,
    req: &Request,
    actor: Uuid,
    node: Uuid,
) -> Result<Option<bool>> {
    if let Some(row) = sqlx::query(
        "SELECT actor_id,node_id,kind,installer_sha256,slot,archive_id FROM worker_diagnostic_jobs WHERE id=$1",
    )
    .bind(req.operation_id)
    .fetch_optional(&mut *conn)
    .await?
    {
        return Ok(Some(req.matches(&row, actor, node)));
    }
    let held_slot: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM held_slot_diagnostics WHERE operation_id=$1)",
    )
    .bind(req.operation_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(held_slot.then_some(false))
}

async fn active(conn: &mut sqlx::PgConnection, node: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM worker_diagnostic_jobs WHERE node_id=$1 AND status IN ('queued','running'))",
    )
    .bind(node)
    .fetch_one(conn)
    .await?)
}

async fn insert(
    conn: &mut sqlx::PgConnection,
    req: Request,
    actor: Uuid,
    supervisor: Option<Uuid>,
    node: Uuid,
    target: Option<Value>,
) -> Result<()> {
    let boot = held_slot::identity(&mut *conn, node).await?.1;
    sqlx::query(
        "INSERT INTO worker_diagnostic_jobs
        (id,node_id,actor_id,kind,installer_sha256,slot,status,created_at_ms,updated_at_ms,slot_release_target,
         archive_id,boot_id,caller_kind,supervisor_id)
        VALUES($1,$2,$3,$4,$5,$6,'queued',$7,$7,$8,$9,$10,$11,$12)",
    )
    .bind(req.operation_id)
    .bind(node)
    .bind(actor)
    .bind(req.kind)
    .bind(req.installer_sha256)
    .bind(req.slot.map(|s| s as i32))
    .bind(now())
    .bind(target)
    .bind(req.archive_id)
    .bind(boot)
    .bind(if supervisor.is_some() {
        "global_supervisor"
    } else {
        "owner"
    })
    .bind(supervisor)
    .execute(conn)
    .await?;
    Ok(())
}
async fn lock_operation(conn: &mut sqlx::PgConnection, id: Uuid) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("worker-diagnostics:{id}"))
        .execute(conn)
        .await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Poll {
    #[serde(default = "version")]
    version: i32,
    operation_id: Option<Uuid>,
    report: Option<Value>,
}
fn version() -> i32 {
    1
}
fn valid_report(report: &Value) -> bool {
    report.as_object().is_some_and(|v| {
        v.len() <= 4
            && v.keys()
                .all(|k| matches!(k.as_str(), "ok" | "phase" | "error" | "details"))
            && v.get("ok").is_some_and(Value::is_boolean)
            && v.get("phase")
                .is_none_or(|v| v.as_str().is_some_and(|s| s.len() <= 128))
            && v.get("error")
                .is_none_or(|v| v.as_str().is_some_and(|s| s.len() <= 4096))
            && v.get("details").is_none_or(Value::is_object)
    }) && serde_json::to_vec(report).is_ok_and(|v| v.len() <= 16384)
}

async fn poll(
    State(s): State<Service>,
    headers: HeaderMap,
    Json(req): Json<Poll>,
) -> Result<Json<Value>> {
    let node = (s.node)(headers.clone()).await?;
    if req.version != 1 || req.operation_id.is_some() != req.report.is_some() {
        return Err(bad("Invalid worker diagnostic receipt"));
    }
    let receiver = Receiver::from_headers(&headers)?;
    let supports_release = receiver.supports(SLOT_RELEASE);
    let supports_hold = receiver.supports(held_slot::KIND);
    let hold_receipt = req
        .report
        .as_ref()
        .is_some_and(|r| r["phase"] == held_slot::PHASE);
    let mut tx = s.pool.begin().await?;
    if supports_release || supports_hold || hold_receipt {
        aq_machine_control::allocation::lock(&mut tx, node)
            .await
            .map_err(management::storage)?;
    }
    super::logins::live(&mut tx, node).await?;
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR KEY SHARE")
        .bind(node)
        .fetch_optional(&mut *tx)
        .await?;
    if (s.node)(headers).await? != node {
        return Err(Error::enrolled_worker_required());
    }
    if let (Some(id), Some(report)) = (req.operation_id, req.report) {
        if hold_receipt {
            let report = serde_json::from_value(report)
                .map_err(|_| bad("Invalid held-slot diagnostic receipt"))?;
            held_slot::save(&mut tx, node, receiver.id, id, report).await?;
        } else {
            if !valid_report(&report) {
                return Err(bad("Invalid worker diagnostic receipt"));
            }
            save_receipt(&mut tx, node, receiver.id, id, report).await?;
        }
        tx.commit().await?;
        return Ok(Json(json!({"operation_id":null})));
    }
    checks::expire(&mut tx, Some(node), now()).await?;
    let boot = if supports_hold {
        held_slot::identity(&mut tx, node).await?.1
    } else {
        None
    };
    receiver.record(&mut tx, node, boot).await?;
    // The receiver has one receipt cache. Keep its diagnosis ahead of later jobs.
    if supports_hold && let Some(job) = held_slot::dispatch(&mut tx, node, receiver.id).await? {
        tx.commit().await?;
        return Ok(Json(job));
    }
    let release_id = if supports_release {
        release::dispatchable(&mut tx, node, receiver.id).await?
    } else {
        None
    };
    let job: Option<Value> = sqlx::query_scalar(
        "UPDATE worker_diagnostic_jobs SET status='running', receiver_id=$2,
            updated_at_ms=CASE WHEN status='queued' THEN $4 ELSE updated_at_ms END
         WHERE node_id=$1 AND (status='queued' OR (status='running' AND receiver_id=$2))
            AND kind=ANY($3) AND (kind<>$5 OR id=$6)
         RETURNING jsonb_build_object(
            'operation_id',id,'kind',kind,'installer_sha256',installer_sha256,'slot',slot
         ) || CASE WHEN archive_id IS NULL THEN '{}'::jsonb ELSE jsonb_build_object('archive_id',archive_id) END",
    )
    .bind(node)
    .bind(receiver.id)
    .bind(receiver.job_kinds())
    .bind(now())
    .bind(SLOT_RELEASE)
    .bind(release_id)
    .fetch_optional(&mut *tx)
    .await?;
    let job = if supports_hold
        && job.is_none()
        && let Some(boot) = boot
    {
        held_slot::restart::inspect(&mut tx, node, boot, receiver.id).await?
    } else {
        job
    };
    tx.commit().await?;
    Ok(Json(job.unwrap_or_else(|| json!({"operation_id":null}))))
}

async fn save_receipt(
    conn: &mut sqlx::PgConnection,
    node: Uuid,
    receiver_id: &str,
    id: Uuid,
    report: Value,
) -> Result<()> {
    let existing: Option<Value> = sqlx::query_scalar(
        "SELECT result FROM worker_diagnostic_jobs
         WHERE id=$1 AND node_id=$2 AND receiver_id=$3 AND status IN ('running','completed')
         FOR UPDATE",
    )
    .bind(id)
    .bind(node)
    .bind(receiver_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(missing)?;
    if let Some(existing) = existing {
        return if existing == report {
            Ok(())
        } else {
            Err(conflict("Diagnostic receipt changed"))
        };
    }
    sqlx::query("UPDATE worker_diagnostic_jobs SET status='completed',result=$2,updated_at_ms=$3 WHERE id=$1")
        .bind(id).bind(report).bind(now()).execute(conn).await?;
    Ok(())
}
