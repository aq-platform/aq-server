//! Git LFS L9b: checkpoint custody through the registered aq-git's verified
//! source exchange (`git.lfs.source_exchange: "verified_range_v1"`).
//!
//! The worker no longer needs prior retention of a candidate it has not
//! pushed. It stages the frozen range first:
//!
//! 1. `PUT …/checkpoint/bundle?operation_id&binding_generation&base&head&transfer_id&size&sha256`
//!    with the raw Git bundle. The bundle advertises exactly
//!    `refs/aq-git/transfers/<transfer_id>` at `head` and has the range base
//!    as a prerequisite. The server checks the current range authority, the
//!    exact size and SHA-256 and the bundle header, writes the artifact
//!    manifest from its own state (repository identity, binding generation,
//!    range, transfer) and only then publishes both under aq-git's private
//!    `artifacts/incoming/<artifact_handle>`. One import per attempt,
//!    checkpoint operation and repository (`lfs_checkpoint_imports`) keeps
//!    its range, transfer and import operation for every retry.
//! 2. `POST …/checkpoint` with the range asks aq-git's
//!    `/<repository>/aq-lfs/candidate` to import the staged artifact under
//!    the import operation. aq-git verifies the bundle and every revision of
//!    the range, the base and reverted intermediate commits included, and
//!    lists the objects it does not hold verified.
//! 3. `PUT …/checkpoint/<sha256>?…&size` streams one listed object to
//!    `/<repository>/aq-lfs/objects/<sha256>`; aq-git checks its scope, size
//!    and SHA-256 before installing it.
//! 4. The worker repeats the `POST` until nothing is missing. aq-git then
//!    returns its import receipt with the range coverage, and the server
//!    records it with the custody receipt in one transaction.
//! 5. The worker pushes the accepted head to its task (or try) ref. The grant
//!    proxy forwards that push under the import's operation, attempt, binding
//!    generation and base, so aq-git's hook admits exactly that commit.
//!
//! Staging conveys no permission to publish: the push alone moves a ref, and
//! only with an accepted import. The incoming artifact is removed once the
//! import is accepted.
use super::*;
use aq_delivery::git_grant::source_exchange::{self as wire, Scope};
use axum::http::{Method, header};
use sqlx::{Row, postgres::PgRow};
use std::{
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::AsyncWriteExt;

/// A bounded aq-git response: the import receipt, a missing list or an error.
const RESPONSE_LIMIT: usize = 1024 * 1024;
/// aq-git refuses bundle headers beyond this size.
const HEADER_LIMIT: usize = 1024 * 1024;
/// aq-git refuses more prerequisites.
const MAX_PREREQUISITES: usize = 64;
const COLUMNS: &str = "import_operation_id,node_id,binding_generation,base,head,task_ref,try_ref,\
    transfer_id,artifact_handle,bundle_size,bundle_sha256,state,missing";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stage {
    operation_id: Uuid,
    binding_generation: u64,
    base: String,
    head: String,
    transfer_id: Uuid,
    size: u64,
    sha256: String,
}

/// The staged import of one attempt, checkpoint operation and repository.
#[derive(Clone, Debug)]
struct Import {
    operation: Uuid,
    node: Uuid,
    generation: u64,
    base: String,
    head: String,
    task_ref: String,
    try_ref: Option<String>,
    transfer: Uuid,
    artifact: Uuid,
    size: u64,
    sha256: String,
    state: String,
    missing: Vec<lfs::ObjectId>,
}

impl Import {
    fn from_row(row: &PgRow) -> Result<Self, AppError> {
        Ok(Self {
            operation: row.get("import_operation_id"),
            node: row.get("node_id"),
            generation: row.get::<i64, _>("binding_generation") as u64,
            base: row.get("base"),
            head: row.get("head"),
            task_ref: row.get("task_ref"),
            try_ref: row.get("try_ref"),
            transfer: row.get("transfer_id"),
            artifact: row.get("artifact_handle"),
            size: row.get::<i64, _>("bundle_size") as u64,
            sha256: row.get("bundle_sha256"),
            state: row.get("state"),
            missing: serde_json::from_value(row.get("missing")).map_err(|_| stale())?,
        })
    }

    /// What every exchange of this import, and the push, carries.
    fn scope(&self, attempt: Uuid) -> Scope {
        Scope {
            attempt,
            operation: self.operation,
            binding_generation: self.generation,
            base: self.base.clone(),
            task_ref: self.task_ref.clone(),
            try_ref: self.try_ref.clone(),
        }
    }

    /// Whether the current range authority still names this import's node,
    /// range and refs.
    fn granted(&self, authority: &Authority, node: Uuid) -> bool {
        self.node == node
            && self.generation == authority.repo.generation
            && self.base == authority.checkpoint.base
            && self.head == authority.checkpoint.head
            && self.task_ref == authority.checkpoint.task_ref
            && self.try_ref == try_ref(authority)
    }

    /// Whether `other` stages the same range from the same bundle.
    fn same_bundle(&self, other: &Import) -> bool {
        (self.node, self.generation, &self.base, &self.head)
            == (other.node, other.generation, &other.base, &other.head)
            && (&self.task_ref, &self.try_ref) == (&other.task_ref, &other.try_ref)
            && (self.transfer, self.size, &self.sha256)
                == (other.transfer, other.size, &other.sha256)
    }
}

/// A primary push may also name the attempt's try ref; aq-git binds the
/// accepted import to exactly the refs the push will carry.
fn try_ref(authority: &Authority) -> Option<String> {
    authority
        .primary
        .then(|| aq_delivery::git_grant::try_ref(authority.checkpoint.attempt_id))
        .flatten()
}

fn valid_range(range: &Range) -> Result<(), AppError> {
    if range.operation_id.is_nil()
        || !hex40(&range.base)
        || !hex40(&range.head)
        || range.base == range.head
    {
        return Err(AppError::BadRequest("invalid LFS checkpoint range".into()));
    }
    Ok(())
}

fn not_staged() -> AppError {
    AppError::Conflict(
        "Stage this checkpoint's Git bundle with PUT …/checkpoint/bundle and the same range before the missing-object exchange".into(),
    )
}

fn other_range() -> AppError {
    AppError::Conflict(
        "this LFS checkpoint operation already stages a different range, transfer or bundle for this repository"
            .into(),
    )
}

fn invalid_bundle() -> AppError {
    AppError::BadRequest(
        "checkpoint bundle must be a v2 Git bundle advertising exactly refs/aq-git/transfers/<transfer_id> at the range head, with the range base as a prerequisite".into(),
    )
}

async fn load(
    db: &mut PgConnection,
    (attempt, checkpoint, repository): (Uuid, Uuid, Uuid),
    lock: bool,
) -> Result<Option<Import>, AppError> {
    let lock = if lock { " FOR UPDATE" } else { "" };
    let row = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM lfs_checkpoint_imports
         WHERE attempt_id=$1 AND checkpoint_operation_id=$2 AND repository_id=$3{lock}"
    ))
    .bind(attempt)
    .bind(checkpoint)
    .bind(repository)
    .fetch_optional(db)
    .await
    .map_err(crate::error::db)?;
    row.as_ref().map(Import::from_row).transpose()
}

