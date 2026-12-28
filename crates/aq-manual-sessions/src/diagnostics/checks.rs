//! Bounds on owner worker checks (`worker_diagnostic_jobs`).
//!
//! A node runs one owner check at a time: while a check is `queued` or
//! `running`, every new check for that node, a slot release included, is
//! refused with "A worker check is already queued or running". A check leaves
//! that state when its receiver sends a receipt, or when a release-capable
//! poll closes an unclaimed slot release whose hold is gone. Nothing else used
//! to close one, so a check no receiver would ever take or answer blocked the
//! node forever. That happened with a kind no receiver on the node
//! advertises, a release whose hold changed after it was claimed (the claimant
//! is never handed it again), an order without a target from before
//! migration 0297, and a receiver that restarted and lost its claim.
//!
//! Each active check now has a deadline. A check expires when it has made no
//! progress for [`NO_PROGRESS_MS`] (progress: its request, then its claim by a
//! receiver), when it was claimed and the node's boot is no longer the one it
//! was requested on (its claimant is gone with that boot; a queued check can
//! still go to the new boot's receiver, and a queued release is checked against
//! the new boot's report at dispatch), or when the node is revoked. Expiry runs when a check is requested for the
//! node, on the node's receiver polls and on the server's minute sweep
//! ([`sweep`]). The owner or the global supervisor can also cancel one check
//! by its operation ID, with a reason, unless it is progressing: claimed and
//! its claimant polled within [`PROGRESS_WINDOW_MS`]. Both write an immutable
//! receipt to `worker_check_closures`. A late receipt for a closed check is
//! refused like one for an unknown check (HTTP 404).
use super::*;
use sqlx::PgConnection;

/// A check with no progress for this long expires: 15 minutes since its
/// request while queued, or since its claim while running.
pub const NO_PROGRESS_MS: i64 = 15 * 60_000;
/// A claimed check is progressing while its claimant has polled this recently.
pub const PROGRESS_WINDOW_MS: i64 = 120_000;
const REASON_CHARS: usize = 2048;
const CLOSURES_SHOWN: i64 = 50;
const CHECKS_SHOWN: i64 = 256;

const ACTIVE: &str = "SELECT j.id,j.node_id,j.kind,j.slot,j.status,j.actor_id,j.caller_kind,
        j.supervisor_id,j.receiver_id,j.boot_id,j.created_at_ms,j.updated_at_ms,
        n.revoked_at IS NOT NULL AS revoked,
        COALESCE(d.boot_id::text,e.state#>>'{identity,boot_id}') AS current_boot,
        r.seen_at_ms AS receiver_seen_at_ms
    FROM worker_diagnostic_jobs j JOIN nodes n ON n.id=j.node_id
    LEFT JOIN delegated_node_boots d ON d.node_id=j.node_id
    LEFT JOIN execution_nodes e ON e.node_id=j.node_id
    LEFT JOIN worker_diagnostic_receivers r ON r.node_id=j.node_id AND r.receiver_id=j.receiver_id
    WHERE j.status IN ('queued','running')";

pub(super) fn routes() -> Router<Service> {
    Router::new()
        .route("/api/worker-checks", get(list))
        .route("/api/worker-checks/{check}/cancel", post(cancel))
}

struct Check {
    id: Uuid,
    node_id: Uuid,
    kind: String,
    slot: Option<i32>,
    status: String,
    actor_id: Uuid,
    caller_kind: Option<String>,
    supervisor_id: Option<Uuid>,
    receiver_id: Option<String>,
    boot_id: Option<Uuid>,
    created_at_ms: i64,
    updated_at_ms: i64,
    revoked: bool,
    current_boot: Option<String>,
    receiver_seen_at_ms: Option<i64>,
}

impl Check {
    fn from_row(row: &sqlx::postgres::PgRow) -> Self {
        Self {
            id: row.get("id"),
            node_id: row.get("node_id"),
            kind: row.get("kind"),
            slot: row.get("slot"),
            status: row.get("status"),
            actor_id: row.get("actor_id"),
            caller_kind: row.get("caller_kind"),
            supervisor_id: row.get("supervisor_id"),
            receiver_id: row.get("receiver_id"),
            boot_id: row.get("boot_id"),
            created_at_ms: row.get("created_at_ms"),
            updated_at_ms: row.get("updated_at_ms"),
            revoked: row.get("revoked"),
            current_boot: row.get("current_boot"),
            receiver_seen_at_ms: row.get("receiver_seen_at_ms"),
        }
    }

    fn current_boot(&self) -> Option<Uuid> {
        self.current_boot.as_deref().and_then(|b| b.parse().ok())
    }

    /// Why the check expires now, if it does.
    fn due(&self, at: i64) -> Option<&'static str> {
        if self.revoked {
            Some("node_revoked")
        } else if self.status == "running"
            && self
                .boot_id
                .zip(self.current_boot())
                .is_some_and(|(asked, current)| asked != current)
        {
            Some("boot_gone")
        } else if self.updated_at_ms <= at - NO_PROGRESS_MS {
            Some("no_progress")
        } else {
            None
        }
    }

    /// Claimed, within its deadline, and its claimant is still polling.
    fn progressing(&self, at: i64) -> bool {
        self.status == "running"
            && self.due(at).is_none()
            && self
                .receiver_seen_at_ms
                .is_some_and(|seen| seen > at - PROGRESS_WINDOW_MS)
    }

    fn view(&self, at: i64) -> Value {
        json!({
            "operation_id": self.id,
            "node_id": self.node_id,
            "kind": self.kind,
            "slot": self.slot,
            "state": self.status,
            "requested_by": {
                "actor_id": self.actor_id,
                "caller_kind": self.caller_kind,
                "supervisor_id": self.supervisor_id,
            },
            "boot_id": self.boot_id,
            "current_boot_id": self.current_boot(),
            "receiver_id": self.receiver_id,
            "receiver_seen_at_ms": self.receiver_seen_at_ms,
            "requested_at_ms": self.created_at_ms,
            "last_progress_at_ms": self.updated_at_ms,
            "age_ms": (at - self.created_at_ms).max(0),
            "idle_ms": (at - self.updated_at_ms).max(0),
            "expires_at_ms": self.updated_at_ms + NO_PROGRESS_MS,
            "expiry_due": self.due(at),
            "progressing": self.progressing(at),
        })
    }
}

