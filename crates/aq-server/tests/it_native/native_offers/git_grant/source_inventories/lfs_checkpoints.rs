//! Git LFS L9: restart-safe checkpoint acceptance and central custody. The
//! deterministic local peer derives each range from a disposable Git
//! repository (every commit's pointer blobs, intermediate revisions
//! included); receipts and releases are real private PostgreSQL state.
use super::*;
use crate::common::native_offer::{lfs_fixture_bytes, lfs_pointer, lfs_range};
<<<<<<< HEAD
use aq_server::test_support::{lfs_collect, lfs_require_pushed};
use std::path::{Path, PathBuf};

const ATTRIBUTES: &str = "*.bin filter=lfs diff=lfs merge=lfs -text\n";
const ASSET: &str = "design/brand logo.bin";

fn revision_two() -> Vec<u8> {
=======
use aq_admission::{
    Label,
    transport::{Feature, ProcessOutcome, ResultReport, StopReason},
};
use aq_server::profiled_execution::{registration, results, stopped};
use aq_server::test_support::{lfs_collect, lfs_require_pushed};
use std::path::{Path, PathBuf};

pub(super) const ATTRIBUTES: &str = "*.bin filter=lfs diff=lfs merge=lfs -text\n";
pub(super) const ASSET: &str = "design/brand logo.bin";

pub(super) fn revision_two() -> Vec<u8> {
>>>>>>> refs/remotes/central/main
    let mut bytes = lfs_fixture_bytes();
    bytes.extend_from_slice(b"revision 2");
    bytes
}

<<<<<<< HEAD
fn object(bytes: &[u8]) -> Value {
    json!({"sha256":Digest::of(bytes),"size":bytes.len()})
}

fn track(work: &Path, bytes: &[u8]) {
=======
pub(super) fn object(bytes: &[u8]) -> Value {
    json!({"sha256":Digest::of(bytes),"size":bytes.len()})
}

pub(super) fn track(work: &Path, bytes: &[u8]) {
>>>>>>> refs/remotes/central/main
    std::fs::create_dir_all(work.join("design")).unwrap();
    std::fs::write(work.join("design/.gitattributes"), ATTRIBUTES).unwrap();
    std::fs::write(work.join(ASSET), lfs_pointer(bytes)).unwrap();
}

<<<<<<< HEAD
fn commit_all(work: &Path, message: &str) -> String {
=======
pub(super) fn commit_all(work: &Path, message: &str) -> String {
>>>>>>> refs/remotes/central/main
    git(work, &["add", "-A"]);
    git(work, &["commit", "-m", message]);
    git(work, &["rev-parse", "HEAD"])
}

<<<<<<< HEAD
struct Fixture {
    c: Prepared,
    work: tempfile::TempDir,
    bare: PathBuf,
    repository: Uuid,
    base: String,
    task_ref: String,
=======
pub(super) struct Fixture {
    pub(super) c: Prepared,
    pub(super) granted: aq_admission::control::InitialGrantDelivery,
    pub(super) work: tempfile::TempDir,
    pub(super) bare: PathBuf,
    pub(super) repository: Uuid,
    pub(super) base: String,
    pub(super) task_ref: String,
    /// The independently authorized read-only LFS sibling, if any.
    pub(super) secondary: Option<Secondary>,
    /// Every sibling source the fixture added, in order.
    pub(super) siblings: Vec<Secondary>,
}

/// A read-only sibling source whose inventory tracks one secondary asset.
#[derive(Clone)]
pub(super) struct Secondary {
    pub(super) repository: Uuid,
    pub(super) head: String,
    pub(super) bytes: Vec<u8>,
}

/// The secondary asset: distinct bytes from the parent's assets.
pub(super) fn secondary_bytes() -> Vec<u8> {
    let mut bytes = b"secondary read-only asset ".to_vec();
    bytes.extend((0..=255u8).rev().cycle().take(64 * 1024));
    bytes
}

/// Register a sibling of the task with `access` whose inventory at `head`
/// tracks `bytes`; central storage already holds them.
async fn add_secondary(case: &Case, bytes: Vec<u8>, access: &str) -> Secondary {
    {
        let (project, repository, head) = (Uuid::new_v4(), Uuid::new_v4(), "e".repeat(40));
        let pool = &case.env.env.pool;
        sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,jsonb_build_object('enabled',true,'repository_id',$2::text,'repository_binding_generation',1),1,'{}')")
            .bind(project).bind(repository.to_string()).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO task_workspace_sources(home_project_id,task_id,target_project_id,project_revision,repository_id,binding_generation,commit_oid,access,state) VALUES($1,$2,$3,1,$4,1,$5,$6,'approved')")
            .bind(case.env.lineage.project_id).bind(case.env.lineage.task_id).bind(project).bind(repository).bind(&head).bind(access)
            .execute(pool).await.unwrap();
        let digest = Digest::of(&bytes);
        let manifest = serde_json::to_vec(&json!({"repository_id":repository,"binding_generation":1,"checkout_head":head,
            "entries":[{"path":"assets/secondary.bin","mode":"100644","blob_oid":"c".repeat(40),"sha256":digest,"size":bytes.len()}]})).unwrap();
        let manifest_digest = Digest::of(&manifest);
        let descriptor = json!({"repository_id":repository,"binding_generation":1,"checkout_head":head,
            "manifest_sha256":manifest_digest,"manifest_size":manifest.len()});
        case.lfs_manifests
            .lock()
            .unwrap()
            .insert(manifest_digest.as_str().into(), manifest);
        case.source_inventories.lock().unwrap().insert((repository, head.clone()),
            json!({"repository_id":repository,"binding_generation":1,"checkout_head":head,"lfs_v1":descriptor,"submodules":[]}));
        case.lfs_peer.store.lock().unwrap().insert(
            (repository.to_string(), digest.as_str().into()),
            bytes.clone(),
        );
        Secondary {
            repository,
            head,
            bytes,
        }
    }
>>>>>>> refs/remotes/central/main
}

/// A granted attempt on a disposable repository. With `lfs` the base tracks
/// `design/brand logo.bin` (bytes(range(256)) * 4096) and central storage
/// already holds it; otherwise the base is an ordinary plain branch.
async fn fixture(lfs: bool) -> Fixture {
<<<<<<< HEAD
=======
    fixture_with(lfs, false).await
}

/// [`fixture`], optionally beside a read-only LFS sibling. The bare
/// repository logs every task ref update, so ref advances can be counted.
pub(super) async fn fixture_with(lfs: bool, secondary: bool) -> Fixture {
    let sources: &[(&str, Vec<u8>)] = if secondary {
        &[("read", secondary_bytes())]
    } else {
        &[]
    };
    fixture_sources(lfs, sources).await
}

/// [`fixture_with`] beside one sibling per `(access, asset bytes)`.
pub(super) async fn fixture_sources(lfs: bool, sources: &[(&str, Vec<u8>)]) -> Fixture {
>>>>>>> refs/remotes/central/main
    let mut case = native_offer::setup_source_features().await;
    let work = tempfile::tempdir().unwrap();
    git(work.path(), &["init", "-b", "main"]);
    std::fs::write(work.path().join("README"), "plain\n").unwrap();
    if lfs {
        track(work.path(), &lfs_fixture_bytes());
    }
    commit_all(work.path(), "base");
    let bare = repository_path(&case);
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    git(
        work.path(),
        &["clone", "--bare", ".", bare.to_str().unwrap()],
    );
<<<<<<< HEAD
=======
    git(&bare, &["config", "core.logAllRefUpdates", "always"]);
>>>>>>> refs/remotes/central/main
    let base = git(&bare, &["rev-parse", "HEAD"]);
    case.pin_source(base.clone()).await;
    let repository = case.env.frozen.project.binding.repository_id;
    if lfs {
        install_inventory(&case, repository, &base, vec![], true).unwrap();
        let bytes = lfs_fixture_bytes();
        case.lfs_peer.store.lock().unwrap().insert(
            (repository.to_string(), Digest::of(&bytes).as_str().into()),
            bytes,
        );
    }
<<<<<<< HEAD
    enroll(&mut case, true);
    let offer = feature_offer(&case, lfs).await;
    let c = setup_from(case, offer).await;
    grant(&c).await.unwrap();
    let task_ref = aq_delivery::commands::task_branch(c.case.env.lineage.task_id);
    Fixture {
        c,
=======
    let mut siblings = Vec::new();
    for (access, bytes) in sources {
        siblings.push(add_secondary(&case, bytes.clone(), access).await);
    }
    let secondary = (sources.first())
        .filter(|(access, _)| *access == "read")
        .and(siblings.first().cloned());
    enroll(&mut case, true);
    let offer = feature_offer(&case, lfs || !siblings.is_empty()).await;
    let c = setup_from(case, offer).await;
    let granted = grant(&c).await.unwrap();
    let task_ref = aq_delivery::commands::task_branch(c.case.env.lineage.task_id);
    Fixture {
        c,
        granted,
>>>>>>> refs/remotes/central/main
        work,
        bare,
        repository,
        base,
        task_ref,
<<<<<<< HEAD
=======
        secondary,
        siblings,
>>>>>>> refs/remotes/central/main
    }
}

impl Fixture {
<<<<<<< HEAD
    fn attempt(&self) -> Uuid {
        self.c.request.binding.attempt_id
    }

    fn route(&self, repository: Uuid) -> String {
=======
    pub(super) fn attempt(&self) -> Uuid {
        self.c.request.binding.attempt_id
    }

    pub(super) fn route(&self, repository: Uuid) -> String {
>>>>>>> refs/remotes/central/main
        format!(
            "/v1/git/grants/{}/workspaces/lfs/{repository}/checkpoint",
            self.attempt()
        )
    }

<<<<<<< HEAD
    async fn send(&self, method: &str, path: &str, body: Vec<u8>) -> (u16, Value) {
=======
    pub(super) async fn send(&self, method: &str, path: &str, body: Vec<u8>) -> (u16, Value) {
>>>>>>> refs/remotes/central/main
        let response = aq_server::build_worker_router(self.c.case.env.env.state.clone())
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header(
                        "authorization",
                        format!("Bearer {}", self.c.case.env.env.credential),
                    )
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes))),
        )
    }

<<<<<<< HEAD
    async fn negotiate(&self, operation: Uuid, base: &str, head: &str) -> (u16, Value) {
=======
    pub(super) async fn negotiate(&self, operation: Uuid, base: &str, head: &str) -> (u16, Value) {
>>>>>>> refs/remotes/central/main
        let range =
            json!({"operation_id":operation,"binding_generation":1,"base":base,"head":head});
        self.send(
            "POST",
            &self.route(self.repository),
            serde_json::to_vec(&range).unwrap(),
        )
        .await
    }

<<<<<<< HEAD
    async fn put(&self, operation: Uuid, base: &str, head: &str, bytes: &[u8]) -> (u16, Value) {
=======
    pub(super) async fn put(
        &self,
        operation: Uuid,
        base: &str,
        head: &str,
        bytes: &[u8],
    ) -> (u16, Value) {
>>>>>>> refs/remotes/central/main
        self.put_body(operation, base, head, bytes, bytes.to_vec())
            .await
    }

<<<<<<< HEAD
    async fn put_body(
=======
    pub(super) async fn put_body(
>>>>>>> refs/remotes/central/main
        &self,
        operation: Uuid,
        base: &str,
        head: &str,
        object: &[u8],
        body: Vec<u8>,
    ) -> (u16, Value) {
        let path = format!(
            "{}/{}?operation_id={operation}&binding_generation=1&base={base}&head={head}&size={}",
            self.route(self.repository),
            Digest::of(object).as_str(),
            object.len()
        );
        self.send("PUT", &path, body).await
    }

<<<<<<< HEAD
    fn push(&self, head: &str, reference: &str) {
=======
    pub(super) fn push(&self, head: &str, reference: &str) {
>>>>>>> refs/remotes/central/main
        git(
            self.work.path(),
            &[
                "push",
                "-f",
                self.bare.to_str().unwrap(),
                &format!("{head}:{reference}"),
            ],
        );
    }

    /// Stage the candidate as a retained source transfer whose verified Git
    /// import is `head`, without advancing the task ref.
<<<<<<< HEAD
    async fn stage(&self, head: &str) -> Uuid {
=======
    pub(super) async fn stage(&self, head: &str) -> Uuid {
>>>>>>> refs/remotes/central/main
        let (transfer, artifact, import) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        self.push(head, &format!("refs/aq-git/transfers/{artifact}"));
        let node = auth(&self.c).await.id();
        let manifest = json!({"transfer_id":transfer,"artifact_id":artifact,
            "checkpoint":{"algorithm":"sha1","hex":head},
            "source":{"repository_id":self.repository,"binding_generation":1}});
        sqlx::query("INSERT INTO source_transfers(transfer_id,attempt_id,node_id,repository_id,artifact_id,import_operation_id,manifest,state,receipt) VALUES($1,$2,$3,$4,$5,$6,$7,'retained',$8)")
            .bind(transfer).bind(self.attempt()).bind(node).bind(self.repository).bind(artifact).bind(import)
            .bind(manifest).bind(json!({"receipt_id":import}))
            .execute(self.pool()).await.unwrap();
        import
    }

<<<<<<< HEAD
    fn pool(&self) -> &sqlx::PgPool {
=======
    pub(super) fn pool(&self) -> &sqlx::PgPool {
>>>>>>> refs/remotes/central/main
        &self.c.case.env.env.pool
    }

    /// Checkpoint receipts: operation, base, head, staged candidate, objects.
<<<<<<< HEAD
    async fn receipts(&self) -> Vec<(Option<Uuid>, String, String, Option<Uuid>, i32)> {
=======
    pub(super) async fn receipts(&self) -> Vec<(Option<Uuid>, String, String, Option<Uuid>, i32)> {
>>>>>>> refs/remotes/central/main
        sqlx::query_as("SELECT operation_id,base,head,candidate_receipt_id,object_count FROM lfs_source_receipts WHERE attempt_id=$1 AND kind='checkpoint' ORDER BY recorded_at_ms,receipt_id")
            .bind(self.attempt())
            .fetch_all(self.pool())
            .await
            .unwrap()
    }

<<<<<<< HEAD
    async fn covered(&self, operation: Uuid) -> Vec<String> {
=======
    pub(super) async fn covered(&self, operation: Uuid) -> Vec<String> {
>>>>>>> refs/remotes/central/main
        sqlx::query_scalar("SELECT o.sha256 FROM lfs_source_objects o JOIN lfs_source_receipts r USING(receipt_id) WHERE r.attempt_id=$1 AND r.operation_id=$2 ORDER BY o.sha256")
            .bind(self.attempt())
            .bind(operation)
            .fetch_all(self.pool())
            .await
            .unwrap()
    }

<<<<<<< HEAD
    async fn acknowledge(&self, head: &str) -> Result<(), aq_server::error::AppError> {
=======
    pub(super) async fn acknowledge(&self, head: &str) -> Result<(), aq_server::error::AppError> {
>>>>>>> refs/remotes/central/main
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("aq-pushed-ref", self.task_ref.parse().unwrap());
        headers.insert("aq-pushed-head", head.parse().unwrap());
        // A terminal report has its own report and operation IDs.
        lfs_require_pushed(
            &self.c.case.env.env.state,
            &auth(&self.c).await,
            (self.attempt(), Uuid::new_v4(), Uuid::new_v4()),
            &headers,
        )
        .await
    }

    /// The consumer behind `operation` finishes (its task settled).
<<<<<<< HEAD
    async fn finish(&self, operation: Uuid) {
=======
    pub(super) async fn finish(&self, operation: Uuid) {
>>>>>>> refs/remotes/central/main
        sqlx::query("UPDATE lfs_source_receipts SET released_at_ms=1 WHERE operation_id=$1")
            .bind(operation)
            .execute(self.pool())
            .await
            .unwrap();
    }

<<<<<<< HEAD
    fn stored(&self, bytes: &[u8]) -> bool {
=======
    pub(super) fn stored(&self, bytes: &[u8]) -> bool {
>>>>>>> refs/remotes/central/main
        self.c.case.lfs_peer.store.lock().unwrap().contains_key(&(
            self.repository.to_string(),
            Digest::of(bytes).as_str().into(),
        ))
    }

<<<<<<< HEAD
    fn requests(&self, operation: &str) -> Vec<Value> {
=======
    pub(super) fn requests(&self, operation: &str) -> Vec<Value> {
>>>>>>> refs/remotes/central/main
        self.c
            .case
            .lfs_peer
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r["operation"] == operation)
            .cloned()
            .collect()
    }
<<<<<<< HEAD
=======

    /// The task ref's update count in central Git (its reflog).
    pub(super) fn ref_advances(&self) -> usize {
        let log = git(
            &self.bare,
            &["reflog", "show", "--format=%H", &self.task_ref],
        );
        log.lines().filter(|l| !l.is_empty()).count()
    }

    /// Start the attempt and record its host stop, as the native worker
    /// does before it reports the terminal result.
    pub(super) async fn stop(&self, reason: StopReason) -> Stopped {
        let case = &self.c.case;
        let state = &case.env.env.state;
        let start = crate::native_offers::handoff::start(case, &self.granted).await;
        let mut stop = crate::common::native_started::stop_request(&start);
        stop.evidence.stop_operation_id = Uuid::new_v4();
        stop.evidence.reason = reason;
        // The stop and result owners need host stop evidence: the synthetic
        // host advertises it for the rest of the test.
        let pool = &case.env.env.pool;
        let native: Value =
            sqlx::query_scalar("SELECT state->'native' FROM execution_nodes WHERE node_id=$1")
                .bind(case.request.identity.node_id)
                .fetch_one(pool)
                .await
                .unwrap();
        let mut capable: registration::NativeRegistration = serde_json::from_value(native).unwrap();
        if !capable
            .request
            .features
            .contains(&Feature::HostStopEvidenceV1)
        {
            capable.request.features.push(Feature::HostStopEvidenceV1);
        }
        capable.semantic_digest = registration::semantic_digest(&capable.request).unwrap();
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE execution_nodes SET state=jsonb_set(state,'{native}',$2) WHERE node_id=$1",
        )
        .bind(case.request.identity.node_id)
        .bind(json!(capable))
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        stopped::record(state, &auth(&self.c).await, &stop)
            .await
            .unwrap();
        Stopped { start, stop }
    }

    /// One terminal report of the stopped attempt with its own report and
    /// operation IDs (not the checkpoint operation's).
    pub(super) fn report(&self, stopped: &Stopped, outcome: ProcessOutcome) -> ResultReport {
        ResultReport {
            agent_turns: None,
            schema_version: 1,
            operation_id: Uuid::new_v4(),
            report_id: Uuid::new_v4(),
            identity: self.c.case.request.identity.clone(),
            binding: stopped.start.binding.clone(),
            supersedes: None,
            outcome,
            stop: stopped.stop.evidence.clone(),
            source_receipt_ids: vec![],
            pending_effect_ids: vec![],
            conclusion: Label::new("Stopped with the LFS asset revision retained").unwrap(),
        }
    }

    /// Record `report` naming the task ref at `head` through the actual
    /// terminal result owner the worker route calls: the LFS acknowledgement
    /// gate, the pushed-ref confirmation and the result record.
    pub(super) async fn record(
        &self,
        report: &ResultReport,
        head: &str,
    ) -> Result<(), aq_server::error::AppError> {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("aq-pushed-ref", self.task_ref.parse().unwrap());
        headers.insert("aq-pushed-head", head.parse().unwrap());
        results::record_pushed(
            &self.c.case.env.env.state,
            &auth(&self.c).await,
            report,
            &headers,
        )
        .await
        .map(|_| ())
    }

    /// Recorded terminal reports of the attempt.
    pub(super) async fn results(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM profiled_result_reports WHERE attempt_id=$1")
            .bind(self.attempt())
            .fetch_one(self.pool())
            .await
            .unwrap()
    }

    /// Every custody receipt of the attempt: kind, repository, receipt.
    pub(super) async fn all_receipts(&self) -> Vec<(String, Uuid, Uuid)> {
        sqlx::query_as("SELECT kind,repository_id,receipt_id FROM lfs_source_receipts WHERE attempt_id=$1 ORDER BY kind,repository_id")
            .bind(self.attempt())
            .fetch_all(self.pool())
            .await
            .unwrap()
    }
}

pub(super) struct Stopped {
    pub(super) start: aq_admission::started::Request,
    pub(super) stop: aq_admission::stopped::Request,
>>>>>>> refs/remotes/central/main
}

#[tokio::test]
async fn reverted_intermediate_asset_needs_custody_and_crashes_yield_one_receipt() {
    let f = fixture(true).await;
    let (v1, v2) = (lfs_fixture_bytes(), revision_two());
    track(f.work.path(), &v2);
    let revision = commit_all(f.work.path(), "revision 2");
    git(f.work.path(), &["revert", "--no-edit", "HEAD"]);
    let head = git(f.work.path(), &["rev-parse", "HEAD"]);
    // The head tree names only the original asset; the range still needs
    // the reverted revision so either retained revision can be checked out.
    assert!(
        lfs_range(&f.bare, &f.base, &revision).is_none(),
        "not central yet"
    );
    let operation = Uuid::new_v4();
    // Neither the task ref nor a staged candidate carries the range yet.
    assert_eq!(f.negotiate(operation, &f.base, &head).await.0, 409);
    let candidate = f.stage(&head).await;
    let range = lfs_range(&f.bare, &f.base, &head).unwrap();
    assert_eq!(range.len(), 2);
    let (status, body) = f.negotiate(operation, &f.base, &head).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({"missing":[object(&v2)]}));
    // A missing intermediate object prevents acknowledgement; nothing is
    // recorded and the staged candidate stays.
    f.push(&head, &f.task_ref);
    let refused = format!("{:?}", f.acknowledge(&head).await.unwrap_err());
    assert!(refused.contains(Digest::of(&v2).as_str()), "{refused}");
    assert!(f.receipts().await.is_empty());
    git(&f.bare, &["update-ref", "-d", &f.task_ref]);

    // Wrong generation, wrong base and an object outside the range are refused.
    let wrong = json!({"operation_id":operation,"binding_generation":2,"base":f.base,"head":head});
    let (status, _) = f
        .send(
            "POST",
            &f.route(f.repository),
            serde_json::to_vec(&wrong).unwrap(),
        )
        .await;
    assert_eq!(status, 403);
    assert_eq!(f.negotiate(operation, &revision, &head).await.0, 403);
    assert_eq!(
        f.put(operation, &f.base, &head, b"other asset").await.0,
        403
    );

    // Interrupted before central acceptance: nothing commits.
    let (status, _) = f
        .put_body(operation, &f.base, &head, &v2, v2[..v2.len() - 1].to_vec())
        .await;
    assert_eq!(status, 400);
    assert!(!f.stored(&v2));
    // Accepted centrally, then the reply is lost before persistence.
    f.c.case
        .lfs_peer
        .lose_upload_reply
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (status, _) = f.put(operation, &f.base, &head, &v2).await;
    assert_eq!(status, 503);
    assert!(f.stored(&v2));
    assert!(f.receipts().await.is_empty());
    // The replay commits nothing again and records the one receipt.
    for _ in 0..2 {
        let (status, body) = f.put(operation, &f.base, &head, &v2).await;
        assert_eq!((status, body), (200, object(&v2)));
    }
    assert_eq!(
        *f.c.case.lfs_peer.checkpoint_uploads.lock().unwrap(),
        [operation]
    );
    let (status, body) = f.negotiate(operation, &f.base, &head).await;
    assert_eq!((status, body), (200, json!({"missing":[]})));
    let receipts = f.receipts().await;
    assert_eq!(receipts.len(), 1);
    assert_eq!(
        receipts[0],
        (
            Some(operation),
            f.base.clone(),
            head.clone(),
            Some(candidate),
            2
        )
    );
    let mut both = vec![
        Digest::of(&v1).as_str().to_owned(),
        Digest::of(&v2).as_str().to_owned(),
    ];
    both.sort();
    assert_eq!(f.covered(operation).await, both);

    // One ref advance; the terminal report's own IDs reuse the receipt.
    f.push(&head, &f.task_ref);
    f.acknowledge(&head).await.unwrap();
    f.acknowledge(&head).await.unwrap();
    assert_eq!(f.receipts().await.len(), 1);
    let inventory: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM lfs_source_receipts WHERE attempt_id=$1 AND kind='inventory'",
    )
    .bind(f.attempt())
    .fetch_one(f.pool())
    .await
    .unwrap();
    assert_eq!(inventory, 1);

    // Lost or corrupt central content prevents acknowledgement again and
    // keeps the receipt and the pushed work intact.
    f.c.case
        .lfs_peer
        .store
        .lock()
        .unwrap()
        .remove(&(f.repository.to_string(), Digest::of(&v2).as_str().into()));
    let refused = format!("{:?}", f.acknowledge(&head).await.unwrap_err());
    assert!(
        refused.contains(Digest::of(&v2).as_str()) && refused.contains(&operation.to_string()),
        "{refused}"
    );
    assert_eq!(f.receipts().await.len(), 1);
    assert_eq!(git(&f.bare, &["rev-parse", &f.task_ref]), head);

    // The exact serialized peer requests carry the checkpoint operation and
    // range. Only the acknowledgement attempted before any receipt existed
    // falls back to that report's own operation.
    let scope = json!({"attempt_id":f.attempt(),"operation_id":operation,"task_ref":f.task_ref,"base":f.base,"head":head});
    let (mine, fallback): (Vec<_>, Vec<_>) = f
        .requests("source.lfs_checkpoint")
        .into_iter()
        .partition(|r| r["params"]["checkpoint"]["operation_id"] == json!(operation));
    assert_eq!(fallback.len(), 1);
    for request in mine.iter().chain(&fallback) {
        assert_eq!(request["repository_id"], json!(f.repository));
        assert_eq!(request["expected_binding_generation"], 1);
    }
    for request in mine {
        assert_eq!(request["params"], json!({"checkpoint":scope}));
    }
    let uploads = f.requests("source.lfs_checkpoint_put");
    assert_eq!(uploads.len(), 2, "interrupted and committed uploads only");
    for request in uploads {
        assert_eq!(request["operation_id"], json!(operation));
        assert_eq!(
            request["params"],
            json!({"checkpoint":scope,"object":object(&v2)})
        );
    }
}

#[tokio::test]
async fn first_lfs_addition_on_a_plain_branch_and_ordinary_results() {
    let f = fixture(false).await;
    // An ordinary checkpoint keeps the legacy path: no LFS peer exchange.
    std::fs::write(f.work.path().join("README"), "ordinary edit\n").unwrap();
    let plain = commit_all(f.work.path(), "ordinary");
    f.push(&plain, &f.task_ref);
    f.acknowledge(&plain).await.unwrap();
    assert!(f.c.case.lfs_peer.requests.lock().unwrap().is_empty());

    let v1 = lfs_fixture_bytes();
    track(f.work.path(), &v1);
    let head = commit_all(f.work.path(), "first LFS asset");
    let operation = Uuid::new_v4();
    let candidate = f.stage(&head).await;
    let (status, body) = f.negotiate(operation, &f.base, &head).await;
    assert_eq!((status, body), (200, json!({"missing":[object(&v1)]})));
    // Only the frozen start of the primary grant is a base.
    assert_eq!(f.negotiate(operation, &plain, &head).await.0, 403);
    let (status, body) = f.put(operation, &f.base, &head, &v1).await;
    assert_eq!((status, body), (200, object(&v1)));
    let receipts = f.receipts().await;
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].3, Some(candidate));
    f.push(&head, &f.task_ref);
    f.acknowledge(&head).await.unwrap();
    assert_eq!(f.receipts().await.len(), 1);
}

#[tokio::test]
async fn shared_objects_leave_central_storage_after_the_last_consumer_only() {
    let f = fixture(false).await;
    let v1 = lfs_fixture_bytes();
    track(f.work.path(), &v1);
    let first = commit_all(f.work.path(), "asset");
    std::fs::write(f.work.path().join("README"), "second\n").unwrap();
    let second = commit_all(f.work.path(), "second");
    f.push(&second, &f.task_ref);
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    f.stage(&first).await;
    assert_eq!(f.negotiate(a, &f.base, &first).await.0, 200);
    assert_eq!(f.put(a, &f.base, &first, &v1).await.0, 200);
    // The second consumer shares the verified bytes without a new upload.
    let (status, body) = f.negotiate(b, &f.base, &second).await;
    assert_eq!((status, body), (200, json!({"missing":[]})));
    assert_eq!(f.receipts().await.len(), 2);
    let state = &f.c.case.env.env.state;
    f.finish(a).await;
    assert_eq!(lfs_collect(state).await.unwrap(), 0);
    assert!(f.stored(&v1));
    assert!(f.requests("source.lfs_release").is_empty());

    // The last consumer finishes; the release is interrupted after the
    // central deletion and replays as the same operation.
    f.finish(b).await;
    f.c.case
        .lfs_peer
        .lose_release_reply
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(lfs_collect(state).await.unwrap(), 0);
    assert!(!f.stored(&v1));
    assert_eq!(lfs_collect(state).await.unwrap(), 1);
    assert_eq!(lfs_collect(state).await.unwrap(), 0);
    let releases = f.requests("source.lfs_release");
    assert_eq!(releases.len(), 2);
    assert_eq!(releases[0]["operation_id"], releases[1]["operation_id"]);
    assert_eq!(releases[0]["params"], json!({"objects":[object(&v1)]}));

    // A later consumer must upload the released bytes again.
    let c = Uuid::new_v4();
    let (status, body) = f.negotiate(c, &f.base, &second).await;
    assert_eq!((status, body), (200, json!({"missing":[object(&v1)]})));
    assert_eq!(f.put(c, &f.base, &second, &v1).await.0, 200);
    assert_eq!(f.receipts().await.len(), 3);
    assert_eq!(lfs_collect(state).await.unwrap(), 0);
    assert!(f.stored(&v1));
}

#[tokio::test]
async fn cancelled_attempts_cannot_checkpoint_or_acknowledge() {
    let f = fixture(true).await;
    track(f.work.path(), &revision_two());
    let head = commit_all(f.work.path(), "revision 2");
    f.push(&head, &f.task_ref);
    let operation = Uuid::new_v4();
    assert_eq!(f.negotiate(operation, &f.base, &head).await.0, 200);
    let (status, body) = crate::common::native_cancellation::cancel(
        &f.c.case.env.env.state,
        f.attempt(),
        Uuid::new_v4(),
        "owner cancelled",
    )
    .await;
    assert!(status.is_success(), "{body}");
    assert_eq!(f.negotiate(operation, &f.base, &head).await.0, 403);
    assert_eq!(
        f.put(operation, &f.base, &head, &revision_two()).await.0,
        403
    );
    assert!(f.acknowledge(&head).await.is_err());
    assert!(f.receipts().await.is_empty());
}

#[tokio::test]
async fn read_only_sources_never_name_a_checkpoint_range() {
<<<<<<< HEAD
    // A read-only LFS source (here beside a writable child) never names a
    // checkpoint range of its own.
    let (c, _) = setup_read_only_lfs_offer().await;
    grant(&c).await.unwrap();
    let attempt = c.request.binding.attempt_id;
    let read_only: Uuid = sqlx::query_scalar(
        "SELECT repository_id FROM task_workspace_sources WHERE task_id=$1 AND access='read'",
    )
    .bind(c.case.env.lineage.task_id)
    .fetch_one(&c.case.env.env.pool)
    .await
    .unwrap();
=======
    // A pinned LFS child beside a writable sibling cannot name a checkpoint range.
    let (c, _) = setup_read_only_lfs_offer().await;
    let attempt = c.request.binding.attempt_id;
    let (status, bytes) = get(&c.case, &format!("/v1/git/grants/{attempt}/workspaces")).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let sources = body["workspaces"].as_array().unwrap();
    assert!(
        sources
            .iter()
            .any(|s| s["access"] == "write" && s["lfs_v1"].is_object())
    );
    let child = sources
        .iter()
        .find(|s| s["submodule_v1"].is_object())
        .unwrap();
    assert_eq!(child["access"], "read");
    assert!(child["lfs_v1"].is_object());
    let read_only = child["repository_id"].as_str().unwrap();
    grant(&c).await.unwrap();
>>>>>>> refs/remotes/central/main
    let range = json!({"operation_id":Uuid::new_v4(),"binding_generation":1,"base":"a".repeat(40),"head":"c".repeat(40)});
    let response = aq_server::build_worker_router(c.case.env.env.state.clone())
        .oneshot(
            Request::post(format!(
                "/v1/git/grants/{attempt}/workspaces/lfs/{read_only}/checkpoint"
            ))
            .header(
                "authorization",
                format!("Bearer {}", c.case.env.env.credential),
            )
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&range).unwrap()))
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    assert!(c.case.lfs_peer.requests.lock().unwrap().is_empty());
}
