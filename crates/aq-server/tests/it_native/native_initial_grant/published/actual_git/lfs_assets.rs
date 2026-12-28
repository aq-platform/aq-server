//! Git LFS L9a against the pinned aq-git and official Git LFS client: the
//! tracked asset of an exact revision reaches the trusted node through the
//! existing workspace grant routes, and backups keep exactly its bytes.
//! No peer double is involved. CI runs these cases by name in
//! `tests/check-child-source-custody.sh` and fails if none ran.
use super::*;

const ASSET: &str = "design/brand logo.bin";
const CONTRACT: &str = include_str!("../../../../contracts/lfs-workspace-read.json");

/// The aq-git under test is the exact candidate the CI script built from
/// the pinned revision and hashed; Git LFS sits beside the selected Git.
fn verify_candidate() {
    let candidate = std::env::var("AQ_TEST_GIT_CANDIDATE").expect("pinned aq-git required");
    let expected =
        std::env::var("AQ_TEST_GIT_CANDIDATE_SHA256").expect("pinned aq-git SHA-256 required");
    let bytes = std::fs::read(&candidate).unwrap();
    assert_eq!(
        Digest::of(&bytes).as_str(),
        expected,
        "aq-git candidate changed"
    );
    let git = std::env::var("AQ_TEST_GIT_EXECUTABLE").expect("selected Git required");
    let lfs = std::path::Path::new(&git).with_file_name("git-lfs");
    assert!(lfs.exists(), "Git LFS must sit beside the selected Git");
}

struct Lfs {
    actual: Actual,
    root: std::path::PathBuf,
    repo: Uuid,
    /// The source checkpoint handle: the consumer the attempt reads under.
    handle: Uuid,
    /// The aq-git workspace checkout that supplied the object (worker cache).
    checkout: std::path::PathBuf,
    workspace: Value,
    blob: String,
    asset: Vec<u8>,
    sha256: String,
}

impl Lfs {
    fn object_file(&self) -> std::path::PathBuf {
        self.root
            .join("repositories")
            .join(self.repo.to_string())
            .join("objects.git/lfs/objects")
            .join(&self.sha256[..2])
            .join(&self.sha256[2..4])
            .join(&self.sha256)
    }
    fn attempt(&self) -> Uuid {
        self.actual.prepared.request.binding.attempt_id
    }
    fn prefix(&self) -> String {
        format!(
            "/v1/git/grants/{}/workspaces/lfs/{}",
            self.attempt(),
            self.repo
        )
    }
    fn object_path(&self, generation: u64, head: &str, size: usize) -> String {
        format!(
            "{}/{}/object?binding_generation={generation}&checkout_head={head}&size={size}",
            self.prefix(),
            self.sha256
        )
    }
    async fn get(&self, path: &str, auth: bool) -> (u16, axum::http::HeaderMap, Vec<u8>) {
        let env = &self.actual.prepared.case.env.env;
        let mut request = axum::http::Request::get(path);
        if auth {
            request = request.header("authorization", format!("Bearer {}", env.credential));
        }
        let response = aq_server::build_worker_router(env.state.clone())
            .oneshot(request.body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        // A body that fails verification ends in an error, never in bytes.
        let bytes = match response.into_body().collect().await {
            Ok(body) => body.to_bytes().to_vec(),
            Err(_) => b"<interrupted>".to_vec(),
        };
        (status, headers, bytes)
    }
    async fn owner(&self, path: &str, body: Value) -> (u16, Value) {
        let state = self.actual.prepared.case.env.env.state.clone();
        let response = aq_server::build_admin_router(state)
            .oneshot(
                axum::http::Request::post(path)
                    .header("content-type", "application/json")
                    .header("x-aq-dev-email", "owner@localhost")
                    .header("X-AQ-Request", "1")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes))),
        )
    }
    async fn release_handle(&self, handle: Uuid) {
        let record = rpc(
            &self.actual.socket,
            self.repo,
            "retention.inspect",
            json!({"handle_id":handle}),
        )
        .await;
        rpc(
            &self.actual.socket,
            self.repo,
            "retention.release",
            json!({"handle_id":handle,"expected_generation":record["generation"],
                "refs":record["refs"],"reason":"qualification consumer release"}),
        )
        .await;
    }
    /// Release every other live handle of the repository (the source
    /// checkpoint, the attempt's source export and any other pin), keeping
    /// only `keep`. Returns how many were released.
    async fn release_others(&self, keep: &[Uuid]) -> usize {
        let page = rpc(
            &self.actual.socket,
            self.repo,
            "retention.inspect",
            json!({"limit":1000}),
        )
        .await;
        assert!(page["next_after"].is_null());
        let mut released = 0;
        for record in page["handles"].as_array().unwrap() {
            let id: Uuid = serde_json::from_value(record["id"].clone()).unwrap();
            if record["state"] == "active" && !keep.contains(&id) {
                self.release_handle(id).await;
                released += 1;
            }
        }
        released
    }
    async fn handle_state(&self, handle: Uuid) -> Value {
        rpc(
            &self.actual.socket,
            self.repo,
            "retention.inspect",
            json!({"handle_id":handle}),
        )
        .await["state"]
            .clone()
    }
    /// Stop aq-git cleanly, so it also ends its own helper processes.
    async fn stop_git(&mut self) {
        use nix::{
            sys::signal::{Signal, kill},
            unistd::Pid,
        };
        let pid = Pid::from_raw(self.actual.process.id().unwrap() as i32);
        kill(pid, Signal::SIGTERM).unwrap();
        assert!(self.actual.process.wait().await.unwrap().success());
    }
    /// Restart aq-git on the same private state.
    async fn restart_git(&mut self) {
        self.stop_git().await;
        self.actual.process = spawn_git(&self.root, &self.actual.socket).await;
    }
}

