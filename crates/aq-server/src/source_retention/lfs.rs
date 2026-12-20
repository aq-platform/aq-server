//! Git LFS L9: central custody receipts for LFS objects.
//!
//! A receipt is the durable statement that central storage held every LFS
//! object of one exact source: a checkpoint range `base..head` (every commit,
//! including reverted intermediate revisions) or one immutable inventory. It
//! is written only after the trusted peer reported nothing missing, keeps
//! repository ID, binding generation and exact revision together, and is
//! idempotent per checkpoint operation or manifest. Its object rows are the
//! consumers of shared bytes: an object is released only when no unreleased
//! receipt in its repository names it, and a release is recorded before the
//! peer call and replayed with the same operation until confirmed.
<<<<<<< HEAD
use super::*;
use aq_delivery::offer_source::lfs::ObjectId;

=======
//!
//! The registered aq-git service keeps LFS bytes while a live retention
//! handle covers a revision that names them; it has no per-object release.
//! There the sweep confirms a release by asking aq-git to delete the bytes
//! no live handle covers (`maintenance` with `kind: "lfs"`). Bytes another
//! consumer's handle still covers stay central.
use super::*;
use aq_delivery::offer_source::lfs::ObjectId;

pub(crate) mod backup;

/// An object stays central while a receipt in its repository that names it
/// is unreleased, or is still referenced by a live backup.
const HELD: &str =
    "EXISTS(SELECT 1 FROM lfs_source_objects k JOIN lfs_source_receipts kr USING(receipt_id)
    WHERE k.repository_id=o.repository_id AND k.sha256=o.sha256
      AND (kr.released_at_ms IS NULL OR EXISTS(SELECT 1 FROM lfs_backup_references b
           WHERE b.receipt_id=kr.receipt_id AND b.released_at_ms IS NULL)))";

>>>>>>> refs/remotes/central/main
/// Serializes receipts and releases of one repository's objects.
async fn lock_repository(tx: &mut Transaction<'_, Postgres>, repository: Uuid) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('lfs-objects:' || $1::text, 0))")
        .bind(repository)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    Ok(())
}

/// The release fence observed before a peer coverage read. A receipt built
/// from that read is refused if any of its objects began or finished a
/// release after this point.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Fence(i64);

pub(crate) async fn fence(db: &PgPool) -> Result<Fence> {
    let seq: i64 = sqlx::query_scalar(
        "SELECT COALESCE((SELECT last_value FROM lfs_object_release_seq WHERE is_called),0)",
    )
    .fetch_one(db)
    .await
    .map_err(internal)?;
    Ok(Fence(seq))
}

pub(crate) enum Source<'a> {
    Checkpoint {
        operation_id: Uuid,
        task_ref: &'a str,
        base: &'a str,
        candidate: Option<Uuid>,
    },
    Inventory {
        manifest_sha256: &'a str,
<<<<<<< HEAD
=======
        manifest_size: u64,
>>>>>>> refs/remotes/central/main
    },
}

pub(crate) struct Receipt<'a> {
    pub attempt_id: Uuid,
    pub repository_id: Uuid,
    pub binding_generation: u64,
    pub head: &'a str,
    pub source: Source<'a>,
    pub objects: &'a [ObjectId],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Recorded {
    pub receipt_id: Uuid,
    pub operation_id: Option<Uuid>,
    pub created: bool,
}

fn release_pending() -> AppError {
    AppError::UpdatesUnavailable(
        "A central LFS object of this source is being released. Repeat the missing-object request with the same operation and upload what it lists."
            .into(),
    )
}

