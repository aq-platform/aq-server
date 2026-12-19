//! Git LFS L9: backup references to LFS custody receipts.
//!
//! A backup that references a source handle keeps the central LFS bytes that
//! source needs. Capture uses the existing custody receipts of one task
//! (checkpoint ranges and immutable inventories, read-only and pinned-child
//! sources included): the trusted peer first confirms central storage holds
//! every object, then one reference per receipt is recorded with the
//! backup's expiry. While any live reference names a receipt, the release
//! sweep keeps its objects even after the task's own receipts finished and
//! every other consumer released them. Restore rechecks the exact source with
//! the peer and reads every object back through it, verifying size and
//! SHA-256 independently. Expiry or release of the final reference makes the
//! bytes collectable again.
use super::*;
use aq_delivery::offer_source::lfs::{self as client, Cause, Checkpoint, Descriptor};
use axum::extract::Path as Segment;

/// Owner request: reference every current LFS custody receipt of `task_id`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Capture {
    operation_id: Uuid,
    backup_id: Uuid,
    task_id: Uuid,
    expires_at_ms: u64,
}

/// One receipt a backup references, as recorded.
struct Referenced {
    receipt_id: Uuid,
    kind: String,
    attempt_id: Uuid,
    repository_id: Uuid,
    binding_generation: u64,
    operation_id: Option<Uuid>,
    task_ref: Option<String>,
    base: Option<String>,
    head: String,
    manifest_sha256: Option<String>,
    manifest_size: Option<u64>,
    objects: Vec<ObjectId>,
}

impl Referenced {
    fn json(&self) -> Value {
        json!({
            "receipt_id": self.receipt_id,
            "kind": self.kind,
            "repository_id": self.repository_id,
            "binding_generation": self.binding_generation,
            "operation_id": self.operation_id,
            "base": self.base,
            "head": self.head,
            "manifest_sha256": self.manifest_sha256,
            "objects": self.objects,
        })
    }

    fn repo(&self) -> aq_delivery::source_checks::Repository {
        aq_delivery::source_checks::Repository {
            id: self.repository_id,
            generation: self.binding_generation,
        }
    }

    fn label(&self) -> String {
        match (&self.base, &self.manifest_sha256) {
            (Some(base), _) => format!(
                "checkpoint {base}..{} (operation {})",
                self.head,
                self.operation_id.unwrap_or_default()
            ),
            (None, Some(manifest)) => format!("inventory {manifest} at {}", self.head),
            (None, None) => format!("revision {}", self.head),
        }
    }

    fn problem(&self, backup: Uuid, object: Option<&ObjectId>, cause: &str) -> AppError {
        let object = object.map_or_else(String::new, |o| {
            format!(", LFS SHA-256 {} ({} bytes)", o.sha256, o.size)
        });
        AppError::WorkspaceSource(format!(
            "Backup {backup} receipt {}: repository {} binding generation {} {}{object}: {cause}. Restore verified central content for this exact source or capture the backup from a current receipt.",
            self.receipt_id,
            self.repository_id,
            self.binding_generation,
            self.label()
        ))
    }

    fn checkpoint(&self) -> Option<Checkpoint> {
        Some(Checkpoint {
            attempt_id: self.attempt_id,
            operation_id: self.operation_id?,
            task_ref: self.task_ref.clone()?,
            base: self.base.clone()?,
            head: self.head.clone(),
        })
    }

    fn descriptor(&self) -> Option<Descriptor> {
        Some(Descriptor {
            repository_id: self.repository_id,
            binding_generation: self.binding_generation,
            checkout_head: self.head.clone(),
            manifest_sha256: self.manifest_sha256.clone()?,
            manifest_size: self.manifest_size?,
        })
    }

