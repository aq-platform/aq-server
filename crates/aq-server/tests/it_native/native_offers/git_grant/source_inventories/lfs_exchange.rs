//! Git LFS L9b over private PostgreSQL: the staged checkpoint exchange, the
//! scoped push and result acknowledgement through the actual routes. A
//! scripted Git HTTP socket plays aq-git's source exchange so faults (a lost
//! reply, a moved binding, refused scope) can be injected deterministically.
//! It is not evidence of wire compatibility: the pinned aq-git
//! qualification (`actual_git::lfs_assets::checkpoint`) is.
use super::lfs_checkpoints::{Fixture, commit_all, fixture_sources, object, revision_two, track};
use super::*;
use crate::common::native_offer::lfs_range;
use aq_server::error::AppError;
use axum::{
    Router,
    extract::{Path as Segments, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{post, put},
};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
};

/// A scripted import: its identity, range objects and receipt once accepted.
type Import = (Value, BTreeMap<String, u64>, Option<Value>);
/// One recorded request: method, path and its `aq-*` headers.
type Seen = (String, String, BTreeMap<String, String>);

/// The scripted aq-git source exchange. Central objects are the fixture
/// peer's verified store; a primary range is read from the staged bundle
/// with Git, a sibling's from `ranges`.
struct Peer {
    git_root: PathBuf,
    primary: Uuid,
    bare: PathBuf,
    lfs: Arc<native_offer::LfsPeer>,
    /// Objects of a sibling repository's range.
    ranges: Mutex<BTreeMap<Uuid, BTreeMap<String, u64>>>,
    /// Pending or accepted imports by operation: range objects and receipt.
    imports: Mutex<BTreeMap<String, Import>>,
    /// Every request: method, path and its `aq-*` headers.
    requests: Mutex<Vec<Seen>>,
    /// Accept the next candidate, then fail its reply.
    lose_accept_reply: AtomicBool,
    /// The central binding moved past generation 1.
    generation_moved: AtomicBool,
}

fn text(status: u16, code: &str) -> Response {
    let status = StatusCode::from_u16(status).unwrap();
    (status, format!("aq-git: {code}: scripted refusal\n")).into_response()
}

fn scoped(headers: &HeaderMap) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter(|(name, _)| name.as_str().starts_with("aq-"))
        .map(|(name, value)| (name.as_str().into(), value.to_str().unwrap().into()))
        .collect()
}

