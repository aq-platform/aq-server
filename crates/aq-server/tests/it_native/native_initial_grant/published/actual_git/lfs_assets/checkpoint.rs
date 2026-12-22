//! Git LFS L9b against the pinned aq-git and official Git LFS client: a
//! worker's checkpoint range (a new revision of `design/brand logo.bin`
//! followed by its revert) is staged as a Git bundle, negotiated and uploaded
//! through the existing workspace grant routes, accepted by aq-git's verified
//! candidate exchange and pushed under that exchange's scope. A clean client
//! then restores both revisions with the upstream and the worker gone, and
//! an owner backup of the range survives the end of its receipt and an
//! aq-git restart until its final reference ends. No peer double is
//! involved. CI runs this case by name in
//! `tests/check-child-source-custody.sh` and fails if none ran.
use super::*;
use aq_delivery::source_checks::Repository;

const EXCHANGE: &str = include_str!("../../../../../contracts/lfs-checkpoint-exchange.json");

fn revision_two(asset: &[u8]) -> Vec<u8> {
    let mut bytes = asset.to_vec();
    bytes.extend_from_slice(b"revision 2");
    bytes
}

fn object(bytes: &[u8]) -> Value {
    json!({"sha256":Digest::of(bytes).as_str(),"size":bytes.len()})
}

/// An independent child consumer in the same database and central store as
/// the LFS range. Main advances to B while both parent consumers keep A.
struct PinnedChild {
    parent: Repository,
    parent_head: String,
    project: Uuid,
    consumer: Uuid,
    a: String,
    b: String,
    receipts: Vec<Value>,
}

