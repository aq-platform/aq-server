//! Map the registered aq-git protocol to AQ's immutable workspace manifest.
use super::*;
use aq_delivery::source_checks::{commit_matches, repository_identity};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const MAX_INVENTORY: usize = 4 * 1024 * 1024 + 8192;

mod hydrate;
#[cfg(feature = "test-support")]
pub(crate) use hydrate::fetch_with_inventory;
pub(crate) use hydrate::{Custody, Upstream, prepare, prepare_checkpoint};

pub(super) fn oid(head: &str) -> Value {
    json!({"algorithm":"sha1","hex":head})
}

fn request(repo: Option<Repository>, operation: &str, params: Value) -> Value {
    let mut value = json!({
        "protocol_version":1,"request_id":Uuid::new_v4(),"operation":operation,
        "params":params,"deadline_ms":5000
    });
    if let Some(repo) = repo {
        value["repository_id"] = json!(repo.id);
        value["expected_binding_generation"] = json!(repo.generation);
    }
    value
}

type Reader = BufReader<tokio::net::UnixStream>;

async fn reply(
    state: &AppState,
    request: Value,
    limit: usize,
) -> Result<(Value, Reader), AppError> {
    reply_within(state, request, limit, Duration::from_secs(6)).await
}

/// A retention or sweep mutation can wait for repository coordination and
/// a connectivity check, so it gets the aq-git deadline it states.
const MUTATION: Duration = Duration::from_secs(30);

async fn reply_within(
    state: &AppState,
    request: Value,
    limit: usize,
    within: Duration,
) -> Result<(Value, Reader), AppError> {
    let call = async {
        let mut socket = tokio::net::UnixStream::connect(command_socket(state)?)
            .await
            .map_err(|_| unavailable())?;
        let mut bytes = serde_json::to_vec(&request).map_err(|_| stale())?;
        bytes.push(b'\n');
        socket.write_all(&bytes).await.map_err(|_| unavailable())?;
        // One request per connection. Half-close so aq-git drains the framed
        // response and ends the raw object stream after the declared bytes.
        socket.shutdown().await.map_err(|_| unavailable())?;
        let mut reader = BufReader::new(socket);
        let mut frame = Vec::new();
        (&mut reader)
            .take((limit + 1) as u64)
            .read_until(b'\n', &mut frame)
            .await
            .map_err(|_| unavailable())?;
        if frame.len() > limit || frame.last() != Some(&b'\n') {
            return Err(unavailable());
        }
        let response: Value = serde_json::from_slice(&frame).map_err(|_| stale())?;
        if !aq_delivery::source_transport::successful_reply(&response, &request["request_id"]) {
            return Err(unavailable());
        }
        Ok((response["result"].clone(), reader))
    };
    tokio::time::timeout(within, call)
        .await
        .map_err(|_| unavailable())?
}

fn mutation(repo: Repository, operation: &str, operation_id: Uuid, params: Value) -> Value {
    let mut value = request(Some(repo), operation, params);
    value["operation_id"] = json!(operation_id);
    value["deadline_ms"] = json!(MUTATION.as_millis() as u64 - 1000);
    value
}

async fn query(
    state: &AppState,
    repo: Repository,
    operation: &str,
    params: Value,
) -> Result<Value, AppError> {
    Ok(
        reply(state, request(Some(repo), operation, params), MAX_INVENTORY)
            .await?
            .0,
    )
}

fn bound(value: &Value, repo: Repository, head: &str) -> bool {
    value["repository_id"] == json!(repo.id)
        && value["binding_generation"] == repo.generation
        && value["commit"] == oid(head)
}

/// Whether the trusted aq-git advertises the registered source protocol.
/// Only then does LFS custody use `lfs.inventory`, `lfs.read` and handles.
pub(crate) async fn available(state: &AppState) -> bool {
    reply(state, request(None, "capabilities", json!({})), 65536)
        .await
        .is_ok_and(|(features, _)| {
            features["git"]["historical_child_retention"] == "authorized_commit_v1"
        })
}

/// Whether the trusted aq-git serves the verified LFS candidate exchange on
/// its Git HTTP socket (`git.lfs.source_exchange: "verified_range_v1"`).
/// Only then do checkpoints stage a bundle and use `/aq-lfs/candidate`.
pub(crate) async fn source_exchange(state: &AppState) -> bool {
    reply(state, request(None, "capabilities", json!({})), 65536)
        .await
        .is_ok_and(|(features, _)| features["git"]["lfs"]["source_exchange"] == "verified_range_v1")
}

