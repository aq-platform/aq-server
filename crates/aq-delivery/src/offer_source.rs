//! First-offer source reads and export identity.
use crate::Result;
use serde::Serialize;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

const MAX_FRAME: usize = 262_144;

pub mod lfs;

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("source Git socket unavailable")]
    Unreachable,
    #[error("source Git read busy")]
    Busy,
    #[error("source Git read failed")]
    Failed,
}

/// Read a fixed public source observation through the central aq-git socket.
pub async fn read(
    socket: &Path,
    repository: crate::source_checks::Repository,
    operation: &str,
    params: Value,
) -> std::result::Result<Value, ReadError> {
    match query(socket, repository, operation, params, MAX_FRAME).await? {
        Ok(result) => Ok(result),
        Err(_) => Err(ReadError::Failed),
    }
}

/// One answer, or aq-git's non-retryable refusal, through the central socket.
/// A retryable refusal is retried once and then reported `Busy`.
async fn query(
    socket: &Path,
    repository: crate::source_checks::Repository,
    operation: &str,
    params: Value,
    max_frame: usize,
) -> std::result::Result<std::result::Result<Value, crate::GitError>, ReadError> {
    let id = format!("profiled-source-{}", Uuid::new_v4());
    let request = json!({"protocol_version":1,"request_id":id,"operation":operation,"repository_id":repository.id,"expected_binding_generation":repository.generation,"params":params,"deadline_ms":5000});
    let exchange = || async {
        let mut socket = tokio::net::UnixStream::connect(socket)
            .await
            .map_err(|_| ReadError::Unreachable)?;
        let mut request = serde_json::to_vec(&request).map_err(|_| ReadError::Failed)?;
        request.push(b'\n');
        socket
            .write_all(&request)
            .await
            .map_err(|_| ReadError::Failed)?;
        let mut frame = Vec::new();
        BufReader::new(socket)
            .take((max_frame + 1) as u64)
            .read_until(b'\n', &mut frame)
            .await
            .map_err(|_| ReadError::Failed)?;
        if frame.len() > max_frame || frame.last() != Some(&b'\n') {
            return Err(ReadError::Failed);
        }
        let value: Value = serde_json::from_slice(&frame).map_err(|_| ReadError::Failed)?;
        let id = Value::String(id.clone());
        if crate::source_transport::successful_reply(&value, &id) {
            return value
                .get("result")
                .cloned()
                .map(Ok)
                .ok_or(ReadError::Failed);
        }
        if value["protocol_version"] != 1
            || value["request_id"] != id
            || value["ok"] != false
            || value.get("result").is_some()
        {
            return Err(ReadError::Failed);
        }
        let error = serde_json::from_value::<crate::GitError>(value["error"].clone())
            .map_err(|_| ReadError::Failed)?;
        if error.retryable_candidate() {
            return Err(ReadError::Busy);
        }
        Ok(Err(error))
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        match exchange().await {
            Err(ReadError::Busy) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                exchange().await
            }
            result => result,
        }
    })
    .await
    .map_err(|_| ReadError::Failed)?
}

/// The largest file aq-git's `blob` query returns (1 MiB).
pub const BLOB_MAX_BYTES: u64 = 1024 * 1024;
/// A `blob` answer's frame: the file in base64 plus its envelope.
const BLOB_MAX_FRAME: usize = (BLOB_MAX_BYTES as usize).div_ceil(3) * 4 + 4096;

/// One regular file at an exact commit, as aq-git's `blob` query answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blob {
    Content(Vec<u8>),
    /// The commit has no regular file at that path.
    Missing,
    /// The file is larger than the `max_bytes` asked for; no content is read.
    TooLarge {
        size: Option<u64>,
    },
}

/// Read the file at `path` in `commit` (a full SHA-1) through aq-git's `blob`
/// query, at most `max_bytes` (1 to [`BLOB_MAX_BYTES`]) of it.
pub async fn blob(
    socket: &Path,
    repository: crate::source_checks::Repository,
    commit: &str,
    path: &str,
    max_bytes: u64,
) -> std::result::Result<Blob, ReadError> {
    use base64::Engine as _;
    if !(1..=BLOB_MAX_BYTES).contains(&max_bytes) {
        return Err(ReadError::Failed);
    }
    let params =
        json!({"commit":{"algorithm":"sha1","hex":commit},"path":path,"max_bytes":max_bytes});
    match query(socket, repository, "blob", params, BLOB_MAX_FRAME).await? {
        Ok(result) => {
            let content = result["content_base64"]
                .as_str()
                .and_then(|text| base64::engine::general_purpose::STANDARD.decode(text).ok())
                .ok_or(ReadError::Failed)?;
            if content.len() as u64 > max_bytes
                || result["size"].as_u64() != Some(content.len() as u64)
            {
                return Err(ReadError::Failed);
            }
            Ok(Blob::Content(content))
        }
        Err(error) => match error.code.as_str() {
            "not_found" | "not_a_file" => Ok(Blob::Missing),
            "too_large" => Ok(Blob::TooLarge {
                size: error.details["size"].as_u64(),
            }),
            _ => Err(ReadError::Failed),
        },
    }
}