/// The current range authority and the import it staged.
async fn authorized(
    state: &AppState,
    node: &AuthenticatedNode,
    (attempt, repository): (Uuid, Uuid),
    range: &Range,
) -> Result<(Authority, Import), AppError> {
    valid_range(range)?;
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    let authority = Authority::locked(state, &mut tx, node, attempt, repository, range).await?;
    let key = (attempt, range.operation_id, repository);
    let import = load(&mut tx, key, false).await?.ok_or_else(not_staged)?;
    tx.commit().await.map_err(crate::error::db)?;
    if !import.granted(&authority, node.id()) {
        return Err(other_range());
    }
    if import.state == "staging" {
        return Err(not_staged());
    }
    Ok((authority, import))
}

fn git_http(state: &AppState) -> Result<&FsPath, AppError> {
    let delivery = state.config.delivery.as_ref().ok_or_else(unavailable)?;
    delivery.git_http_socket.as_deref().ok_or_else(unavailable)
}

/// The push limit the grant proxy forwards, and the transfer deadline.
async fn limits(state: &AppState) -> Result<(u64, tokio::time::Instant), AppError> {
    let (limits, _) = aq_role_settings::delivery_limits(&state.store.pool)
        .await
        .map_err(|_| unavailable())?;
    let deadline =
        tokio::time::Instant::now() + Duration::from_millis(limits.git_transfer_timeout_ms);
    Ok((limits.max_push_bytes, deadline))
}

fn staged_reply(request: &Stage) -> Value {
    json!({"operation_id":request.operation_id,"binding_generation":request.binding_generation,
        "base":request.base,"head":request.head,"transfer_id":request.transfer_id,
        "size":request.size,"sha256":request.sha256})
}