/// Who closes a check.
struct Closer<'a> {
    caller_kind: &'static str,
    actor_id: Option<Uuid>,
    supervisor_id: Option<Uuid>,
    reason: Option<&'a str>,
}
const SERVER: Closer<'static> = Closer {
    caller_kind: "server",
    actor_id: None,
    supervisor_id: None,
    reason: None,
};

async fn load(
    conn: &mut PgConnection,
    node: Option<Uuid>,
    id: Option<Uuid>,
    lock: bool,
) -> sqlx::Result<Vec<Check>> {
    let sql = format!(
        "{ACTIVE} AND ($1::uuid IS NULL OR j.node_id=$1) AND ($2::uuid IS NULL OR j.id=$2)
         ORDER BY j.created_at_ms,j.id LIMIT $3{}",
        if lock { " FOR UPDATE OF j" } else { "" }
    );
    Ok(sqlx::query(&sql)
        .bind(node)
        .bind(id)
        .bind(CHECKS_SHOWN)
        .fetch_all(conn)
        .await?
        .iter()
        .map(Check::from_row)
        .collect())
}

/// A closed check's receipt and, for a cancel, its reason.
async fn closure(
    conn: &mut PgConnection,
    id: Uuid,
) -> sqlx::Result<Option<(Value, Option<String>)>> {
    sqlx::query_as("SELECT to_jsonb(c),c.reason FROM worker_check_closures c WHERE operation_id=$1")
        .bind(id)
        .fetch_optional(conn)
        .await
}

/// Closes an active check and writes its receipt. `None` if it was no longer active.
async fn close(
    conn: &mut PgConnection,
    check: &Check,
    code: &'static str,
    by: &Closer<'_>,
    at: i64,
) -> sqlx::Result<Option<Value>> {
    let outcome = if by.reason.is_some() {
        "cancelled"
    } else {
        "expired"
    };
    let closed = sqlx::query(
        "UPDATE worker_diagnostic_jobs SET status=$2,updated_at_ms=$3,result=$4
         WHERE id=$1 AND status IN ('queued','running')",
    )
    .bind(check.id)
    .bind(outcome)
    .bind(at)
    .bind(json!({"ok":false,"phase":outcome,"error":code}))
    .execute(&mut *conn)
    .await?;
    if closed.rows_affected() == 0 {
        return Ok(None);
    }
    sqlx::query_scalar(
        "INSERT INTO worker_check_closures(operation_id,node_id,kind,slot,outcome,reason_code,
            reason,caller_kind,actor_id,supervisor_id,previous_status,receiver_id,boot_id,
            requested_at_ms,last_progress_at_ms,closed_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)
         RETURNING to_jsonb(worker_check_closures.*)",
    )
    .bind(check.id)
    .bind(check.node_id)
    .bind(&check.kind)
    .bind(check.slot)
    .bind(outcome)
    .bind(code)
    .bind(by.reason)
    .bind(by.caller_kind)
    .bind(by.actor_id)
    .bind(by.supervisor_id)
    .bind(&check.status)
    .bind(&check.receiver_id)
    .bind(check.boot_id)
    .bind(check.created_at_ms)
    .bind(check.updated_at_ms)
    .bind(at)
    .fetch_one(conn)
    .await
    .map(Some)
}