/// A disposable upstream whose main commits `design/.gitattributes` and the
/// pointer of `design/brand logo.bin`. The object enters central custody the
/// way a worker supplies it: from the checkout's `.git/lfs/objects` through
/// `workspace.checkpoint`, whose handle the admitted source retains.
async fn setup_lfs() -> Lfs {
    setup_lfs_with(false).await
}

/// [`setup_lfs`]; `delivery` enrolls the project in Git delivery through the
/// real aq-git's Git HTTP socket, so the attempt holds a live Git grant.
async fn setup_lfs_with(delivery: bool) -> Lfs {
    let mut case = native_offer::setup_source_features().await;
    let dir = case.env.env._dir.path().to_owned();
    let asset = native_offer::lfs_fixture_bytes();
    let sha256 = Digest::of(&asset).as_str().to_owned();
    let seed = dir.join("actual-seed");
    std::fs::create_dir_all(seed.join("design")).unwrap();
    git(&seed, &["init", "-b", "main"]).await;
    std::fs::write(
        seed.join("design/.gitattributes"),
        b"*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    std::fs::write(seed.join(ASSET), native_offer::lfs_pointer(&asset)).unwrap();
    git(&seed, &["add", "."]).await;
    git(&seed, &["commit", "-m", "brand asset"]).await;
    let base = git(&seed, &["rev-parse", "HEAD"]).await;
    let blob = git(&seed, &["rev-parse", &format!("HEAD:{ASSET}")]).await;
    let socket = dir.join("actual-git.sock");
    let root = dir.join("actual-git");
    let process = spawn_git(&root, &socket).await;
    let repo = case.env.frozen.project.binding.repository_id;
    rpc(
        &socket,
        repo,
        "repo.register",
        json!({"identity":"native-real-git-lfs","mode":"central",
        "remote_url":seed,"allow_file_transport":true,"allowed_refs":["refs/heads/main"],
        "allowed_targets":["refs/heads/main"]}),
    )
    .await;
    rpc(&socket, repo, "repo.sync", json!({})).await;
    let oid = json!({"algorithm":"sha1","hex":base});
    let workspace = rpc(&socket, repo, "workspace.create", json!({"base":oid})).await;
    let checkout = std::path::PathBuf::from(workspace["path"].as_str().unwrap());
    let cached = checkout
        .join(".git/lfs/objects")
        .join(&sha256[..2])
        .join(&sha256[2..4]);
    std::fs::create_dir_all(&cached).unwrap();
    std::fs::write(cached.join(&sha256), &asset).unwrap();
    let checkpoint = rpc(
        &socket,
        repo,
        "workspace.checkpoint",
        json!({
        "workspace_id":workspace["workspace_id"],"expected_generation":1,"expected_head":oid,
        "quiescent":true,"mode":"head"}),
    )
    .await;
    assert_eq!(checkpoint["source"], oid);
    let handle: Uuid = serde_json::from_value(checkpoint["retention_handle"].clone()).unwrap();
    let mut config = (*case.env.env.state.config).clone();
    let mut profiled = (**config.profiled_execution.as_ref().unwrap()).clone();
    profiled.revision += 1;
    profiled.projects[0].retention_handle = handle;
    profiled.projects[0].source = aq_admission::SourceSelection::Immutable {
        object: aq_admission::ObjectId {
            format: aq_admission::ObjectFormat::Sha1,
            hex: base.clone(),
        },
    };
    config.profiled_execution = Some(Arc::new(profiled));
    case.env.env.state.config = Arc::new(config);
    crate::common::set_source_limits(&case.env.env.pool, 4_194_304, 1_048_576).await;
    case.env.env.state.source_retention = Some(Arc::new(
        aq_server::source_retention::Runtime::new(
            aq_server::source_retention::SourceRetentionConfig {
                keep_per_task: 2,
                max_age: 30 * 86400,
                git_root: root.clone(),
                git_socket: socket.clone(),
                staging_root: dir.join("actual-staging"),
                bulk_concurrency: 1,
                incomplete_ttl_secs: 60,
                git_deadline_ms: 30_000,
            },
        )
        .unwrap(),
    ));
    if delivery {
        Arc::make_mut(&mut case.env.env.state.config).delivery =
            Some(aq_delivery::github::DeliveryConfig {
                git_http_socket: Some(socket.with_extension("http")),
                project_allowlist: std::collections::BTreeSet::from([case.env.lineage.project_id]),
                ..Default::default()
            });
    }
    aq_server::profiled_execution::policies::install(&case.env.env.state)
        .await
        .unwrap();
    // The node advertises supplemental workspace support, as a worker that
    // can prepare LFS sources does.
    let app = aq_server::build_worker_router(case.env.env.state.clone());
    let mut offered = None;
    for _ in 0..4 {
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::post("/v1/worker/profiled/poll")
                    .header(
                        "authorization",
                        format!("Bearer {}", case.env.env.credential),
                    )
                    .header("aq-workspace-expansion", "1")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::to_vec(&case.request).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
        let page = aq_profiled_state::git_author::decode_poll_reply(&bytes, &case.request).unwrap();
        if let Some(entry) = page.offers.into_iter().next() {
            offered = Some(entry.native);
            break;
        }
        native_offer::assembled(&case).await;
    }
    // Keep the preparation fixture's clock so reads and retries exercise
    // custody within the same assignment lifetime. The Git peer keeps wall time.
    let prepared = setup_from(case, offered.expect("the LFS source must be offered")).await;
    Lfs {
        actual: Actual {
            prepared,
            process,
            socket,
            seed,
            base,
        },
        root,
        repo,
        handle,
        checkout,
        workspace,
        blob,
        asset,
        sha256,
    }
}

/// The supplemental grant's primary descriptor and the manifest it names.
async fn manifest(f: &Lfs) -> (Value, Vec<u8>) {
    let (status, _, grants) = f
        .get(&format!("/v1/git/grants/{}/workspaces", f.attempt()), true)
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&grants));
    let grants: Value = serde_json::from_slice(&grants).unwrap();
    let descriptor = grants["primary_lfs_v1"].clone();
    assert_eq!(descriptor["repository_id"], json!(f.repo));
    assert_eq!(descriptor["binding_generation"], 1);
    assert_eq!(descriptor["checkout_head"], f.actual.base);
    let digest = descriptor["manifest_sha256"].as_str().unwrap();
    let (status, headers, bytes) = f.get(&format!("{}/{digest}", f.prefix()), true).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(Digest::of(&bytes).as_str(), digest);
    assert_eq!(descriptor["manifest_size"], bytes.len());
    (descriptor, bytes)
}