impl PinnedChild {
    async fn retain(f: &Lfs, state: &aq_server::AppState) -> Self {
        let upstream = tempfile::tempdir().unwrap();
        let child = upstream.path().join("child");
        let parent_path = upstream.path().join("parent");
        for path in [&child, &parent_path] {
            std::fs::create_dir(path).unwrap();
            git(path, &["init", "-b", "main"]).await;
        }
        std::fs::write(child.join("proof"), b"child A\n").unwrap();
        git(&child, &["add", "proof"]).await;
        git(&child, &["commit", "-m", "child A"]).await;
        let a = git(&child, &["rev-parse", "HEAD"]).await;
        std::fs::write(child.join("proof"), b"child B\n").unwrap();
        git(&child, &["commit", "-am", "child B"]).await;
        let b = git(&child, &["rev-parse", "HEAD"]).await;
        std::fs::write(
            parent_path.join(".gitmodules"),
            b"[submodule \"shared\"]\n\tpath = deps/shared\n\turl = ../child\n",
        )
        .unwrap();
        git(&parent_path, &["add", ".gitmodules"]).await;
        git(
            &parent_path,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{a},deps/shared"),
            ],
        )
        .await;
        git(&parent_path, &["commit", "-m", "pin child A"]).await;
        let parent_head = git(&parent_path, &["rev-parse", "HEAD"]).await;
        let parent = Repository {
            id: Uuid::new_v4(),
            generation: 1,
        };
        let child_repo = Uuid::new_v4();
        let socket = &f.actual.socket;
        for (id, path, identity) in [
            (parent.id, parent_path, "range-parent"),
            (child_repo, child, "range-child"),
        ] {
            rpc(
                socket,
                id,
                "repo.register",
                json!({"identity":identity,"mode":"central",
                "remote_url":path,"allow_file_transport":true,"allowed_refs":["refs/heads/main"],
                "feature_profile":"no_attributes_v1"}),
            )
            .await;
        }
        rpc(
            socket,
            parent.id,
            "repo.retain_ref",
            json!({"ref":"refs/heads/main"}),
        )
        .await;
        let observed = rpc(
            socket,
            child_repo,
            "repo.retain_ref",
            json!({"ref":"refs/heads/main"}),
        )
        .await;
        assert_eq!(observed["head"]["hex"], b);
        let handle: Uuid = serde_json::from_value(observed["retention_handle"].clone()).unwrap();
        let project = f.actual.prepared.case.env.lineage.project_id;
        let child_project = Uuid::new_v4();
        let pool = &f.actual.prepared.case.env.env.pool;
        sqlx::query("INSERT INTO profiled_main_syncs (project_id,repository_id,binding_generation,reference,
            retention_handle,head,synced_at_ms,recorded_at_ms) VALUES ($1,$2,1,'refs/heads/main',$3,$4,1,1)")
            .bind(child_project).bind(child_repo).bind(handle).bind(&b).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO project_execution_bindings
            (project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')")
            .bind(child_project).bind(json!({"enabled":true,"project_id":child_project,"repository_id":child_repo,
                "repository_binding_generation":1,"ceilings":{"permissions":[
                    {"operation":"workspace.share.read","scope_reference":format!("project:{project}")}]}}))
            .execute(pool).await.unwrap();
        let declaration = Digest::of(
            &serde_json::to_vec(&json!({
                "name":"shared","path":"deps/shared","keys":{"url":"../child"}
            }))
            .unwrap(),
        );
        sqlx::query("INSERT INTO project_submodule_mappings (mapping_id,parent_project_id,path,
            declaration_sha256,child_project_id,child_repository_id,child_binding_generation,configured_at_ms)
            VALUES($1,$2,'deps/shared',$3,$4,$5,1,1)")
            .bind(Uuid::new_v4()).bind(project).bind(declaration.as_str()).bind(child_project).bind(child_repo)
            .execute(pool).await.unwrap();

        let (consumer, settled_consumer) = (Uuid::new_v4(), Uuid::new_v4());
        let retain = |owner| {
            aq_server::test_support::checkpoint_child_receipts(
                state,
                project,
                owner,
                parent,
                &parent_head,
                true,
            )
        };
        let receipts = retain(consumer).await.unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0]["submodule_v1"]["gitlink_oid"], a);
        assert_eq!(retain(settled_consumer).await.unwrap(), receipts);
        aq_server::test_support::release_settled_child_receipts(state, settled_consumer)
            .await
            .unwrap();
        let live_consumers: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM source_child_dependencies WHERE parent_repository_id=$1",
        )
        .bind(parent.id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(live_consumers, 1);
        upstream.close().unwrap();
        Self {
            parent,
            parent_head,
            project,
            consumer,
            a,
            b,
            receipts,
        }
    }

    async fn verify(&self, f: &Lfs, state: &aq_server::AppState, dir: &Path) {
        let receipts = aq_server::test_support::checkpoint_child_receipts(
            state,
            self.project,
            self.consumer,
            self.parent,
            &self.parent_head,
            false,
        )
        .await
        .unwrap();
        assert_eq!(receipts, self.receipts);
        let receipt = &receipts[0]["receipt"];
        let bundle = f
            .root
            .join("artifacts")
            .join(receipt["retention_handle"].as_str().unwrap())
            .join("objects.bundle");
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init"]).await;
        git(dir, &["bundle", "unbundle", bundle.to_str().unwrap()]).await;
        git(dir, &["checkout", "--detach", &self.a]).await;
        assert_eq!(git(dir, &["rev-parse", "HEAD"]).await, self.a);
        let bytes = std::fs::read(dir.join("proof")).unwrap();
        assert_eq!(bytes, b"child A\n");
        println!(
            "git_backup_child repository={} generation={} pin={} advanced_main={} file_sha256={} bundle_sha256={} reused_handles=1",
            receipts[0]["repository_id"],
            receipts[0]["binding_generation"],
            self.a,
            self.b,
            Digest::of(&bytes).as_str(),
            receipt["bundle_sha256"]
        );
    }
}

/// A Git command whose failure the test inspects.
async fn git_status(path: &std::path::Path, args: &[&str]) -> (bool, String) {
    let output = tokio::process::Command::new(std::env::var("AQ_TEST_GIT_EXECUTABLE").unwrap())
        .current_dir(path)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), text)
}

