//! Real central custody -> authenticated grant/bundle -> portable container replay.
//! This does not stand in for two run-native workers or protected settlement.
use super::*;

const ASSET_PATH: &str = "design/brand logo.bin";

#[tokio::test]
async fn replay_source_revision_requires_installation_before_poll() {
    let mut case = native_offer::setup_source_features().await;
    let config = Arc::make_mut(&mut case.env.env.state.config);
    Arc::make_mut(config.profiled_execution.as_mut().unwrap()).revision += 1;

    // Match the replay's change of source configuration after initial setup.
    // The registered worker is still valid, but dispatch must fence the new
    // configuration until startup installs it. This used to stop both real
    // one/six-child cases at Poll, before they reached any custody assertion.
    let (status, _) = native_offer::poll(&case).await;
    assert_eq!(status, 409);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM execution_attempts")
            .fetch_one(&case.env.env.pool)
            .await
            .unwrap(),
        0
    );
    let policy = case
        .env
        .env
        .state
        .config
        .profiled_execution
        .as_ref()
        .unwrap()
        .projects[0]
        .clone();
    let aq_admission::SourceSelection::Immutable { object } = policy.source else {
        panic!("replay requires an exact parent commit")
    };
    select_parent_source(&mut case, &object.hex, policy.retention_handle).await;
    let (status, body) = native_offer::poll_offered(&case).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    assert_eq!(page.offers.len(), 1);
    page.validate_for(&case.request).unwrap();
    let (status, replayed) = native_offer::poll_offered(&case).await;
    assert_eq!(status, 200, "{replayed}");
    assert_eq!(replayed["body"]["offers"], body["body"]["offers"]);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM execution_attempts")
            .fetch_one(&case.env.env.pool)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
#[ignore = "qualification requires the protected aq-git executable"]
async fn one_private_child_exports_exact_offline_replay() {
    replay(1).await;
}

#[tokio::test]
#[ignore = "qualification requires the protected aq-git executable"]
async fn six_private_children_export_exact_offline_replay() {
    replay(6).await;
}

struct Child {
    upstream: tempfile::TempDir,
    project: Uuid,
    repository: Uuid,
    a: String,
    b: String,
    proof: Vec<u8>,
    path: String,
}

/// Use the same startup-owned policy path after changing the retained tree as
/// initial setup uses. Updating only the vault leaves the registered worker
/// fenced against the previously installed configuration at Poll.
pub(super) async fn select_parent_source(case: &mut Case, head: &str, handle: Uuid) {
    let config = Arc::make_mut(&mut case.env.env.state.config);
    let profiled = Arc::make_mut(config.profiled_execution.as_mut().unwrap());
    profiled.revision += 1;
    profiled.projects[0].retention_handle = handle;
    profiled.projects[0].source = aq_admission::SourceSelection::Immutable {
        object: aq_admission::ObjectId {
            format: aq_admission::ObjectFormat::Sha1,
            hex: head.into(),
        },
    };
    aq_server::profiled_execution::policies::install(&case.env.env.state)
        .await
        .unwrap();
}

