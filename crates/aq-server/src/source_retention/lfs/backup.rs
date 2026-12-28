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
//!
//! With the registered aq-git service (`lfs.inventory`, `lfs.read`), a
//! reference also holds its own retention handle on the exact revision,
//! created by `repo.retain_commit` from the consumer's live handle. Restore
//! reads through that handle only, so releasing every other consumer's handle
//! or clearing worker caches cannot break it. The sweep releases the handle
//! after the reference ends and then asks aq-git to delete unreferenced bytes.
//!
//! A checkpoint range accepted through aq-git's verified exchange (Git LFS
//! L9b) is held by that import's transfer retention handle, which covers
//! every revision of the range, the reverted intermediate ones included.
//! A live reference keeps the sweep from releasing it (see
//! `checkpoint::exchange::release_handles`), so capture creates no handle of
//! its own. Capture and restore locate each receipt object in a revision of
//! the range (aq-git's `inspect` and `contains` walk from the head to the
//! base) and read it through the transfer handle.
use super::*;
use crate::profiled_execution::git_grant::workspaces::extensions::{self, registered};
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
    /// The reference's own retention handle (registered aq-git only).
    pin_handle: Option<Uuid>,
    /// The unreleased transfer handle of the accepted L9b import that
    /// recorded this checkpoint receipt.
    transfer: Option<Uuid>,
}

/// The revisions a backup walks to locate the objects of one range.
const MAX_RANGE_REVISIONS: usize = 1000;

/// The handle a capture operation creates for one receipt. A replay of the
/// capture asks aq-git for the same handle, so a lost reply never leaks one.
fn pin_id(operation: Uuid, receipt: Uuid) -> Uuid {
    derived(b"aq-lfs-backup-pin", operation, receipt)
}

