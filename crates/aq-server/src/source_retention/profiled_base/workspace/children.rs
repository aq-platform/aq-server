//! Independent child export ownership. The SQL association survives project
//! revisions and the Git journal replays a partially completed reservation.
use super::*;
use aq_delivery::source_checks::{Repository, hex40, repository_identity, retention_holds};
use serde::Deserialize;
use sqlx::{FromRow, PgConnection, Row, postgres::PgRow};

mod release;
pub(crate) use release::{collect, reconcile};

const OWNER: &str = "aq.workspace-base-v1";

#[derive(Clone, Copy)]
pub(crate) struct Parent<'a> {
    pub project: Uuid,
    pub task: Uuid,
    pub repository: Repository,
    pub commit: &'a str,
}

#[derive(Debug, Clone)]
pub(crate) struct Pin {
    pub export_id: Uuid,
    repository_id: Uuid,
    binding_generation: i64,
    commit_oid: String,
    logical_identity: String,
    pin_id: Uuid,
    source_handle: Uuid,
    export_receipt: Option<Value>,
}

impl FromRow<'_, PgRow> for Pin {
    fn from_row(row: &PgRow) -> sqlx::Result<Self> {
        Ok(Self {
            export_id: row.try_get("export_id")?,
            repository_id: row.try_get("repository_id")?,
            binding_generation: row.try_get("binding_generation")?,
            commit_oid: row.try_get("commit_oid")?,
            logical_identity: row.try_get("logical_identity")?,
            pin_id: row.try_get("pin_id")?,
            source_handle: row.try_get("source_handle")?,
            export_receipt: row.try_get("export_receipt")?,
        })
    }
}

impl Pin {
    pub(crate) fn repository(&self) -> Repository {
        Repository {
            id: self.repository_id,
            generation: self.binding_generation as u64,
        }
    }

    pub(crate) fn commit(&self) -> &str {
        &self.commit_oid
    }

    fn export_request(&self) -> Value {
        let object = oid(self.commit());
        json!({
            "protocol_version":1, "request_id":self.export_id, "operation_id":self.export_id,
            "repository_id":self.repository_id,"expected_binding_generation": self.binding_generation,
            "operation":"artifact.export","deadline_ms":30000,
            "params":{"source":object,"base":object,"retention_handle":self.pin_id,
                "confirmed_prerequisites":[],"reference_only":false,"caller_correlation":{"owner":OWNER}}
        })
    }

    fn verify_receipt(&self, receipt: &Value, max: u64) -> Result<GitManifest> {
        let manifest: GitManifest =
            serde_json::from_value(receipt["manifest"].clone()).map_err(|_| refused())?;
        if manifest.repository_id != self.repository_id.to_string()
            || manifest.repository_identity != self.logical_identity
            || manifest.binding_generation != self.binding_generation as u64
            || manifest.caller_correlation != json!({"owner":OWNER})
            || !manifest.is_full_base(&object(self.commit()), max)
            || !matches_export_response(&manifest, receipt, self.export_id)?
        {
            return Err(refused());
        }
        Ok(manifest)
    }
}

fn oid(commit: &str) -> Value {
    json!({"algorithm":"sha1","hex":commit})
}

fn object(commit: &str) -> ObjectId {
    ObjectId {
        algorithm: ObjectAlgorithm::Sha1,
        hex: commit.to_owned(),
    }
}

async fn read(rt: &Runtime, repo: Repository, operation: &str, params: Value) -> Result<Value> {
    aq_delivery::offer_source::read(&rt.config.git_socket, repo, operation, params)
        .await
        .map_err(|_| refused())
}

pub(crate) async fn inspect_handle(rt: &Runtime, repo: Repository, handle: Uuid) -> Result<Value> {
    read(
        rt,
        repo,
        "retention.inspect",
        json!({"handle_id":handle,"limit":1}),
    )
    .await
}