impl Peer {
    async fn start(f: &Fixture) -> Arc<Self> {
        let state = &f.c.case.env.env.state;
        let socket = state
            .config
            .delivery
            .as_ref()
            .unwrap()
            .git_http_socket
            .clone()
            .unwrap();
        let peer = Arc::new(Self {
            git_root: state
                .source_retention
                .as_ref()
                .unwrap()
                .config
                .git_root
                .clone(),
            primary: f.repository,
            bare: f.bare.clone(),
            lfs: f.c.case.lfs_peer.clone(),
            ranges: Default::default(),
            imports: Default::default(),
            requests: Default::default(),
            lose_accept_reply: AtomicBool::new(false),
            generation_moved: AtomicBool::new(false),
        });
        f.c.case.lfs_peer.source_exchange.store(true, SeqCst);
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let router = Router::new()
            .route("/{repository}/aq-lfs/candidate", post(candidate))
            .route("/{repository}/aq-lfs/objects/{sha256}", put(upload))
            .route("/{repository}/git-receive-pack", post(receive))
            .with_state(peer.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        peer
    }

    fn record(&self, method: &str, path: String, headers: &HeaderMap) -> BTreeMap<String, String> {
        let scope = scoped(headers);
        (self.requests.lock().unwrap()).push((method.into(), path, scope.clone()));
        scope
    }

    fn requests(&self, suffix: &str) -> Vec<BTreeMap<String, String>> {
        (self.requests.lock().unwrap().iter())
            .filter(|(_, path, _)| path.ends_with(suffix))
            .map(|(_, _, headers)| headers.clone())
            .collect()
    }

    /// The range's objects: from the staged bundle with Git (primary), or
    /// the scripted sibling range.
    fn objects(
        &self,
        repository: Uuid,
        manifest: &Value,
        bundle: &std::path::Path,
    ) -> Option<BTreeMap<String, u64>> {
        if repository != self.primary {
            return self.ranges.lock().unwrap().get(&repository).cloned();
        }
        let reference = format!(
            "refs/aq-git/transfers/{}",
            manifest["transfer_id"].as_str()?
        );
        git(
            &self.bare,
            &[
                "fetch",
                "-q",
                bundle.to_str()?,
                &format!("{reference}:{reference}"),
            ],
        );
        lfs_range(
            &self.bare,
            manifest["base"]["hex"].as_str()?,
            manifest["source"]["hex"].as_str()?,
        )
    }

    fn central(&self, repository: Uuid, sha256: &str) -> bool {
        (self.lfs.store.lock().unwrap()).contains_key(&(repository.to_string(), sha256.into()))
    }
}

/// `POST /<repository>/aq-lfs/candidate`: import the staged artifact.
async fn candidate(
    State(peer): State<Arc<Peer>>,
    Segments(repository): Segments<Uuid>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let scope = peer.record("POST", format!("/{repository}/aq-lfs/candidate"), &headers);
    if peer.generation_moved.load(SeqCst) {
        return text(409, "binding_conflict");
    }
    let request: Value = serde_json::from_slice(&body).unwrap();
    let operation = scope["aq-operation"].clone();
    let handle = request["artifact_handle"].as_str().unwrap();
    let incoming = peer.git_root.join("artifacts/incoming").join(handle);
    let identity = json!({"attempt_id":scope["aq-attempt"],"repository_id":repository,
        "binding_generation":scope["aq-binding-generation"].parse::<u64>().unwrap(),
        "operation_id":operation,"base":{"algorithm":"sha1","hex":scope["aq-base"]},
        "source":request["source"]});
    let recorded = peer.imports.lock().unwrap().get(&operation).cloned();
    let objects = match recorded {
        Some((previous, _, _)) if previous != identity => return text(409, "idempotency_conflict"),
        Some((_, objects, _)) => objects,
        None => {
            let Ok(manifest) = std::fs::read(incoming.join("manifest.json")) else {
                return text(409, "invalid_artifact");
            };
            let manifest: Value = serde_json::from_slice(&manifest).unwrap();
            let bundle = std::fs::read(incoming.join("objects.bundle")).unwrap();
            if manifest["base"] != identity["base"]
                || manifest["source"] != identity["source"]
                || manifest["repository_id"] != json!(repository)
                || manifest["binding_generation"] != identity["binding_generation"]
                || manifest["bundle_sha256"] != json!(Digest::of(&bundle).as_str())
                || manifest["bundle_size"] != json!(bundle.len())
            {
                return text(403, "lfs_scope_denied");
            }
            let objects = peer
                .objects(repository, &manifest, &incoming.join("objects.bundle"))
                .unwrap();
            (peer.imports.lock().unwrap())
                .insert(operation.clone(), (identity.clone(), objects.clone(), None));
            objects
        }
    };
    let missing: Vec<Value> = (objects.iter())
        .filter(|(sha256, _)| !peer.central(repository, sha256))
        .map(|(sha256, size)| json!({"sha256":sha256,"size":size}))
        .collect();
    if !missing.is_empty() {
        let mut details = identity.clone();
        details["missing"] = json!(missing);
        let envelope = json!({"protocol_version":1,"request_id":operation,"operation_id":operation,
            "operation_state":"pending","ok":false,"error":{"code":"lfs_object_unavailable",
            "message":"Candidate range needs verified LFS bytes","details":details,"retry":"manual"}});
        return (StatusCode::CONFLICT, axum::Json(envelope)).into_response();
    }
    let transfer: Value = {
        let manifest = std::fs::read(incoming.join("manifest.json"));
        let recorded = peer.imports.lock().unwrap()[&operation].2.clone();
        match (recorded, manifest) {
            (Some(receipt), _) => receipt["transfer_id"].clone(),
            (None, Ok(bytes)) => {
                serde_json::from_slice::<Value>(&bytes).unwrap()["transfer_id"].clone()
            }
            (None, Err(_)) => return text(409, "invalid_artifact"),
        }
    };
    let mut receipt = identity.clone();
    receipt["transfer_id"] = transfer.clone();
    receipt["retention_handle"] = transfer;
    receipt["lfs"] =
        json!({"coverage_sha256":"0".repeat(64),"revisions":3,"objects":objects.len()});
    peer.imports.lock().unwrap().get_mut(&operation).unwrap().2 = Some(receipt.clone());
    if peer.lose_accept_reply.swap(false, SeqCst) {
        return text(500, "io_error");
    }
    let envelope = json!({"protocol_version":1,"request_id":operation,"operation_id":operation,
        "operation_state":"complete","ok":true,"result":receipt});
    axum::Json(envelope).into_response()
}

/// `PUT /<repository>/aq-lfs/objects/<sha256>`: one verified object of a
/// pending import's range.
async fn upload(
    State(peer): State<Arc<Peer>>,
    Segments((repository, sha256)): Segments<(Uuid, String)>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let scope = peer.record(
        "PUT",
        format!("/{repository}/aq-lfs/objects/{sha256}"),
        &headers,
    );
    let operation = &scope["aq-operation"];
    let size: u64 = scope["aq-lfs-size"].parse().unwrap();
    let Some((identity, objects, _)) = peer.imports.lock().unwrap().get(operation).cloned() else {
        return text(403, "lfs_scope_denied");
    };
    if identity["source"]["hex"] != scope["aq-lfs-source"] || objects.get(&sha256) != Some(&size) {
        return text(403, "lfs_scope_denied");
    }
    if body.len() as u64 != size || Digest::of(&body).as_str() != sha256 {
        return text(422, "lfs_object_corrupt");
    }
    (peer.lfs.store.lock().unwrap())
        .insert((repository.to_string(), sha256.clone()), body.to_vec());
    let mut verified = identity;
    verified["sha256"] = json!(sha256);
    verified["size"] = json!(size);
    axum::Json(verified).into_response()
}

/// `POST /<repository>/git-receive-pack`: record the push grant only.
async fn receive(
    State(peer): State<Arc<Peer>>,
    Segments(repository): Segments<Uuid>,
    headers: HeaderMap,
) -> Response {
    peer.record("POST", format!("/{repository}/git-receive-pack"), &headers);
    (
        [("content-type", "application/x-git-receive-pack-result")],
        Vec::<u8>::new(),
    )
        .into_response()
}

/// A Git bundle of `base..head` advertising the transfer ref, made by Git.
fn bundle(f: &Fixture, transfer: Uuid, base: &str, head: &str) -> Vec<u8> {
    let reference = format!("refs/aq-git/transfers/{transfer}");
    git(f.work.path(), &["update-ref", &reference, head]);
    let path = f.work.path().join(format!("{transfer}.bundle"));
    git(
        f.work.path(),
        &[
            "bundle",
            "create",
            "-q",
            path.to_str().unwrap(),
            &reference,
            &format!("^{base}"),
        ],
    );
    std::fs::read(path).unwrap()
}

/// A sibling bundle header for a scripted range: only its header is read.
fn scripted_bundle(transfer: Uuid, base: &str, head: &str) -> Vec<u8> {
    format!("# v2 git bundle\n-{base} sibling base\n{head} refs/aq-git/transfers/{transfer}\n\nPACK scripted").into_bytes()
}

struct Range {
    repository: Uuid,
    operation: Uuid,
    base: String,
    head: String,
}

impl Range {
    fn route(&self, f: &Fixture) -> String {
        f.route(self.repository)
    }
    fn body(&self, generation: u64) -> Vec<u8> {
        serde_json::to_vec(
            &json!({"operation_id":self.operation,"binding_generation":generation,
            "base":self.base,"head":self.head}),
        )
        .unwrap()
    }
    fn stage(&self, f: &Fixture, generation: u64, transfer: Uuid, bytes: &[u8]) -> String {
        format!(
            "{}/bundle?operation_id={}&binding_generation={generation}&base={}&head={}&transfer_id={transfer}&size={}&sha256={}",
            self.route(f),
            self.operation,
            self.base,
            self.head,
            bytes.len(),
            Digest::of(bytes).as_str()
        )
    }
    fn upload(&self, f: &Fixture, object: &[u8]) -> String {
        format!(
            "{}/{}?operation_id={}&binding_generation=1&base={}&head={}&size={}",
            self.route(f),
            Digest::of(object).as_str(),
            self.operation,
            self.base,
            self.head,
            object.len()
        )
    }
    async fn negotiate(&self, f: &Fixture) -> (u16, Value) {
        f.send("POST", &self.route(f), self.body(1)).await
    }
}

/// Revision 2 of the asset, then its revert, on the primary.
fn reverted(f: &Fixture) -> (String, String) {
    track(f.work.path(), &revision_two());
    let revision = commit_all(f.work.path(), "revision 2");
    git(f.work.path(), &["revert", "--no-edit", "HEAD"]);
    (revision, git(f.work.path(), &["rev-parse", "HEAD"]))
}

async fn import_row(
    f: &Fixture,
    operation: Uuid,
    repository: Uuid,
) -> Option<(Uuid, String, bool)> {
    sqlx::query_as(
        "SELECT import_operation_id,state,staging_released FROM lfs_checkpoint_imports
         WHERE attempt_id=$1 AND checkpoint_operation_id=$2 AND repository_id=$3",
    )
    .bind(f.attempt())
    .bind(operation)
    .bind(repository)
    .fetch_optional(f.pool())
    .await
    .unwrap()
}

/// One receive-pack request through the node's Git route updating the task
/// ref from no head to `head`; returns the status.
async fn push(f: &Fixture, head: &str) -> u16 {
    fn pkt(line: &str) -> String {
        format!("{:04x}{line}", line.len() + 4)
    }
    let command = pkt(&format!(
        "{} {head} {}\0report-status\n",
        "0".repeat(40),
        f.task_ref
    ));
    let response = aq_server::build_worker_router(f.c.case.env.env.state.clone())
        .oneshot(
            Request::post(format!("/v1/git/{}/git-receive-pack", f.repository))
                .header(
                    "authorization",
                    format!("Bearer {}", f.c.case.env.env.credential),
                )
                .header("aq-attempt", f.attempt().to_string())
                .header("content-type", "application/x-git-receive-pack-request")
                .body(Body::from(format!("{command}0000PACK")))
                .unwrap(),
        )
        .await
        .unwrap();
    response.status().as_u16()
}

#[tokio::test]
async fn staged_range_is_verified_once_pushed_under_its_scope_and_acknowledged() {
    let f = fixture_sources(true, &[]).await;
    let peer = Peer::start(&f).await;
    let (revision, head) = reverted(&f);
    let range = Range {
        repository: f.repository,
        operation: Uuid::new_v4(),
        base: f.base.clone(),
        head: head.clone(),
    };
    // Not staged yet: nothing to negotiate, nothing pushed under a scope.
    let (status, body) = range.negotiate(&f).await;
    assert_eq!(status, 409, "{body}");
    let transfer = Uuid::new_v4();
    let bytes = bundle(&f, transfer, &f.base, &head);
    let path = range.stage(&f, 1, transfer, &bytes);
    // An interrupted capture stages nothing and is retried.
    let (status, _) = f
        .send("PUT", &path, bytes[..bytes.len() / 2].to_vec())
        .await;
    assert_eq!(status, 400);
    let incoming = peer.git_root.join("artifacts/incoming");
    assert_eq!(
        std::fs::read_dir(&incoming).map(|d| d.count()).unwrap_or(0),
        0
    );
    assert_eq!(
        import_row(&f, range.operation, f.repository)
            .await
            .unwrap()
            .1,
        "staging"
    );
    // Concurrent identical requests and a replay give one staged artifact.
    let (first, second) = tokio::join!(
        f.send("PUT", &path, bytes.clone()),
        f.send("PUT", &path, bytes.clone())
    );
    assert_eq!(first.0, 200, "{}", first.1);
    assert_eq!(first, second);
    assert_eq!(f.send("PUT", &path, bytes.clone()).await, first);
    assert_eq!(std::fs::read_dir(&incoming).unwrap().count(), 1);
    let (import, staged, _) = import_row(&f, range.operation, f.repository).await.unwrap();
    assert_eq!(staged, "staged");
    // The manifest is the server's, from trusted state.
    let artifact: Uuid = sqlx::query_scalar(
        "SELECT artifact_handle FROM lfs_checkpoint_imports WHERE import_operation_id=$1",
    )
    .bind(import)
    .fetch_one(f.pool())
    .await
    .unwrap();
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(incoming.join(artifact.to_string()).join("manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        manifest["repository_identity"],
        "synthetic-native-repository"
    );
    assert_eq!(
        manifest["prerequisites"],
        json!([{"algorithm":"sha1","hex":f.base}])
    );
    assert_eq!(
        manifest["caller_correlation"]["import_operation_id"],
        json!(import)
    );

    // Missing: only the reverted intermediate revision's object.
    let (status, missing) = range.negotiate(&f).await;
    assert_eq!(
        (status, &missing),
        (200, &json!({"missing":[object(&revision_two())]}))
    );
    let mut corrupt = revision_two();
    corrupt[3] ^= 1;
    let (status, _) = f
        .send("PUT", &range.upload(&f, &revision_two()), corrupt)
        .await;
    assert_eq!(status, 400);
    let (status, body) = f
        .send("PUT", &range.upload(&f, b"outside"), b"outside".to_vec())
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(range.negotiate(&f).await, (200, missing.clone()));
    // A push before acceptance carries no candidate scope.
    assert_eq!(push(&f, &head).await, 200);
    let unscoped = peer.requests("git-receive-pack").pop().unwrap();
    assert!(!unscoped.contains_key("aq-attempt"), "{unscoped:?}");
    assert_ne!(unscoped["aq-operation"], import.to_string());
    let (status, body) = f
        .send("PUT", &range.upload(&f, &revision_two()), revision_two())
        .await;
    assert_eq!((status, body), (200, object(&revision_two())));

    // Accepted, but the reply is lost: nothing is acknowledged or recorded.
    peer.lose_accept_reply.store(true, SeqCst);
    let (status, _) = range.negotiate(&f).await;
    assert_eq!(status, 503);
    assert_eq!(
        import_row(&f, range.operation, f.repository)
            .await
            .unwrap()
            .1,
        "staged"
    );
    assert!(f.receipts().await.is_empty(), "premature custody receipt");
    // The same import converges on one receipt; replays repeat it.
    for _ in 0..2 {
        assert_eq!(range.negotiate(&f).await, (200, json!({"missing":[]})));
    }
    let (_, accepted, released) = import_row(&f, range.operation, f.repository).await.unwrap();
    assert_eq!((accepted.as_str(), released), ("accepted", true));
    assert_eq!(
        std::fs::read_dir(&incoming).unwrap().count(),
        0,
        "accepted staging kept"
    );
    let receipts = f.receipts().await;
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].0, Some(range.operation));
    assert_eq!(receipts[0].3, Some(import));
    assert!(
        f.covered(range.operation)
            .await
            .contains(&Digest::of(&revision_two()).as_str().to_owned())
    );
    // Every exchange of the import carried one scope.
    for headers in peer
        .requests("/aq-lfs/candidate")
        .iter()
        .chain(&peer.requests(Digest::of(&revision_two()).as_str()))
    {
        assert_eq!(headers["aq-operation"], import.to_string());
        assert_eq!(headers["aq-attempt"], f.attempt().to_string());
        assert_eq!(headers["aq-binding-generation"], "1");
        assert_eq!(headers["aq-base"], f.base);
        assert_eq!(headers["aq-task-ref"], f.task_ref);
    }