impl Receipt<'_> {
    /// Record the receipt once. A replay of the same operation or manifest
    /// returns the original receipt; a different range or object set under
    /// the same identity is refused, so one operation has one receipt.
    pub(crate) async fn record(&self, db: &PgPool, fence: Fence, now: u64) -> Result<Recorded> {
        let mut tx = db.begin().await.map_err(internal)?;
        sqlx::query("SET LOCAL lock_timeout='5s'")
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
        let recorded = self.record_in(&mut tx, fence, now).await?;
        tx.commit().await.map_err(internal)?;
        Ok(recorded)
    }

    /// [`Self::record`] inside a caller's transaction that already holds
    /// the attempt's locks; the receipt commits with the caller's facts.
    pub(crate) async fn record_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        fence: Fence,
        now: u64,
    ) -> Result<Recorded> {
        lock_repository(tx, self.repository_id).await?;
<<<<<<< HEAD
        let (operation, task_ref, base, candidate, manifest) = match &self.source {
=======
        let (operation, task_ref, base, candidate, manifest, manifest_size) = match &self.source {
>>>>>>> refs/remotes/central/main
            Source::Checkpoint {
                operation_id,
                task_ref,
                base,
                candidate,
            } => (
                Some(*operation_id),
                Some(*task_ref),
                Some(*base),
                *candidate,
                None,
<<<<<<< HEAD
            ),
            Source::Inventory { manifest_sha256 } => {
                (None, None, None, None, Some(*manifest_sha256))
            }
=======
                None,
            ),
            Source::Inventory {
                manifest_sha256,
                manifest_size,
            } => (
                None,
                None,
                None,
                None,
                Some(*manifest_sha256),
                Some(i64::try_from(*manifest_size).map_err(internal)?),
            ),
>>>>>>> refs/remotes/central/main
        };
        let existing = sqlx::query(
            "SELECT receipt_id,binding_generation,task_ref,base,head,operation_id FROM lfs_source_receipts
             WHERE attempt_id=$1 AND repository_id=$2
               AND (operation_id=$3 OR manifest_sha256=$4) FOR UPDATE",
        )
        .bind(self.attempt_id)
        .bind(self.repository_id)
        .bind(operation)
        .bind(manifest)
        .fetch_optional(&mut **tx)
        .await
        .map_err(internal)?;
        if let Some(row) = existing {
            let receipt: Uuid = row.get("receipt_id");
            let stored: Vec<(String, i64)> = sqlx::query_as(
                "SELECT sha256,size FROM lfs_source_objects WHERE receipt_id=$1 ORDER BY sha256",
            )
            .bind(receipt)
            .fetch_all(&mut **tx)
            .await
            .map_err(internal)?;
            let same = row.get::<i64, _>("binding_generation") as u64 == self.binding_generation
                && row.get::<Option<String>, _>("task_ref").as_deref() == task_ref
                && row.get::<Option<String>, _>("base").as_deref() == base
                && row.get::<String, _>("head") == self.head
                && stored
                    .iter()
                    .map(|(sha256, size)| (sha256.as_str(), *size as u64))
                    .eq(sorted(self.objects)
                        .iter()
                        .map(|o| (o.sha256.as_str(), o.size)));
            if !same {
                return Err(conflict(
                    "this LFS checkpoint operation already covers a different source range",
                ));
            }
            return Ok(Recorded {
                receipt_id: receipt,
                operation_id: row.get("operation_id"),
                created: false,
            });
        }
        let digests: Vec<&str> = self.objects.iter().map(|o| o.sha256.as_str()).collect();
        let raced: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM lfs_object_releases WHERE repository_id=$1
             AND sha256=ANY($2) AND (state='releasing' OR seq>$3))",
        )
        .bind(self.repository_id)
        .bind(&digests)
        .bind(fence.0)
        .fetch_one(&mut **tx)
        .await
        .map_err(internal)?;
        if raced {
            return Err(release_pending());
        }
        // The peer verified these objects after their earlier release.
        sqlx::query("DELETE FROM lfs_object_releases WHERE repository_id=$1 AND sha256=ANY($2) AND state='released'")
            .bind(self.repository_id)
            .bind(&digests)
            .execute(&mut **tx)
            .await
            .map_err(internal)?;
        let task: Uuid =
            sqlx::query_scalar("SELECT task_id FROM execution_attempts WHERE attempt_id=$1")
                .bind(self.attempt_id)
                .fetch_one(&mut **tx)
                .await
                .map_err(internal)?;
        let receipt = Uuid::new_v4();
        let bytes = self
            .objects
            .iter()
            .fold(0u64, |sum, o| sum.saturating_add(o.size));
        sqlx::query(
            "INSERT INTO lfs_source_receipts(receipt_id,kind,attempt_id,task_id,repository_id,binding_generation,
<<<<<<< HEAD
               operation_id,task_ref,base,head,candidate_receipt_id,manifest_sha256,object_count,object_bytes,recorded_at_ms)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)",
=======
               operation_id,task_ref,base,head,candidate_receipt_id,manifest_sha256,object_count,object_bytes,recorded_at_ms,manifest_size)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)",
>>>>>>> refs/remotes/central/main
        )
        .bind(receipt)
        .bind(if operation.is_some() { "checkpoint" } else { "inventory" })
        .bind(self.attempt_id)
        .bind(task)
        .bind(self.repository_id)
        .bind(i64::try_from(self.binding_generation).map_err(internal)?)
        .bind(operation)
        .bind(task_ref)
        .bind(base)
        .bind(self.head)
        .bind(candidate)
        .bind(manifest)
        .bind(i32::try_from(self.objects.len()).map_err(internal)?)
        .bind(i64::try_from(bytes).map_err(internal)?)
        .bind(i64::try_from(now).map_err(internal)?)