async fn covers(rt: &Runtime, repo: Repository, handle: Uuid, commit: &str) -> bool {
    let Ok(record) = inspect_handle(rt, repo, handle).await else {
        return false;
    };
    if retention_holds(&record, handle, repo, commit) {
        return true;
    }
    let Some(refs) = record["refs"].as_array() else {
        return false;
    };
    for reference in refs {
        let Some(head) = reference["oid"].as_str().filter(|head| hex40(head)) else {
            continue;
        };
        if retention_holds(&record, handle, repo, head)
            && read(
                rt,
                repo,
                "contains",
                json!({"ancestor":oid(commit),"descendant":oid(head)}),
            )
            .await
            .is_ok_and(|result| result["contains"] == true)
        {
            return true;
        }
    }
    false
}

/// Only explicit custody belonging to this registered project's binding is a
/// candidate, even when the requested object is present in the central pool.
async fn historical(
    state: &AppState,
    rt: &Runtime,
    project: Uuid,
    repo: Repository,
    commit: &str,
) -> Result<(String, Uuid)> {
    let info = read(rt, repo, "repo.show", json!({})).await?;
    let identity = repository_identity(&info, repo.id, repo.generation).ok_or_else(refused)?;
    let mut candidates: Vec<Uuid> = sqlx::query_scalar(
        "SELECT retention_handle FROM profiled_main_syncs
         WHERE project_id=$1 AND repository_id=$2 AND binding_generation=$3
         ORDER BY (head=$4) DESC,synced_at_ms DESC LIMIT 8",
    )
    .bind(project)
    .bind(repo.id)
    .bind(repo.generation as i64)
    .bind(commit)
    .fetch_all(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    if let Ok(policy) =
        crate::profiled_execution::config::effective::record(state, &state.store.pool, project)
            .await
        && policy.enabled
        && !candidates.contains(&policy.retention_handle)
    {
        candidates.push(policy.retention_handle);
    }
    for handle in candidates {
        if covers(rt, repo, handle, commit).await {
            return Ok((identity, handle));
        }
    }
    Err(refused())
}

type Link = crate::profiled_execution::git_grant::workspaces::extensions::Submodule;

/// Which child commit a parent commit owns at a path: the one its tree
/// records, or (Git submodules M9) the authorized delivered commit C that an
/// approved pin transition mounts while the tree still records the old pin.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Role<'a> {
    Gitlink,
    Delivered(&'a str),
}

impl<'a> Role<'a> {
    fn name(self) -> &'static str {
        match self {
            Self::Gitlink => "gitlink",
            Self::Delivered(_) => "delivered",
        }
    }

    fn commit(self, link: &'a Link) -> &'a str {
        match self {
            Self::Gitlink => &link.gitlink_oid,
            Self::Delivered(commit) => commit,
        }
    }
}

pub(crate) async fn retained(
    db: &mut PgConnection,
    parent: Parent<'_>,
    child_project: Uuid,
    child: Repository,
    link: &Link,
    declaration: Option<&str>,
) -> Result<Pin> {
    retained_as(
        db,
        parent,
        child_project,
        child,
        link,
        declaration,
        Role::Gitlink,
    )
    .await
}

pub(crate) async fn retained_as(
    db: &mut PgConnection,
    parent: Parent<'_>,
    child_project: Uuid,
    child: Repository,
    link: &Link,
    declaration: Option<&str>,
    role: Role<'_>,
) -> Result<Pin> {
    if link.parent_repository_id != parent.repository.id || link.parent_commit != parent.commit {
        return Err(refused());
    }
    let row = sqlx::query(
        "SELECT d.child_project_id,d.modules_blob_oid,d.declaration_sha256,p.*
         FROM source_child_dependencies d JOIN source_child_pins p USING(export_id)
         WHERE (d.parent_project_id,d.task_id,d.parent_repository_id,d.parent_binding_generation,d.parent_oid,d.path,d.role)
              = ($1,$2,$3,$4,$5,$6,$7) AND p.release_intent IS NULL",
    )
    .bind(parent.project)
    .bind(parent.task)
    .bind(parent.repository.id)
    .bind(parent.repository.generation as i64)
    .bind(parent.commit)
    .bind(&link.path)
    .bind(role.name())
    .fetch_optional(db)
    .await
    .map_err(crate::error::db)?
    .ok_or_else(refused)?;
    let pin = Pin::from_row(&row).map_err(crate::error::db)?;
    let recorded: &str = row
        .try_get("declaration_sha256")
        .map_err(crate::error::db)?;
    if row
        .try_get::<Uuid, _>("child_project_id")
        .map_err(crate::error::db)?
        != child_project
        || row
            .try_get::<&str, _>("modules_blob_oid")
            .map_err(crate::error::db)?
            != link.modules_blob_oid
        || declaration.is_some_and(|value| value != recorded)
        || pin.repository() != child
        || pin.commit() != role.commit(link)
    {
        return Err(refused());
    }
    Ok(pin)
}

/// Git submodules M9b: the receipt aq-git requires for an authorized pin
/// update. The parent commit's `delivered` dependency at `path` names one
/// active child pin of exactly the child repository, generation and commit
/// C; its `pin_id` is the completed `repo.retain_commit` operation whose
/// handle retains C. A released pin, another child, generation, commit or
/// metadata identity never qualifies, and the handle must still hold C in
/// central aq-git. The protected delivery evidence stays a separate proof.
pub(crate) async fn delivered_receipt(
    state: &AppState,
    parent: Parent<'_>,
    (path, modules_blob_oid): (&str, &str),
    child_project: Uuid,
    child: Repository,
    delivered: &str,
) -> Result<Uuid> {
    let row = sqlx::query(
        "SELECT d.child_project_id,d.modules_blob_oid,p.*
         FROM source_child_dependencies d JOIN source_child_pins p USING(export_id)
         WHERE (d.parent_project_id,d.task_id,d.parent_repository_id,d.parent_binding_generation,d.parent_oid,d.path,d.role)
              = ($1,$2,$3,$4,$5,$6,'delivered') AND p.release_intent IS NULL",
    )
    .bind(parent.project)
    .bind(parent.task)
    .bind(parent.repository.id)
    .bind(parent.repository.generation as i64)
    .bind(parent.commit)
    .bind(path)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(crate::error::db)?
    .ok_or_else(refused)?;
    let pin = Pin::from_row(&row).map_err(crate::error::db)?;
    if row
        .try_get::<Uuid, _>("child_project_id")
        .map_err(crate::error::db)?
        != child_project
        || row
            .try_get::<&str, _>("modules_blob_oid")
            .map_err(crate::error::db)?
            != modules_blob_oid
        || pin.repository() != child
        || pin.commit() != delivered
        || pin.export_receipt.is_none()
    {
        return Err(refused());
    }
    let rt = runtime(state)?;
    let record = inspect_handle(&rt, child, pin.pin_id).await?;
    if !retention_holds(&record, pin.pin_id, child, delivered) {
        return Err(refused());
    }
    Ok(pin.pin_id)
}

#[allow(clippy::too_many_arguments)]
async fn reserve_child(
    state: &AppState,
    rt: &Runtime,
    parent: Parent<'_>,
    child_project: Uuid,
    child: Repository,
    link: &Link,
    declaration: &str,
    role: Role<'_>,
) -> Result<Pin> {
    let pool = &state.store.pool;
    let commit = role.commit(link);
    let read_sql =
        "SELECT * FROM source_child_pins WHERE repository_id=$1 AND binding_generation=$2
        AND commit_oid=$3 AND release_intent IS NULL";
    let existing = sqlx::query_as::<_, Pin>(read_sql)
        .bind(child.id)
        .bind(child.generation as i64)
        .bind(commit)
        .fetch_optional(pool)
        .await
        .map_err(crate::error::db)?;
    let candidate = if existing.is_none() {
        Some(historical(state, rt, child_project, child, commit).await?)
    } else {
        None
    };
    let mut tx = pool.begin().await.map_err(crate::error::db)?;
    if let Some((identity, source_handle)) = candidate {
        sqlx::query(
            "INSERT INTO source_child_pins (export_id,repository_id,binding_generation,commit_oid,
             logical_identity,pin_id,source_handle) VALUES ($1,$2,$3,$4,$5,$6,$7)
             ON CONFLICT (repository_id,binding_generation,commit_oid) WHERE release_intent IS NULL DO NOTHING",
        )
        .bind(Uuid::new_v4()).bind(child.id).bind(child.generation as i64).bind(commit)
        .bind(identity).bind(Uuid::new_v4()).bind(source_handle)
        .execute(&mut *tx).await.map_err(crate::error::db)?;
    }
    let pin: Pin = sqlx::query_as(&format!("{read_sql} FOR UPDATE"))
        .bind(child.id)
        .bind(child.generation as i64)
        .bind(commit)
        .fetch_optional(&mut *tx)
        .await
        .map_err(crate::error::db)?
        .ok_or_else(refused)?;
    sqlx::query(
        "INSERT INTO source_child_dependencies (parent_project_id,task_id,parent_repository_id,
         parent_binding_generation,parent_oid,path,modules_blob_oid,child_project_id,declaration_sha256,export_id,role)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT DO NOTHING",
    )
    .bind(parent.project).bind(parent.task).bind(parent.repository.id)
    .bind(parent.repository.generation as i64).bind(parent.commit)
    .bind(&link.path).bind(&link.modules_blob_oid).bind(child_project).bind(declaration)
    .bind(pin.export_id).bind(role.name()).execute(&mut *tx).await.map_err(crate::error::db)?;
    let pin = retained_as(
        &mut tx,
        parent,
        child_project,
        child,
        link,
        Some(declaration),
        role,
    )
    .await?;
    tx.commit().await.map_err(crate::error::db)?;
    Ok(pin)
}