/// The central binding's repository identity for the exact generation.
pub(crate) async fn identity(state: &AppState, repo: Repository) -> Result<String, AppError> {
    let info = query(state, repo, "repo.show", json!({})).await?;
    repository_identity(&info, repo.id, repo.generation).ok_or_else(stale)
}

pub(super) async fn supplement(
    state: &AppState,
    repo: Repository,
    head: &str,
    mut inspected: Value,
) -> Result<Value, AppError> {
    if inspected.get("source_inventory_v1").is_some() || !commit_matches(&inspected, head) {
        return Ok(inspected);
    }
    if !available(state).await {
        return Ok(inspected);
    }
    let info = query(state, repo, "repo.show", json!({})).await?;
    let identity = repository_identity(&info, repo.id, repo.generation).ok_or_else(stale)?;
    let revision = query(state, repo, "submodules", json!({"commit":oid(head)}))
        .await.map_err(|_| AppError::WorkspaceSource(format!(
            "Repository {} revision {head} has unavailable or invalid submodule metadata. Check the committed tree and .gitmodules in aq-git and retry.", repo.id
        )))?;
    if !bound(&revision, repo, head) || revision["repository_identity"] != identity {
        return Err(stale());
    }
    let entries = revision["entries"].as_array().ok_or_else(stale)?;
    if entries.len() > MAX_WORKSPACES {
        return Err(stale());
    }
    let (modules, children) = if entries.is_empty() {
        (Value::Null, Vec::new())
    } else {
        let blob = revision["gitmodules_blob"]["hex"]
            .as_str()
            .filter(|blob| hex40(blob))
            .ok_or_else(stale)?;
        if revision["gitmodules_blob"] != oid(blob) {
            return Err(stale());
        }
        let bytes = aq_delivery::offer_source::blob(
            command_socket(state)?,
            repo,
            head,
            ".gitmodules",
            super::super::submodules::MAX_MODULES_BYTES as u64,
        )
        .await
        .map_err(|_| stale())?;
        let aq_delivery::offer_source::Blob::Content(bytes) = bytes else {
            return Err(stale());
        };
        let text = String::from_utf8(bytes).map_err(|_| stale())?;
        let children = entries.iter().map(|entry| {
            let path = entry["path"].as_str().filter(|name| path(name)).ok_or_else(stale)?;
            let gitlink = entry["oid"]["hex"].as_str().filter(|oid| hex40(oid)).ok_or_else(stale)?;
            if entry["oid"] != oid(gitlink) { return Err(stale()) }
            Ok(json!({"submodule_v1":Submodule{
                parent_repository_id:repo.id,parent_commit:head.into(),modules_blob_oid:blob.into(),
                path:path.into(),gitlink_oid:gitlink.into(),
            }}))
        }).collect::<Result<Vec<_>, AppError>>()?;
        (json!({"blob_oid":blob,"text":text}), children)
    };
    let lfs = if info["feature_profile"] == "no_attributes_v1" {
        None
    } else {
        let inventory = assets(state, repo, head).await?;
        if inventory.manifest.entries.is_empty() {
            None
        } else {
            if inventory.tree != inspected["tree"] {
                return Err(stale());
            }
            Some(inventory.descriptor())
        }
    };
    if !children.is_empty() || lfs.is_some() {
        inspected["source_inventory_v1"] = json!({
            "repository_id":repo.id,"binding_generation":repo.generation,"checkout_head":head,
            "submodules":children,"modules_v1":modules,"lfs_v1":lfs
        });
    }
    inspected["registered_source_v1"] = json!(true);
    Ok(inspected)
}

pub(super) struct Assets {
    pub manifest: Manifest,
    pub bytes: Vec<u8>,
    pub inventory_digest: String,
    tree: Value,
}

impl Assets {
    pub fn descriptor(&self) -> Lfs {
        Lfs {
            repository_id: self.manifest.repository_id,
            binding_generation: self.manifest.binding_generation,
            checkout_head: self.manifest.checkout_head.clone(),
            manifest_sha256: aq_admission::Digest::of(&self.bytes).as_str().to_owned(),
            manifest_size: self.bytes.len() as u64,
        }
    }
}