impl Lfs {
    async fn send(&self, method: &str, path: &str, body: Vec<u8>) -> (u16, Value) {
        let env = &self.actual.prepared.case.env.env;
        let response = aq_server::build_worker_router(env.state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method(method)
                    .uri(path)
                    .header("authorization", format!("Bearer {}", env.credential))
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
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

    /// Run one aq-git `lfs.read` of `commit` under `handle` and return the
    /// raw bytes after its header.
    async fn read_retained(&self, commit: &str, handle: Uuid, wanted: &Value) -> Vec<u8> {
        use tokio::io::AsyncReadExt;
        let oid = json!({"algorithm":"sha1","hex":commit});
        let inventory = rpc(
            &self.actual.socket,
            self.repo,
            "lfs.inventory",
            json!({"commit":oid}),
        )
        .await;
        let request = json!({"protocol_version":1,"request_id":Uuid::new_v4().to_string(),
            "operation":"lfs.read","repository_id":self.repo,"expected_binding_generation":1,
            "params":{"commit":oid,"inventory_sha256":inventory["inventory_sha256"],
                "source":{"kind":"retention","retention_handle":handle},
                "sha256":wanted["sha256"],"size":wanted["size"]}});
        let stream = tokio::net::UnixStream::connect(&self.actual.socket)
            .await
            .unwrap();
        let mut reader = BufReader::new(stream);
        reader
            .get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        // One request per connection: half-close so aq-git ends the stream
        // after the declared bytes.
        reader.get_mut().shutdown().await.unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let header: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(header["ok"], true, "{header}");
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        bytes
    }
}

#[tokio::test]
#[ignore = "qualification requires the pinned aq-git, Git and Git LFS executables"]
async fn lfs_checkpoint_range_is_staged_verified_pushed_and_restored_offline() {
    verify_candidate();
    let mut f = setup_lfs_with(true).await;
    // Hold AQ's clock so the execution grant cannot lapse mid-exchange;
    // aq-git keeps its own time.
    let started = chrono::Utc::now();
    f.actual.prepared.case.env.env.state.clock = Arc::new(move || started);
    grant(&f.actual.prepared).await.unwrap();
    let attempt = f.attempt();
    let state = f.actual.prepared.case.env.env.state.clone();
    let pool = f.actual.prepared.case.env.env.pool.clone();
    let base = f.actual.base.clone();
    let (status, _, grant) = f.get(&format!("/v1/git/grants/{attempt}"), true).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&grant));
    let grant: Value = serde_json::from_slice(&grant).unwrap();
    assert_eq!(
        (grant["base"].as_str(), &grant["lease"]),
        (Some(base.as_str()), &Value::Null)
    );
    let task_ref = grant["task_ref"].as_str().unwrap().to_owned();

    // The worker's range: a new revision of the asset, then its revert. The
    // head's tree is the base's: only the intermediate commit names the
    // second object.
    let root = f.actual.prepared.case.env.env._dir.path().to_owned();
    let worker = root.join("checkpoint-worker");
    git(
        &root,
        &[
            "clone",
            "-q",
            f.actual.seed.to_str().unwrap(),
            worker.to_str().unwrap(),
        ],
    )
    .await;
    let second = revision_two(&f.asset);
    std::fs::write(worker.join(ASSET), native_offer::lfs_pointer(&second)).unwrap();
    git(&worker, &["commit", "-qam", "revision 2"]).await;
    let intermediate = git(&worker, &["rev-parse", "HEAD"]).await;
    git(&worker, &["revert", "--no-edit", "HEAD"]).await;
    let head = git(&worker, &["rev-parse", "HEAD"]).await;
    assert_eq!(
        git(&worker, &["rev-parse", "HEAD^{tree}"]).await,
        git(&worker, &["rev-parse", &format!("{base}^{{tree}}")]).await
    );
    let bundle_for = |transfer: Uuid| {
        let worker = worker.clone();
        let base = base.clone();
        let head = head.clone();
        async move {
            let reference = format!("refs/aq-git/transfers/{transfer}");
            git(&worker, &["update-ref", &reference, &head]).await;
            let path = worker.join(format!("{transfer}.bundle"));
            git(
                &worker,
                &[
                    "bundle",
                    "create",
                    "-q",
                    path.to_str().unwrap(),
                    &reference,
                    &format!("^{base}"),
                ],
            )
            .await;
            std::fs::read(path).unwrap()
        }
    };
    let transfer = Uuid::new_v4();
    let bundle = bundle_for(transfer).await;
    let digest = Digest::of(&bundle).as_str().to_owned();
    // The bundle is exactly the committed example's shape.
    let contract: Value = serde_json::from_str(EXCHANGE).unwrap();
    let id = &contract["identities"];
    let header = contract["bundle"]["header"]
        .as_str()
        .unwrap()
        .replace(id["base"].as_str().unwrap(), &base)
        .replace(id["head"].as_str().unwrap(), &head)
        .replace(id["transfer_id"].as_str().unwrap(), &transfer.to_string());
    assert!(
        bundle.starts_with(header.as_bytes()),
        "bundle header differs from the contract"
    );