#[derive(Deserialize)]
struct ExactRetention {
    repository_id: Uuid,
    repository_identity: String,
    binding_generation: u64,
    commit: ObjectId,
    retention_handle: Uuid,
}

pub(crate) async fn retain(
    state: &AppState,
    parent: Parent<'_>,
    child_project: Uuid,
    child: Repository,
    link: &Link,
    declaration: &str,
) -> Result<Pin> {
    retain_as(
        state,
        parent,
        child_project,
        child,
        link,
        declaration,
        Role::Gitlink,
    )
    .await
}

pub(crate) async fn retain_as(
    state: &AppState,
    parent: Parent<'_>,
    child_project: Uuid,
    child: Repository,
    link: &Link,
    declaration: &str,
    role: Role<'_>,
) -> Result<Pin> {
    let rt = runtime(state)?;
    let mut pin = reserve_child(
        state,
        &rt,
        parent,
        child_project,
        child,
        link,
        declaration,
        role,
    )
    .await?;
    let mut owner =
        crate::profiled_execution::source_exports::orphans::own_operation(state, pin.export_id)
            .await?;
    pin = load(&mut *owner, pin.export_id).await?;
    if pin.export_receipt.is_none() {
        let operation = pin.pin_id;
        let request = json!({
            "protocol_version":1,"request_id":operation,"operation_id":operation,
            "operation":"repo.retain_commit","repository_id":child.id,
            "expected_binding_generation":child.generation,"deadline_ms":30000,
            "params":{"repository_identity":pin.logical_identity,"commit":oid(pin.commit()),
                "retention_handle":pin.source_handle}
        });
        let receipt: ExactRetention = serde_json::from_value(
            exchange(&rt, &request, MAX_RETENTION, Duration::from_secs(35)).await?,
        )
        .map_err(|_| refused())?;
        let record = inspect_handle(&rt, child, operation).await?;
        if receipt.repository_id != child.id
            || receipt.binding_generation != child.generation
            || receipt.repository_identity != pin.logical_identity
            || receipt.commit != object(pin.commit())
            || receipt.retention_handle != operation
            || !retention_holds(&record, operation, child, pin.commit())
        {
            return Err(refused());
        }
        // The first export of this child revision needs its tracked objects.
        use crate::profiled_execution::git_grant::workspaces::extensions::registered;
        registered::prepare(
            state,
            registered::Custody {
                repo: child,
                head: pin.commit(),
                handle: operation,
                operation: pin.export_id,
                upstream: registered::Upstream::Followed(child_project),
            },
        )
        .await?;
        let receipt = exchange(
            &rt,
            &pin.export_request(),
            MAX_MANIFEST,
            Duration::from_secs(35),
        )
        .await?;
        let max = limits(&mut owner).await?.max_bundle_bytes;
        pin.verify_receipt(&receipt, max)?;
        sqlx::query("UPDATE source_child_pins SET export_receipt=$2 WHERE export_id=$1 AND release_intent IS NULL AND export_receipt IS NULL")
            .bind(pin.export_id).bind(&receipt).execute(&mut *owner).await.map_err(crate::error::db)?;
        pin.export_receipt = Some(receipt);
    }
    owner.commit().await.map_err(crate::error::db)?;
    verify(state, &pin).await?;
    Ok(pin)
}