#[tokio::test]
#[ignore = "qualification requires the pinned aq-git, Git and Git LFS executables"]
async fn lfs_asset_reaches_node_exactly_offline_and_refuses_wrong_scope() {
    verify_candidate();
    let mut f = setup_lfs().await;
    let (descriptor, bytes) = manifest(&f).await;
    // Path, mode, pointer blob, length and SHA-256 agree with Git and with an
    // independent hash, and the bytes are the committed worker contract's.
    let manifest: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        manifest,
        json!({"repository_id":f.repo,"binding_generation":1,"checkout_head":f.actual.base,
            "entries":[{"path":ASSET,"mode":"100644","blob_oid":f.blob,"sha256":f.sha256,
            "size":f.asset.len()}]})
    );
    let contract: Value = serde_json::from_str(CONTRACT).unwrap();
    let id = &contract["identities"];
    let example = contract["exchanges"][0]["response"]["body"]
        .as_str()
        .unwrap()
        .replace(id["repository_id"].as_str().unwrap(), &f.repo.to_string())
        .replace(id["checkout_head"].as_str().unwrap(), &f.actual.base);
    assert_eq!(String::from_utf8(bytes.clone()).unwrap(), example);
    assert_eq!(contract["fixture"]["blob_oid"], f.blob);
    let pointer = git(&f.actual.seed, &["cat-file", "blob", &f.blob]).await;
    assert_eq!(format!("{pointer}\n"), native_offer::lfs_pointer(&f.asset));

    let size = f.asset.len();
    let path = f.object_path(1, &f.actual.base, size);
    let (status, headers, body) = f.get(&path, true).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(headers["content-type"], "application/octet-stream");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(headers["aq-source-sha256"], f.sha256.as_str());
    assert_eq!(headers["aq-source-size"], size.to_string().as_str());
    assert!(body == f.asset, "object bytes differ");

    // The upstream and the worker checkout that supplied the object are gone:
    // central custody alone serves the exact bytes, current authority rechecked.
    std::fs::remove_dir_all(&f.actual.seed).unwrap();
    std::fs::remove_dir_all(&f.checkout).unwrap();
    let (status, _, body) = f.get(&path, true).await;
    assert_eq!(status, 200);
    assert!(body == f.asset, "offline object bytes differ");
    let (status, _, again) = f
        .get(
            &format!(
                "{}/{}",
                f.prefix(),
                descriptor["manifest_sha256"].as_str().unwrap()
            ),
            true,
        )
        .await;
    assert_eq!((status, again), (200, bytes.clone()));

    // Wrong generation, revision, size, object, digest, repository or attempt.
    let other_head = "1".repeat(40);
    let other_attempt = format!(
        "/v1/git/grants/{}/workspaces/lfs/{}/{}/object?binding_generation=1&checkout_head={}&size={size}",
        Uuid::new_v4(),
        f.repo,
        f.sha256,
        f.actual.base
    );
    let other_repository = format!(
        "/v1/git/grants/{}/workspaces/lfs/{}/{}/object?binding_generation=1&checkout_head={}&size={size}",
        f.attempt(),
        Uuid::new_v4(),
        f.sha256,
        f.actual.base
    );
    let other_object = format!(
        "{}/{}/object?binding_generation=1&checkout_head={}&size={size}",
        f.prefix(),
        "a".repeat(64),
        f.actual.base
    );
    for (label, path) in [
        ("generation", f.object_path(2, &f.actual.base, size)),
        ("revision", f.object_path(1, &other_head, size)),
        ("short length", f.object_path(1, &f.actual.base, size - 1)),
        ("long length", f.object_path(1, &f.actual.base, size + 1)),
        ("object", other_object),
        (
            "manifest digest",
            format!("{}/{}", f.prefix(), "0".repeat(64)),
        ),
        ("repository", other_repository),
        ("attempt", other_attempt),
    ] {
        let (status, _, body) = f.get(&path, true).await;
        assert_eq!(status, 403, "{label}: {}", String::from_utf8_lossy(&body));
        assert!(body.len() < 4096, "{label} returned object bytes");
    }
    let (status, _, _) = f.get(&path, false).await;
    assert_eq!(status, 401);

    // Corrupt or short central bytes are refused before any byte is sent.
    let file = f.object_file();
    let original = std::fs::read(&file).unwrap();
    assert!(original == f.asset);
    let writable = |file: &std::path::Path| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600)).unwrap();
    };
    writable(&file);
    let mut corrupt = original.clone();
    corrupt[size / 2] ^= 0xff;
    for (label, damaged) in [
        ("corrupt", corrupt),
        ("short", original[..size - 1].to_vec()),
    ] {
        std::fs::write(&file, &damaged).unwrap();
        let (status, _, body) = f.get(&path, true).await;
        assert_ne!(status, 200, "{label} object served");
        assert!(body.len() < 4096, "{label} object returned partial bytes");
    }
    std::fs::write(&file, &original).unwrap();
    let (status, _, body) = f.get(&path, true).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(body == f.asset);

    // Revoked source access: the project binding is disabled.
    let pool = &f.actual.prepared.case.env.env.pool;
    sqlx::query(
        "UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{enabled}','false') WHERE project_id=$1",
    )
    .bind(f.actual.prepared.case.env.lineage.project_id)
    .execute(pool)
    .await
    .unwrap();
    let (status, _, body) = f.get(&path, true).await;
    assert_ne!(status, 200, "revoked source served");
    assert!(body.len() < 4096);
    f.stop_git().await;
    println!(
        "LFS_REAL_READ repository={} head={} manifest_sha256={} object_sha256={} size={size} blob={}",
        f.repo,
        f.actual.base,
        descriptor["manifest_sha256"].as_str().unwrap(),
        f.sha256,
        f.blob
    );
}