/// Stage the checkpoint's Git bundle for aq-git's candidate exchange.
pub(super) async fn stage(
    State(state): State<AppState>,
    Path((attempt, repository)): Path<(Uuid, Uuid)>,
    Query(request): Query<Stage>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, AppError> {
    let node = crate::worker_api::authenticate_context(&state, &headers).await?;
    let range = Range {
        operation_id: request.operation_id,
        binding_generation: request.binding_generation,
        base: request.base.clone(),
        head: request.head.clone(),
    };
    valid_range(&range)?;
    if request.transfer_id.is_nil() || !lfs::digest(&request.sha256) || request.size == 0 {
        return Err(AppError::BadRequest("invalid checkpoint bundle".into()));
    }
    if !registered::source_exchange(&state).await {
        return Err(AppError::Conflict(
            "the central Git service does not offer the verified LFS candidate exchange".into(),
        ));
    }
    let rt = state.source_retention.clone().ok_or_else(unavailable)?;
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    if request.size
        > crate::source_retention::limits(&mut tx)
            .await?
            .max_bundle_bytes
    {
        return Err(AppError::PayloadTooLarge(
            "checkpoint bundle exceeds the source bundle limit".into(),
        ));
    }
    let authority = Authority::locked(&state, &mut tx, &node, attempt, repository, &range).await?;
    let wanted = Import {
        operation: Uuid::new_v4(),
        node: node.id(),
        generation: authority.repo.generation,
        base: request.base.clone(),
        head: request.head.clone(),
        task_ref: authority.checkpoint.task_ref.clone(),
        try_ref: try_ref(&authority),
        transfer: request.transfer_id,
        artifact: Uuid::new_v4(),
        size: request.size,
        sha256: request.sha256.clone(),
        state: "staging".into(),
        missing: Vec::new(),
    };
    let key = (attempt, request.operation_id, repository);
    let import = reserve(&mut tx, key, &wanted).await?;
    tx.commit().await.map_err(crate::error::db)?;
    // A replay after a lost reply, or a concurrent identical upload that
    // finished first: the staged bytes are the exact bytes named here.
    if import.state != "staging" {
        return Ok(Json(staged_reply(&request)));
    }
    let _bulk = rt.bulk().acquire().await.map_err(|_| unavailable())?;
    let scratch = rt.config.staging_root.join(format!(
        "lfs-checkpoint-{}-{}",
        import.operation,
        Uuid::new_v4()
    ));
    let staged = async {
        let bundle = receive(&scratch, body, &import).await?;
        let prerequisites = prerequisites(&bundle, &import).await?;
        let identity = registered::identity(&state, authority.repo).await?;
        let manifest = manifest(key, &import, &identity, prerequisites)?;
        let publication = Publication {
            authority: &authority,
            import: &import,
            key,
            bundle: &bundle,
            manifest: &manifest,
        };
        publication.publish(&state, &rt, &node, &range).await
    }
    .await;
    // The verified local copy is private scratch whatever the outcome.
    let _ = tokio::fs::remove_dir_all(&scratch).await;
    staged?;
    Ok(Json(staged_reply(&request)))
}

/// Insert the import once; a replay or a concurrent identical request finds
/// the same row. A different range, transfer or bundle under the same
/// checkpoint operation and repository is refused.
async fn reserve(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    key: (Uuid, Uuid, Uuid),
    wanted: &Import,
) -> Result<Import, AppError> {
    let (attempt, checkpoint, repository) = key;
    let inserted = sqlx::query(
        "INSERT INTO lfs_checkpoint_imports(import_operation_id,attempt_id,checkpoint_operation_id,node_id,
           repository_id,binding_generation,base,head,task_ref,try_ref,transfer_id,artifact_handle,
           bundle_size,bundle_sha256,state)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,'staging')
         ON CONFLICT (attempt_id,checkpoint_operation_id,repository_id) DO NOTHING",
    )
    .bind(wanted.operation)
    .bind(attempt)
    .bind(checkpoint)
    .bind(wanted.node)
    .bind(repository)
    .bind(i64::try_from(wanted.generation).map_err(|_| stale())?)
    .bind(&wanted.base)
    .bind(&wanted.head)
    .bind(&wanted.task_ref)
    .bind(&wanted.try_ref)
    .bind(wanted.transfer)
    .bind(wanted.artifact)
    .bind(i64::try_from(wanted.size).map_err(|_| stale())?)
    .bind(&wanted.sha256)
    .execute(&mut **tx)
    .await;
    unique(inserted)?;
    let import = load(tx, key, true).await?.ok_or_else(stale)?;
    if import.same_bundle(wanted) {
        return Ok(import);
    }
    // Nothing was published yet (an earlier body failed verification or
    // was interrupted): the node may name its bundle again. Published or
    // accepted imports never change.
    if import.state != "staging" {
        return Err(other_range());
    }
    let replaced = sqlx::query(
        "UPDATE lfs_checkpoint_imports SET node_id=$2,binding_generation=$3,base=$4,head=$5,task_ref=$6,
           try_ref=$7,transfer_id=$8,bundle_size=$9,bundle_sha256=$10,missing='[]',updated_at=now()
         WHERE import_operation_id=$1 AND state='staging'",
    )
    .bind(import.operation)
    .bind(wanted.node)
    .bind(i64::try_from(wanted.generation).map_err(|_| stale())?)
    .bind(&wanted.base)
    .bind(&wanted.head)
    .bind(&wanted.task_ref)
    .bind(&wanted.try_ref)
    .bind(wanted.transfer)
    .bind(i64::try_from(wanted.size).map_err(|_| stale())?)
    .bind(&wanted.sha256)
    .execute(&mut **tx)
    .await;
    unique(replaced)?;
    load(tx, key, true).await?.ok_or_else(stale)
}

/// A transfer ID already bound to another checkpoint, repository or attempt.
fn unique(result: Result<sqlx::postgres::PgQueryResult, sqlx::Error>) -> Result<(), AppError> {
    match result {
        Ok(_) => Ok(()),
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("23505") => Err(other_range()),
        Err(e) => Err(crate::error::db(e)),
    }
}

/// Write the body to private scratch, verifying its exact size and SHA-256.
async fn receive(scratch: &FsPath, body: Body, import: &Import) -> Result<PathBuf, AppError> {
    use std::os::unix::fs::PermissionsExt;
    let io = |_| unavailable();
    tokio::fs::create_dir_all(scratch).await.map_err(io)?;
    tokio::fs::set_permissions(scratch, std::fs::Permissions::from_mode(0o700))
        .await
        .map_err(io)?;
    let path = scratch.join("objects.bundle");
    let mut file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .await
        .map_err(io)?;
    let invalid =
        || AppError::BadRequest("checkpoint bundle failed size or SHA-256 verification".into());
    let mut body = body.into_data_stream();
    let mut left = import.size;
    let mut hasher = Sha256::new();
    while let Some(chunk) = tokio::time::timeout(lfs::OBJECT_IDLE, body.next())
        .await
        .map_err(|_| invalid())?
    {
        let chunk = chunk.map_err(|_| invalid())?;
        left = left.checked_sub(chunk.len() as u64).ok_or_else(invalid)?;
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(io)?;
    }
    if left != 0 || format!("{:x}", hasher.finalize()) != import.sha256 {
        return Err(invalid());
    }
    file.sync_all().await.map_err(io)?;
    Ok(path)
}