/// The peer inventory digest includes raw paths and typed Git IDs. The public
/// AQ manifest separately hashes the exact bytes sent to the worker.
pub(super) async fn assets(
    state: &AppState,
    repo: Repository,
    head: &str,
) -> Result<Assets, AppError> {
    let mut value = query(state, repo, "lfs.inventory", json!({"commit":oid(head)})).await
        .map_err(|_| AppError::WorkspaceSource(format!(
            "Repository {} revision {head} has unavailable LFS inventory. Restore the exact commit and its Git LFS support in aq-git and retry.", repo.id
        )))?;
    if !bound(&value, repo, head) {
        return Err(stale());
    }
    let inventory_digest = value
        .as_object_mut()
        .ok_or_else(stale)?
        .remove("inventory_sha256")
        .and_then(|digest| digest.as_str().map(str::to_owned))
        .ok_or_else(stale)?;
    value.sort_all_objects();
    let canonical = serde_json::to_vec(&value).map_err(|_| stale())?;
    if aq_admission::Digest::of(&canonical).as_str() != inventory_digest {
        return Err(stale());
    }
    let entries = value["entries"]
        .as_array()
        .ok_or_else(stale)?
        .iter()
        .map(|item| {
            let path = item["path"]["value"]
                .as_str()
                .filter(|name| path(name))
                .ok_or_else(stale)?;
            let blob_oid = item["blob_oid"]["hex"]
                .as_str()
                .filter(|hex| hex40(hex))
                .ok_or_else(stale)?;
            if item["path"]["encoding"] != "utf8" || item["blob_oid"] != oid(blob_oid) {
                return Err(stale());
            }
            Ok(Entry {
                path: path.into(),
                mode: item["mode"].as_str().ok_or_else(stale)?.into(),
                blob_oid: blob_oid.into(),
                sha256: item["sha256"].as_str().ok_or_else(stale)?.into(),
                size: item["size"].as_u64().ok_or_else(stale)?,
            })
        })
        .collect::<Result<_, AppError>>()?;
    let manifest = Manifest {
        repository_id: repo.id,
        binding_generation: repo.generation,
        checkout_head: head.into(),
        entries,
    };
    let bytes = serde_json::to_vec(&manifest).map_err(|_| stale())?;
    let assets = Assets {
        manifest,
        bytes,
        inventory_digest,
        tree: value["tree"].clone(),
    };
    if !assets.manifest.entries.is_empty() {
        verify_manifest(&assets.descriptor(), &assets.bytes)?;
    }
    Ok(assets)
}

pub(super) async fn open_object(
    state: &AppState,
    descriptor: &Lfs,
    scope: &AssetScope,
    attempt: Option<Uuid>,
    entry: &Entry,
) -> Result<Reader, AppError> {
    let repo = Repository {
        id: descriptor.repository_id,
        generation: descriptor.binding_generation,
    };
    let object = Retained {
        head: &descriptor.checkout_head,
        inventory_sha256: &scope.inventory_sha256,
        handle: scope.handle,
    };
    read(state, repo, &object, attempt, &entry.sha256, entry.size).await
}

/// One exact revision read under one live retention handle.
pub(crate) struct Retained<'a> {
    pub head: &'a str,
    pub inventory_sha256: &'a str,
    pub handle: Uuid,
}

/// Open one object of the exact retained revision. aq-git verifies the
/// handle, revision, inventory digest, SHA-256 and size, and the durable
/// object's length and digest, before it sends the header; the caller still
/// verifies the raw bytes that follow.
pub(crate) async fn read(
    state: &AppState,
    repo: Repository,
    object: &Retained<'_>,
    attempt: Option<Uuid>,
    sha256: &str,
    size: u64,
) -> Result<Reader, AppError> {
    let mut params = json!({"commit":oid(object.head),"inventory_sha256":object.inventory_sha256,
        "source":{"kind":"retention","retention_handle":object.handle},"sha256":sha256,"size":size});
    if let Some(attempt) = attempt {
        params["attempt_id"] = json!(attempt);
    }
    let (header, reader) = reply(state, request(Some(repo), "lfs.read", params), 65536).await?;
    if !bound(&header, repo, object.head)
        || header["inventory_sha256"] != object.inventory_sha256
        || header["sha256"] != sha256
        || header["size"] != size
        || header["encoding"] != "raw"
        || header["attempt_id"] != json!(attempt)
    {
        return Err(stale());
    }
    Ok(reader)
}