    let operation = Uuid::new_v4();
    let range = |generation: u64, base: &str| {
        serde_json::to_vec(&json!({"operation_id":operation,"binding_generation":generation,"base":base,"head":head})).unwrap()
    };
    let checkpoint = format!("{}/checkpoint", f.prefix());
    let stage = |generation: u64, base: &str, transfer: Uuid, size: usize, sha256: &str| {
        format!(
            "{checkpoint}/bundle?operation_id={operation}&binding_generation={generation}&base={base}&head={head}&transfer_id={transfer}&size={size}&sha256={sha256}"
        )
    };
    let upload = |bytes: &[u8], size: usize| {
        format!(
            "{checkpoint}/{}?operation_id={operation}&binding_generation=1&base={base}&head={head}&size={size}",
            Digest::of(bytes).as_str()
        )
    };
    let size = bundle.len();
    let (status, body) = f.send("POST", &checkpoint, range(1, &base)).await;
    assert_eq!(status, 409, "unstaged range negotiated: {body}");

    // The worker's Git endpoint, as a node reaches it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = aq_server::build_worker_router(state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let credential = format!(
        "http.extraHeader=Authorization: Bearer {}",
        f.actual.prepared.case.env.env.credential
    );
    let attempt_header = format!("http.extraHeader=AQ-Attempt: {attempt}");
    let url = format!("{origin}{}", grant["endpoint"].as_str().unwrap());
    let push = |head: String| {
        let (worker, credential, attempt_header, url, task_ref) = (
            worker.clone(),
            credential.clone(),
            attempt_header.clone(),
            url.clone(),
            task_ref.clone(),
        );
        async move {
            git_status(
                &worker,
                &[
                    "-c",
                    &credential,
                    "-c",
                    &attempt_header,
                    "push",
                    "--porcelain",
                    &url,
                    &format!("{head}:{task_ref}"),
                ],
            )
            .await
        }
    };
    let task_head = |f: &Lfs| {
        let (socket, repo, task_ref) = (f.actual.socket.clone(), f.repo, task_ref.clone());
        async move { rpc(&socket, repo, "ref.show", json!({"ref":task_ref})).await["oid"].clone() }
    };
    // Before acceptance aq-git refuses the unscoped LFS push; nothing moves.
    let (pushed, output) = push(head.clone()).await;
    assert!(!pushed, "LFS range pushed before acceptance: {output}");
    assert_eq!(task_head(&f).await, Value::Null);

    // Refusals before staging: digest, length, generation, base, transfer.
    let other = Uuid::new_v4();
    for (label, path, body, expected) in [
        (
            "digest",
            stage(1, &base, transfer, size, &"0".repeat(64)),
            bundle.clone(),
            400,
        ),
        (
            "short body",
            stage(1, &base, transfer, size, &digest),
            bundle[..size - 1].to_vec(),
            400,
        ),
        (
            "long body",
            stage(1, &base, transfer, size - 1, &digest),
            bundle.clone(),
            400,
        ),
        (
            "generation",
            stage(2, &base, transfer, size, &digest),
            bundle.clone(),
            403,
        ),
        (
            "base",
            stage(1, &intermediate, transfer, size, &digest),
            bundle.clone(),
            403,
        ),
        (
            "transfer ref",
            stage(1, &base, other, size, &digest),
            bundle.clone(),
            400,
        ),
    ] {
        let (status, reply) = f.send("PUT", &path, body).await;
        assert_eq!(status, expected, "{label}: {reply}");
    }
    let incoming = f.root.join("artifacts/incoming");
    let published = || std::fs::read_dir(&incoming).map(|d| d.count()).unwrap_or(0);
    assert_eq!(published(), 0, "an unverified bundle reached aq-git");

    // An interrupted capture (above) is retried; concurrent identical
    // requests and a replay after a lost reply give one staged artifact.
    let path = stage(1, &base, transfer, size, &digest);
    let (first, concurrent) = tokio::join!(
        f.send("PUT", &path, bundle.clone()),
        f.send("PUT", &path, bundle.clone())
    );
    assert_eq!(first.0, 200, "{}", first.1);
    assert_eq!(first, concurrent);
    let expected = json!({"operation_id":operation,"binding_generation":1,"base":base,"head":head,
        "transfer_id":transfer,"size":size,"sha256":digest});
    assert_eq!(first.1, expected);
    assert_eq!(f.send("PUT", &path, bundle.clone()).await, first);
    assert_eq!(published(), 1);
    // Once staged, another transfer or bundle under this operation is refused.
    let other_bundle = bundle_for(other).await;
    let other_digest = Digest::of(&other_bundle).as_str().to_owned();
    let (status, reply) = f
        .send(
            "PUT",
            &stage(1, &base, other, other_bundle.len(), &other_digest),
            other_bundle,
        )
        .await;
    assert_eq!(status, 409, "another transfer under one operation: {reply}");
    assert_eq!(published(), 1);

    // Missing objects: only the intermediate revision's asset. The base's
    // asset is already central.
    let (status, missing) = f.send("POST", &checkpoint, range(1, &base)).await;
    assert_eq!(
        (status, &missing),
        (200, &json!({"missing":[object(&second)]}))
    );
    let mut corrupt = second.clone();
    corrupt[17] ^= 0xff;
    for (label, path, body, expected) in [
        ("corrupt", upload(&second, second.len()), corrupt, 400),
        (
            "short",
            upload(&second, second.len()),
            second[..second.len() - 1].to_vec(),
            400,
        ),
        (
            "outside the range",
            upload(b"not in the range", 16),
            b"not in the range".to_vec(),
            403,
        ),
    ] {
        let (status, reply) = f.send("PUT", &path, body).await;
        assert_eq!(status, expected, "{label}: {reply}");
    }
    let (status, again) = f.send("POST", &checkpoint, range(1, &base)).await;
    assert_eq!((status, &again), (200, &missing), "refused bytes counted");
    // aq-git restarts mid-transfer; the same operation continues.
    f.restart_git().await;
    let (status, verified) = f
        .send("PUT", &upload(&second, second.len()), second.clone())
        .await;
    assert_eq!((status, &verified), (200, &object(&second)));
    let (status, replay) = f
        .send("PUT", &upload(&second, second.len()), second.clone())
        .await;
    assert_eq!((status, &replay), (200, &verified));

    // A lost reply: aq-git accepts the import, the server never hears it.
    let row: (Uuid, Uuid, Option<String>, String) = sqlx::query_as(
        "SELECT import_operation_id,artifact_handle,try_ref,state FROM lfs_checkpoint_imports
         WHERE attempt_id=$1 AND checkpoint_operation_id=$2 AND repository_id=$3",
    )
    .bind(attempt)
    .bind(operation)
    .bind(f.repo)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.3, "staged");
    let scope = aq_delivery::git_grant::source_exchange::Scope {
        attempt,
        operation: row.0,
        binding_generation: 1,
        base: base.clone(),
        task_ref: task_ref.clone(),
        try_ref: row.2.clone(),
    };
    let body = serde_json::to_vec(
        &json!({"artifact_handle":row.1,"source":{"algorithm":"sha1","hex":head}}),
    )
    .unwrap();
    let length = body.len().to_string();
    let lost = aq_delivery::git_grant::source_exchange::send(
        &f.actual.socket.with_extension("http"),
        (f.repo, "candidate"),
        axum::http::Method::POST,
        (&scope, 1 << 30),
        &[
            ("content-type", "application/json".into()),
            ("content-length", length),
        ],
        axum::body::Body::from(body),
        tokio::time::Instant::now() + std::time::Duration::from_secs(30),
    )
    .await
    .unwrap();
    assert_eq!(lost.status(), 200);
    let lost: Value =
        serde_json::from_slice(&lost.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(lost["result"]["operation_id"], json!(row.0));
    for _ in 0..2 {
        let (status, done) = f.send("POST", &checkpoint, range(1, &base)).await;
        assert_eq!((status, &done), (200, &json!({"missing":[]})));
    }
    let (state_name, receipt, released): (String, Value, bool) = sqlx::query_as(
        "SELECT state,receipt,staging_released FROM lfs_checkpoint_imports WHERE import_operation_id=$1",
    )
    .bind(row.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state_name, "accepted");
    assert_eq!(receipt["transfer_id"], json!(transfer));
    assert_eq!(receipt["operation_id"], json!(row.0));
    // Exact coverage: base, intermediate and head revisions, both objects.
    assert_eq!(
        (
            receipt["lfs"]["revisions"].as_u64(),
            receipt["lfs"]["objects"].as_u64()
        ),
        (Some(3), Some(2)),
        "{receipt}"
    );
    assert!(released && published() == 0, "accepted staging kept");
    let custody: Vec<String> = sqlx::query_scalar(
        "SELECT o.sha256 FROM lfs_source_objects o JOIN lfs_source_receipts r USING(receipt_id)
         WHERE r.attempt_id=$1 AND r.operation_id=$2 ORDER BY o.sha256",
    )
    .bind(attempt)
    .bind(operation)
    .fetch_all(&pool)
    .await
    .unwrap();
    let mut both = vec![
        Digest::of(&f.asset).as_str().to_owned(),
        Digest::of(&second).as_str().to_owned(),
    ];
    both.sort();
    assert_eq!(custody, both);

    // Only now may the task ref advance, and only to the accepted head.
    let (pushed, output) = push(head.clone()).await;
    assert!(pushed, "accepted head refused: {output}");
    assert_eq!(task_head(&f).await, json!({"algorithm":"sha1","hex":head}));
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("aq-pushed-ref", task_ref.parse().unwrap());
    headers.insert("aq-pushed-head", head.parse().unwrap());
    let mut auth = axum::http::HeaderMap::new();
    let bearer = format!("Bearer {}", f.actual.prepared.case.env.env.credential);
    auth.insert("authorization", bearer.parse().unwrap());
    let node = aq_server::worker_api::authenticate_context(&state, &auth)
        .await
        .unwrap();
    aq_server::test_support::lfs_require_pushed(
        &state,
        &node,
        (attempt, Uuid::new_v4(), Uuid::new_v4()),
        &headers,
    )
    .await
    .unwrap();

    // Pause enrollment for new pilot tasks with the existing delivery
    // allowlist. Keep the Git reader and the persisted grant on this attempt.
    let mut state = state;
    let config = Arc::make_mut(&mut state.config);
    let delivery = config.delivery.as_mut().unwrap();
    delivery.task_allowlist = Some(Default::default());
    assert!(delivery.git_http_socket.is_some());
    f.actual.prepared.case.env.env.state = state.clone();
    let (status, _, after_pause) = f.get(&format!("/v1/git/grants/{attempt}"), true).await;
    assert_eq!(status, 200, "paused enrollment lost the in-flight grant");
    assert_eq!(
        serde_json::from_slice::<Value>(&after_pause).unwrap(),
        grant
    );

    // A clean second client restores both revisions with the upstream and
    // the worker gone: Git history through the node's endpoint, the asset
    // bytes of each revision from central custody under the transfer.
    std::fs::remove_dir_all(&f.actual.seed).unwrap();
    std::fs::remove_dir_all(&worker).unwrap();
    let successor = root.join("checkpoint-successor");
    let branch = task_ref.strip_prefix("refs/heads/").unwrap();
    let (cloned, output) = git_status(
        &root,
        &[
            "-c",
            &credential,
            "-c",
            &attempt_header,
            "clone",
            "-q",
            "--branch",
            branch,
            &url,
            successor.to_str().unwrap(),
        ],
    )
    .await;
    assert!(cloned, "{output}");
    for (commit, bytes) in [(&intermediate, &second), (&head, &f.asset)] {
        let pointer = git(&successor, &["show", &format!("{commit}:{ASSET}")]).await;
        assert_eq!(format!("{pointer}\n"), native_offer::lfs_pointer(bytes));
        let restored = f.read_retained(commit, transfer, &object(bytes)).await;
        assert_eq!(restored.len(), bytes.len());
        assert_eq!(
            Digest::of(&restored),
            Digest::of(bytes),
            "restored bytes differ"
        );
    }
    server.abort();

    // An owner backup of the task's custody receipts references the
    // accepted range under its transfer handle.
    let task = f.actual.prepared.case.env.lineage.task_id;
    let now = started.timestamp_millis();
    let capture = |backup: Uuid, operation: Uuid| {
        json!({"operation_id":operation,"backup_id":backup,"task_id":task,
            "expires_at_ms":now + 3_600_000})
    };
    let backups = "/api/source-retention/lfs-backups";
    let (backup, capture_op) = (Uuid::new_v4(), Uuid::new_v4());
    let references = |backup: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (Uuid, String, Option<Uuid>)>(
                "SELECT b.receipt_id,r.kind,b.pin_handle FROM lfs_backup_references b
                 JOIN lfs_source_receipts r USING(receipt_id) WHERE b.backup_id=$1",
            )
            .bind(backup)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    // An interrupted capture (aq-git down) records nothing, and is no 500.
    f.stop_git().await;
    let (status, refused) = f.owner(backups, capture(backup, capture_op)).await;
    assert!(
        (status != 200 && status < 500) || status == 503,
        "{status} {refused}"
    );
    assert!(references(backup).await.is_empty());
    f.actual.process = spawn_git(&f.root, &f.actual.socket).await;
    // Concurrent identical captures and a replay after a lost reply give
    // one set of references.
    let (first, concurrent) = tokio::join!(
        f.owner(backups, capture(backup, capture_op)),
        f.owner(backups, capture(backup, capture_op))
    );
    assert_eq!(first.0, 200, "{}", first.1);
    assert_eq!(first, concurrent);
    assert_eq!(f.owner(backups, capture(backup, capture_op)).await, first);
    // The operation with another request, or the backup under another
    // operation, is a conflict.
    let (status, reply) = f.owner(backups, capture(Uuid::new_v4(), capture_op)).await;
    assert_eq!(status, 409, "{reply}");
    let (status, reply) = f.owner(backups, capture(backup, Uuid::new_v4())).await;
    assert_eq!(status, 409, "{reply}");
    let recorded = references(backup).await;
    let checkpoint_receipt = recorded
        .iter()
        .find(|(_, kind, _)| kind == "checkpoint")
        .expect("checkpoint receipt referenced");
    assert_eq!(checkpoint_receipt.2, None, "range got a handle of its own");
    let mut objects = vec![object(&f.asset), object(&second)];
    objects.sort_by(|a, b| a["sha256"].as_str().cmp(&b["sha256"].as_str()));
    let referenced = first.1["references"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"] == "checkpoint")
        .unwrap();
    assert_eq!(
        (
            &referenced["base"],
            &referenced["head"],
            &referenced["objects"]
        ),
        (&json!(base), &json!(head), &json!(objects))
    );

    // The receipt finishes; the backup alone keeps the range transfer.
    let child = PinnedChild::retain(&f, &state).await;
    sqlx::query("UPDATE lfs_source_receipts SET released_at_ms=$2 WHERE task_id=$1")
        .bind(task)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
    aq_server::test_support::lfs_collect(&state).await.unwrap();
    assert_eq!(f.handle_state(transfer).await, "active");
    std::fs::remove_dir_all(&successor).unwrap();
    f.stop_git().await;
    let (db, metrics) =
        crate::common::git_backup::restore_backup(&f.actual.prepared.case.env.env._db, &f.root)
            .await;
    state.store = db.store().await;
    let pool = db.pool().await;
    f.actual.prepared.case.env.env.state = state.clone();
    f.actual.process = spawn_git(&f.root, &f.actual.socket).await;
    let restore = format!("{backups}/{backup}/restore");
    let (status, restored) = f.owner(&restore, json!({})).await;
    assert_eq!(status, 200, "{restored}");
    assert!(
        restored["restored"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "checkpoint" && r["objects"] == json!(objects))
    );
    // A fresh checkout reads the exact Git range and both sets of bytes
    // using only the restored central source and its backup transfer.
    let cold = tempfile::tempdir().unwrap();
    git(cold.path(), &["init"]).await;
    let central = f
        .root
        .join("repositories")
        .join(f.repo.to_string())
        .join("objects.git");
    git(cold.path(), &["fetch", central.to_str().unwrap(), &head]).await;
    git(cold.path(), &["checkout", "--detach", "FETCH_HEAD"]).await;
    assert_eq!(git(cold.path(), &["rev-parse", "HEAD"]).await, head);
    for (commit, bytes) in [(&intermediate, &second), (&head, &f.asset)] {
        let pointer = git(cold.path(), &["show", &format!("{commit}:{ASSET}")]).await;
        assert_eq!(format!("{pointer}\n"), native_offer::lfs_pointer(bytes));
        let restored = f.read_retained(commit, transfer, &object(bytes)).await;
        assert_eq!(&restored, bytes);
    }
    child
        .verify(&f, &state, &cold.path().join("deps/shared"))
        .await;

    // The final reference expires, releasing this transfer while the
    // independent source handle on the base still keeps its own bytes.
    let expired = started + chrono::Duration::hours(2);
    state.clock = Arc::new(move || expired);
    f.actual.prepared.case.env.env.state = state.clone();
    aq_server::test_support::lfs_collect(&state).await.unwrap();
    assert_eq!(f.handle_state(transfer).await, "released");
    let released: Option<i64> = sqlx::query_scalar(
        "SELECT handle_released_at_ms FROM lfs_checkpoint_imports WHERE import_operation_id=$1",
    )
    .bind(row.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(released.is_some());
    assert_eq!(f.handle_state(f.handle).await, "active");
    assert_eq!(
        f.read_retained(&base, f.handle, &object(&f.asset)).await,
        f.asset
    );
    let after_expiry = tempfile::tempdir().unwrap();
    child.verify(&f, &state, after_expiry.path()).await;
    aq_server::test_support::lfs_collect(&state).await.unwrap();
    let (status, refused) = f.owner(&restore, json!({})).await;
    assert_eq!(status, 404, "{refused}");

    f.stop_git().await;
    crate::common::git_backup::record(
        "reverted-range-and-child",
        metrics,
        json!({
            "repository_id":f.repo, "binding_generation":1,
            "base":base, "intermediate":intermediate, "head":head,
            "intermediate_sha256":Digest::of(&second).as_str(), "head_sha256":f.sha256,
            "transfer":transfer, "operation":operation, "backup_id":backup, "transfer_released":true,
            "objects":receipt["lfs"]["objects"], "revisions":receipt["lfs"]["revisions"],
            "child":child.receipts[0], "child_main_after":child.b,
            "child_file_sha256":Digest::of(b"child A\n").as_str(), "reused_child_pins":1,
        }),
    );
    println!(
        "LFS_REAL_CHECKPOINT_BACKUP backup={backup} references={} transfer_released=true",
        recorded.len()
    );
    println!(
        "LFS_REAL_CHECKPOINT repository={} base={base} intermediate={intermediate} head={head} transfer={transfer} import={} missing={} revisions={} objects={}",
        f.repo,
        row.0,
        Digest::of(&second).as_str(),
        receipt["lfs"]["revisions"],
        receipt["lfs"]["objects"]
    );
}