fn derived(label: &[u8], a: Uuid, b: Uuid) -> Uuid {
    let mut hash = Sha256::new();
    hash.update(label);
    hash.update(a.as_bytes());
    hash.update(b.as_bytes());
    let digest = hash.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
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

    /// Registered aq-git: retain the exact revision under the reference's
    /// own handle, then confirm central custody of every object through it.
    /// An accepted L9b range is confirmed through its transfer handle
    /// instead, and gets no handle of its own.
    async fn pin(&self, state: &AppState, backup: Uuid, operation: Uuid) -> Result<Option<Uuid>> {
        if let Some(transfer) = self.transfer {
            for (object, revision, digest) in self.located(state, backup).await? {
                self.open_at(state, backup, (&revision, &digest), transfer, &object)
                    .await?;
            }
            return Ok(None);
        }
        let source = self.consumer_handle(state, backup).await?;
        let handle = registered::pin(
            state,
            self.repo(),
            &self.head,
            source,
            pin_id(operation, self.receipt_id),
        )
        .await
        .map_err(|_| self.problem(backup, None, "aq-git could not retain the exact revision"))?;
        let digest = self.inventory(state, backup).await?;
        for object in &self.objects {
            self.open(state, backup, handle, &digest, object).await?;
        }
        Ok(Some(handle))
    }

    /// Every receipt object of an accepted range with a revision of the
    /// range that names it and that revision's inventory digest. The walk
    /// starts at the head and follows parents that are not already part of
    /// the base's history, then inspects the base; it stops once every
    /// object is located.
    async fn located(
        &self,
        state: &AppState,
        backup: Uuid,
    ) -> Result<Vec<(ObjectId, String, String)>> {
        let base = self
            .base
            .as_deref()
            .ok_or_else(|| self.problem(backup, None, "the receipt has no range"))?;
        let walk = |_| self.problem(backup, None, "aq-git could not walk the range");
        let mut wanted: Vec<&ObjectId> = self.objects.iter().collect();
        let mut found = Vec::new();
        let mut queue = std::collections::VecDeque::from([self.head.clone()]);
        let mut seen = std::collections::BTreeSet::from([self.head.clone()]);
        let mut base_reached = false;
        while !wanted.is_empty() {
            let revision = match queue.pop_front() {
                Some(revision) => revision,
                None if base_reached => {
                    base_reached = false;
                    base.to_owned()
                }
                None => break,
            };
            if seen.len() > MAX_RANGE_REVISIONS {
                return Err(self.problem(
                    backup,
                    None,
                    "the range has more revisions than a backup verifies",
                ));
            }
            let (digest, objects) = registered::inventory(state, self.repo(), &revision)
                .await
                .map_err(|_| self.problem(backup, None, "aq-git could not inventory the range"))?;
            wanted.retain(|object| {
                if objects.get(&object.sha256) != Some(&object.size) {
                    return true;
                }
                found.push(((*object).clone(), revision.clone(), digest.clone()));
                false
            });
            if revision == base || wanted.is_empty() {
                continue;
            }
            for parent in registered::parents(state, self.repo(), &revision)
                .await
                .map_err(walk)?
            {
                if parent == base {
                    base_reached = true;
                } else if !seen.contains(&parent)
                    && !registered::contains(state, self.repo(), &parent, base)
                        .await
                        .map_err(walk)?
                {
                    seen.insert(parent.clone());
                    queue.push_back(parent);
                }
            }
        }
        if let Some(object) = wanted.first() {
            return Err(self.problem(
                backup,
                Some(object),
                "no revision of the range names this object",
            ));
        }
        Ok(found)
    }

    /// The exact revision's inventory digest, after checking it still names
    /// every object of the receipt with the same size.
    async fn inventory(&self, state: &AppState, backup: Uuid) -> Result<String> {
        let (digest, objects) = registered::inventory(state, self.repo(), &self.head)
            .await
            .map_err(|_| self.problem(backup, None, "aq-git could not inventory the revision"))?;
        if let Some(object) = self
            .objects
            .iter()
            .find(|o| objects.get(&o.sha256) != Some(&o.size))
        {
            return Err(self.problem(
                backup,
                Some(object),
                "the revision no longer names this object",
            ));
        }
        Ok(digest)
    }

    /// The live handle under which the receipt's own attempt read this exact
    /// revision. A checkpoint range has none: aq-git retains revisions, not
    /// the range exchange of a legacy peer.
    async fn consumer_handle(&self, state: &AppState, backup: Uuid) -> Result<Uuid> {
        let unscoped = || {
            self.problem(
                backup,
                None,
                "the registered aq-git has no retention handle for this source; capture the backup from a current inventory receipt",
            )
        };
        let Some(manifest) = &self.manifest_sha256 else {
            return Err(unscoped());
        };
        let mut db = state.store.pool.acquire().await.map_err(internal)?;
        let plan = extensions::stored(&mut db, self.attempt_id)
            .await
            .map_err(|_| unscoped())?;
        let described = plan.manifests().any(|d| {
            d.repository_id == self.repository_id
                && d.binding_generation == self.binding_generation
                && d.checkout_head == self.head
                && d.manifest_sha256 == *manifest
        });
        match plan.asset_scopes.get(&self.repository_id) {
            Some(scope) if described => Ok(scope.handle()),
            _ => Err(unscoped()),
        }
    }

    /// Open one object of the exact revision under `handle`. aq-git verifies
    /// the durable object's length and SHA-256 before the header.
    async fn open(
        &self,
        state: &AppState,
        backup: Uuid,
        handle: Uuid,
        digest: &str,
        object: &ObjectId,
    ) -> Result<tokio::io::BufReader<tokio::net::UnixStream>> {
        self.open_at(state, backup, (&self.head, digest), handle, object)
            .await
    }

    /// Open one object of `revision` (with its inventory digest) under
    /// `handle`.
    async fn open_at(
        &self,
        state: &AppState,
        backup: Uuid,
        (revision, digest): (&str, &str),
        handle: Uuid,
        object: &ObjectId,
    ) -> Result<tokio::io::BufReader<tokio::net::UnixStream>> {
        let retained = registered::Retained {
            head: revision,
            inventory_sha256: digest,
            handle,
        };
        registered::read(
            state,
            self.repo(),
            &retained,
            None,
            &object.sha256,
            object.size,
        )
        .await
        .map_err(|_| {
            self.problem(
                backup,
                Some(object),
                "aq-git could not verify the retained object",
            )
        })
    }

    /// Registered restore: read every object back through the reference's
    /// own handle (an accepted L9b range: through its transfer handle, at a
    /// revision of the range that names it) and verify length and SHA-256
    /// independently.
    async fn restore_pinned(&self, state: &AppState, backup: Uuid) -> Result<()> {
        if let Some(transfer) = self.transfer {
            for (object, revision, digest) in self.located(state, backup).await? {
                let reader = self
                    .open_at(state, backup, (&revision, &digest), transfer, &object)
                    .await?;
                verified(reader, &object)
                    .await
                    .map_err(|cause| self.problem(backup, Some(&object), cause.message()))?;
            }
            return Ok(());
        }
        if self.kind == "checkpoint" && self.pin_handle.is_none() {
            return Err(self.problem(
                backup,
                None,
                "aq-git no longer retains this checkpoint range",
            ));
        }
        let handle = self.pin_handle.ok_or_else(|| {
            self.problem(
                backup,
                None,
                "the reference was captured without its own retention handle; capture the backup again",
            )
        })?;
        let digest = self.inventory(state, backup).await?;
        for object in &self.objects {
            let reader = self.open(state, backup, handle, &digest, object).await?;
            verified(reader, object)
                .await
                .map_err(|cause| self.problem(backup, Some(object), cause.message()))?;
        }
        Ok(())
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

const RECEIPT: &str =
    "SELECT r.receipt_id,r.kind,r.attempt_id,r.repository_id,r.binding_generation,
    r.operation_id,r.task_ref,r.base,r.head,r.manifest_sha256,r.manifest_size,
    (SELECT i.transfer_id FROM lfs_checkpoint_imports i
      WHERE r.kind='checkpoint' AND i.import_operation_id=r.candidate_receipt_id
        AND i.attempt_id=r.attempt_id AND i.checkpoint_operation_id=r.operation_id
        AND i.repository_id=r.repository_id AND i.binding_generation=r.binding_generation
        AND i.base=r.base AND i.head=r.head AND i.state='accepted'
        AND i.handle_released_at_ms IS NULL) AS transfer";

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
            pin_handle: row.try_get::<Option<Uuid>, _>("pin_handle").ok().flatten(),
            transfer: row.get("transfer"),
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
        "{RECEIPT},b.pin_handle FROM lfs_source_receipts r JOIN lfs_backup_references b USING(receipt_id) WHERE b.operation_id=$1 ORDER BY r.recorded_at_ms,r.receipt_id"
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
        "{RECEIPT} FROM lfs_source_receipts r WHERE r.task_id=$1 AND r.released_at_ms IS NULL ORDER BY r.recorded_at_ms,r.receipt_id"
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
    let pinned = registered::available(state).await;
    let mut pins = std::collections::BTreeMap::new();
    for reference in &references {
        if pinned {
            if let Some(handle) = reference
                .pin(state, request.backup_id, request.operation_id)
                .await?
            {
                pins.insert(reference.receipt_id, handle);
            }
        } else {
            reference
                .verify(&rt.config.git_socket, request.backup_id)
                .await?;
        }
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
        // An L9b range is held by its transfer handle only while a live
        // reference names its unreleased receipt. Lock both rows so the
        // receipt cannot finish (and the sweep release the transfer) before
        // this reference commits.
        if let Some(transfer) = reference.transfer {
            let held: Option<Uuid> = sqlx::query_scalar(
                "SELECT r.receipt_id FROM lfs_source_receipts r JOIN lfs_checkpoint_imports i
                   ON i.import_operation_id=r.candidate_receipt_id
                 WHERE r.receipt_id=$1 AND r.released_at_ms IS NULL AND i.transfer_id=$2
                   AND i.state='accepted' AND i.handle_released_at_ms IS NULL FOR SHARE",
            )
            .bind(reference.receipt_id)
            .bind(transfer)
            .fetch_optional(&mut *tx)
            .await
            .map_err(internal)?;
            if held.is_none() {
                return Err(reference.problem(
                    request.backup_id,
                    None,
                    "the checkpoint's custody finished during capture",
                ));
            }
        }
        sqlx::query(
            "INSERT INTO lfs_backup_references(backup_id,receipt_id,operation_id,task_id,repository_id,captured_at_ms,expires_at_ms,pin_handle)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
        )
        .bind(request.backup_id)
        .bind(reference.receipt_id)
        .bind(request.operation_id)
        .bind(request.task_id)
        .bind(reference.repository_id)
        .bind(now)
        .bind(request.expires_at_ms as i64)
        .bind(pins.get(&reference.receipt_id))
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(answer(&references))
}

/// The updater retains dumps by count. A dump can remain active indefinitely,
/// so its references are released when the updater discards that dump.
pub(crate) async fn capture_upgrade(state: &AppState, backup: Uuid) -> Result<()> {
    // Serialize against the updater's discard, including when its Docker
    // client went away while this one-shot container was still running.
    let mut capture_guard = state.store.pool.begin().await.map_err(internal)?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 21012))")
        .bind(backup.to_string())
        .execute(&mut *capture_guard)
        .await
        .map_err(internal)?;
    let tasks: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT task_id FROM lfs_source_receipts
         WHERE released_at_ms IS NULL ORDER BY task_id",
    )
    .fetch_all(&state.store.pool)
    .await
    .map_err(internal)?;
    if tasks.is_empty() {
        return Ok(());
    }
    for task_id in tasks {
        capture(
            state,
            &Capture {
                operation_id: derived(b"aq-upgrade-lfs-backup", backup, task_id),
                backup_id: backup,
                task_id,
                expires_at_ms: i64::MAX as u64,
            },
        )
        .await?;
    }
    restore(state, backup).await?;
    capture_guard.commit().await.map_err(internal)?;
    Ok(())
}