/// The verified inventory digest and object list of one exact revision.
pub(crate) async fn inventory(
    state: &AppState,
    repo: Repository,
    head: &str,
) -> Result<(String, BTreeMap<String, u64>), AppError> {
    let assets = assets(state, repo, head).await?;
    let mut objects = BTreeMap::new();
    for entry in assets.manifest.entries {
        objects.insert(entry.sha256, entry.size);
    }
    Ok((assets.inventory_digest, objects))
}

fn hex_oid(value: &Value) -> Option<String> {
    let hex = value["hex"].as_str()?;
    (value["algorithm"] == "sha1"
        && hex.len() == 40
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| hex.to_owned())
}

/// The parents of one exact commit, from aq-git's `inspect` query.
pub(crate) async fn parents(
    state: &AppState,
    repo: Repository,
    commit: &str,
) -> Result<Vec<String>, AppError> {
    let info = query(state, repo, "inspect", json!({"oid":oid(commit)})).await?;
    if info["oid"] != oid(commit) {
        return Err(stale());
    }
    info["parents"]
        .as_array()
        .ok_or_else(stale)?
        .iter()
        .map(|parent| hex_oid(parent).ok_or_else(stale))
        .collect()
}

/// Whether `ancestor` is `descendant` or one of its ancestors (`contains`).
pub(crate) async fn contains(
    state: &AppState,
    repo: Repository,
    ancestor: &str,
    descendant: &str,
) -> Result<bool, AppError> {
    let answer = query(
        state,
        repo,
        "contains",
        json!({"ancestor":oid(ancestor),"descendant":oid(descendant)}),
    )
    .await?;
    answer["contains"].as_bool().ok_or_else(stale)
}

/// Retain `head` under a new handle that a live `source` handle covers.
/// Each consumer releases its own handle; a replay of `operation` returns
/// the same handle. Nested gitlinks are refused by aq-git.
pub(crate) async fn pin(
    state: &AppState,
    repo: Repository,
    head: &str,
    source: Uuid,
    operation: Uuid,
) -> Result<Uuid, AppError> {
    let info = query(state, repo, "repo.show", json!({})).await?;
    let identity = repository_identity(&info, repo.id, repo.generation).ok_or_else(stale)?;
    let params =
        json!({"repository_identity":identity,"commit":oid(head),"retention_handle":source});
    let call = mutation(repo, "repo.retain_commit", operation, params);
    let (pinned, _) = reply_within(state, call, 65536, MUTATION).await?;
    if !bound(&pinned, repo, head)
        || pinned["repository_identity"] != identity
        || pinned["retention_handle"] != json!(operation)
    {
        return Err(stale());
    }
    Ok(operation)
}

/// Release a handle this server created. A handle already released, for
/// example by a replay after a lost reply, is the same outcome.
pub(crate) async fn release(
    state: &AppState,
    repo: Repository,
    handle: Uuid,
    operation: Uuid,
    reason: &str,
) -> Result<(), AppError> {
    let record = query(
        state,
        repo,
        "retention.inspect",
        json!({"handle_id":handle}),
    )
    .await?;
    if record["id"] != json!(handle)
        || record["repository_id"] != json!(repo.id)
        || record["binding_generation"] != repo.generation
    {
        return Err(stale());
    }
    if record["state"] == "released" {
        return Ok(());
    }
    let params = json!({"handle_id":handle,"expected_generation":record["generation"],
        "refs":record["refs"],"reason":reason});
    let call = mutation(repo, "retention.release", operation, params);
    let (released, _) = reply_within(state, call, 65536, MUTATION).await?;
    if released["id"] != json!(handle) || released["state"] != "released" {
        return Err(stale());
    }
    Ok(())
}

/// Delete central LFS bytes that no live retention handle covers. Returns
/// the number of objects aq-git removed.
pub(crate) async fn sweep(
    state: &AppState,
    repo: Repository,
    operation: Uuid,
) -> Result<u64, AppError> {
    let call = mutation(repo, "maintenance", operation, json!({"kind":"lfs"}));
    let (swept, _) = reply_within(state, call, 65536, MUTATION).await?;
    if swept["kind"] != "lfs" {
        return Err(stale());
    }
    swept["removed_objects"].as_u64().ok_or_else(stale)
}