/// The bundle's prerequisites, after checking that its header is exactly
/// what aq-git imports for this range: one ref, the transfer ref at `head`,
/// and the range base among at most 64 distinct prerequisites.
async fn prerequisites(bundle: &FsPath, import: &Import) -> Result<Vec<String>, AppError> {
    use tokio::io::AsyncReadExt;
    let file = tokio::fs::File::open(bundle)
        .await
        .map_err(|_| unavailable())?;
    let mut header = Vec::new();
    file.take(HEADER_LIMIT as u64 + 1)
        .read_to_end(&mut header)
        .await
        .map_err(|_| unavailable())?;
    let end = header
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or_else(invalid_bundle)?;
    let text = std::str::from_utf8(&header[..end + 1]).map_err(|_| invalid_bundle())?;
    parse_header(text, import)
}

fn parse_header(text: &str, import: &Import) -> Result<Vec<String>, AppError> {
    let mut lines = text.lines();
    if lines.next() != Some("# v2 git bundle") {
        return Err(invalid_bundle());
    }
    let mut prerequisites = BTreeSet::new();
    let mut refs = Vec::new();
    for line in lines {
        if line.len() > 16384 {
            return Err(invalid_bundle());
        }
        if let Some(rest) = line.strip_prefix('-') {
            let oid = rest.split_once(' ').map_or(rest, |(oid, _)| oid);
            if !hex40(oid) || !prerequisites.insert(oid.to_owned()) {
                return Err(invalid_bundle());
            }
        } else {
            let (oid, name) = line.split_once(' ').ok_or_else(invalid_bundle)?;
            refs.push((oid, name));
        }
    }
    let reference = format!("refs/aq-git/transfers/{}", import.transfer);
    if refs != [(import.head.as_str(), reference.as_str())]
        || !prerequisites.contains(&import.base)
        || prerequisites.len() > MAX_PREREQUISITES
    {
        return Err(invalid_bundle());
    }
    Ok(prerequisites.into_iter().collect())
}

/// The artifact manifest aq-git imports, derived from trusted state only:
/// the node supplies nothing but the transfer ID and bundle bytes it named.
fn manifest(
    (attempt, checkpoint, repository): (Uuid, Uuid, Uuid),
    import: &Import,
    identity: &str,
    prerequisites: Vec<String>,
) -> Result<Vec<u8>, AppError> {
    let oid = registered::oid;
    let prerequisites: Vec<Value> = prerequisites.iter().map(|p| oid(p)).collect();
    serde_json::to_vec(&json!({
        "format_version":1,"repository_id":repository,"repository_identity":identity,
        "binding_generation":import.generation,"transfer_id":import.transfer,"object_format":"sha1",
        "base":oid(&import.base),"source":oid(&import.head),"prerequisites":prerequisites,
        "bundle_size":import.size,"bundle_sha256":import.sha256,
        "producer_installation_id":import.node,"reference_only":false,
        "caller_correlation":{"attempt_id":attempt,"checkpoint_operation_id":checkpoint,
            "import_operation_id":import.operation}
    }))
    .map_err(|_| AppError::Internal)
}

struct Publication<'a> {
    authority: &'a Authority,
    import: &'a Import,
    key: (Uuid, Uuid, Uuid),
    bundle: &'a FsPath,
    manifest: &'a [u8],
}

impl Publication<'_> {
    /// Recheck the range authority after the transfer, then publish the
    /// verified artifact under aq-git's incoming area once, while holding
    /// the import row: a concurrent identical request waits and finds it.
    async fn publish(
        &self,
        state: &AppState,
        rt: &crate::source_retention::Runtime,
        node: &AuthenticatedNode,
        range: &Range,
    ) -> Result<(), AppError> {
        let (attempt, _, repository) = self.key;
        let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
        let current = Authority::locked(state, &mut tx, node, attempt, repository, range).await?;
        if current != *self.authority {
            return Err(stale());
        }
        let row = load(&mut tx, self.key, true).await?.ok_or_else(stale)?;
        // A concurrent request named another bundle meanwhile.
        if row.operation != self.import.operation || !row.same_bundle(self.import) {
            return Err(stale());
        }
        if row.state == "staging" {
            let incoming = rt
                .config
                .git_root
                .join("artifacts/incoming")
                .join(self.import.artifact.to_string());
            self.install(&incoming).await?;
            sqlx::query(
                "UPDATE lfs_checkpoint_imports SET state='staged',updated_at=now()
                 WHERE import_operation_id=$1 AND state='staging'",
            )
            .bind(self.import.operation)
            .execute(&mut *tx)
            .await
            .map_err(crate::error::db)?;
        }
        tx.commit().await.map_err(crate::error::db)
    }

    async fn install(&self, incoming: &FsPath) -> Result<(), AppError> {
        use std::os::unix::fs::PermissionsExt;
        let io = |_| unavailable();
        if tokio::fs::try_exists(incoming).await.map_err(io)? {
            // Published before a restart lost the state change: it must be
            // this exact artifact.
            let existing = tokio::fs::read(incoming.join("manifest.json"))
                .await
                .map_err(io)?;
            let (digest, size) =
                aq_delivery::artifact_files::digest(&incoming.join("objects.bundle"))
                    .await
                    .map_err(io)?;
            if existing != self.manifest
                || (digest, size) != (self.import.sha256.clone(), self.import.size)
            {
                return Err(stale());
            }
            return Ok(());
        }
        let scratch = self.bundle.parent().ok_or_else(stale)?;
        let artifact = scratch.join("artifact");
        tokio::fs::create_dir(&artifact).await.map_err(io)?;
        tokio::fs::set_permissions(&artifact, std::fs::Permissions::from_mode(0o700))
            .await
            .map_err(io)?;
        let mut file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(artifact.join("manifest.json"))
            .await
            .map_err(io)?;
        file.write_all(self.manifest).await.map_err(io)?;
        file.sync_all().await.map_err(io)?;
        tokio::fs::rename(self.bundle, artifact.join("objects.bundle"))
            .await
            .map_err(io)?;
        let parent = incoming.parent().ok_or_else(stale)?;
        tokio::fs::create_dir_all(parent).await.map_err(io)?;
        // Atomic rename only: deployments place private staging on the same
        // filesystem as aq-git's state, as source transfers already require.
        tokio::fs::rename(&artifact, incoming).await.map_err(io)?;
        tokio::fs::File::open(parent)
            .await
            .map_err(io)?
            .sync_all()
            .await
            .map_err(io)
    }
}

