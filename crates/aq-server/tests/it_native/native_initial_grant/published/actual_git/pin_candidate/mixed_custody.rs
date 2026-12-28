//! M10's mixed A/C custody regression. This is a real-peer server test,
//! separate from packaged native workers and Graph settlement qualification.
use super::*;
use tokio::io::AsyncReadExt;

const ASSET: &str = "design/brand logo.bin";

pub(super) struct OtherChild {
    upstream: tempfile::TempDir,
    project: Uuid,
    repository: Uuid,
    path: String,
    a: String,
    b: String,
    proof: String,
}

/// Five independent plain children alongside the one authorized mixed pin.
/// Each parent's old pin predates that child's main advancement.
pub(super) async fn additional_children(
    c: &Case,
    socket: &Path,
    seed: &Path,
    count: usize,
) -> Vec<OtherChild> {
    let pool = &c.env.env.pool;
    let home = c.env.lineage.project_id;
    let mut modules = std::fs::read_to_string(seed.join(".gitmodules")).unwrap();
    let mut children = Vec::new();
    for i in 1..=count {
        let upstream = tempfile::tempdir().unwrap();
        let dir = upstream.path();
        git(dir, &["init", "-q", "-b", "main"]).await;
        let proof = format!("independent child {i} at A\n");
        let a = commit_file(dir, "proof", &proof, "A").await;
        let path = format!("deps/child{i}");
        git(
            seed,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{a},{path}"),
            ],
        )
        .await;
        let name = format!("child{i}");
        let url = format!("../child{i}");
        modules.push_str(&format!(
            "[submodule \"{name}\"]\n  path = {path}\n  url = {url}\n"
        ));
        let b = commit_file(dir, "proof", &format!("independent child {i} at B\n"), "B").await;
        assert_ne!(a, b);
        let (project, repository) = (Uuid::new_v4(), Uuid::new_v4());
        rpc(
            socket,
            repository,
            "repo.register",
            json!({"identity":format!("mixed-replay-child-{i}"),
            "mode":"central","remote_url":dir,"allow_file_transport":true,
            "allowed_refs":["refs/heads/main"],"feature_profile":"no_attributes_v1"}),
        )
        .await;
        let held = rpc(
            socket,
            repository,
            "repo.retain_ref",
            json!({"ref":"refs/heads/main"}),
        )
        .await;
        assert_eq!(held["head"]["hex"], b);
        let handle: Uuid = serde_json::from_value(held["retention_handle"].clone()).unwrap();
        let mut binding: Value = sqlx::query_scalar(
            "SELECT binding FROM project_execution_bindings WHERE project_id=$1",
        )
        .bind(home)
        .fetch_one(pool)
        .await
        .unwrap();
        binding["project_id"] = json!(project);
        binding["repository_id"] = json!(repository);
        binding["ceilings"]["permissions"] = json!([{"operation":"workspace.share.read","scope_reference":format!("project:{home}")}]);
        sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')")
            .bind(project).bind(binding).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO profiled_main_syncs(project_id,repository_id,binding_generation,reference,retention_handle,head,synced_at_ms,recorded_at_ms) VALUES($1,$2,1,'refs/heads/main',$3,$4,1,1)")
            .bind(project).bind(repository).bind(handle).bind(&b).execute(pool).await.unwrap();
        let declaration = Digest::of(
            &serde_json::to_vec(&json!({"name":name,"path":path,"keys":{"url":url}})).unwrap(),
        );
        sqlx::query("INSERT INTO project_submodule_mappings(mapping_id,parent_project_id,path,declaration_sha256,child_project_id,child_repository_id,child_binding_generation,configured_at_ms) VALUES($1,$2,$3,$4,$5,$6,1,1)")
            .bind(Uuid::new_v4()).bind(home).bind(&path).bind(declaration.as_str()).bind(project).bind(repository).execute(pool).await.unwrap();
        children.push(OtherChild {
            upstream,
            project,
            repository,
            path,
            a,
            b,
            proof,
        });
    }
    if count > 0 {
        std::fs::write(seed.join(".gitmodules"), modules).unwrap();
        git(seed, &["add", ".gitmodules"]).await;
        git(
            seed,
            &[
                "commit",
                "-q",
                "-m",
                "Keep five independent child pins alongside the mixed child",
            ],
        )
        .await;
    }
    children
}