    /// The trusted peer confirms central storage holds every object of the
    /// exact source (range coverage or inventory check).
    async fn verify(&self, socket: &std::path::Path, backup: Uuid) -> Result<()> {
        if let Some(checkpoint) = self.checkpoint() {
            let coverage = client::coverage(socket, self.repo(), &checkpoint)
                .await
                .map_err(|e| match e {
                    client::CoverageError::GenerationChanged => {
                        self.problem(backup, None, "the binding generation changed")
                    }
                    _ => self.problem(backup, None, "central LFS verification unavailable"),
                })?;
            if let Some(object) = coverage.missing.first() {
                return Err(self.problem(backup, Some(object), coverage.cause(object).message()));
            }
            if self.objects.iter().any(|o| !coverage.objects.contains(o)) {
                return Err(self.problem(backup, None, "the range no longer names its objects"));
            }
            return Ok(());
        }
        let descriptor = self.descriptor().ok_or_else(|| {
            self.problem(backup, None, "the receipt has no restorable descriptor")
        })?;
        let request = serde_json::to_value(&descriptor).map_err(internal)?;
        match client::check(socket, self.repo(), request).await {
            Ok(None) => Ok(()),
            Ok(Some(failure)) => {
                let object = ObjectId {
                    sha256: failure.sha256,
                    size: failure.size,
                };
                Err(self.problem(backup, Some(&object), failure.cause.message()))
            }
            Err(_) => Err(self.problem(backup, None, "central LFS verification unavailable")),
        }
    }

    /// Read one object back through the peer and verify it independently.
    async fn read(&self, socket: &std::path::Path, backup: Uuid, object: &ObjectId) -> Result<()> {
        let opened = match (self.checkpoint(), self.descriptor()) {
            (Some(range), _) => {
                client::open_retained(socket, self.repo(), &range, &object.sha256, object.size)
                    .await
            }
            (None, Some(descriptor)) => {
                let descriptor = serde_json::to_value(&descriptor).map_err(internal)?;
                client::open(socket, self.repo(), descriptor, &object.sha256, object.size).await
            }
            (None, None) => {
                return Err(self.problem(backup, None, "the receipt has no restorable source"));
            }
        };
        let reader = match opened {
            Ok(client::Object::Bytes(reader)) => reader,
            Ok(client::Object::Refused(cause)) => {
                return Err(self.problem(backup, Some(object), cause.message()));
            }
            Err(_) => {
                return Err(self.problem(backup, Some(object), "central LFS stream unavailable"));
            }
        };
        verified(reader, object)
            .await
            .map_err(|cause| self.problem(backup, Some(object), cause.message()))
    }
}

/// Exactly `size` bytes with the object's SHA-256, then clean EOF.
async fn verified(
    mut reader: tokio::io::BufReader<tokio::net::UnixStream>,
    object: &ObjectId,
) -> std::result::Result<(), Cause> {
    let mut left = object.size;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 131_072];
    while left > 0 {
        let want = left.min(buffer.len() as u64) as usize;
        let read = tokio::time::timeout(client::OBJECT_IDLE, reader.read(&mut buffer[..want]))
            .await
            .map_err(|_| Cause::Missing)?
            .map_err(|_| Cause::Missing)?;
        if read == 0 {
            return Err(Cause::Corrupt);
        }
        hasher.update(&buffer[..read]);
        left -= read as u64;
    }
    let trailing = tokio::time::timeout(client::OBJECT_IDLE, reader.read_u8())
        .await
        .map_err(|_| Cause::Missing)?;
    if !trailing.is_err_and(|e| e.kind() == std::io::ErrorKind::UnexpectedEof)
        || hex::encode(hasher.finalize()) != object.sha256
    {
        return Err(Cause::Corrupt);
    }
    Ok(())
}

async fn objects(db: &PgPool, receipt: Uuid) -> Result<Vec<ObjectId>> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT sha256,size FROM lfs_source_objects WHERE receipt_id=$1 ORDER BY sha256",
    )
    .bind(receipt)
    .fetch_all(db)
    .await
    .map_err(internal)?;
    Ok(rows
        .into_iter()
        .map(|(sha256, size)| ObjectId {
            sha256,
            size: size as u64,
        })
        .collect())
}

const RECEIPT: &str = "SELECT r.receipt_id,r.kind,r.attempt_id,r.repository_id,r.binding_generation,
    r.operation_id,r.task_ref,r.base,r.head,r.manifest_sha256,r.manifest_size FROM lfs_source_receipts r";