async fn bundle_limit(state: &AppState) -> Result<u64> {
    let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
    Ok(limits(&mut conn).await?.max_bundle_bytes)
}

pub(crate) async fn verify(state: &AppState, pin: &Pin) -> Result<()> {
    let rt = runtime(state)?;
    let max = bundle_limit(state).await?;
    let receipt = pin.export_receipt.as_ref().ok_or_else(refused)?;
    let manifest = pin.verify_receipt(receipt, max)?;
    let journal = read(
        &rt,
        pin.repository(),
        "operation.show",
        json!({"target_operation_id":pin.export_id}),
    )
    .await?;
    let request = pin.export_request();
    if journal["id"] != json!(pin.export_id)
        || journal["status"] != "complete"
        || journal["error"] != Value::Null
        || journal["payload"]["operation"] != request["operation"]
        || journal["payload"]["repository_id"] != request["repository_id"]
        || journal["payload"]["expected_binding_generation"]
            != request["expected_binding_generation"]
        || journal["payload"]["params"] != request["params"]
        || journal["result"] != *receipt
    {
        return Err(refused());
    }
    let active = inspect_handle(&rt, pin.repository(), pin.export_id).await?;
    verify_active(pin, &active)?;
    let root = rt.config.git_root.clone();
    let operation = pin.export_id;
    let slot = file_slot()?;
    let work = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let root = Installation::open(&root).map_err(|_| refused())?;
        if manifest.producer_installation_id != root.id().map_err(|_| refused())?.to_string() {
            return Err(refused());
        }
        let directory = root.artifact(operation).map_err(|_| refused())?;
        let bytes = directory.manifest(MAX_MANIFEST).map_err(|_| refused())?;
        let actual: GitManifest = serde_json::from_slice(&bytes).map_err(|_| refused())?;
        if canonical(&manifest)? != canonical(&actual)? {
            return Err(refused());
        }
        directory.verify_bundle(&manifest).map_err(|_| refused())?;
        Ok(())
    });
    tokio::time::timeout(Duration::from_secs(25), work)
        .await
        .map_err(|_| pending())?
        .map_err(|_| pending())?
}