/// aq-git's answer to one candidate request.
enum Candidate {
    /// The verified range lacks these objects; the operation stays pending.
    Missing(Vec<lfs::ObjectId>),
    /// The import receipt, range coverage included.
    Accepted(Value),
}

/// One bounded aq-git response: status, whether it is JSON, and its bytes.
async fn read(
    response: aq_delivery::git_grant::Served,
    deadline: tokio::time::Instant,
) -> Result<(u16, bool, Vec<u8>), AppError> {
    let status = response.status().as_u16();
    let json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"application/json"));
    let body = Body::new(response.into_body());
    let bytes = tokio::time::timeout_at(deadline, axum::body::to_bytes(body, RESPONSE_LIMIT))
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())?;
    Ok((status, json, bytes.to_vec()))
}

/// aq-git's error code of a plain-text refusal (`aq-git: <code>: <message>`).
fn error_code(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?.strip_prefix("aq-git: ")?;
    text.split_once(':').map(|(code, _)| code)
}

/// A refused exchange, named for the worker. The staged import, the pushed
/// work and any earlier receipt are kept.
fn refusal(authority: &Authority, status: u16, bytes: &[u8]) -> AppError {
    let code = error_code(bytes).unwrap_or_default();
    let range = format!(
        "Repository {} binding generation {} checkpoint {}..{} (operation {})",
        authority.repo.id,
        authority.repo.generation,
        authority.checkpoint.base,
        authority.checkpoint.head,
        authority.checkpoint.operation_id
    );
    match (status, code) {
        (_, "binding_conflict" | "binding_generation_mismatch") => generation_problem(authority),
        (403, _) | (_, "lfs_scope_denied") => unauthorized(),
        (_, "idempotency_conflict") => other_range(),
        (_, "prerequisite_missing") => AppError::WorkspaceSource(format!(
            "{range}: central Git lacks a prerequisite of the staged bundle. Stage a bundle whose prerequisites are central commits, such as the range base, and retry."
        )),
        (
            _,
            "invalid_artifact"
            | "artifact_digest_mismatch"
            | "invalid_submodules"
            | "unsupported_feature"
            | "lfs_pointer_invalid"
            | "lfs_pointer_inconsistent"
            | "invalid_path",
        ) => AppError::WorkspaceSource(format!(
            "{range}: central Git refused the staged candidate ({code}). Fix the committed range and checkpoint again under a new operation."
        )),
        (413, _) | (_, "limit_exceeded") => AppError::PayloadTooLarge(format!(
            "{range}: the candidate exceeds a central Git limit"
        )),
        _ => unavailable(),
    }
}

/// Ask aq-git to import the staged artifact as the exact candidate range.
async fn candidate(
    state: &AppState,
    authority: &Authority,
    import: &Import,
) -> Result<Candidate, AppError> {
    let attempt = authority.checkpoint.attempt_id;
    let repository = authority.repo.id;
    let (max_push_bytes, deadline) = limits(state).await?;
    let body = serde_json::to_vec(&json!({
        "artifact_handle":import.artifact,"source":registered::oid(&import.head)
    }))
    .map_err(|_| AppError::Internal)?;
    let headers = [
        ("content-type", "application/json".to_owned()),
        ("content-length", body.len().to_string()),
    ];
    let response = wire::send(
        git_http(state)?,
        (repository, "candidate"),
        Method::POST,
        (&import.scope(attempt), max_push_bytes),
        &headers,
        Body::from(body),
        deadline,
    )
    .await
    .map_err(|_| unavailable())?;
    let (status, json, bytes) = read(response, deadline).await?;
    interpret(authority, import, (status, json, &bytes))
}