async fn referenced(db: &PgPool, rows: Vec<sqlx::postgres::PgRow>) -> Result<Vec<Referenced>> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let receipt_id: Uuid = row.get("receipt_id");
        out.push(Referenced {
            receipt_id,
            kind: row.get("kind"),
            attempt_id: row.get("attempt_id"),
            repository_id: row.get("repository_id"),
            binding_generation: row.get::<i64, _>("binding_generation") as u64,
            operation_id: row.get("operation_id"),
            task_ref: row.get("task_ref"),
            base: row.get("base"),
            head: row.get("head"),
            manifest_sha256: row.get("manifest_sha256"),
            manifest_size: row.get::<Option<i64>, _>("manifest_size").map(|s| s as u64),
            objects: objects(db, receipt_id).await?,
        });
    }
    Ok(out)
}

fn now_ms(state: &AppState) -> i64 {
    (state.clock)().timestamp_millis()
}

/// The receipts an existing capture operation recorded, if any.
async fn captured(db: &PgPool, request: &Capture) -> Result<Option<Vec<Referenced>>> {
    let existing: Vec<(Uuid, Uuid, i64)> = sqlx::query_as(
        "SELECT backup_id,task_id,expires_at_ms FROM lfs_backup_references WHERE operation_id=$1",
    )
    .bind(request.operation_id)
    .fetch_all(db)
    .await
    .map_err(internal)?;
    if existing.is_empty() {
        return Ok(None);
    }
    if existing.iter().any(|(backup, task, expires)| {
        (*backup, *task, *expires as u64)
            != (request.backup_id, request.task_id, request.expires_at_ms)
    }) {
        return Err(conflict(
            "this backup capture operation recorded another request",
        ));
    }
    let rows = sqlx::query(&format!(
        "{RECEIPT} JOIN lfs_backup_references b USING(receipt_id) WHERE b.operation_id=$1 ORDER BY r.recorded_at_ms,r.receipt_id"
    ))
    .bind(request.operation_id)
    .fetch_all(db)
    .await
    .map_err(internal)?;
    Ok(Some(referenced(db, rows).await?))
}

/// Capture: reference every receipt of the task whose bytes the peer
/// confirms central now. A receipt any of whose objects began or finished a
/// release after that confirmation is refused, like a new custody receipt.
pub(crate) async fn capture(state: &AppState, request: &Capture) -> Result<Value> {
    if request.operation_id.is_nil() || request.backup_id.is_nil() {
        return Err(bad("non-nil backup operation and backup required"));
    }
    let now = now_ms(state);
    if request.expires_at_ms as i64 <= now || request.expires_at_ms > i64::MAX as u64 {
        return Err(bad("a backup reference must expire in the future"));
    }
    let rt = runtime(state)?;
    let db = &state.store.pool;
    let answer = |references: &[Referenced]| {
        json!({
            "backup_id": request.backup_id,
            "task_id": request.task_id,
            "expires_at_ms": request.expires_at_ms,
            "references": references.iter().map(Referenced::json).collect::<Vec<_>>(),
        })
    };
    if let Some(references) = captured(db, request).await? {
        return Ok(answer(&references));
    }
    let other: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lfs_backup_references WHERE backup_id=$1 AND task_id=$2)",
    )
    .bind(request.backup_id)
    .bind(request.task_id)
    .fetch_one(db)
    .await
    .map_err(internal)?;
    if other {
        return Err(conflict(
            "this backup already references the task's LFS sources",
        ));
    }
    let rows = sqlx::query(&format!(
        "{RECEIPT} WHERE r.task_id=$1 AND r.released_at_ms IS NULL ORDER BY r.recorded_at_ms,r.receipt_id"
    ))
    .bind(request.task_id)
    .fetch_all(db)
    .await
    .map_err(internal)?;
    let references = referenced(db, rows).await?;
    if references.is_empty() {
        return Err(AppError::NotFound(
            "the task has no current LFS custody receipt to back up".into(),
        ));
    }
    let fence = fence(db).await?;
    for reference in &references {
        reference
            .verify(&rt.config.git_socket, request.backup_id)
            .await?;
    }
    let mut tx = db.begin().await.map_err(internal)?;
    sqlx::query("SET LOCAL lock_timeout='5s'")
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    let mut repositories: Vec<Uuid> = references.iter().map(|r| r.repository_id).collect();
    repositories.sort();
    repositories.dedup();
    for repository in repositories {
        lock_repository(&mut tx, repository).await?;
    }
    if let Some(references) = captured(db, request).await? {
        return Ok(answer(&references));
    }
    for reference in &references {
        let digests: Vec<&str> = reference
            .objects
            .iter()
            .map(|o| o.sha256.as_str())
            .collect();
        let raced: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM lfs_object_releases WHERE repository_id=$1
             AND sha256=ANY($2) AND (state='releasing' OR seq>$3))",
        )
        .bind(reference.repository_id)
        .bind(&digests)
        .bind(fence.0)
        .fetch_one(&mut *tx)
        .await
        .map_err(internal)?;
        if raced {
            return Err(release_pending());
        }
        sqlx::query(
            "INSERT INTO lfs_backup_references(backup_id,receipt_id,operation_id,task_id,repository_id,captured_at_ms,expires_at_ms)
             VALUES($1,$2,$3,$4,$5,$6,$7)",
        )
        .bind(request.backup_id)
        .bind(reference.receipt_id)
        .bind(request.operation_id)
        .bind(request.task_id)
        .bind(reference.repository_id)
        .bind(now)
        .bind(request.expires_at_ms as i64)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(answer(&references))
}

