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

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, serde::Serialize)]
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

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, serde::Serialize)]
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

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct Checkpoint {
    pub attempt_id: Uuid,
    pub operation_id: Uuid,
    pub task_ref: String,
    pub base: String,
    pub head: String,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, serde::Serialize)]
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
    objects: Vec<ObjectId>,
<<<<<<< HEAD
=======
    #[serde(default)]
    failures: Vec<Failure>,
>>>>>>> refs/remotes/central/main
}

/// What one exact candidate range needs centrally. `objects` is every LFS
/// object named by any commit of `base..head` (intermediate revisions
/// included); `missing` is the subset central storage does not hold verified.
<<<<<<< HEAD
=======
/// `failures` names the cause for a missing object whose central copy failed
/// verification (`corrupt`) or that the repository's central credential
/// profile may not read (`denied`); any other missing object is `missing`.
>>>>>>> refs/remotes/central/main
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Coverage {
    pub missing: Vec<ObjectId>,
    pub objects: Vec<ObjectId>,
<<<<<<< HEAD
=======
    pub failures: Vec<Failure>,
}

impl Coverage {
    /// Why `object` is missing: the peer's stated cause, else `missing`.
    pub fn cause(&self, object: &ObjectId) -> Cause {
        self.failures
            .iter()
            .find(|f| f.sha256 == object.sha256 && f.size == object.size)
            .map_or(Cause::Missing, |f| f.cause)
    }
}

/// A coverage exchange that did not produce a usable answer.
#[derive(Debug)]
pub enum CoverageError {
    /// Unreachable, busy, malformed or inconsistent.
    Read(ReadError),
    /// The central binding of the repository is no longer the expected
    /// generation (`binding_generation_mismatch`).
    GenerationChanged,
    /// Another non-retryable refusal, by aq-git error code.
    Refused(String),
}

impl From<ReadError> for CoverageError {
    fn from(error: ReadError) -> Self {
        Self::Read(error)
    }
>>>>>>> refs/remotes/central/main
}

fn unique(objects: &[ObjectId]) -> Option<std::collections::BTreeMap<&str, u64>> {
    let mut seen = std::collections::BTreeMap::new();
    for o in objects {
        if !digest(&o.sha256)
            || o.size > i64::MAX as u64
            || seen.insert(o.sha256.as_str(), o.size).is_some()
        {
            return None;
        }
    }
    Some(seen)
}

/// The peer walks the whole candidate range and verifies any cached content.
/// Its missing list is scoped to the existing checkpoint operation.
pub async fn coverage(
<<<<<<< HEAD
    socket: &Path,
    repo: Repository,
    checkpoint: &Checkpoint,
) -> Result<Coverage, ReadError> {
    let expected = serde_json::to_value(checkpoint).map_err(|_| ReadError::Failed)?;
    let reply = read(
        socket,
        repo,
        "source.lfs_checkpoint",
        json!({"checkpoint":expected}),
    )
    .await?;
    let reply: Missing = serde_json::from_value(reply).map_err(|_| ReadError::Failed)?;
    if reply.checkpoint != expected {
        return Err(ReadError::Failed);
    }
    let (Some(missing), Some(objects)) = (unique(&reply.missing), unique(&reply.objects)) else {
        return Err(ReadError::Failed);
    };
    if missing
        .iter()
        .any(|(sha256, size)| objects.get(sha256) != Some(size))
    {
        return Err(ReadError::Failed);
    }
    let mut coverage = Coverage {
        missing: reply.missing,
        objects: reply.objects,
    };
    coverage.missing.sort();
    coverage.objects.sort();
    Ok(coverage)
}

/// The missing part of [`coverage`].
pub async fn missing(
    socket: &Path,
    repo: Repository,
    checkpoint: &Checkpoint,
) -> Result<Vec<ObjectId>, ReadError> {
    Ok(coverage(socket, repo, checkpoint).await?.missing)
}

