//! Private aq-git source commands. The binding owns upstream credentials and
//! endpoint selection. Object responses carry a bounded header and raw bytes.
use super::{ReadError, read};
use crate::source_checks::Repository;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};
use uuid::Uuid;

pub const OBJECT_IDLE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    Missing,
    Corrupt,
    Denied,
}

impl Cause {
    pub fn message(self) -> &'static str {
        match self {
            Self::Missing => "missing from central storage and upstream",
            Self::Corrupt => "content failed size or SHA-256 verification",
            Self::Denied => "upstream access denied",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Availability {
    descriptor: Value,
    available: bool,
    #[serde(default)]
    failure: Option<Failure>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    pub sha256: String,
    pub size: u64,
    pub cause: Cause,
}

/// Check that the central LFS client can supply every object in the manifest.
/// The peer fetches absent content through the credential profile of `repo`.
pub async fn check(
    socket: &Path,
    repo: Repository,
    descriptor: Value,
) -> Result<Option<Failure>, ReadError> {
    let reply = read(
        socket,
        repo,
        "source.lfs_check",
        json!({"descriptor":descriptor}),
    )
    .await?;
    let reply: Availability = serde_json::from_value(reply).map_err(|_| ReadError::Failed)?;
    if reply.descriptor != descriptor || reply.available == reply.failure.is_some() {
        return Err(ReadError::Failed);
    }
    Ok(reply.failure)
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileCause {
    UnsupportedFilter,
    UntrustedEndpoint,
    InvalidPointer,
}

impl ProfileCause {
    pub fn message(self) -> &'static str {
        match self {
            Self::UnsupportedFilter => "unsupported Git filter",
            Self::UntrustedEndpoint => "untrusted Git LFS endpoint",
            Self::InvalidPointer => "invalid Git LFS pointer",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileRefusal {
    pub cause: ProfileCause,
    pub path: String,
}

pub fn safe_path(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 4096
        && !s.contains('\\')
        && !s.chars().any(char::is_control)
        && s.split('/')
            .all(|s| !s.is_empty() && s != "." && s != ".." && !s.eq_ignore_ascii_case(".git"))
}

/// `inspect` reports a source profile for the exact commit, including trees
/// that it cannot prepare. Legacy peers omit both extensions.
pub fn profile(
    reply: &Value,
    repo: Repository,
    head: &str,
) -> Result<Option<ProfileRefusal>, ReadError> {
    if !crate::source_checks::commit_matches(reply, head) {
        return Err(ReadError::Failed);
    }
    let Some(value) = reply.get("source_refusal_v1") else {
        return Ok(None);
    };
    if reply.get("source_inventory_v1").is_some() {
        return Err(ReadError::Failed);
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Refusal {
        repository_id: Uuid,
        binding_generation: u64,
        checkout_head: String,
        cause: ProfileCause,
        path: String,
    }
    let refused: Refusal = serde_json::from_value(value.clone()).map_err(|_| ReadError::Failed)?;
    if refused.repository_id != repo.id
        || refused.binding_generation != repo.generation
        || refused.checkout_head != head
        || !safe_path(&refused.path)
    {
        return Err(ReadError::Failed);
    }
    Ok(Some(ProfileRefusal {
        cause: refused.cause,
        path: refused.path,
    }))
}

pub const MAX_MANIFEST: u64 = 64 * 1024 * 1024;

pub fn digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Descriptor {
    pub repository_id: Uuid,
    pub binding_generation: u64,
    pub checkout_head: String,
    pub manifest_sha256: String,
    pub manifest_size: u64,
}

impl Descriptor {
    pub fn matches(&self, repo: Repository, head: &str) -> bool {
        self.repository_id == repo.id
            && self.binding_generation == repo.generation
            && self.checkout_head == head
            && digest(&self.manifest_sha256)
            && (1..=MAX_MANIFEST).contains(&self.manifest_size)
    }
}

pub enum Object {
    Bytes(BufReader<UnixStream>),
    Refused(Cause),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObjectHeader {
    descriptor: Value,
    sha256: String,
    size: u64,
    #[serde(default)]
    failure: Option<Cause>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct Checkpoint {
    pub attempt_id: Uuid,
    pub operation_id: Uuid,
    pub task_ref: String,
    pub base: String,
    pub head: String,
}

#[derive(Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectId {
    pub sha256: String,
    pub size: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Missing {
    checkpoint: Value,
    missing: Vec<ObjectId>,
}

/// The peer walks the whole candidate range and verifies any cached content.
/// Its missing list is scoped to the existing checkpoint operation.
pub async fn missing(
    socket: &Path,
    repo: Repository,
    checkpoint: &Checkpoint,
) -> Result<Vec<ObjectId>, ReadError> {
    let expected = serde_json::to_value(checkpoint).map_err(|_| ReadError::Failed)?;
    let reply = read(
        socket,
        repo,
        "source.lfs_checkpoint",
        json!({"checkpoint":expected}),
    )
    .await?;
    let reply: Missing = serde_json::from_value(reply).map_err(|_| ReadError::Failed)?;
    let mut seen = std::collections::BTreeSet::new();
    if reply.checkpoint != expected
        || reply
            .missing
            .iter()
            .any(|o| !digest(&o.sha256) || !seen.insert(&o.sha256))
    {
        return Err(ReadError::Failed);
    }
    Ok(reply.missing)
}

pub struct Upload {
    socket: UnixStream,
    request: Value,
    object: ObjectId,
}

impl Upload {
    pub async fn begin(
        socket: &Path,
        repo: Repository,
        checkpoint: &Checkpoint,
        object: ObjectId,
    ) -> Result<Self, ReadError> {
        let id = json!(format!("profiled-lfs-upload-{}", Uuid::new_v4()));
        let request = json!({
            "protocol_version":1,"request_id":id,"operation":"source.lfs_checkpoint_put",
            "repository_id":repo.id,"expected_binding_generation":repo.generation,
            "operation_id":checkpoint.operation_id,
            "params":{"checkpoint":checkpoint,"object":object},"deadline_ms":5000
        });
        tokio::time::timeout(OBJECT_IDLE, async {
            let mut socket = UnixStream::connect(socket)
                .await
                .map_err(|_| ReadError::Unreachable)?;
            let mut frame = serde_json::to_vec(&request).map_err(|_| ReadError::Failed)?;
            frame.push(b'\n');
            socket
                .write_all(&frame)
                .await
                .map_err(|_| ReadError::Failed)?;
            Ok(Self {
                socket,
                request,
                object,
            })
        })
        .await
        .map_err(|_| ReadError::Failed)?
    }

    pub async fn chunk(&mut self, bytes: &[u8]) -> Result<(), ReadError> {
        tokio::time::timeout(OBJECT_IDLE, self.socket.write_all(bytes))
            .await
            .map_err(|_| ReadError::Failed)?
            .map_err(|_| ReadError::Failed)
    }

    /// The commit byte follows the exact object length only after the caller
    /// verifies the body. EOF alone never commits an interrupted upload.
    pub async fn finish(mut self) -> Result<ObjectId, ReadError> {
        tokio::time::timeout(OBJECT_IDLE, async {
            self.socket
                .write_all(&[1])
                .await
                .map_err(|_| ReadError::Failed)?;
            self.socket
                .shutdown()
                .await
                .map_err(|_| ReadError::Failed)?;
            let mut frame = Vec::new();
            BufReader::new(self.socket)
                .take(8193)
                .read_until(b'\n', &mut frame)
                .await
                .map_err(|_| ReadError::Failed)?;
            if frame.len() > 8192 || frame.last() != Some(&b'\n') {
                return Err(ReadError::Failed);
            }
            let reply: Value = serde_json::from_slice(&frame).map_err(|_| ReadError::Failed)?;
            if !crate::source_transport::successful_reply(&reply, &self.request["request_id"])
                || reply["operation_id"] != self.request["operation_id"]
                || reply["result"]["checkpoint"] != self.request["params"]["checkpoint"]
            {
                return Err(ReadError::Failed);
            }
            let object: ObjectId = serde_json::from_value(reply["result"]["object"].clone())
                .map_err(|_| ReadError::Failed)?;
            if object.sha256 != self.object.sha256 || object.size != self.object.size {
                return Err(ReadError::Failed);
            }
            Ok(object)
        })
        .await
        .map_err(|_| ReadError::Failed)?
    }
}

/// Open a read-only stream of a member of the immutable manifest. The peer
/// closes the connection after the body. The caller verifies length and hash.
pub async fn open(
    socket: &Path,
    repo: Repository,
    descriptor: Value,
    sha256: &str,
    size: u64,
) -> Result<Object, ReadError> {
    tokio::time::timeout(OBJECT_IDLE, async {
        let id = json!(format!("profiled-lfs-{}", Uuid::new_v4()));
        let request = json!({
            "protocol_version":1,"request_id":id,"operation":"source.lfs_object",
            "repository_id":repo.id,"expected_binding_generation":repo.generation,
            "params":{"descriptor":descriptor,"sha256":sha256,"size":size},"deadline_ms":5000
        });
        let mut stream = UnixStream::connect(socket)
            .await
            .map_err(|_| ReadError::Unreachable)?;
        let mut frame = serde_json::to_vec(&request).map_err(|_| ReadError::Failed)?;
        frame.push(b'\n');
        stream
            .write_all(&frame)
            .await
            .map_err(|_| ReadError::Failed)?;
        let mut stream = BufReader::new(stream);
        frame.clear();
        (&mut stream)
            .take(8193)
            .read_until(b'\n', &mut frame)
            .await
            .map_err(|_| ReadError::Failed)?;
        if frame.len() > 8192 || frame.last() != Some(&b'\n') {
            return Err(ReadError::Failed);
        }
        let reply: Value = serde_json::from_slice(&frame).map_err(|_| ReadError::Failed)?;
        if !crate::source_transport::successful_reply(&reply, &id) {
            return Err(ReadError::Failed);
        }
        let header: ObjectHeader =
            serde_json::from_value(reply["result"].clone()).map_err(|_| ReadError::Failed)?;
        if header.descriptor != descriptor || header.sha256 != sha256 || header.size != size {
            return Err(ReadError::Failed);
        }
        Ok(match header.failure {
            Some(cause) => Object::Refused(cause),
            None => Object::Bytes(stream),
        })
    })
    .await
    .map_err(|_| ReadError::Failed)?
}