pub(super) fn asset(delivered: bool) -> Vec<u8> {
    let mut bytes: Vec<u8> = (0..4096).flat_map(|_| 0u8..=255).collect();
    if delivered {
        bytes.extend_from_slice(b"revision 2");
    }
    bytes
}

fn pointer(bytes: &[u8]) -> String {
    format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
        Digest::of(bytes).as_str(),
        bytes.len()
    )
}

pub(super) fn write_pointer(dir: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(dir.join("design")).unwrap();
    std::fs::write(
        dir.join("design/.gitattributes"),
        b"*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    std::fs::write(dir.join(ASSET), pointer(bytes)).unwrap();
}

fn object_path(root: &Path, repository: Uuid, bytes: &[u8]) -> std::path::PathBuf {
    let digest = Digest::of(bytes);
    let digest = digest.as_str();
    root.join("repositories")
        .join(repository.to_string())
        .join("objects.git/lfs/objects")
        .join(&digest[..2])
        .join(&digest[2..4])
        .join(digest)
}

pub(super) fn store_asset(root: &Path, repository: Uuid, delivered: bool) {
    let bytes = asset(delivered);
    let path = object_path(root, repository, &bytes);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

async fn get(c: &Prepared, path: &str) -> (u16, Vec<u8>) {
    let env = &c.case.env.env;
    let response = aq_server::build_worker_router(env.state.clone())
        .oneshot(
            axum::http::Request::get(path)
                .header("authorization", format!("Bearer {}", env.credential))
                .header("aq-attempt", c.request.binding.attempt_id.to_string())
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, bytes.to_vec())
}

/// Read through the actual trusted Git stream, independently verifying its
/// header, length, digest and EOF. The handle comes from the server's durable
/// child dependency, rather than an arbitrary object left in a repository.
async fn retained_asset(
    socket: &Path,
    repository: Uuid,
    head: &str,
    handle: Uuid,
    bytes: &[u8],
) -> Vec<u8> {
    let inventory = rpc(
        socket,
        repository,
        "lfs.inventory",
        json!({"commit":sha1(head)}),
    )
    .await;
    let id = Uuid::new_v4();
    let request = json!({"protocol_version":1,"request_id":id.to_string(),
        "repository_id":repository,"expected_binding_generation":1,"operation":"lfs.read",
        "params":{"commit":sha1(head),"inventory_sha256":inventory["inventory_sha256"],
            "source":{"kind":"retention","retention_handle":handle},
            "sha256":Digest::of(bytes).as_str(),"size":bytes.len()}});
    let mut reader = BufReader::new(tokio::net::UnixStream::connect(socket).await.unwrap());
    reader
        .get_mut()
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    reader.get_mut().shutdown().await.unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let header: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(header["ok"], true, "{header}");
    let result = &header["result"];
    assert_eq!(result["repository_id"], json!(repository));
    assert_eq!(result["binding_generation"], 1);
    assert_eq!(result["commit"]["hex"], head);
    assert_eq!(result["sha256"], Digest::of(bytes).as_str());
    assert_eq!(result["size"], bytes.len());
    assert_eq!(result["encoding"], "raw");
    let mut received = Vec::new();
    reader.read_to_end(&mut received).await.unwrap();
    assert_eq!(received, bytes);
    received
}

pub(super) async fn after_publication(
    c: &Prepared,
    child: &ChildCommits,
    repository: Uuid,
    root: &Path,
    socket: &Path,
    process: &mut tokio::process::Child,
) {
    stop(process).await;
    *process = spawn_git(root, socket).await;
    for (head, delivered) in [(&child.a, false), (&child.c, true)] {
        let (pin, export): (Uuid, Uuid) = sqlx::query_as(
            "SELECT pin_id,export_id FROM source_child_pins WHERE repository_id=$1
             AND commit_oid=$2 AND binding_generation=1 AND release_intent IS NULL",
        )
        .bind(repository)
        .bind(head)
        .fetch_one(&c.case.env.env.pool)
        .await
        .unwrap();
        let held = rpc(
            socket,
            repository,
            "retention.inspect",
            json!({"handle_id":export}),
        )
        .await;
        assert_eq!(
            held["state"], "active",
            "publication must keep both revisions"
        );
        retained_asset(socket, repository, head, pin, &asset(delivered)).await;
    }
    let evidence: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_merge_evidence WHERE task_id=(SELECT child_task_id FROM submodule_pin_updates WHERE parent_task_id=$1)")
        .bind(c.case.env.lineage.task_id).fetch_one(&c.case.env.env.pool).await.unwrap();
    assert_eq!(
        evidence, 1,
        "parent recovery preserves the child's delivery proof"
    );
    println!(
        "M10_MIXED_AFTER_PUBLICATION child_a={} child_c={} retained_revisions=2 child_delivery_proofs={evidence}",
        child.a, child.c
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn restore(
    c: &Prepared,
    child: &ChildCommits,
    project: Uuid,
    repository: Uuid,
    root: &Path,
    socket: &Path,
    process: &mut tokio::process::Child,
    others: &[OtherChild],
) {
    let pool = &c.case.env.env.pool;
    let task = c.case.env.lineage.task_id;
    let attempt = c.request.binding.attempt_id;
    let before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(task)
            .fetch_one(pool)
            .await
            .unwrap();
    let pins: Vec<(String, String, Uuid, Uuid, Value)> = sqlx::query_as(
        "SELECT d.role,p.commit_oid,p.pin_id,p.export_id,p.export_receipt
         FROM source_child_dependencies d JOIN source_child_pins p USING(export_id)
         WHERE d.task_id=$1 AND p.repository_id=$2 AND p.release_intent IS NULL ORDER BY d.role",
    )
    .bind(task)
    .bind(repository)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(pins.len(), 2, "the same parent must retain both A and C");
    assert_eq!(
        (pins[0].0.as_str(), pins[0].1.as_str()),
        ("delivered", child.c.as_str())
    );
    assert_eq!(
        (pins[1].0.as_str(), pins[1].1.as_str()),
        ("gitlink", child.a.as_str())
    );

    // The caller removed this upstream before the first parent offer.
    // Remove the other upstreams, restart central Git, and use fresh receivers.
    assert!(!child.upstream.path().exists());
    for other in others {
        std::fs::remove_dir_all(other.upstream.path()).unwrap();
    }
    stop(process).await;
    *process = spawn_git(root, socket).await;
    for (role, head, pin, export, receipt) in &pins {
        let delivered = role == "delivered";
        let bytes = asset(delivered);
        assert_eq!(receipt["lfs"]["objects"], 1);
        let bundle = root
            .join("artifacts")
            .join(export.to_string())
            .join("objects.bundle");
        assert_eq!(
            Digest::of(&std::fs::read(&bundle).unwrap()).as_str(),
            receipt["manifest"]["bundle_sha256"]
        );
        let receiver = tempfile::tempdir().unwrap();
        git(receiver.path(), &["init", "-q"]).await;
        git(
            receiver.path(),
            &["bundle", "unbundle", bundle.to_str().unwrap()],
        )
        .await;
        git(receiver.path(), &["checkout", "-q", "--detach", head]).await;
        assert_eq!(
            std::fs::read_to_string(receiver.path().join("shared.txt")).unwrap(),
            if delivered {
                "child task T\n"
            } else {
                "child A\n"
            }
        );
        assert_eq!(
            std::fs::read_to_string(receiver.path().join(ASSET)).unwrap(),
            pointer(&bytes)
        );
        let inventory = rpc(
            socket,
            repository,
            "lfs.inventory",
            json!({"commit":sha1(head)}),
        )
        .await;
        let entry = &inventory["entries"][0];
        assert_eq!(entry["path"], json!({"encoding":"utf8","value":ASSET}));
        assert_eq!(entry["mode"], "100644");
        assert_eq!(entry["sha256"], Digest::of(&bytes).as_str());
        assert_eq!(entry["size"], bytes.len());
        assert_eq!(
            entry["blob_oid"]["hex"],
            git(receiver.path(), &["rev-parse", &format!("HEAD:{ASSET}")]).await
        );
        let received = retained_asset(socket, repository, head, *pin, &bytes).await;
        std::fs::write(receiver.path().join(ASSET), &received).unwrap();
        assert_eq!(std::fs::read(receiver.path().join(ASSET)).unwrap(), bytes);
        println!(
            "M10_MIXED_COLD role={role} revision={head} handle={pin} export={export} sha256={} size={}",
            Digest::of(&bytes).as_str(),
            bytes.len()
        );
    }

    let list = format!("/v1/git/grants/{attempt}/workspaces");
    let (status, bytes) = get(c, &list).await;
    assert_eq!(status, 200);
    let workspaces: Value = serde_json::from_slice(&bytes).unwrap();
    for other in others {
        let grant = workspaces["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["repository_id"] == json!(other.repository))
            .unwrap();
        assert_eq!(grant["project_id"], json!(other.project));
        assert_eq!(grant["repository_id"], json!(other.repository));
        assert_eq!(grant["binding_generation"], 1);
        assert_eq!(grant["checkout_head"], other.a);
        assert_eq!(grant["submodule_v1"]["gitlink_oid"], other.a);
        assert_eq!(grant["submodule_v1"]["path"], other.path);
        assert_eq!(grant["access"], "read");
        assert!(grant.get("lfs_v1").is_none());
        let (status, bundle) = get(
            c,
            &format!(
                "/v1/git/workspaces/{}/{}/aq-source-bundle?offset=0",
                other.project, other.repository
            ),
        )
        .await;
        assert_eq!(status, 200);
        let receiver = tempfile::tempdir().unwrap();
        let path = receiver.path().join("received.bundle");
        std::fs::write(&path, &bundle).unwrap();
        git(receiver.path(), &["init", "-q"]).await;
        git(
            receiver.path(),
            &["bundle", "unbundle", path.to_str().unwrap()],
        )
        .await;
        git(receiver.path(), &["checkout", "-q", "--detach", &other.a]).await;
        assert_eq!(
            std::fs::read_to_string(receiver.path().join("proof")).unwrap(),
            other.proof
        );
        println!(
            "M10_UNCHANGED_PIN path={} a={} advanced_main={} bundle_sha256={}",
            other.path,
            other.a,
            other.b,
            Digest::of(&bundle).as_str()
        );
    }

    // The independently authorized worker read is C. A's existence in custody
    // does not authorize substituting it for this assignment's delivered pin.
    let url = format!(
        "/v1/git/grants/{attempt}/workspaces/lfs/{repository}/{}/object?binding_generation=1&checkout_head={}&size={}",
        Digest::of(&asset(true)).as_str(),
        child.c,
        asset(true).len()
    );
    assert_eq!(get(c, &url).await, (200, asset(true)));
    let old = format!(
        "/v1/git/grants/{attempt}/workspaces/lfs/{repository}/{}/object?binding_generation=1&checkout_head={}&size={}",
        Digest::of(&asset(false)).as_str(),
        child.a,
        asset(false).len()
    );
    assert_eq!(get(c, &old).await.0, 403);
    let permissions: Value = sqlx::query_scalar("SELECT binding#>'{ceilings,permissions}' FROM project_execution_bindings WHERE project_id=$1")
        .bind(project).fetch_one(pool).await.unwrap();
    sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{ceilings,permissions}','[]') WHERE project_id=$1")
        .bind(project).execute(pool).await.unwrap();
    assert_eq!(get(c, &url).await.0, 403);
    sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{ceilings,permissions}',$2) WHERE project_id=$1")
        .bind(project).bind(permissions).execute(pool).await.unwrap();
    let object = object_path(root, repository, &asset(true));
    std::fs::remove_file(&object).unwrap();
    assert_ne!(get(c, &url).await.0, 200);
    // A remains usable while only C's object is missing.
    retained_asset(socket, repository, &child.a, pins[1].2, &asset(false)).await;
    store_asset(root, repository, true);
    for _ in 0..2 {
        assert_eq!(get(c, &url).await, (200, asset(true)));
    }
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
        .bind(task)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        after, before,
        "repair reuses the assignment without another pickup"
    );
}
