//! Map the registered aq-git protocol to AQ's immutable workspace manifest.
use super::*;
use aq_delivery::source_checks::{commit_matches, repository_identity};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const MAX_INVENTORY: usize = 4 * 1024 * 1024 + 8192;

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
    tokio::time::timeout(Duration::from_secs(6), call)
        .await
        .map_err(|_| unavailable())?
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

pub(super) async fn available(state: &AppState) -> bool {
    reply(state, request(None, "capabilities", json!({})), 65536)
        .await
        .is_ok_and(|(features, _)| {
            features["git"]["historical_child_retention"] == "authorized_commit_v1"
        })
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
    let commit = oid(&descriptor.checkout_head);
    let mut params = json!({"commit":commit,"inventory_sha256":scope.inventory_sha256,
        "source":{"kind":"retention","retention_handle":scope.handle},"sha256":entry.sha256,"size":entry.size});
    if let Some(attempt) = attempt {
        params["attempt_id"] = json!(attempt);
    }
    let (header, reader) = reply(state, request(Some(repo), "lfs.read", params), 65536).await?;
    if !bound(&header, repo, &descriptor.checkout_head)
        || header["inventory_sha256"] != scope.inventory_sha256
        || header["sha256"] != entry.sha256
        || header["size"] != entry.size
        || header["encoding"] != "raw"
        || header["attempt_id"] != json!(attempt)
    {
        return Err(stale());
    }
    Ok(reader)
}
