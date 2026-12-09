//! Fixed remote checks and pinned receiver updates, requested by the owner.
use super::*;
use axum::{
    Router,
    extract::{DefaultBodyLimit, Path, State},
    routing::{get, post},
};
use sqlx::Row;
pub mod held_slot;
mod receiver;
use receiver::Receiver;

const SANDBOX_STARTUP: &str = "sandbox_startup_v1";
const RECEIVER_UPDATE: &str = "receiver_update_v1";
const SERVICE_RESTART: &str = "service_restart_v1";

pub(super) fn human_routes() -> Router<Service> {
    Router::new()
        .route("/api/worker-diagnostics", get(list))
        .route("/api/worker-diagnostics/{node}", post(request))
        .layer(DefaultBodyLimit::max(4096))
}
pub(super) fn worker_routes() -> Router<Service> {
    Router::new()
        .route("/v1/worker/diagnostics", post(poll))
        .layer(DefaultBodyLimit::max(24576))
}
async fn list(State(s): State<Service>, headers: HeaderMap) -> Result<Json<Value>> {
    (s.owner)(headers).await?;
    let jobs:Vec<Value>=sqlx::query_scalar("SELECT DISTINCT ON (j.node_id) to_jsonb(j)-'actor_id' FROM worker_diagnostic_jobs j JOIN nodes n ON n.id=j.node_id WHERE n.revoked_at IS NULL ORDER BY j.node_id,j.created_at_ms DESC,j.id DESC").fetch_all(&s.pool).await?;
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
}
/// Orders the worker to free one slot it reports held: its receiver leaves the order in the
/// slot's state and the worker archives that state instead of holding or retrying it.
const SLOT_RELEASE: &str = "slot_release_v1";
/// What a receiver that names no features runs: the jobs that predate the feature list.
const LEGACY_KINDS: [&str; 2] = ["sandbox_startup_v1", "receiver_update_v1"];
fn default_kind() -> String {
    SANDBOX_STARTUP.into()
}
impl Request {
    fn valid(&self) -> bool {
<<<<<<< HEAD
        match (self.kind.as_str(), self.installer_sha256.as_deref()) {
            (SANDBOX_STARTUP | SERVICE_RESTART, None) => true,
            (RECEIVER_UPDATE, Some(hash)) => {
=======
        match (
            self.kind.as_str(),
            self.installer_sha256.as_deref(),
            self.slot,
        ) {
            ("sandbox_startup_v1", None, None) => true,
            (SLOT_RELEASE, None, Some(slot)) => (1..=1024).contains(&slot),
            ("receiver_update_v1", Some(hash), None) => {
>>>>>>> refs/remotes/central/main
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
    }
}
async fn request(
    State(s): State<Service>,
    headers: HeaderMap,
    Path(node): Path<Uuid>,
    Json(req): Json<Request>,
) -> Result<Json<Value>> {
    let actor = (s.owner)(headers).await?;
    valid_id(req.operation_id)?;
    if !req.valid() {
        return Err(bad(
<<<<<<< HEAD
            "Choose a supported worker check, pinned receiver update or service restart",
=======
            "Choose a supported worker check, a pinned receiver update or a slot to release",
>>>>>>> refs/remotes/central/main
        ));
    }
    let mut tx = s.pool.begin().await?;
    lock_operation(&mut tx, req.operation_id).await?;
    aq_machine_control::allocation::lock(&mut tx, node)
        .await
        .map_err(management::storage)?;
    super::logins::live(&mut tx, node).await?;
    if let Some(row) = sqlx::query(
        "SELECT actor_id,node_id,kind,installer_sha256,slot FROM worker_diagnostic_jobs WHERE id=$1",
    )
    .bind(req.operation_id)
    .fetch_optional(&mut *tx)
    .await?
    {
        if !req.matches(&row, actor, node) {
            return Err(conflict(
                "Operation was used for a different worker request",
            ));
        }
        return Ok(Json(json!({"operation_id":req.operation_id})));
    }
    let held_slot: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM held_slot_diagnostics WHERE operation_id=$1)",
    )
    .bind(req.operation_id)
    .fetch_one(&mut *tx)
    .await?;
    if held_slot {
        return Err(conflict(
            "Operation was used for a different worker request",
        ));
    }
    let active:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM worker_diagnostic_jobs WHERE node_id=$1 AND status IN ('queued','running'))").bind(node).fetch_one(&mut *tx).await?;
    if active {
        return Err(conflict("A worker check is already queued or running"));
    }
    if let Some(slot) = req.slot {
        // Only the worker's own report is consulted, never the server's attempt records:
        // the two disagreeing is when a slot stays held.
        use aq_machine_control::slot_availability::{SlotAvailabilityState, latest};
        let seen = latest(&mut tx, node, now() as u64)
            .await
            .map_err(management::storage)?;
        let held = seen.state == SlotAvailabilityState::Fresh
            && seen
                .report
                .is_some_and(|r| r.unavailable.iter().any(|s| s.slot == slot));
        if !held {
            return Err(conflict("The worker does not report this slot as held"));
        }
    }
    sqlx::query("INSERT INTO worker_diagnostic_jobs(id,node_id,actor_id,kind,installer_sha256,slot,status,created_at_ms,updated_at_ms) VALUES($1,$2,$3,$4,$5,$6,'queued',$7,$7)").bind(req.operation_id).bind(node).bind(actor).bind(req.kind).bind(req.installer_sha256).bind(req.slot.map(|s| s as i32)).bind(now()).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(json!({"operation_id":req.operation_id})))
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
<<<<<<< HEAD
    let receiver = Receiver::from_headers(&headers)?;
    let supports_hold = receiver.features.iter().any(|f| f == held_slot::KIND);
=======
    let supports_hold = headers
        .get("x-aq-receiver-version")
        .is_some_and(|v| v == "2")
        && headers
            .get("x-aq-receiver-features")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(',')
                    .any(|feature| feature.trim() == held_slot::KIND)
            });
    // A receiver that cannot run a job never acknowledges it, so it is handed only the kinds
    // it names. The list is also what the worker deployer reads to find an updatable machine.
    let features: Option<Vec<String>> = headers
        .get("x-aq-receiver-features")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').map(|f| f.trim().to_owned()).collect());
    // Receivers from before the list was complete name nothing, or only held-slot diagnosis,
    // and run the older jobs all the same.
    let mut kinds = features.unwrap_or_default();
    if kinds.iter().all(|k| k == "held_slot_diagnosis_v1") {
        kinds.extend(LEGACY_KINDS.map(String::from));
    }