/// Restore: for every live reference of the backup, recheck the exact
/// source with the peer and read each object back, verifying size and
/// SHA-256 independently. Nothing is contacted upstream by AQ.
pub(crate) async fn restore(state: &AppState, backup: Uuid) -> Result<Value> {
    let rt = runtime(state)?;
    let _bulk = rt.admit_bulk()?;
    let db = &state.store.pool;
    let rows = sqlx::query(&format!(
        "{RECEIPT} JOIN lfs_backup_references b USING(receipt_id)
         WHERE b.backup_id=$1 AND b.released_at_ms IS NULL AND b.expires_at_ms>$2
         ORDER BY r.recorded_at_ms,r.receipt_id"
    ))
    .bind(backup)
    .bind(now_ms(state))
    .fetch_all(db)
    .await
    .map_err(internal)?;
    let references = referenced(db, rows).await?;
    if references.is_empty() {
        return Err(AppError::NotFound(
            "the backup has no live LFS reference".into(),
        ));
    }
    let socket = &rt.config.git_socket;
    for reference in &references {
        reference.verify(socket, backup).await?;
        for object in &reference.objects {
            reference.read(socket, backup, object).await?;
        }
    }
    Ok(json!({
        "backup_id": backup,
        "restored": references.iter().map(Referenced::json).collect::<Vec<_>>(),
    }))
}

/// Release every reference of the backup; idempotent.
pub(crate) async fn release(state: &AppState, backup: Uuid) -> Result<Value> {
    let released = sqlx::query(
        "UPDATE lfs_backup_references SET released_at_ms=$2 WHERE backup_id=$1 AND released_at_ms IS NULL",
    )
    .bind(backup)
    .bind(now_ms(state))
    .execute(&state.store.pool)
    .await
    .map_err(internal)?
    .rows_affected();
    Ok(json!({"backup_id": backup, "released": released}))
}

/// References past their expiry are released; run before each LFS sweep.
pub(crate) async fn expire(db: &PgPool, now: i64) -> Result<u64> {
    sqlx::query(
        "UPDATE lfs_backup_references SET released_at_ms=$1 WHERE released_at_ms IS NULL AND expires_at_ms<=$1",
    )
    .bind(now)
    .execute(db)
    .await
    .map(|r| r.rows_affected())
    .map_err(internal)
}

pub(crate) async fn capture_route(
    State(s): State<AppState>,
    _owner: crate::authz::RequireOwner,
    ApiJson(request): ApiJson<Capture>,
) -> Result<Json<Value>> {
    capture(&s, &request).await.map(Json)
}

pub(crate) async fn restore_route(
    State(s): State<AppState>,
    _owner: crate::authz::RequireOwner,
    Segment(backup): Segment<Uuid>,
) -> Result<Json<Value>> {
    restore(&s, backup).await.map(Json)
}

pub(crate) async fn release_route(
    State(s): State<AppState>,
    _owner: crate::authz::RequireOwner,
    Segment(backup): Segment<Uuid>,
) -> Result<Json<Value>> {
    release(&s, backup).await.map(Json)
}