    // The accepted head is pushed under that scope; another head is not.
    assert_eq!(push(&f, &head).await, 200);
    let scoped = peer.requests("git-receive-pack").pop().unwrap();
    assert_eq!(scoped["aq-operation"], import.to_string());
    assert_eq!(scoped["aq-attempt"], f.attempt().to_string());
    assert_eq!(scoped["aq-binding-generation"], "1");
    assert_eq!(scoped["aq-base"], f.base);
    assert_eq!(push(&f, &revision).await, 200);
    assert!(
        !peer
            .requests("git-receive-pack")
            .pop()
            .unwrap()
            .contains_key("aq-attempt")
    );

    // The result is acknowledged only for the accepted range.
    f.push(&revision, &f.task_ref);
    let refused = f.acknowledge(&revision).await.unwrap_err();
    assert!(matches!(refused, AppError::WorkspaceSource(m) if m.contains("has not accepted")));
    f.push(&head, &f.task_ref);
    f.acknowledge(&head).await.unwrap();
    // A later sweep keeps the accepted import's transfer while its receipt is live.
    assert_eq!(
        aq_server::test_support::lfs_collect(&f.c.case.env.env.state)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn staging_refuses_wrong_scope_and_a_moved_binding_keeps_prior_custody() {
    let f = fixture_sources(true, &[("read", super::lfs_checkpoints::secondary_bytes())]).await;
    let peer = Peer::start(&f).await;
    let (_, head) = reverted(&f);
    let transfer = Uuid::new_v4();
    let bytes = bundle(&f, transfer, &f.base, &head);
    let range = Range {
        repository: f.repository,
        operation: Uuid::new_v4(),
        base: f.base.clone(),
        head: head.clone(),
    };
    let secondary = f.secondary.clone().unwrap();
    let read_only = Range {
        repository: secondary.repository,
        operation: range.operation,
        base: secondary.head.clone(),
        head: "f".repeat(40),
    };
    let other_base = Range {
        repository: f.repository,
        operation: range.operation,
        base: "c".repeat(40),
        head: head.clone(),
    };
    let wrong_digest = range
        .stage(&f, 1, transfer, &bytes)
        .replace(Digest::of(&bytes).as_str(), &"0".repeat(64));
    for (label, path, body, expected) in [
        ("digest", wrong_digest, bytes.clone(), 400),
        (
            "generation",
            range.stage(&f, 2, transfer, &bytes),
            bytes.clone(),
            403,
        ),
        (
            "base",
            other_base.stage(&f, 1, transfer, &bytes),
            bytes.clone(),
            403,
        ),
        (
            "read-only origin",
            read_only.stage(
                &f,
                1,
                transfer,
                &scripted_bundle(transfer, &read_only.base, &read_only.head),
            ),
            scripted_bundle(transfer, &read_only.base, &read_only.head),
            403,
        ),
        (
            "bundle of another transfer",
            range.stage(&f, 1, Uuid::new_v4(), &bytes),
            bytes.clone(),
            400,
        ),
    ] {
        let (status, body) = f.send("PUT", &path, body).await;
        assert_eq!(status, expected, "{label}: {body}");
    }
    let (status, _) = f
        .send("PUT", &range.stage(&f, 1, transfer, &bytes), bytes.clone())
        .await;
    assert_eq!(status, 200);
    // The transfer belongs to this checkpoint: another operation cannot reuse it.
    let reuse = Range {
        repository: f.repository,
        operation: Uuid::new_v4(),
        base: f.base.clone(),
        head: head.clone(),
    };
    let (status, _) = f
        .send("PUT", &reuse.stage(&f, 1, transfer, &bytes), bytes.clone())
        .await;
    assert_eq!(status, 409);
    // The binding moves on: a named refusal, nothing acknowledged.
    peer.generation_moved.store(true, SeqCst);
    let (status, body) = range.negotiate(&f).await;
    assert_eq!(status, 409, "{body}");
    assert!(
        body.to_string().contains("no longer the central binding"),
        "{body}"
    );
    assert_eq!(
        import_row(&f, range.operation, f.repository)
            .await
            .unwrap()
            .1,
        "staged"
    );
    assert!(f.receipts().await.is_empty());
    peer.generation_moved.store(false, SeqCst);
    // Without the advertised exchange, staging is refused outright.
    f.c.case.lfs_peer.source_exchange.store(false, SeqCst);
    let (status, _) = f
        .send("PUT", &range.stage(&f, 1, transfer, &bytes), bytes)
        .await;
    assert_eq!(status, 409);
}

#[tokio::test]
async fn writable_siblings_sharing_one_checkpoint_operation_stay_isolated() {
    let first_asset = b"first writable sibling asset".repeat(64);
    let second_asset = b"second writable sibling asset".repeat(64);
    let f = fixture_sources(
        false,
        &[
            ("write", first_asset.clone()),
            ("write", second_asset.clone()),
        ],
    )
    .await;
    let peer = Peer::start(&f).await;
    // The node lists its workspace grants, which freezes each writable one.
    let (status, listed) = f
        .send(
            "GET",
            &format!("/v1/git/grants/{}/workspaces", f.attempt()),
            Vec::new(),
        )
        .await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(
        listed["workspaces"].as_array().map(Vec::len),
        Some(2),
        "{listed}"
    );
    let operation = Uuid::new_v4();
    let mut ranges = Vec::new();
    for (sibling, revised) in f
        .siblings
        .iter()
        .zip([b"first revision".to_vec(), b"second revision".to_vec()])
    {
        let range = Range {
            repository: sibling.repository,
            operation,
            base: sibling.head.clone(),
            head: if revised[0] == b'f' {
                "1".repeat(40)
            } else {
                "2".repeat(40)
            },
        };
        let mut objects = BTreeMap::new();
        objects.insert(
            Digest::of(&sibling.bytes).as_str().to_owned(),
            sibling.bytes.len() as u64,
        );
        objects.insert(
            Digest::of(&revised).as_str().to_owned(),
            revised.len() as u64,
        );
        peer.ranges
            .lock()
            .unwrap()
            .insert(sibling.repository, objects);
        let transfer = Uuid::new_v4();
        let bytes = scripted_bundle(transfer, &range.base, &range.head);
        let (status, body) = f
            .send("PUT", &range.stage(&f, 1, transfer, &bytes), bytes)
            .await;
        assert_eq!(status, 200, "{body}");
        ranges.push((range, revised));
    }
    // One import each, under distinct import operations and refs.
    let imports: Vec<Uuid> = sqlx::query_scalar(
        "SELECT import_operation_id FROM lfs_checkpoint_imports WHERE attempt_id=$1 AND checkpoint_operation_id=$2 ORDER BY repository_id",
    )
    .bind(f.attempt())
    .bind(operation)
    .fetch_all(f.pool())
    .await
    .unwrap();
    assert_eq!(imports.len(), 2);
    assert_ne!(imports[0], imports[1]);
    let (first, second) = (&ranges[0], &ranges[1]);
    for (range, revised) in [first, second] {
        assert_eq!(
            range.negotiate(&f).await,
            (200, json!({"missing":[object(revised)]}))
        );
    }
    // One sibling's object is outside the other's range.
    let (status, _) = f
        .send("PUT", &second.0.upload(&f, &first.1), first.1.clone())
        .await;
    assert_eq!(status, 403);
    let (status, _) = f
        .send("PUT", &first.0.upload(&f, &first.1), first.1.clone())
        .await;
    assert_eq!(status, 200);
    assert_eq!(first.0.negotiate(&f).await, (200, json!({"missing":[]})));
    assert_eq!(
        second.0.negotiate(&f).await,
        (200, json!({"missing":[object(&second.1)]})),
        "isolation"
    );
    let (status, _) = f
        .send("PUT", &second.0.upload(&f, &second.1), second.1.clone())
        .await;
    assert_eq!(status, 200);
    assert_eq!(second.0.negotiate(&f).await, (200, json!({"missing":[]})));
    let receipts: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT repository_id,operation_id FROM lfs_source_receipts WHERE attempt_id=$1 AND kind='checkpoint' ORDER BY repository_id",
    )
    .bind(f.attempt())
    .fetch_all(f.pool())
    .await
    .unwrap();
    let mut expected: Vec<_> = f
        .siblings
        .iter()
        .map(|s| (s.repository, Some(operation)))
        .collect();
    expected.sort();
    assert_eq!(receipts, expected);
    // Each sibling's result head is covered by its own import only.
    for (range, _) in [first, second] {
        gate(&f, range.repository, operation, &range.head)
            .await
            .unwrap();
        assert!(
            gate(&f, range.repository, operation, &"3".repeat(40))
                .await
                .is_err()
        );
        assert!(
            gate(&f, range.repository, Uuid::new_v4(), &range.head)
                .await
                .is_err()
        );
    }
}

/// A writable sibling's workspace result gate for `head` under `operation`.
async fn gate(f: &Fixture, repository: Uuid, operation: Uuid, head: &str) -> Result<(), AppError> {
    let node = auth(&f.c).await;
    let state = &f.c.case.env.env.state;
    aq_server::test_support::lfs_require_workspace(
        state,
        &node,
        f.attempt(),
        repository,
        Some(operation),
        head,
    )
    .await
}