async fn replay(count: usize) {
    let asset: Vec<u8> = (0..4096).flat_map(|_| 0u8..=255).collect();
    let asset_sha = Digest::of(&asset);
    let mut children = Vec::new();
    for i in 0..count {
        let upstream = tempfile::tempdir().unwrap();
        let dir = upstream.path();
        git(dir, &["init", "-b", "main"]).await;
        let proof = format!("private child {i} revision A\n").into_bytes();
        std::fs::write(dir.join("proof"), &proof).unwrap();
        if i == 0 {
            std::fs::create_dir(dir.join("design")).unwrap();
            std::fs::write(
                dir.join("design/.gitattributes"),
                b"*.bin filter=lfs diff=lfs merge=lfs -text\n",
            )
            .unwrap();
            std::fs::write(
                dir.join(ASSET_PATH),
                format!(
                    "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
                    asset_sha.as_str(),
                    asset.len()
                ),
            )
            .unwrap();
        }
        git(dir, &["add", "."]).await;
        git(dir, &["commit", "-m", "A"]).await;
        let a = git(dir, &["rev-parse", "HEAD"]).await;
        children.push(Child {
            upstream,
            project: Uuid::new_v4(),
            repository: Uuid::new_v4(),
            a,
            b: String::new(),
            proof,
            path: if i == 0 {
                "deps/shared".into()
            } else {
                format!("deps/child{i}")
            },
        });
    }
    let mut f = setup_actual_project(true, Some(&children[0].a)).await;
    let home = f.case.env.lineage.project_id;
    let parent_repository = f.case.env.frozen.project.binding.repository_id;
    let pool = &f.case.env.env.pool;
    let root = f.case.env.env._dir.path().join("actual-git");
    let share =
        json!([{"operation":"workspace.share.read","scope_reference":format!("project:{home}")}]);
    let mut modules = String::new();
    for (i, child) in children.iter().enumerate() {
        let name = if i == 0 {
            "shared".to_owned()
        } else {
            format!("child{i}")
        };
        let url = format!("../private-child{i}");
        modules.push_str(&format!(
            "[submodule \"{name}\"]\n  path = {}\n  url = {url}\n",
            child.path
        ));
        git(
            &f.seed,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},{}", child.a, child.path),
            ],
        )
        .await;
        rpc(&f.socket, child.repository, "repo.register", json!({
            "identity":format!("private-replay-{i}"),"mode":"central","remote_url":child.upstream.path(),
            "allow_file_transport":true,"allowed_refs":["refs/heads/main"],
            "feature_profile":if i == 0 {"lfs_v1"} else {"no_attributes_v1"}
        })).await;
        let held = rpc(
            &f.socket,
            child.repository,
            "repo.retain_ref",
            json!({"ref":"refs/heads/main"}),
        )
        .await;
        assert_eq!(held["head"]["hex"], child.a);
        let mut binding: Value = sqlx::query_scalar(
            "SELECT binding FROM project_execution_bindings WHERE project_id=$1",
        )
        .bind(home)
        .fetch_one(pool)
        .await
        .unwrap();
        binding["project_id"] = json!(child.project);
        binding["repository_id"] = json!(child.repository);
        binding["ceilings"]["permissions"] = share.clone();
        sqlx::query("INSERT INTO project_execution_bindings (project_id,revision,binding,validated_at_ms,binding_observation)
            VALUES ($1,1,$2,1,'{}')")
            .bind(child.project).bind(binding).execute(pool).await.unwrap();
        let handle: Uuid = serde_json::from_value(held["retention_handle"].clone()).unwrap();
        sqlx::query("INSERT INTO profiled_main_syncs (project_id,repository_id,binding_generation,reference,
            retention_handle,head,synced_at_ms,recorded_at_ms) VALUES ($1,$2,1,'refs/heads/main',$3,$4,1,1)")
            .bind(child.project).bind(child.repository).bind(handle).bind(&child.a).execute(pool).await.unwrap();
        let declaration = Digest::of(
            &serde_json::to_vec(&json!({"name":name,"path":child.path,"keys":{"url":url}}))
                .unwrap(),
        );
        sqlx::query("INSERT INTO project_submodule_mappings (mapping_id,parent_project_id,path,declaration_sha256,
            child_project_id,child_repository_id,child_binding_generation,configured_at_ms)
            VALUES ($1,$2,$3,$4,$5,$6,1,1)")
            .bind(Uuid::new_v4()).bind(home).bind(&child.path).bind(declaration.as_str())
            .bind(child.project).bind(child.repository).execute(pool).await.unwrap();
    }
    // Seed verified central bytes, as the existing custody fixture does. This
    // case qualifies local retained reads, not the upstream lfs.fetch path.
    let object = root
        .join("repositories")
        .join(children[0].repository.to_string())
        .join("objects.git/lfs/objects")
        .join(&asset_sha.as_str()[..2])
        .join(&asset_sha.as_str()[2..4])
        .join(asset_sha.as_str());
    std::fs::create_dir_all(object.parent().unwrap()).unwrap();
    std::fs::write(&object, &asset).unwrap();
    std::fs::write(f.seed.join(".gitmodules"), &modules).unwrap();
    git(&f.seed, &["add", ".gitmodules"]).await;
    git(
        &f.seed,
        &["commit", "-m", "Parent pins independent children A"],
    )
    .await;
    f.base = git(&f.seed, &["rev-parse", "HEAD"]).await;
    let modules_blob = git(&f.seed, &["rev-parse", "HEAD:.gitmodules"]).await;
    // P exists at A before any child branch advances to B.
    for (i, child) in children.iter_mut().enumerate() {
        let dir = child.upstream.path();
        std::fs::write(dir.join("proof"), format!("private child {i} revision B\n")).unwrap();
        git(dir, &["commit", "-am", "B"]).await;
        child.b = git(dir, &["rev-parse", "HEAD"]).await;
        assert_ne!(child.a, child.b);
        let advanced = rpc(
            &f.socket,
            child.repository,
            "repo.retain_ref",
            json!({"ref":"refs/heads/main"}),
        )
        .await;
        assert_eq!(advanced["head"]["hex"], child.b);
        let handle: Uuid = serde_json::from_value(advanced["retention_handle"].clone()).unwrap();
        let changed = sqlx::query("UPDATE profiled_main_syncs SET retention_handle=$3,head=$4
            WHERE project_id=$1 AND repository_id=$2 AND binding_generation=1 AND reference='refs/heads/main'")
            .bind(child.project).bind(child.repository).bind(handle).bind(&child.b).execute(pool).await.unwrap();
        assert_eq!(changed.rows_affected(), 1);
    }
    let held = rpc(
        &f.socket,
        parent_repository,
        "repo.retain_ref",
        json!({"ref":"refs/heads/main"}),
    )
    .await;
    {
        let config = Arc::make_mut(&mut f.case.env.env.state.config);
        config.delivery = Some(aq_delivery::github::DeliveryConfig {
            git_http_socket: Some(f.socket.with_extension("http")),
            task_allowlist: Some(Default::default()),
            ..Default::default()
        });
    }
    select_parent_source(
        &mut f.case,
        &f.base,
        serde_json::from_value(held["retention_handle"].clone()).unwrap(),
    )
    .await;
    // Lose all original upstreams, then restart the central service before
    // preparing the first assignment. Only central custody can supply A.
    for child in &children {
        std::fs::remove_dir_all(child.upstream.path()).unwrap();
    }
    std::fs::remove_dir_all(&f.seed).unwrap();
    sibling_bundle::stop_git(&mut f.process).await;
    f.process = spawn_git(&root, &f.socket).await;
    let app = aq_server::build_worker_router(f.case.env.env.state.clone());
    let mut offered = None;
    for _ in 0..4 {
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::post("/v1/worker/profiled/poll")
                    .header(
                        "authorization",
                        format!("Bearer {}", f.case.env.env.credential),
                    )
                    .header("aq-workspace-expansion", "1")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::to_vec(&f.case.request).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
        let page =
            aq_profiled_state::git_author::decode_poll_reply(&bytes, &f.case.request).unwrap();
        if let Some(entry) = page.offers.into_iter().next() {
            offered = Some(entry.native);
            break;
        }
        native_offer::assembled(&f.case).await;
    }
    let prepared = setup_from(
        f.case,
        offered.expect("all exact children are offered offline"),
    )
    .await;
    let env = &prepared.case.env.env;
    let attempt = prepared.request.binding.attempt_id;
    let app = aq_server::build_worker_router(env.state.clone());
    let get = |path: String| {
        app.clone().oneshot(
            axum::http::Request::get(path)
                .header("authorization", format!("Bearer {}", env.credential))
                .header("aq-attempt", attempt.to_string())
                .body(axum::body::Body::empty())
                .unwrap(),
        )
    };
    let list = format!("/v1/git/grants/{attempt}/workspaces");
    let response = get(list.clone()).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["workspaces"].as_array().unwrap().len(), count);
    let destination = std::env::var_os("AQ_TEST_CHILD_REPLAY_ROOT")
        .map(|d| std::path::PathBuf::from(d).join(format!("pins-{count}")));
    if let Some(dir) = &destination {
        std::fs::create_dir_all(dir).unwrap();
    }
    let parent_bytes = download(&prepared, "bundle").await;
    if let Some(dir) = &destination {
        std::fs::write(dir.join("parent.bundle"), &parent_bytes).unwrap();
    }
    let mut sources = Vec::new();
    for (i, child) in children.iter().enumerate() {
        let w = wire["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["project_id"] == json!(child.project))
            .unwrap();
        assert_eq!(w["access"], "read");
        assert_eq!(w["repository_id"], json!(child.repository));
        assert_eq!(w["binding_generation"], 1);
        assert_eq!(w["checkout_head"], child.a);
        let link = &w["submodule_v1"];
        assert_eq!(link["parent_repository_id"], json!(parent_repository));
        assert_eq!(link["parent_commit"], f.base);
        assert_eq!(link["modules_blob_oid"], modules_blob);
        assert_eq!(link["path"], child.path);
        assert_eq!(link["gitlink_oid"], child.a);
        let route = format!(
            "/v1/git/workspaces/{}/{}/aq-source-bundle?offset=0",
            child.project, child.repository
        );
        let response = get(route.clone()).await.unwrap();
        assert_eq!(response.status(), 200);
        let digest = response.headers()["aq-workspace-bundle-sha256"]
            .to_str()
            .unwrap()
            .to_owned();
        let bundle = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(Digest::of(&bundle).as_str(), digest);
        // A fresh receiver proves the bundle rather than the upstream or an
        // existing node cache. The Git blob stays a pointer for the mixed child.
        let receiver = tempfile::tempdir().unwrap();
        let file = receiver.path().join("objects.bundle");
        std::fs::write(&file, &bundle).unwrap();
        git(receiver.path(), &["init"]).await;
        git(
            receiver.path(),
            &["bundle", "unbundle", file.to_str().unwrap()],
        )
        .await;
        git(receiver.path(), &["checkout", "--detach", &child.a]).await;
        assert_eq!(
            std::fs::read(receiver.path().join("proof")).unwrap(),
            child.proof
        );
        let filename = format!("child-{i}.bundle");
        if let Some(dir) = &destination {
            std::fs::write(dir.join(&filename), &bundle).unwrap();
        }
        let mut source = json!({"grant":w,"current_main":child.b,"bundle":filename,"bundle_sha256":digest,
            "files":{"proof":Digest::of(&child.proof).as_str()}});
        if i == 0 {
            let lfs = &w["lfs_v1"];
            assert_eq!(lfs["checkout_head"], child.a);
            let response = get(format!(
                "{list}/lfs/{}/{}",
                child.repository,
                lfs["manifest_sha256"].as_str().unwrap()
            ))
            .await
            .unwrap();
            assert_eq!(response.status(), 200);
            let manifest_bytes = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                Digest::of(&manifest_bytes).as_str(),
                lfs["manifest_sha256"].as_str().unwrap()
            );
            let manifest: Value = serde_json::from_slice(&manifest_bytes).unwrap();
            let entry = &manifest["entries"][0];
            assert_eq!(entry["path"], ASSET_PATH);
            assert_eq!(entry["sha256"], asset_sha.as_str());
            assert_eq!(entry["size"], asset.len());
            assert_eq!(
                entry["blob_oid"],
                git(
                    receiver.path(),
                    &["rev-parse", &format!("HEAD:{ASSET_PATH}")]
                )
                .await
            );
            let url = format!(
                "{list}/lfs/{}/{}/object?binding_generation=1&checkout_head={}&size={}",
                child.repository,
                asset_sha.as_str(),
                child.a,
                asset.len()
            );
            let response = get(url.clone()).await.unwrap();
            assert_eq!(response.status(), 200);
            let received = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&received[..], &asset);
            if let Some(dir) = &destination {
                std::fs::write(dir.join("asset.bin"), &received).unwrap();
            }
            source["asset"] = json!({"file":"asset.bin","entry":entry});
            // Revocation and missing custody refuse this read; repair under
            // current authority reuses the assignment and the same bytes.
            sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{ceilings,permissions}','[]') WHERE project_id=$1")
                .bind(child.project).execute(&env.pool).await.unwrap();
            assert_eq!(get(url.clone()).await.unwrap().status(), 403);
            sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{ceilings,permissions}',$2) WHERE project_id=$1")
                .bind(child.project).bind(&share).execute(&env.pool).await.unwrap();
            std::fs::remove_file(&object).unwrap();
            assert!(!get(url.clone()).await.unwrap().status().is_success());
            // The missing asset blocks only that read: the parent source and
            // the other children stay available under the same assignment.
            assert_eq!(download(&prepared, "bundle").await, parent_bytes);
            for other in &children[1..] {
                let route = format!(
                    "/v1/git/workspaces/{}/{}/aq-source-bundle?offset=0",
                    other.project, other.repository
                );
                assert_eq!(get(route).await.unwrap().status(), 200);
            }
            std::fs::write(&object, &asset).unwrap();
            assert_eq!(get(url).await.unwrap().status(), 200);
        } else {
            assert!(w.get("lfs_v1").is_none());
        }
        assert_eq!(get(route).await.unwrap().status(), 200);
        sources.push(source);
    }
    assert_eq!(get(list).await.unwrap().status(), 200);
    if let Some(dir) = &destination {
        let candidate = std::env::var("AQ_TEST_GIT_CANDIDATE").unwrap();
        let executable = std::env::var("AQ_TEST_GIT_EXECUTABLE").unwrap();
        let version = |program: &Path| {
            let output = std::process::Command::new(program)
                .arg("--version")
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let lfs = Path::new(&executable).parent().unwrap().join("git-lfs");
        let runtime = json!({
            "git_candidate":serde_json::from_str::<Value>(include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../vendor/git-candidate.json"))).unwrap(),
            "aq_git_executable_sha256":Digest::of(&std::fs::read(&candidate).unwrap()).as_str(),
            "aq_git_version":version(Path::new(&candidate)),
            "git_executable_sha256":Digest::of(&std::fs::read(&executable).unwrap()).as_str(),
            "git_version":version(Path::new(&executable)),
            "git_lfs_executable_sha256":Digest::of(&std::fs::read(&lfs).unwrap()).as_str(),
            "git_lfs_version":version(&lfs)
        });
        let document = json!({"schema_version":1,"provenance":"authenticated-real-aq-git-custody","runtime":runtime,
            "parent":{"repository_id":parent_repository,"commit":f.base,"modules_blob_oid":modules_blob,
                "bundle":"parent.bundle","bundle_sha256":Digest::of(&parent_bytes).as_str()},
            "children":sources});
        std::fs::write(
            dir.join("replay.json"),
            serde_json::to_vec_pretty(&document).unwrap(),
        )
        .unwrap();
    }
    println!(
        "M10_CUSTODY children={count} parent={} asset_sha256={} asset_size={} replay_export={}",
        f.base,
        asset_sha.as_str(),
        asset.len(),
        destination.is_some()
    );
    sibling_bundle::stop_git(&mut f.process).await;
}