fn verify_active(pin: &Pin, active: &Value) -> Result<()> {
    if !retention_holds(active, pin.export_id, pin.repository(), pin.commit())
        || !RetentionRecord(active).matches_ref(pin.export_id, pin.commit())
        || !RetentionRecord(active).active_transfer()
    {
        return Err(refused());
    }
    Ok(())
}

pub(crate) async fn chunk(
    state: &AppState,
    pin: &Pin,
    offset: u64,
) -> Result<(u64, String, Vec<u8>)> {
    if !offset.is_multiple_of(CHUNK) {
        return Err(refused());
    }
    let rt = runtime(state)?;
    let repo = pin.repository();
    let active = inspect_handle(&rt, repo, pin.export_id).await?;
    verify_active(pin, &active)?;
    let max = bundle_limit(state).await?;
    let manifest = pin.verify_receipt(pin.export_receipt.as_ref().ok_or_else(refused)?, max)?;
    let result = read_chunk(
        rt.config.git_root.clone(),
        repo.id,
        repo.generation,
        object(pin.commit()),
        pin.export_id,
        max,
        offset,
    )
    .await?
    .ok_or_else(refused)?;
    if manifest.bundle_size != result.0 || manifest.bundle_sha256.as_deref() != Some(&result.1) {
        return Err(refused());
    }
    Ok(result)
}