#[tokio::test]
#[ignore = "qualification requires the pinned aq-git, Git and Git LFS executables"]
async fn lfs_backups_keep_exact_bytes_until_the_final_reference_across_restart() {
    verify_candidate();
    let mut f = setup_lfs().await;
    let (descriptor, _) = manifest(&f).await;
    let size = f.asset.len();
    let path = f.object_path(1, &f.actual.base, size);
    let state = f.actual.prepared.case.env.env.state.clone();
    let pool = f.actual.prepared.case.env.env.pool.clone();
    let task = f.actual.prepared.case.env.lineage.task_id;
    aq_server::test_support::lfs_retain_inventories(&state, f.attempt())
        .await
        .unwrap();
    let receipt: (Uuid, String, i32) = sqlx::query_as(
        "SELECT receipt_id,manifest_sha256,object_count FROM lfs_source_receipts WHERE attempt_id=$1",
    )
    .bind(f.attempt())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(receipt.1, descriptor["manifest_sha256"].as_str().unwrap());
    assert_eq!(receipt.2, 1);

    // Owner and updater backups share the object through independent handles.
    let now = (state.clock)().timestamp_millis();
    let capture = |backup: Uuid, operation: Uuid| {
        json!({"operation_id":operation,
        "backup_id":backup,"task_id":task,"expires_at_ms":now + 3_600_000})
    };
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let first_op = Uuid::new_v4();
    let backups = "/api/source-retention/lfs-backups";
    let (status, captured) = f.owner(backups, capture(first, first_op)).await;
    assert_eq!(status, 200, "{captured}");
    assert_eq!(
        captured["references"][0]["objects"],
        json!([{"sha256":f.sha256,"size":size}])
    );
    let (status, replay) = f.owner(backups, capture(first, first_op)).await;
    assert_eq!((status, &replay), (200, &captured));
    let mut config = (*state.config).clone();
    config.source_retention = Some(state.source_retention.as_ref().unwrap().config.clone());
    aq_server::source_retention::capture_upgrade_backup(config, state.store.clone(), second)
        .await
        .unwrap();
    let pins: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT backup_id,pin_handle FROM lfs_backup_references WHERE task_id=$1 ORDER BY captured_at_ms,backup_id",
    )
    .bind(task)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(pins.len(), 2);
    assert_ne!(pins[0].1, pins[1].1);
    let pin = |backup: Uuid| pins.iter().find(|(b, _)| *b == backup).unwrap().1;
    for backup in [first, second] {
        assert_eq!(f.handle_state(pin(backup)).await, "active");
    }

    // Every other consumer goes: the upstream, the worker checkout and the
    // attempt's own source handle. Reads under that handle are revoked; both
    // backups still restore the exact bytes from central custody.
    std::fs::remove_dir_all(&f.actual.seed).unwrap();
    rpc(
        &f.actual.socket,
        f.repo,
        "workspace.retire",
        json!({
        "workspace_id":f.workspace["workspace_id"],"expected_generation":2,
        "expected_head":{"algorithm":"sha1","hex":f.actual.base},"quiescent":true}),
    )
    .await;
    let _ = std::fs::remove_dir_all(&f.checkout);
    assert_eq!(f.handle_state(f.handle).await, "active");
    let others = f.release_others(&[pin(first), pin(second)]).await;
    assert!(
        others >= 2,
        "the source checkpoint and export hold the revision"
    );
    assert_eq!(f.handle_state(f.handle).await, "released");
    let (status, _, body) = f.get(&path, true).await;
    assert_ne!(status, 200, "released consumer handle still served");
    assert!(body.len() < 4096);
    for backup in [first, second] {
        let (status, restored) = f
            .owner(&format!("{backups}/{backup}/restore"), json!({}))
            .await;
        assert_eq!(status, 200, "{restored}");
    }
    sqlx::query("UPDATE lfs_source_receipts SET released_at_ms=$2 WHERE task_id=$1")
        .bind(task)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();

    // Releasing one backup releases only its own handle; the other keeps the
    // bytes through an aq-git restart.
    let (status, _) = f
        .owner(&format!("{backups}/{first}/release"), json!({}))
        .await;
    assert_eq!(status, 200);
    aq_server::test_support::lfs_collect(&state).await.unwrap();
    assert_eq!(f.handle_state(pin(first)).await, "released");
    assert_eq!(f.handle_state(pin(second)).await, "active");
    assert!(f.object_file().exists());
    f.restart_git().await;
    let (status, restored) = f
        .owner(&format!("{backups}/{second}/restore"), json!({}))
        .await;
    assert_eq!(status, 200, "{restored}");

    // The final reference ends. Its handle was already released by a lost
    // reply (aq-git done, AQ unrecorded); the sweep converges and aq-git
    // deletes the bytes no live handle covers. A repeat changes nothing.
    f.release_handle(pin(second)).await;
    let (status, _) = f
        .owner(&format!("{backups}/{second}/release"), json!({}))
        .await;
    assert_eq!(status, 200);
    let released = aq_server::test_support::lfs_collect(&state).await.unwrap();
    assert_eq!(released, 1);
    assert!(!f.object_file().exists(), "unreferenced object kept");
    let recorded: Vec<Option<i64>> =
        sqlx::query_scalar("SELECT pin_released_at_ms FROM lfs_backup_references WHERE task_id=$1")
            .bind(task)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(recorded.iter().all(Option::is_some));
    assert_eq!(
        aq_server::test_support::lfs_collect(&state).await.unwrap(),
        0
    );
    let (status, _) = f
        .owner(&format!("{backups}/{second}/release"), json!({}))
        .await;
    assert_eq!(status, 200);
    let (status, refused) = f
        .owner(&format!("{backups}/{second}/restore"), json!({}))
        .await;
    assert_eq!(status, 404, "{refused}");
    let state_rows: Vec<String> =
        sqlx::query_scalar("SELECT state FROM lfs_object_releases WHERE repository_id=$1")
            .bind(f.repo)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(state_rows, ["released"]);
    f.stop_git().await;
    println!(
        "LFS_REAL_RETENTION repository={} sha256={} backups=2 other_consumers_released={others} pins={:?}",
        f.repo,
        f.sha256,
        pins.iter().map(|(_, p)| p).collect::<Vec<_>>()
    );
}

// Git LFS L9b: checkpoint ranges through aq-git's verified candidate exchange.
#[path = "lfs_assets/checkpoint.rs"]
mod checkpoint;