/// Judge aq-git's candidate reply against the import's exact scope.
fn interpret(
    authority: &Authority,
    import: &Import,
    (status, json, bytes): (u16, bool, &[u8]),
) -> Result<Candidate, AppError> {
    let attempt = authority.checkpoint.attempt_id;
    let repository = authority.repo.id;
    if !json {
        return Err(refusal(authority, status, bytes));
    }
    let envelope: Value = serde_json::from_slice(bytes).map_err(|_| unavailable())?;
    let operation = json!(import.operation.to_string());
    if envelope["request_id"] != operation || envelope["operation_id"] != operation {
        return Err(unavailable());
    }
    let identity = |value: &Value| {
        value["attempt_id"] == json!(attempt)
            && value["repository_id"] == json!(repository)
            && value["binding_generation"] == import.generation
            && value["operation_id"] == operation
            && value["base"] == registered::oid(&import.base)
            && value["source"] == registered::oid(&import.head)
    };
    match (status, envelope["ok"].as_bool()) {
        (200, Some(true)) => {
            let receipt = envelope["result"].clone();
            let transfer = json!(import.transfer);
            if !identity(&receipt)
                || receipt["transfer_id"] != transfer
                || receipt["retention_handle"] != transfer
            {
                return Err(unavailable());
            }
            Ok(Candidate::Accepted(receipt))
        }
        (409, Some(false)) if envelope["error"]["code"] == "lfs_object_unavailable" => {
            let details = &envelope["error"]["details"];
            if !identity(details) {
                return Err(unavailable());
            }
            let missing: Vec<lfs::ObjectId> =
                serde_json::from_value(details["missing"].clone()).map_err(|_| unavailable())?;
            let mut seen = BTreeSet::new();
            if missing.is_empty()
                || !missing
                    .iter()
                    .all(|o| lfs::digest(&o.sha256) && seen.insert(&o.sha256))
            {
                return Err(unavailable());
            }
            Ok(Candidate::Missing(missing))
        }
        _ => Err(refusal(authority, status, bytes)),
    }
}

/// The missing-object exchange of a staged range against aq-git.
pub(super) async fn negotiate(
    state: &AppState,
    node: &AuthenticatedNode,
    (attempt, repository): (Uuid, Uuid),
    range: &Range,
) -> Result<Json<Value>, AppError> {
    let (authority, import) = authorized(state, node, (attempt, repository), range).await?;
    // Accepted earlier (a replay after a lost reply): its receipt is durable.
    if import.state == "accepted" {
        return Ok(Json(json!({"missing":[]})));
    }
    let fence = custody::fence(&state.store.pool).await?;
    match candidate(state, &authority, &import).await? {
        Candidate::Missing(missing) => {
            remember(state, &import, &missing).await?;
            Ok(Json(json!({"missing":missing})))
        }
        Candidate::Accepted(receipt) => {
            let accepted = Acceptance {
                authority: &authority,
                import: &import,
                receipt: &receipt,
            };
            accepted.record(state, node, range, fence).await?;
            accepted.release_staging(state).await;
            Ok(Json(json!({"missing":[]})))
        }
    }
}

/// Keep every object aq-git listed for this import: the custody receipt
/// names them once the range is accepted.
async fn remember(
    state: &AppState,
    import: &Import,
    missing: &[lfs::ObjectId],
) -> Result<(), AppError> {
    let mut all: BTreeSet<lfs::ObjectId> = import.missing.iter().cloned().collect();
    all.extend(missing.iter().cloned());
    let all: Vec<_> = all.into_iter().collect();
    sqlx::query(
        "UPDATE lfs_checkpoint_imports SET missing=(
            SELECT COALESCE(jsonb_agg(DISTINCT o ORDER BY o),'[]'::jsonb)
            FROM jsonb_array_elements(missing || $2::jsonb) o),updated_at=now()
         WHERE import_operation_id=$1",
    )
    .bind(import.operation)
    .bind(serde_json::to_value(&all).map_err(|_| AppError::Internal)?)
    .execute(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    Ok(())
}

struct Acceptance<'a> {
    authority: &'a Authority,
    import: &'a Import,
    receipt: &'a Value,
}

impl Acceptance<'_> {
    /// Record aq-git's import receipt and the custody receipt together,
    /// after rechecking the range authority. A replay records nothing new.
    async fn record(
        &self,
        state: &AppState,
        node: &AuthenticatedNode,
        range: &Range,
        fence: custody::Fence,
    ) -> Result<(), AppError> {
        let repo = self.authority.repo;
        // The custody receipt names every object aq-git listed during the
        // exchange and, with the registered inventory protocol, every object
        // of the accepted head. aq-git's own transfer retention holds the
        // complete range coverage it reports (`receipt.lfs`), reverted
        // intermediate objects included.
        let mut objects: BTreeSet<lfs::ObjectId> = self.import.missing.iter().cloned().collect();
        if self.receipt.get("lfs").is_some_and(|l| !l.is_null())
            && registered::available(state).await
        {
            let (_, head) = registered::inventory(state, repo, &self.import.head).await?;
            objects.extend(
                head.into_iter()
                    .map(|(sha256, size)| lfs::ObjectId { sha256, size }),
            );
        }
        let objects: Vec<_> = objects.into_iter().collect();
        let attempt = self.authority.checkpoint.attempt_id;
        let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
        let current = Authority::locked(state, &mut tx, node, attempt, repo.id, range).await?;
        if current != *self.authority {
            return Err(stale());
        }
        let key = (attempt, range.operation_id, repo.id);
        let row = load(&mut tx, key, true).await?.ok_or_else(stale)?;
        if row.operation != self.import.operation {
            return Err(stale());
        }
        self.authority
            .receipt(Some(self.import.operation), &objects)
            .record_in(&mut tx, fence, now(state)?)
            .await?;
        if row.state != "accepted" {
            sqlx::query(
                "UPDATE lfs_checkpoint_imports SET state='accepted',receipt=$2,accepted_at_ms=$3,
                   updated_at=now() WHERE import_operation_id=$1",
            )
            .bind(self.import.operation)
            .bind(self.receipt)
            .bind(i64::try_from(now(state)?).map_err(|_| stale())?)
            .execute(&mut *tx)
            .await
            .map_err(crate::error::db)?;
        }
        tx.commit().await.map_err(crate::error::db)
    }

    /// aq-git holds the accepted range under its transfer retention; the
    /// incoming artifact is no longer needed. A failed removal is retried
    /// by the source retention sweep.
    async fn release_staging(&self, state: &AppState) {
        if let Err(error) = release_staging(state, self.import.operation).await {
            tracing::warn!(operation = %self.import.operation, ?error, "LFS checkpoint staging release deferred");
        }
    }
}