/// Restore: for every live reference of the backup, recheck the exact
/// source with the peer and read each object back, verifying size and
/// SHA-256 independently. Nothing is contacted upstream by AQ.
pub(crate) async fn restore(state: &AppState, backup: Uuid) -> Result<Value> {
    let rt = runtime(state)?;
    let _bulk = rt.admit_bulk()?;
    let db = &state.store.pool;
    let rows = sqlx::query(&format!(
        "{RECEIPT},b.pin_handle FROM lfs_source_receipts r JOIN lfs_backup_references b USING(receipt_id)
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
    let pinned = registered::available(state).await;
    for reference in &references {
        if pinned {
            reference.restore_pinned(state, backup).await?;
            continue;
        }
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

/// Release the own handle of every ended reference (registered aq-git),
/// before the sweep asks aq-git to delete bytes no live handle covers. A
/// release confirmed by aq-git is recorded; anything else repeats next pass.
pub(crate) async fn release_pins(state: &AppState, now: i64) -> Result<u64> {
    let ended: Vec<(Uuid, Uuid, Uuid, i64, Uuid)> = sqlx::query_as(
        "SELECT b.backup_id,b.receipt_id,b.repository_id,r.binding_generation,b.pin_handle
         FROM lfs_backup_references b JOIN lfs_source_receipts r USING(receipt_id)
         WHERE b.pin_handle IS NOT NULL AND b.pin_released_at_ms IS NULL AND b.released_at_ms IS NOT NULL
         ORDER BY b.released_at_ms,b.backup_id,b.receipt_id LIMIT 64",
    )
    .fetch_all(&state.store.pool)
    .await
    .map_err(internal)?;
    let mut released = 0;
    for (backup, receipt, repository, generation, handle) in ended {
        let repo = aq_delivery::source_checks::Repository {
            id: repository,
            generation: generation as u64,
        };
        let operation = derived(b"aq-lfs-backup-pin-release", handle, receipt);
        if registered::release(state, repo, handle, operation, "AQ backup reference ended")
            .await
            .is_err()
        {
            tracing::warn!(%backup, %repository, %handle, "LFS backup handle release deferred");
            continue;
        }
        sqlx::query(
            "UPDATE lfs_backup_references SET pin_released_at_ms=$3
             WHERE backup_id=$1 AND receipt_id=$2 AND pin_released_at_ms IS NULL",
        )
        .bind(backup)
        .bind(receipt)
        .bind(now)
        .execute(&state.store.pool)
        .await
        .map_err(internal)?;
        released += 1;
    }
    Ok(released)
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