/// Release central copies that no retained AQ consumer references. The
/// operation ID makes a replay after a lost reply the same release.
pub async fn release(
    socket: &Path,
    repo: Repository,
    operation_id: Uuid,
    objects: &[ObjectId],
) -> Result<(), ReadError> {
    let request_id = json!(format!("profiled-lfs-release-{operation_id}"));
    let request = json!({
        "protocol_version":1,"request_id":request_id,"operation":"source.lfs_release",
        "repository_id":repo.id,"expected_binding_generation":repo.generation,
        "operation_id":operation_id,"params":{"objects":objects},"deadline_ms":5000
    });
    let reply = tokio::time::timeout(OBJECT_IDLE, async {
        let mut stream = UnixStream::connect(socket)
            .await
            .map_err(|_| ReadError::Unreachable)?;
        let mut frame = serde_json::to_vec(&request).map_err(|_| ReadError::Failed)?;
        frame.push(b'\n');
        stream
            .write_all(&frame)
            .await
            .map_err(|_| ReadError::Failed)?;
        frame.clear();
        BufReader::new(stream)
            .take(1024 * 1024 + 1)
            .read_until(b'\n', &mut frame)
            .await
            .map_err(|_| ReadError::Failed)?;
        if frame.len() > 1024 * 1024 || frame.last() != Some(&b'\n') {
            return Err(ReadError::Failed);
        }
        serde_json::from_slice::<Value>(&frame).map_err(|_| ReadError::Failed)
    })
    .await
    .map_err(|_| ReadError::Failed)??;
    if !crate::source_transport::successful_reply(&reply, &request_id)
        || reply["operation_id"] != json!(operation_id)
        || reply["result"]["released"] != json!(objects)
    {
        return Err(ReadError::Failed);
    }
=======
    socket: &Path,
    repo: Repository,
    checkpoint: &Checkpoint,
) -> Result<Coverage, CoverageError> {
    let expected = serde_json::to_value(checkpoint).map_err(|_| ReadError::Failed)?;
    let reply = match super::query(
        socket,
        repo,
        "source.lfs_checkpoint",
        json!({"checkpoint":expected}),
        super::MAX_FRAME,
    )
    .await?
    {
        Ok(reply) => reply,
        Err(error) if error.code == "binding_generation_mismatch" => {
            return Err(CoverageError::GenerationChanged);
        }
        Err(error) => return Err(CoverageError::Refused(error.code)),
    };
    let reply: Missing = serde_json::from_value(reply).map_err(|_| ReadError::Failed)?;
    if reply.checkpoint != expected {
        return Err(ReadError::Failed.into());
    }
    let (Some(missing), Some(objects)) = (unique(&reply.missing), unique(&reply.objects)) else {
        return Err(ReadError::Failed.into());
    };
    let causes: Vec<ObjectId> = reply
        .failures
        .iter()
        .map(|f| ObjectId {
            sha256: f.sha256.clone(),
            size: f.size,
        })
        .collect();
    let Some(causes) = unique(&causes) else {
        return Err(ReadError::Failed.into());
    };
    if missing
        .iter()
        .any(|(sha256, size)| objects.get(sha256) != Some(size))
        || causes
            .iter()
            .any(|(sha256, size)| missing.get(sha256) != Some(size))
    {
        return Err(ReadError::Failed.into());
    }
    let mut coverage = Coverage {
        missing: reply.missing,
        objects: reply.objects,
        failures: reply.failures,
    };
    coverage.missing.sort();
    coverage.objects.sort();
    coverage.failures.sort_by(|a, b| a.sha256.cmp(&b.sha256));
    Ok(coverage)
}

/// The missing part of [`coverage`].
pub async fn missing(
    socket: &Path,
    repo: Repository,
    checkpoint: &Checkpoint,
) -> Result<Vec<ObjectId>, ReadError> {
    match coverage(socket, repo, checkpoint).await {
        Ok(coverage) => Ok(coverage.missing),
        Err(CoverageError::Read(error)) => Err(error),
        Err(_) => Err(ReadError::Failed),
    }
}