>>>>>>> refs/remotes/central/main
    let hold_receipt = req
        .report
        .as_ref()
        .is_some_and(|r| r["phase"] == held_slot::PHASE);
    let mut tx = s.pool.begin().await?;
    if supports_hold || hold_receipt {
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
    let boot = if supports_hold {
        held_slot::identity(&mut tx, node).await?.1
    } else {
        None
    };
<<<<<<< HEAD
    receiver.record(&mut tx, node, boot).await?;
    // The receiver has one receipt cache. Keep its diagnosis ahead of later jobs.
    if supports_hold && let Some(job) = held_slot::dispatch(&mut tx, node, receiver.id).await? {
        tx.commit().await?;
        return Ok(Json(job));
    }
    let job: Option<Value> = sqlx::query_scalar(
        "UPDATE worker_diagnostic_jobs SET status='running', receiver_id=$2,
            updated_at_ms=CASE WHEN status='queued' THEN $4 ELSE updated_at_ms END
         WHERE node_id=$1 AND (status='queued' OR (status='running' AND receiver_id=$2))
            AND kind=ANY($3)
         RETURNING jsonb_build_object('operation_id',id,'kind',kind,'installer_sha256',installer_sha256)",
    )
    .bind(node)
    .bind(receiver.id)
    .bind(receiver.job_kinds())
    .bind(now())
    .fetch_optional(&mut *tx)
    .await?;
=======
    // shortcut: one row per node, so two receivers of one node (local and hosted) share it and
    // the row names what any of them advertised in the last five minutes; give each receiver
    // its own row when they must be told apart.
    sqlx::query("INSERT INTO worker_diagnostic_receivers AS r(node_id,seen_at_ms,version,held_slot_boot_id,features,features_at_ms) VALUES($1,$2,$3,$4,$5,$2) ON CONFLICT(node_id) DO UPDATE SET seen_at_ms=$2,version=$3,held_slot_boot_id=$4,\
        features=CASE WHEN r.features IS NULL OR r.features_at_ms<$2-300000 THEN $5 ELSE (SELECT jsonb_agg(DISTINCT e ORDER BY e) FROM jsonb_array_elements(r.features||$5) e) END,\
        features_at_ms=CASE WHEN r.features IS NULL OR r.features_at_ms<$2-300000 THEN $2 ELSE r.features_at_ms END")
        .bind(node).bind(now()).bind(if supports_hold { 2 } else { req.version }).bind(boot).bind(json!(kinds)).execute(&mut *tx).await?;
    // The receiver caches one receipt per node. Keep a dispatched diagnosis
    // ahead of subsequently queued owner jobs until it settles or expires.
    if supports_hold && let Some(job) = held_slot::dispatch(&mut tx, node).await? {
        tx.commit().await?;
        return Ok(Json(job));
    }
    let job:Option<Value>=sqlx::query_scalar("SELECT jsonb_build_object('operation_id',id,'kind',kind,'installer_sha256',installer_sha256,'slot',slot) FROM worker_diagnostic_jobs WHERE node_id=$1 AND status IN ('queued','running') AND kind=ANY($2) ORDER BY created_at_ms LIMIT 1 FOR UPDATE").bind(node).bind(&kinds).fetch_optional(&mut *tx).await?;
    if let Some(ref job) = job {
        let id: Uuid = serde_json::from_value(job["operation_id"].clone())
            .map_err(|_| bad("Invalid retained worker check"))?;
        sqlx::query("UPDATE worker_diagnostic_jobs SET status='running',updated_at_ms=$2 WHERE id=$1 AND status='queued'").bind(id).bind(now()).execute(&mut *tx).await?;
    }
>>>>>>> refs/remotes/central/main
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