pub struct ExportScope {
    pub project: Uuid,
    pub revision: u64,
    pub generation: u64,
    pub enrolled: bool,
}
/// Keep the original export key for immutable policies. A followed ref adds
/// the exact commit retained for this offer, so moving the ref gets a new key.
pub fn export_operation(
    scope: ExportScope,
    task: &impl Serialize,
    policy_ref: impl Serialize,
    commit: Option<&str>,
) -> Result<Uuid> {
    let ExportScope {
        project,
        revision: project_revision,
        generation,
        enrolled,
    } = scope;
    let mut key = match commit {
        None => serde_json::to_value((project, task, project_revision, generation, policy_ref))?,
        Some(commit) => serde_json::to_value((
            project,
            task,
            project_revision,
            generation,
            policy_ref,
            commit,
        ))?,
    };
    key.sort_all_objects();
    // Separate legacy reservations from new delivery offers, even at the same base.
    let namespace = if enrolled {
        *b"aq-delivery-base"
    } else {
        *b"aq-native-export"
    };
    Ok(Uuid::new_v5(
        &Uuid::from_bytes(namespace),
        &serde_json::to_vec(&key)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One aq-git answer per connection: `reply` gets the request.
    fn serve(
        path: &Path,
        reply: impl Fn(&Value) -> Value + Send + Sync + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let listener = tokio::net::UnixListener::bind(path).unwrap();
        let reply = std::sync::Arc::new(reply);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = Vec::new();
                reader.read_until(b'\n', &mut line).await.unwrap();
                let request: Value = serde_json::from_slice(&line).unwrap();
                let mut answer = reply(&request);
                answer["protocol_version"] = json!(1);
                answer["request_id"] = request["request_id"].clone();
                let mut bytes = serde_json::to_vec(&answer).unwrap();
                bytes.push(b'\n');
                reader.into_inner().write_all(&bytes).await.unwrap();
            }
        })
    }

    #[tokio::test]
    async fn blob_reads_a_file_and_names_a_missing_or_oversized_one() {
        use base64::Engine as _;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("aq-git.sock");
        let head = "c".repeat(40);
        let expected = head.clone();
        let server = serve(&socket, move |r| {
            assert_eq!(r["operation"], "blob");
            assert_eq!(
                r["params"]["commit"],
                json!({"algorithm":"sha1","hex":expected})
            );
            let error = |code: &str, details: Value| json!({"ok":false,"error":{"code":code,"message":code,"details":details,"retry":"refresh_inputs"}});
            match r["params"]["path"].as_str().unwrap() {
                "out.json" => {
                    json!({"ok":true,"result":{"oid":{"algorithm":"sha1","hex":"d".repeat(40)},
                    "size":2,"content_base64":base64::engine::general_purpose::STANDARD.encode(b"{}")}})
                }
                "lying.json" => {
                    json!({"ok":true,"result":{"oid":{"algorithm":"sha1","hex":"d".repeat(40)},
                    "size":9,"content_base64":base64::engine::general_purpose::STANDARD.encode(b"{}")}})
                }
                "big.json" => error(
                    "too_large",
                    json!({"size":4096,"max_bytes":r["params"]["max_bytes"]}),
                ),
                "dir" => error("not_a_file", json!({"path":"dir","mode":"40000"})),
                "gone" => error("binding_changed", json!({})),
                _ => error("not_found", json!({"path":r["params"]["path"]})),
            }
        });
        let repository = crate::source_checks::Repository {
            id: Uuid::from_u128(1),
            generation: 1,
        };
        let read = |path: &'static str, max| blob(&socket, repository, &head, path, max);
        assert_eq!(
            read("out.json", 16).await.unwrap(),
            Blob::Content(b"{}".to_vec())
        );
        assert_eq!(read("missing.json", 16).await.unwrap(), Blob::Missing);
        assert_eq!(read("dir", 16).await.unwrap(), Blob::Missing);
        assert_eq!(
            read("big.json", 16).await.unwrap(),
            Blob::TooLarge { size: Some(4096) }
        );
        assert!(matches!(
            read("lying.json", 16).await,
            Err(ReadError::Failed)
        ));
        assert!(matches!(read("gone", 16).await, Err(ReadError::Failed)));
        for max in [0, BLOB_MAX_BYTES + 1] {
            assert!(matches!(
                read("out.json", max).await,
                Err(ReadError::Failed)
            ));
        }
        server.abort();
        let unreachable = dir.path().join("none.sock");
        assert!(matches!(
            blob(&unreachable, repository, &head, "out.json", 16).await,
            Err(ReadError::Unreachable)
        ));
    }

    #[test]
    fn moving_a_named_ref_changes_the_export_key_and_immutable_keys_stay_compatible() {
        let project = Uuid::from_u128(7);
        let task = json!({"workspace_id":Uuid::from_u128(8),"task_id":Uuid::from_u128(9),"version":1,"content_revision":1});
        let policy_ref = "policy";
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let scoped = |commit, enrolled| {
            export_operation(
                ExportScope {
                    project,
                    revision: 3,
                    generation: 1,
                    enrolled,
                },
                &task,
                policy_ref,
                commit,
            )
            .unwrap()
        };
        let key = |commit| scoped(commit, false);
        assert_ne!(scoped(Some(&a), true), key(Some(&a)));
        assert_ne!(key(Some(&a)), key(Some(&b)));
        assert_eq!(key(Some(&a)), key(Some(&a)));
        assert_ne!(key(Some(&a)), key(None));
        let mut historical = json!((project, &task, 3_u64, 1_u64, policy_ref));
        historical.sort_all_objects();
        assert_eq!(
            key(None),
            Uuid::new_v5(
                &Uuid::from_bytes(*b"aq-native-export"),
                &serde_json::to_vec(&historical).unwrap()
            )
        );
    }
}