/// Release central copies that no retained AQ consumer references. The
/// operation ID makes a replay after a lost reply the same release.
pub async fn release(
    socket: &Path,
    repo: Repository,
    operation_id: Uuid,
    objects: &[ObjectId],
) -> Result<(), ReadError> {
    let request_id = json!(format!("profiled-lfs-release-{operation_id}"));
    let request = json!({
        "protocol_version":1,"request_id":request_id,"operation":"source.lfs_release",
        "repository_id":repo.id,"expected_binding_generation":repo.generation,
        "operation_id":operation_id,"params":{"objects":objects},"deadline_ms":5000
    });
    let reply = tokio::time::timeout(OBJECT_IDLE, async {
        let mut stream = UnixStream::connect(socket)
            .await
            .map_err(|_| ReadError::Unreachable)?;
        let mut frame = serde_json::to_vec(&request).map_err(|_| ReadError::Failed)?;
        frame.push(b'\n');
        stream
            .write_all(&frame)
            .await
            .map_err(|_| ReadError::Failed)?;
        frame.clear();
        BufReader::new(stream)
            .take(1024 * 1024 + 1)
            .read_until(b'\n', &mut frame)
            .await
            .map_err(|_| ReadError::Failed)?;
        if frame.len() > 1024 * 1024 || frame.last() != Some(&b'\n') {
            return Err(ReadError::Failed);
        }
        serde_json::from_slice::<Value>(&frame).map_err(|_| ReadError::Failed)
    })
    .await
    .map_err(|_| ReadError::Failed)??;
    if !crate::source_transport::successful_reply(&reply, &request_id)
        || reply["operation_id"] != json!(operation_id)
        || reply["result"]["released"] != json!(objects)
    {
        return Err(ReadError::Failed);
    }
>>>>>>> refs/remotes/central/main
    Ok(())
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
    open_scoped(socket, repo, "descriptor", descriptor, sha256, size).await
}

/// Open a read-only stream of an object a retained checkpoint receipt names:
/// any commit of the receipt's exact range, a reverted intermediate revision
/// included. The peer verifies the range and object membership itself, so a
/// successor can check out a retained revision from central custody alone.
pub async fn open_retained(
    socket: &Path,
    repo: Repository,
    checkpoint: &Checkpoint,
    sha256: &str,
    size: u64,
) -> Result<Object, ReadError> {
    let scope = serde_json::to_value(checkpoint).map_err(|_| ReadError::Failed)?;
    open_scoped(socket, repo, "checkpoint", scope, sha256, size).await
}