pub(crate) async fn load<'a>(db: impl sqlx::PgExecutor<'a>, handle: Uuid) -> Result<Pin> {
    sqlx::query_as("SELECT * FROM source_child_pins WHERE export_id=$1 AND release_intent IS NULL")
        .bind(handle)
        .fetch_optional(db)
        .await
        .map_err(crate::error::db)?
        .ok_or_else(refused)
}

/// The live retention handle of the task's unpublished `parent.commit`: a
/// retained source transfer, or the transfer of an accepted Git LFS checkpoint
/// import. A delivery grant pushes its result to the task ref through that
/// import and records no source transfer. A lease neither records (AQ's own
/// merge of main into a returned branch) gets a handle of its own.
pub(crate) async fn parent_handle(state: &AppState, parent: Parent<'_>) -> Result<Uuid> {
    let recorded: Option<Uuid> = sqlx::query_scalar(
        "SELECT handle FROM (
           SELECT t.artifact_id AS handle,t.created_at FROM source_transfers t
             JOIN execution_attempts a USING(attempt_id)
             LEFT JOIN source_retention_releases r USING(transfer_id)
            WHERE a.task_id=$1 AND t.repository_id=$2 AND t.state='retained' AND r.request IS NULL
              AND t.receipt->>'binding_generation'=$3 AND t.receipt#>>'{source,hex}'=$4
           UNION ALL
           SELECT i.transfer_id,i.created_at FROM lfs_checkpoint_imports i
             JOIN execution_attempts a USING(attempt_id)
            WHERE a.task_id=$1 AND i.repository_id=$2 AND i.state='accepted'
              AND i.handle_released_at_ms IS NULL AND i.binding_generation::text=$3 AND i.head=$4
         ) held ORDER BY created_at DESC LIMIT 1",
    )
    .bind(parent.task)
    .bind(parent.repository.id)
    .bind(parent.repository.generation.to_string())
    .bind(parent.commit)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    let handle = match recorded {
        Some(handle) => handle,
        None => release::hold_lease(state, parent).await?,
    };
    let rt = runtime(state)?;
    let inspected = inspect_handle(&rt, parent.repository, handle).await?;
    if !retention_holds(&inspected, handle, parent.repository, parent.commit) {
        return Err(refused());
    }
    Ok(handle)
}

impl Pin {
    pub(crate) fn evidence(&self) -> Result<Value> {
        let receipt = self.export_receipt.as_ref().ok_or_else(refused)?;
        Ok(json!({
            "retention_handle":self.export_id,"checkout_head":self.commit_oid,
            "bundle_sha256":receipt["manifest"]["bundle_sha256"],
            "lfs":receipt["lfs"]
        }))
    }
}

pub(crate) async fn has_dependencies(state: &AppState, parent: Parent<'_>) -> Result<bool> {
    #[cfg(feature = "test-support")]
    if state
        .store
        .fixture_profile
        .is_some_and(|version| version < 315)
    {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM source_child_dependencies
         WHERE (parent_project_id,task_id,parent_repository_id,parent_binding_generation,parent_oid)
             = ($1,$2,$3,$4,$5))",
    )
    .bind(parent.project)
    .bind(parent.task)
    .bind(parent.repository.id)
    .bind(parent.repository.generation as i64)
    .bind(parent.commit)
    .fetch_one(&state.store.pool)
    .await
    .map_err(crate::error::db)
}