<<<<<<< HEAD
=======
        .bind(manifest_size)
>>>>>>> refs/remotes/central/main
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
        let sizes: Vec<i64> = self
            .objects
            .iter()
            .map(|o| i64::try_from(o.size).map_err(internal))
            .collect::<Result<_>>()?;
        sqlx::query(
            "INSERT INTO lfs_source_objects(receipt_id,repository_id,sha256,size)
             SELECT $1,$2,d,s FROM unnest($3::text[],$4::bigint[]) AS o(d,s)",
        )
        .bind(receipt)
        .bind(self.repository_id)
        .bind(&digests)
        .bind(&sizes)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
        Ok(Recorded {
            receipt_id: receipt,
            operation_id: operation,
            created: true,
        })
    }
}

fn sorted(objects: &[ObjectId]) -> Vec<ObjectId> {
    let mut objects = objects.to_vec();
    objects.sort();
    objects
}

/// The receipt of an attempt's checkpoint covering exactly `base..head`,
/// whatever checkpoint operation recorded it. A terminal report can name a
/// different report or operation ID than the checkpoint it acknowledges.
pub(crate) async fn covering(
    db: &PgPool,
    attempt: Uuid,
    repository: Uuid,
    generation: u64,
    base: &str,
    head: &str,
) -> Result<Option<Uuid>> {
    sqlx::query_scalar(
        "SELECT operation_id FROM lfs_source_receipts WHERE kind='checkpoint' AND attempt_id=$1
         AND repository_id=$2 AND binding_generation=$3 AND base=$4 AND head=$5
         ORDER BY recorded_at_ms,receipt_id LIMIT 1",
    )
    .bind(attempt)
    .bind(repository)
    .bind(i64::try_from(generation).map_err(internal)?)
    .bind(base)
    .bind(head)
    .fetch_optional(db)
    .await
    .map_err(internal)
}

/// The receipts of a settled task finish; their objects stay central while
/// any other unreleased receipt in the same repository still names them.
pub(crate) async fn finish_task(db: &PgPool, task: Uuid, now: u64) -> Result<u64> {
    sqlx::query(
        "UPDATE lfs_source_receipts SET released_at_ms=$2 WHERE task_id=$1 AND released_at_ms IS NULL",
    )
    .bind(task)
    .bind(i64::try_from(now).map_err(internal)?)
    .execute(db)
    .await
    .map(|r| r.rows_affected())
    .map_err(internal)
}

/// Release central copies of objects no unreleased receipt names. Each
/// repository batch is recorded as `releasing` with a fixed operation before
/// the peer call, so an interrupted sweep replays the same release and a
/// concurrent receipt either waits for it or is refused and re-uploads.
pub(crate) async fn collect(state: &AppState) -> Result<usize> {
    let rt = runtime(state)?;
    let pool = &state.store.pool;
    let now = u64::try_from((state.clock)().timestamp_millis()).unwrap_or(0) as i64;
<<<<<<< HEAD
    let candidates: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT o.repository_id FROM lfs_source_objects o JOIN lfs_source_receipts r USING(receipt_id)
         WHERE r.released_at_ms IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM lfs_source_objects k JOIN lfs_source_receipts kr USING(receipt_id)
              WHERE k.repository_id=o.repository_id AND k.sha256=o.sha256 AND kr.released_at_ms IS NULL)
           AND NOT EXISTS(SELECT 1 FROM lfs_object_releases x WHERE x.repository_id=o.repository_id AND x.sha256=o.sha256)
         UNION SELECT repository_id FROM lfs_object_releases WHERE state='releasing'
         ORDER BY 1 LIMIT 16",
    )
=======
    // A backup past its expiry no longer holds the bytes it referenced.
    backup::expire(pool, now).await?;
    // Only a registered aq-git creates a reference's own handle.
    backup::release_pins(state, now).await?;
    // Git LFS L9b: incoming checkpoint artifacts aq-git no longer reads, and
    // transfer handles no live receipt or backup reference holds.
    if let Err(error) =
        crate::profiled_execution::git_grant::workspaces::extensions::checkpoint::exchange::sweep_staging(state)
            .await
    {
        tracing::warn!(?error, "LFS checkpoint staging release deferred");
    }
    // Asked once, and only when a batch awaits confirmation.
    let mut registered = None;
    let candidates: Vec<Uuid> = sqlx::query_scalar(&format!(
        "SELECT DISTINCT o.repository_id FROM lfs_source_objects o JOIN lfs_source_receipts r USING(receipt_id)
         WHERE r.released_at_ms IS NOT NULL AND NOT {HELD}
           AND NOT EXISTS(SELECT 1 FROM lfs_object_releases x WHERE x.repository_id=o.repository_id AND x.sha256=o.sha256)
         UNION SELECT repository_id FROM lfs_object_releases WHERE state='releasing'
         ORDER BY 1 LIMIT 16"
    ))