async fn open_scoped(
    socket: &Path,
    repo: Repository,
    key: &'static str,
    scope: Value,
    sha256: &str,
    size: u64,
) -> Result<Object, ReadError> {
    tokio::time::timeout(OBJECT_IDLE, async {
        let id = json!(format!("profiled-lfs-{}", Uuid::new_v4()));
        let mut params = json!({"sha256":sha256,"size":size});
        params[key] = scope.clone();
        let request = json!({
            "protocol_version":1,"request_id":id,"operation":"source.lfs_object",
            "repository_id":repo.id,"expected_binding_generation":repo.generation,
            "params":params,"deadline_ms":5000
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
        // The header echoes exactly the scope, SHA-256 and size, and carries
        // an optional failure cause instead of a body.
        let header = reply["result"].as_object().ok_or(ReadError::Failed)?;
        if header
            .keys()
            .any(|k| ![key, "sha256", "size", "failure"].contains(&k.as_str()))
            || header.get(key) != Some(&scope)
            || header.get("sha256") != Some(&json!(sha256))
            || header.get("size") != Some(&json!(size))
        {
            return Err(ReadError::Failed);
        }
        let failure: Option<Cause> =
            serde_json::from_value(header.get("failure").cloned().unwrap_or(Value::Null))
                .map_err(|_| ReadError::Failed)?;
        Ok(match failure {
            Some(cause) => Object::Refused(cause),
            None => Object::Bytes(stream),
        })
    })
    .await
    .map_err(|_| ReadError::Failed)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const EXAMPLES: &str =
        include_str!("../../../aq-server/tests/contracts/lfs-checkpoint-peer.json");

    fn example(name: &str) -> (Value, Value) {
        let doc: Value = serde_json::from_str(EXAMPLES).unwrap();
        let item = doc["socket"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == name)
            .unwrap()
            .clone();
        (item["request"].clone(), item["reply"].clone())
    }

    /// The request line (without `request_id`) and raw body a peer received.
    type Seen = Arc<Mutex<Option<(Value, Vec<u8>)>>>;

    /// Replays the example reply once and records the request line and body.
    fn peer(path: &Path, reply: Value, body: usize) -> (Seen, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::UnixListener::bind(path).unwrap();
        let seen = Arc::new(Mutex::new(None));
        let record = seen.clone();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = Vec::new();
            reader.read_until(b'\n', &mut line).await.unwrap();
            let mut request: Value = serde_json::from_slice(&line).unwrap();
            let mut bytes = vec![0; body];
            reader.read_exact(&mut bytes).await.unwrap();
            let mut answer = reply;
            answer["request_id"] = request["request_id"].clone();
            request.as_object_mut().unwrap().remove("request_id");
            *record.lock().unwrap() = Some((request, bytes));
            let mut frame = serde_json::to_vec(&answer).unwrap();
            frame.push(b'\n');
            reader.into_inner().write_all(&frame).await.unwrap();
        });
        (seen, task)
    }

    fn scope(request: &Value) -> (Repository, Checkpoint) {
        let c = &request["params"]["checkpoint"];
        (
            Repository {
                id: serde_json::from_value(request["repository_id"].clone()).unwrap(),
                generation: 1,
            },
            Checkpoint {
                attempt_id: serde_json::from_value(c["attempt_id"].clone()).unwrap(),
                operation_id: serde_json::from_value(c["operation_id"].clone()).unwrap(),
                task_ref: c["task_ref"].as_str().unwrap().into(),
                base: c["base"].as_str().unwrap().into(),
                head: c["head"].as_str().unwrap().into(),
            },
        )
    }

    #[tokio::test]
    async fn checkpoint_coverage_example_round_trips_and_rejects_inconsistent_replies() {
        let dir = tempfile::tempdir().unwrap();
        let (request, reply) = example("checkpoint coverage");
        let (repo, checkpoint) = scope(&request);
        let socket = dir.path().join("ok.sock");
        let (seen, task) = peer(&socket, reply.clone(), 0);
        let coverage = coverage(&socket, repo, &checkpoint).await.unwrap();
        task.await.unwrap();
        assert_eq!(seen.lock().unwrap().take().unwrap().0, request);
        let objects: Vec<ObjectId> =
            serde_json::from_value(reply["result"]["objects"].clone()).unwrap();
        let mut sorted = objects.clone();
        sorted.sort();
        // The client returns the coverage in digest order.
        assert_eq!(coverage.objects, sorted);
        assert_eq!(coverage.missing, [objects[1].clone()]);
        // A missing object outside the coverage, a duplicate or an omitted
        // coverage list is not a usable answer.
        let mut outside = reply.clone();
        outside["result"]["objects"] = json!([objects[0]]);
        let mut duplicate = reply.clone();
        duplicate["result"]["objects"] = json!([objects[0], objects[0]]);
        let mut legacy = reply.clone();
        legacy["result"].as_object_mut().unwrap().remove("objects");
        for (i, bad) in [outside, duplicate, legacy].into_iter().enumerate() {
            let socket = dir.path().join(format!("bad{i}.sock"));
            let (_, task) = peer(&socket, bad, 0);
            assert!(coverage_err(&socket, repo, &checkpoint).await);
            task.await.unwrap();
        }
    }

<<<<<<< HEAD
=======
    #[tokio::test]
    async fn coverage_causes_and_generation_refusal_examples_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let (request, reply) = example("checkpoint coverage with causes");
        let (repo, checkpoint) = scope(&request);
        let socket = dir.path().join("causes.sock");
        let (seen, task) = peer(&socket, reply.clone(), 0);
        let covered = coverage(&socket, repo, &checkpoint).await.unwrap();
        task.await.unwrap();
        assert_eq!(seen.lock().unwrap().take().unwrap().0, request);
        let failures: Vec<Failure> =
            serde_json::from_value(reply["result"]["failures"].clone()).unwrap();
        for failure in &failures {
            let object = ObjectId {
                sha256: failure.sha256.clone(),
                size: failure.size,
            };
            assert!(covered.missing.contains(&object));
            assert_eq!(covered.cause(&object), failure.cause);
        }
        assert_eq!(
            [Cause::Corrupt, Cause::Denied],
            [failures[0].cause, failures[1].cause]
        );
        // A cause for an object that is not missing, or a duplicate cause,
        // is not a usable answer.
        let mut covered = reply.clone();
        covered["result"]["missing"] = json!([reply["result"]["missing"][0]]);
        let mut duplicate = reply.clone();
        duplicate["result"]["failures"] = json!([failures[0], failures[0]]);
        for (i, bad) in [covered, duplicate].into_iter().enumerate() {
            let socket = dir.path().join(format!("cause{i}.sock"));
            let (_, task) = peer(&socket, bad, 0);
            assert!(coverage_err(&socket, repo, &checkpoint).await);
            task.await.unwrap();
        }

        let (request, reply) = example("binding generation changed");
        let socket = dir.path().join("generation.sock");
        let (seen, task) = peer(&socket, reply, 0);
        assert!(matches!(
            coverage(&socket, repo, &checkpoint).await,
            Err(CoverageError::GenerationChanged)
        ));
        task.await.unwrap();
        assert_eq!(seen.lock().unwrap().take().unwrap().0, request);
    }

    #[tokio::test]
    async fn retained_revision_object_example_is_the_exact_request() {
        let dir = tempfile::tempdir().unwrap();
        let (request, reply) = example("retained revision object");
        let (repo, checkpoint) = scope(&request);
        let sha256 = request["params"]["sha256"].as_str().unwrap();
        let size = request["params"]["size"].as_u64().unwrap();
        let socket = dir.path().join("retained.sock");
        let (seen, task) = peer(&socket, reply.clone(), 0);
        let Object::Bytes(_) = open_retained(&socket, repo, &checkpoint, sha256, size)
            .await
            .unwrap()
        else {
            panic!("retained object refused")
        };
        task.await.unwrap();
        assert_eq!(seen.lock().unwrap().take().unwrap().0, request);
        // A header for another range, or with an unknown field, is refused.
        let mut other = reply.clone();
        other["result"]["checkpoint"]["head"] = json!("c".repeat(40));
        let mut unknown = reply;
        unknown["result"]["descriptor"] = json!({});
        for (i, bad) in [other, unknown].into_iter().enumerate() {
            let socket = dir.path().join(format!("retained{i}.sock"));
            let (_, task) = peer(&socket, bad, 0);
            assert!(
                open_retained(&socket, repo, &checkpoint, sha256, size)
                    .await
                    .is_err()
            );
            task.await.unwrap();
        }
    }