/// Remove an import's incoming artifact once it is accepted (or abandoned)
/// and record that it is gone.
pub(crate) async fn release_staging(state: &AppState, operation: Uuid) -> Result<(), AppError> {
    let rt = state.source_retention.as_ref().ok_or_else(unavailable)?;
    let artifact: Option<Uuid> = sqlx::query_scalar(
        "SELECT artifact_handle FROM lfs_checkpoint_imports
         WHERE import_operation_id=$1 AND NOT staging_released",
    )
    .bind(operation)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    let Some(artifact) = artifact else {
        return Ok(());
    };
    let incoming = rt
        .config
        .git_root
        .join("artifacts/incoming")
        .join(artifact.to_string());
    match tokio::fs::remove_dir_all(&incoming).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(unavailable()),
    }
    sqlx::query("UPDATE lfs_checkpoint_imports SET staging_released=TRUE,updated_at=now() WHERE import_operation_id=$1")
        .bind(operation)
        .execute(&state.store.pool)
        .await
        .map_err(crate::error::db)?;
    Ok(())
}

/// Release incoming artifacts nobody needs any more: those of accepted
/// imports whose release failed earlier, and staged ranges of attempts that
/// no longer hold their task once the incomplete-transfer TTL passed. Then
/// release finished imports' transfer handles ([`release_handles`]).
pub(crate) async fn sweep_staging(state: &AppState) -> Result<usize, AppError> {
    let rt = state.source_retention.as_ref().ok_or_else(unavailable)?;
    let ttl = i64::try_from(rt.config.incomplete_ttl_secs).unwrap_or(i64::MAX);
    let operations: Vec<Uuid> = sqlx::query_scalar(
        "SELECT i.import_operation_id FROM lfs_checkpoint_imports i JOIN execution_attempts a USING(attempt_id)
         WHERE NOT i.staging_released AND (i.state='accepted'
           OR (NOT a.holds_task AND i.updated_at < now()-($1::bigint * interval '1 second')))
         ORDER BY i.updated_at,i.import_operation_id LIMIT 64",
    )
    .bind(ttl)
    .fetch_all(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    for operation in &operations {
        release_staging(state, *operation).await?;
    }
    Ok(operations.len() + release_handles(state).await?)
}

/// Release aq-git's transfer retention handle of every accepted import whose
/// checkpoint custody receipt finished (its task passed the retention age)
/// and that no live backup reference still names. A pushed task branch
/// keeps its own LFS bytes in aq-git while it points at the accepted head.
/// An already released handle (a lost reply) is the same outcome.
async fn release_handles(state: &AppState) -> Result<usize, AppError> {
    let rows: Vec<(Uuid, Uuid, Uuid, i64)> = sqlx::query_as(
        "SELECT i.import_operation_id,i.repository_id,i.transfer_id,i.binding_generation
         FROM lfs_checkpoint_imports i JOIN lfs_source_receipts r
           ON r.kind='checkpoint' AND r.attempt_id=i.attempt_id AND r.repository_id=i.repository_id
          AND r.operation_id=i.checkpoint_operation_id
         WHERE i.state='accepted' AND i.handle_released_at_ms IS NULL AND r.released_at_ms IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM lfs_backup_references b
                          WHERE b.receipt_id=r.receipt_id AND b.released_at_ms IS NULL)
         ORDER BY i.accepted_at_ms,i.import_operation_id LIMIT 64",
    )
    .fetch_all(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    let mut released = 0;
    for (operation, repository, transfer, generation) in rows {
        let repo = Repository {
            id: repository,
            generation: generation as u64,
        };
        let reason = "AQ checkpoint custody finished";
        if let Err(error) = registered::release(state, repo, transfer, Uuid::new_v4(), reason).await
        {
            tracing::warn!(%operation, ?error, "LFS checkpoint transfer release deferred");
            continue;
        }
        sqlx::query(
            "UPDATE lfs_checkpoint_imports SET handle_released_at_ms=$2,updated_at=now()
             WHERE import_operation_id=$1",
        )
        .bind(operation)
        .bind(i64::try_from(now(state)?).map_err(|_| stale())?)
        .execute(&state.store.pool)
        .await
        .map_err(crate::error::db)?;
        released += 1;
    }
    Ok(released)
}

/// Running size and SHA-256 of an object body as it is forwarded.
struct Tally {
    left: u64,
    hasher: Sha256,
}

/// Stream one listed object of a staged range to aq-git.
pub(super) async fn upload(
    state: &AppState,
    node: &AuthenticatedNode,
    (attempt, repository): (Uuid, Uuid),
    range: &Range,
    (sha256, size): (String, u64),
    body: Body,
) -> Result<Json<lfs::ObjectId>, AppError> {
    use futures_util::StreamExt as _;
    if !lfs::digest(&sha256) || size == 0 {
        return Err(AppError::BadRequest("invalid LFS object".into()));
    }
    let (authority, import) = authorized(state, node, (attempt, repository), range).await?;
    let (max_push_bytes, deadline) = limits(state).await?;
    let invalid = || AppError::BadRequest("LFS upload failed size or SHA-256 verification".into());
    let tally = Arc::new(Mutex::new(Tally {
        left: size,
        hasher: Sha256::new(),
    }));
    let counted = tally.clone();
    let stream = body.into_data_stream().map(move |chunk| {
        let chunk = chunk?;
        let mut tally = counted.lock().unwrap_or_else(|e| e.into_inner());
        tally.left = (tally.left)
            .checked_sub(chunk.len() as u64)
            .ok_or_else(|| axum::Error::new("LFS upload exceeds its declared size"))?;
        tally.hasher.update(&chunk);
        Ok::<_, axum::Error>(chunk)
    });
    let headers = [
        ("content-type", "application/octet-stream".to_owned()),
        ("content-length", size.to_string()),
        ("aq-lfs-source", import.head.clone()),
        ("aq-lfs-size", size.to_string()),
    ];
    let response = wire::send(
        git_http(state)?,
        (repository, &format!("objects/{sha256}")),
        Method::PUT,
        (&import.scope(attempt), max_push_bytes),
        &headers,
        Body::from_stream(stream),
        deadline,
    )
    .await;
    let (left, digest) = {
        let tally = tally.lock().unwrap_or_else(|e| e.into_inner());
        (tally.left, format!("{:x}", tally.hasher.clone().finalize()))
    };
    // The bytes the node sent are judged here, whatever aq-git answered.
    if left != 0 || digest != sha256 {
        return Err(invalid());
    }
    let (status, json, bytes) = read(response.map_err(|_| unavailable())?, deadline).await?;
    match status {
        200 if json => {}
        422 => return Err(invalid()),
        _ => return Err(refusal(&authority, status, &bytes)),
    }
    let verified: Value = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
    let object = lfs::ObjectId { sha256, size };
    if !confirms(&verified, (attempt, repository), &import, &object) {
        return Err(unavailable());
    }
    Ok(Json(object))
}

/// Whether aq-git's upload answer confirms exactly this import's scope and
/// object.
fn confirms(
    verified: &Value,
    (attempt, repository): (Uuid, Uuid),
    import: &Import,
    object: &lfs::ObjectId,
) -> bool {
    verified["attempt_id"] == json!(attempt)
        && verified["repository_id"] == json!(repository)
        && verified["binding_generation"] == import.generation
        && verified["operation_id"] == json!(import.operation)
        && verified["base"] == registered::oid(&import.base)
        && verified["source"] == registered::oid(&import.head)
        && verified["sha256"] == object.sha256
        && verified["size"] == object.size
}

/// A pushed range is covered only by aq-git's accepted import of exactly
/// that range under the checkpoint operation, recorded with its custody
/// receipt. aq-git's receive hook refused any other LFS push already; this
/// keeps the acknowledgement on the same evidence.
pub(super) async fn covered(
    state: &AppState,
    authority: &Authority,
    tx: Option<&mut sqlx::Transaction<'_, sqlx::Postgres>>,
) -> Result<(), AppError> {
    let query = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lfs_checkpoint_imports i JOIN lfs_source_receipts r
           ON r.kind='checkpoint' AND r.attempt_id=i.attempt_id AND r.repository_id=i.repository_id
          AND r.operation_id=i.checkpoint_operation_id AND r.head=i.head AND r.base=i.base
         WHERE i.attempt_id=$1 AND i.repository_id=$2 AND i.checkpoint_operation_id=$3
           AND i.binding_generation=$4 AND i.base=$5 AND i.head=$6 AND i.task_ref=$7
           AND i.state='accepted')",
    )
    .bind(authority.checkpoint.attempt_id)
    .bind(authority.repo.id)
    .bind(authority.checkpoint.operation_id)
    .bind(i64::try_from(authority.repo.generation).map_err(|_| stale())?)
    .bind(&authority.checkpoint.base)
    .bind(&authority.checkpoint.head)
    .bind(&authority.checkpoint.task_ref);
    let accepted: bool = match tx {
        Some(tx) => query.fetch_one(&mut **tx).await,
        None => query.fetch_one(&state.store.pool).await,
    }
    .map_err(crate::error::db)?;
    if accepted {
        return Ok(());
    }
    Err(AppError::WorkspaceSource(format!(
        "Repository {} binding generation {} checkpoint {}..{}: central Git has not accepted an LFS candidate of this range for checkpoint operation {}. Stage the checkpoint bundle, repeat the missing-object exchange until nothing is missing, push the accepted head and retry.",
        authority.repo.id,
        authority.repo.generation,
        authority.checkpoint.base,
        authority.checkpoint.head,
        authority.checkpoint.operation_id
    )))
}

#[cfg(test)]
mod tests;