>>>>>>> refs/remotes/central/main
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    let mut released = 0;
    for repository in candidates {
        let mut tx = pool.begin().await.map_err(internal)?;
        lock_repository(&mut tx, repository).await?;
<<<<<<< HEAD
        sqlx::query(
            "INSERT INTO lfs_object_releases(repository_id,sha256,size,binding_generation,operation_id,state,seq,updated_at_ms)
             SELECT o.repository_id,o.sha256,max(o.size),max(r.binding_generation),$2,'releasing',nextval('lfs_object_release_seq'),$3
             FROM lfs_source_objects o JOIN lfs_source_receipts r USING(receipt_id)
             WHERE o.repository_id=$1 AND r.released_at_ms IS NOT NULL
               AND NOT EXISTS(SELECT 1 FROM lfs_source_objects k JOIN lfs_source_receipts kr USING(receipt_id)
                  WHERE k.repository_id=o.repository_id AND k.sha256=o.sha256 AND kr.released_at_ms IS NULL)
               AND NOT EXISTS(SELECT 1 FROM lfs_object_releases x WHERE x.repository_id=o.repository_id AND x.sha256=o.sha256)
             GROUP BY o.repository_id,o.sha256",
        )
=======
        sqlx::query(&format!(
            "INSERT INTO lfs_object_releases(repository_id,sha256,size,binding_generation,operation_id,state,seq,updated_at_ms)
             SELECT o.repository_id,o.sha256,max(o.size),max(r.binding_generation),$2,'releasing',nextval('lfs_object_release_seq'),$3
             FROM lfs_source_objects o JOIN lfs_source_receipts r USING(receipt_id)
             WHERE o.repository_id=$1 AND r.released_at_ms IS NOT NULL AND NOT {HELD}
               AND NOT EXISTS(SELECT 1 FROM lfs_object_releases x WHERE x.repository_id=o.repository_id AND x.sha256=o.sha256)
             GROUP BY o.repository_id,o.sha256"
        ))
>>>>>>> refs/remotes/central/main
        .bind(repository)
        .bind(Uuid::new_v4())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
        let pending: Vec<(Uuid, i64)> = sqlx::query_as(
            "SELECT operation_id,max(binding_generation) FROM lfs_object_releases
             WHERE repository_id=$1 AND state='releasing' GROUP BY operation_id ORDER BY operation_id",
        )
        .bind(repository)
        .fetch_all(pool)
        .await
        .map_err(internal)?;
        for (operation, generation) in pending {
            let objects: Vec<ObjectId> = sqlx::query_as::<_, (String, i64)>(
                "SELECT sha256,size FROM lfs_object_releases WHERE operation_id=$1 AND state='releasing' ORDER BY sha256",
            )
            .bind(operation)
            .fetch_all(pool)
            .await
            .map_err(internal)?
            .into_iter()
            .map(|(sha256, size)| ObjectId {
                sha256,
                size: size as u64,
            })
            .collect();
            let repo = aq_delivery::source_checks::Repository {
                id: repository,
                generation: generation as u64,
            };
<<<<<<< HEAD
            if aq_delivery::offer_source::lfs::release(
                &rt.config.git_socket,
                repo,
                operation,
                &objects,
            )
            .await
            .is_err()
            {
=======
            let is_registered = match registered {
                Some(known) => known,
                None => *registered.insert(
                    crate::profiled_execution::git_grant::workspaces::extensions::registered::available(state)
                        .await,
                ),
            };
            let confirmed = if is_registered {
                crate::profiled_execution::git_grant::workspaces::extensions::registered::sweep(
                    state, repo, operation,
                )
                .await
                .is_ok()
            } else {
                aq_delivery::offer_source::lfs::release(
                    &rt.config.git_socket,
                    repo,
                    operation,
                    &objects,
                )
                .await
                .is_ok()
            };
            if !confirmed {
>>>>>>> refs/remotes/central/main
                tracing::warn!(%repository, %operation, "central LFS release deferred");
                continue;
            }
            let done = sqlx::query(
                "UPDATE lfs_object_releases SET state='released',seq=nextval('lfs_object_release_seq'),updated_at_ms=$2
                 WHERE operation_id=$1 AND state='releasing'",
            )
            .bind(operation)
            .bind(now)
            .execute(pool)
            .await
            .map_err(internal)?;
            released += done.rows_affected() as usize;
        }
    }
    Ok(released)
}