>>>>>>> refs/remotes/central/main
    async fn coverage_err(socket: &Path, repo: Repository, checkpoint: &Checkpoint) -> bool {
        coverage(socket, repo, checkpoint).await.is_err()
    }

    #[tokio::test]
    async fn checkpoint_upload_and_release_examples_are_the_exact_requests() {
        let dir = tempfile::tempdir().unwrap();
        let (request, reply) = example("checkpoint upload");
        let (repo, checkpoint) = scope(&request);
        let object: ObjectId = serde_json::from_value(request["params"]["object"].clone()).unwrap();
        let bytes = vec![7u8; object.size as usize];
        let socket = dir.path().join("put.sock");
        let (seen, task) = peer(&socket, reply, bytes.len() + 1);
        let mut upload = Upload::begin(&socket, repo, &checkpoint, object.clone())
            .await
            .unwrap();
        upload.chunk(&bytes).await.unwrap();
        assert_eq!(upload.finish().await.unwrap(), object);
        task.await.unwrap();
        let (sent, body) = seen.lock().unwrap().take().unwrap();
        assert_eq!(sent, request);
        assert_eq!(body.last(), Some(&1));
        assert_eq!(&body[..bytes.len()], &bytes[..]);

        let (request, reply) = example("release unreferenced objects");
        let objects: Vec<ObjectId> =
            serde_json::from_value(request["params"]["objects"].clone()).unwrap();
        let operation: Uuid = serde_json::from_value(request["operation_id"].clone()).unwrap();
        let socket = dir.path().join("release.sock");
        let (seen, task) = peer(&socket, reply.clone(), 0);
        release(&socket, repo, operation, &objects).await.unwrap();
        task.await.unwrap();
        let (sent, _) = seen.lock().unwrap().take().unwrap();
        assert_eq!(sent, request);
        // A reply naming other objects or another operation is unconfirmed.
        let mut other = reply;
        other["operation_id"] = json!(Uuid::new_v4());
        let socket = dir.path().join("other.sock");
        let (_, task) = peer(&socket, other, 0);
        assert!(release(&socket, repo, operation, &objects).await.is_err());
        task.await.unwrap();
    }
}