/// Expires the due active checks of `node` (every node when `None`) and
/// returns their receipts.
pub async fn expire(
    conn: &mut PgConnection,
    node: Option<Uuid>,
    at: i64,
) -> sqlx::Result<Vec<Value>> {
    let mut receipts = Vec::new();
    for check in load(conn, node, None, true).await? {
        if let Some(code) = check.due(at)
            && let Some(receipt) = close(conn, &check, code, &SERVER, at).await?
        {
            tracing::warn!(
                operation_id = %check.id, node_id = %check.node_id, kind = %check.kind,
                state = %check.status, reason_code = code, "worker check expired"
            );
            receipts.push(receipt);
        }
    }
    Ok(receipts)
}

/// The server's periodic expiry pass over every node.
pub async fn sweep(pool: &sqlx::PgPool, at: i64) -> sqlx::Result<usize> {
    let mut tx = pool.begin().await?;
    let expired = expire(&mut tx, None, at).await?.len();
    tx.commit().await?;
    Ok(expired)
}

/// The active checks of every live node, oldest first. Changes nothing.
pub async fn active(conn: &mut PgConnection, at: i64) -> sqlx::Result<Vec<Value>> {
    Ok(load(conn, None, None, false)
        .await?
        .iter()
        .map(|check| check.view(at))
        .collect())
}

async fn list(State(s): State<Service>, headers: HeaderMap) -> Result<Json<Value>> {
    (s.owner)(headers).await?;
    let at = now();
    let mut conn = s.pool.acquire().await?;
    let checks = active(&mut conn, at).await?;
    let closures: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(c) FROM worker_check_closures c ORDER BY closed_at_ms DESC LIMIT $1",
    )
    .bind(CLOSURES_SHOWN)
    .fetch_all(&mut *conn)
    .await?;
    Ok(Json(json!({
        "checks": checks,
        "recent_closures": closures,
        "no_progress_ms": NO_PROGRESS_MS,
        "progress_window_ms": PROGRESS_WINDOW_MS,
        "server_time_ms": at,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cancel {
    reason: String,
}

async fn cancel(
    State(s): State<Service>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<Cancel>,
) -> Result<Json<Value>> {
    let actor = (s.owner)(headers).await?;
    let supervisor = match s.supervisor() {
        Some((_, Some(_))) => {
            return Err(Error(
                StatusCode::FORBIDDEN,
                "Only the owner or the global supervisor can cancel a worker check",
            ));
        }
        Some((supervisor, None)) => Some(supervisor),
        None => None,
    };
    valid_id(id)?;
    let reason = req.reason.trim();
    if reason.is_empty() || reason.chars().count() > REASON_CHARS {
        return Err(bad("Give a reason of 1 to 2048 characters"));
    }
    let mut tx = s.pool.begin().await?;
    super::lock_operation(&mut tx, id).await?;
    let Some((node, status)) = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT node_id,status FROM worker_diagnostic_jobs WHERE id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(missing());
    };
    if status == "completed" {
        return Err(conflict("The worker check already finished with a receipt"));
    }
    if !matches!(status.as_str(), "queued" | "running") {
        let (receipt, previous) = closure(&mut tx, id).await?.ok_or_else(missing)?;
        return match previous {
            // An expiry already cleared it; a replay of the same cancel answers the same receipt.
            None => Ok(Json(receipt)),
            Some(previous) if previous == reason => Ok(Json(receipt)),
            Some(_) => Err(conflict(
                "The worker check was already cancelled with another reason",
            )),
        };
    }
    let at = now();
    if !expire(&mut tx, Some(node), at).await?.is_empty()
        && let Some((receipt, None)) = closure(&mut tx, id).await?
    {
        tx.commit().await?;
        return Ok(Json(receipt));
    }
    let check = load(&mut tx, None, Some(id), true)
        .await?
        .pop()
        .ok_or_else(missing)?;
    if check.progressing(at) {
        return Err(conflict(
            "The worker check is progressing: its receiver claimed it and is still polling. Wait for its receipt or its deadline",
        ));
    }
    let by = Closer {
        caller_kind: if supervisor.is_some() {
            "global_supervisor"
        } else {
            "owner"
        },
        actor_id: Some(actor),
        supervisor_id: supervisor,
        reason: Some(reason),
    };
    let receipt = close(&mut tx, &check, "cancelled", &by, at)
        .await?
        .ok_or_else(missing)?;
    tx.commit().await?;
    Ok(Json(receipt))
}
