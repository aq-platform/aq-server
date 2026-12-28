use super::*;

#[tokio::test]
#[ignore = "qualification requires explicit actual aq-git and Git executable paths"]
async fn sibling_bundle_http_hydrates_hidden_commit_and_refuses_revoked_source() {
    let mut actual = setup_actual().await;
    let c = &mut actual.prepared;
    let env = &mut c.case.env;
    let pool = &env.env.pool;
    let attempt = c.request.binding.attempt_id;
    let home = env.lineage.project_id;
    let task = env.lineage.task_id;
    let (project, repository) = (Uuid::new_v4(), Uuid::new_v4());
    let root = env.env._dir.path();
    let remote = root.join("sibling-seed");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-b", "main"]).await;
    git(&remote, &["commit", "--allow-empty", "-m", "advertised"]).await;
    git(&remote, &["switch", "--orphan", "approved"]).await;
    std::fs::write(remote.join("proof"), b"retained sibling source\n").unwrap();
    git(&remote, &["add", "proof"]).await;
    git(&remote, &["commit", "-m", "hidden source"]).await;
    let base = git(&remote, &["rev-parse", "HEAD"]).await;
    git(&remote, &["switch", "main"]).await;
    rpc(
        &actual.socket,
        repository,
        "repo.register",
        json!({
            "identity":"hidden-sibling-source","mode":"central","remote_url":remote,
            "allow_file_transport":true,"allowed_refs":["refs/heads/main","refs/heads/approved"],
            "allowed_targets":["refs/heads/main"]
        }),
    )
    .await;
    let retained = rpc(
        &actual.socket,
        repository,
        "repo.retain_ref",
        json!({"ref":"refs/heads/approved"}),
    )
    .await;
    assert_eq!(retained["head"]["hex"], base);
    let source_handle: Uuid = serde_json::from_value(retained["retention_handle"].clone()).unwrap();
    git(&remote, &["branch", "-D", "approved"]).await;
    let heads = git(
        &remote,
        &["for-each-ref", "--format=%(objectname)", "refs/heads"],
    )
    .await;
    assert!(!heads.contains(&base));
    let central_pool = root
        .join("actual-git/repositories")
        .join(repository.to_string())
        .join("objects.git");
    let advertised = git(
        &central_pool,
        &["for-each-ref", "--format=%(objectname)", "refs/heads"],
    )
    .await;
    assert!(!advertised.contains(&base));

    Arc::make_mut(&mut env.env.state.config).delivery = Some(aq_delivery::github::DeliveryConfig {
        git_http_socket: Some(actual.socket.with_extension("http")),
        ..Default::default()
    });
    sqlx::query(
        "INSERT INTO project_execution_bindings
       (project_id,revision,binding,validated_at_ms,binding_observation)
       VALUES($1,1,jsonb_build_object('enabled',true,'repository_id',$2::text,
                                      'repository_binding_generation',1),1,'{}')",
    )
    .bind(project)
    .bind(repository.to_string())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_workspace_sources
      (home_project_id,task_id,target_project_id,project_revision,repository_id,
       binding_generation,commit_oid,access,state)
      VALUES($1,$2,$3,1,$4,1,$5,'read','approved')",
    )
    .bind(home)
    .bind(task)
    .bind(project)
    .bind(repository)
    .bind(&base)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_workspace_retained_bases
      (repository_id,binding_generation,commit_oid,source_handle) VALUES($1,1,$2,$3)",
    )
    .bind(repository)
    .bind(&base)
    .bind(source_handle)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO task_workspace_offer_fences(attempt_id,scope)
        SELECT $1,jsonb_build_object('sources',jsonb_build_array(to_jsonb(s)),'services','[]'::jsonb)
        FROM task_workspace_sources s WHERE s.home_project_id=$2 AND s.task_id=$3 AND s.target_project_id=$4
        ON CONFLICT(attempt_id) DO NOTHING")
        .bind(attempt).bind(home).bind(task).bind(project).execute(pool).await.unwrap();
    let app = aq_server::build_worker_router(env.env.state.clone());
    let get = |path: String, auth: bool| {
        let mut request = axum::http::Request::get(path).header("aq-attempt", attempt.to_string());
        if auth {
            request = request.header("authorization", format!("Bearer {}", env.env.credential));
        }
        app.clone()
            .oneshot(request.body(axum::body::Body::empty()).unwrap())
    };
    let grants = get(format!("/v1/git/grants/{attempt}/workspaces"), true)
        .await
        .unwrap();
    let status = grants.status();
    let bytes = grants.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let wire: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["workspaces"][0]["base"], base);
    let path = format!("/v1/git/workspaces/{project}/{repository}/aq-source-bundle?offset=0");
    assert_eq!(get(path.clone(), false).await.unwrap().status(), 401);
    let reply = get(path.clone(), true).await.unwrap();
    let status = reply.status();
    let headers = reply.headers().clone();
    let bytes = reply.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(headers["content-type"], "application/x-git-bundle");
    assert_eq!(headers["aq-workspace-bundle-size"], bytes.len().to_string());
    assert_eq!(
        headers["aq-workspace-bundle-sha256"],
        aq_admission::Digest::of(&bytes).as_str()
    );
    let repeat = get(path.clone(), true).await.unwrap();
    assert_eq!(repeat.status(), 200);
    assert_eq!(
        repeat.into_body().collect().await.unwrap().to_bytes(),
        bytes
    );
    let bundle = root.join("authenticated.bundle");
    std::fs::write(&bundle, bytes).unwrap();
    let fresh = root.join("fresh-sibling");
    std::fs::create_dir(&fresh).unwrap();
    git(&fresh, &["init"]).await;
    git(&fresh, &["bundle", "unbundle", bundle.to_str().unwrap()]).await;
    git(&fresh, &["checkout", "--detach", &base]).await;
    assert_eq!(
        std::fs::read(fresh.join("proof")).unwrap(),
        b"retained sibling source\n"
    );
    sqlx::query("UPDATE task_workspace_sources SET state='denied' WHERE home_project_id=$1 AND task_id=$2 AND target_project_id=$3")
        .bind(home).bind(task).bind(project).execute(pool).await.unwrap();
    assert_eq!(get(path, true).await.unwrap().status(), 403);
}

#[tokio::test]
#[ignore = "qualification requires the exact protected aq-git executable"]
async fn mapped_child_bundle_survives_offline_parent_and_rechecks_read_share() {
    let upstream = tempfile::tempdir().unwrap();
    git(upstream.path(), &["init", "-b", "main"]).await;
    std::fs::write(upstream.path().join("proof"), b"child A\n").unwrap();
    let asset = b"retained child checkout asset\n";
    let asset_sha = aq_admission::Digest::of(asset);
    std::fs::write(
        upstream.path().join(".gitattributes"),
        b"*.asset filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    std::fs::write(
        upstream.path().join("proof.asset"),
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
            asset_sha.as_str(),
            asset.len()
        ),
    )
    .unwrap();
    git(upstream.path(), &["add", "."]).await;
    git(upstream.path(), &["commit", "-m", "A"]).await;
    let a = git(upstream.path(), &["rev-parse", "HEAD"]).await;
    git(upstream.path(), &["switch", "--orphan", "later"]).await;
    std::fs::write(upstream.path().join("proof"), b"child B\n").unwrap();
    git(upstream.path(), &["add", "."]).await;
    git(upstream.path(), &["commit", "-m", "B"]).await;
    let b = git(upstream.path(), &["rev-parse", "HEAD"]).await;
    git(upstream.path(), &["branch", "-M", "original"]).await;

    let mut f = setup_actual_project(true, Some(&a)).await;
    let home = f.case.env.lineage.project_id;
    let parent_repository = f.case.env.frozen.project.binding.repository_id;
    let root = f.case.env.env._dir.path().join("actual-git");
    let child_project = Uuid::new_v4();
    let child_repository = Uuid::new_v4();
    rpc(&f.socket,child_repository,"repo.register",json!({
        "identity":"private-child-offline-fixture","mode":"central","remote_url":upstream.path(),
        "allow_file_transport":true,"allowed_refs":["refs/heads/main","refs/heads/original"],
        "feature_profile":"lfs_v1"
    })).await;
    let held = rpc(
        &f.socket,
        child_repository,
        "repo.retain_ref",
        json!({"ref":"refs/heads/main"}),
    )
    .await;
    assert_eq!(held["head"]["hex"], a);
    let asset_path = root
        .join("repositories")
        .join(child_repository.to_string())
        .join("objects.git/lfs/objects")
        .join(&asset_sha.as_str()[..2])
        .join(&asset_sha.as_str()[2..4])
        .join(asset_sha.as_str());
    std::fs::create_dir_all(asset_path.parent().unwrap()).unwrap();
    std::fs::write(&asset_path, asset).unwrap();
    git(upstream.path(), &["branch", "-M", "main"]).await;
    let current = rpc(
        &f.socket,
        child_repository,
        "repo.retain_ref",
        json!({"ref":"refs/heads/main"}),
    )
    .await;
    assert_eq!(current["head"]["hex"], b);

    let pool = &f.case.env.env.pool;
    let mut child: Value =
        sqlx::query_scalar("SELECT binding FROM project_execution_bindings WHERE project_id=$1")
            .bind(home)
            .fetch_one(pool)
            .await
            .unwrap();
    child["project_id"] = json!(child_project);
    child["repository_id"] = json!(child_repository);
    let share =
        json!([{"operation":"workspace.share.read","scope_reference":format!("project:{home}")}]);
    child["ceilings"]["permissions"] = share.clone();
    sqlx::query("INSERT INTO project_execution_bindings (project_id,revision,binding,validated_at_ms,binding_observation)
        VALUES ($1,1,$2,1,'{}')").bind(child_project).bind(child).execute(pool).await.unwrap();
    let historical: Uuid = serde_json::from_value(held["retention_handle"].clone()).unwrap();
    sqlx::query("INSERT INTO profiled_main_syncs (project_id,repository_id,binding_generation,reference,
        retention_handle,head,synced_at_ms,recorded_at_ms) VALUES ($1,$2,1,'refs/heads/main',$3,$4,1,1)")
        .bind(child_project).bind(child_repository).bind(historical).bind(&a).execute(pool).await.unwrap();
    let declaration = aq_admission::Digest::of(
        &serde_json::to_vec(&json!({
            "name":"shared","path":"deps/shared","keys":{"url":"../child"}
        }))
        .unwrap(),
    );
    sqlx::query("INSERT INTO project_submodule_mappings (mapping_id,parent_project_id,path,declaration_sha256,
        child_project_id,child_repository_id,child_binding_generation,configured_at_ms)
        VALUES ($1,$2,'deps/shared',$3,$4,$5,1,1)")
        .bind(Uuid::new_v4()).bind(home).bind(declaration.as_str()).bind(child_project).bind(child_repository)
        .execute(pool).await.unwrap();
    Arc::make_mut(&mut f.case.env.env.state.config).delivery =
        Some(aq_delivery::github::DeliveryConfig {
            git_http_socket: Some(f.socket.with_extension("http")),
            task_allowlist: Some(Default::default()),
            ..Default::default()
        });
    upstream.close().unwrap();
    std::fs::remove_dir_all(&f.seed).unwrap();
    stop_git(&mut f.process).await;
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
        assert_eq!(response.status(), 200);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let page =
            aq_profiled_state::git_author::decode_poll_reply(&bytes, &f.case.request).unwrap();
        if let Some(entry) = page.offers.into_iter().next() {
            offered = Some(entry.native);
            break;
        }
        native_offer::assembled(&f.case).await;
    }
    let prepared = setup_from(f.case, offered.expect("exact child must be offered")).await;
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
    let result = get(list.clone()).await.unwrap();
    let status = result.status();
    let bytes = result.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let grant: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(grant["workspaces"][0]["checkout_head"], a);
    assert_eq!(
        grant["workspaces"][0]["repository_id"],
        json!(child_repository)
    );
    assert_eq!(
        grant["workspaces"][0]["submodule_v1"]["parent_repository_id"],
        json!(parent_repository)
    );
    assert_eq!(
        grant["workspaces"][0]["submodule_v1"]["parent_commit"],
        f.base
    );
    let lfs = &grant["workspaces"][0]["lfs_v1"];
    assert_eq!(lfs["checkout_head"], a);
    assert_eq!(lfs["repository_id"], json!(child_repository));
    assert!(grant.get("primary_lfs_v1").is_none());
    let manifest_digest = lfs["manifest_sha256"].as_str().unwrap();
    let response = get(format!("{list}/lfs/{child_repository}/{manifest_digest}"))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let manifest_bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        aq_admission::Digest::of(&manifest_bytes).as_str(),
        manifest_digest
    );
    let manifest: Value = serde_json::from_slice(&manifest_bytes).unwrap();
    assert_eq!(manifest["entries"][0]["path"], "proof.asset");
    assert_eq!(manifest["entries"][0]["sha256"], asset_sha.as_str());
    let asset_url = format!(
        "{list}/lfs/{child_repository}/{}/object?binding_generation=1&checkout_head={a}&size={}",
        asset_sha.as_str(),
        asset.len()
    );
    let response = get(asset_url.clone()).await.unwrap();
    assert_eq!(response.status(), 200);
    let received_asset = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&received_asset[..], asset);
    println!(
        "child_asset_sha256={}",
        aq_admission::Digest::of(&received_asset).as_str()
    );
    let path =
        format!("/v1/git/workspaces/{child_project}/{child_repository}/aq-source-bundle?offset=0");
    let result = get(path.clone()).await.unwrap();
    let status = result.status();
    let headers = result.headers().clone();
    let bytes = result.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let digest = aq_admission::Digest::of(&bytes);
    assert_eq!(headers["aq-workspace-bundle-sha256"], digest.as_str());
    let recipient = tempfile::tempdir().unwrap();
    git(recipient.path(), &["init"]).await;
    let parent_bundle = recipient.path().join("parent.bundle");
    let parent = recipient.path().join("parent");
    std::fs::create_dir(&parent).unwrap();
    git(&parent, &["init"]).await;
    let parent_bytes = download(&prepared, "bundle").await;
    std::fs::write(&parent_bundle, &parent_bytes).unwrap();
    git(
        &parent,
        &["bundle", "unbundle", parent_bundle.to_str().unwrap()],
    )
    .await;
    git(&parent, &["checkout", "--detach", &f.base]).await;
    let parent_file = std::fs::read(parent.join("source")).unwrap();
    assert_eq!(parent_file, b"actual source bytes\n");
    assert!(
        git(&parent, &["ls-tree", "-r", &f.base, "deps/shared"])
            .await
            .starts_with(&format!("160000 commit {a}"))
    );
    let bundle = recipient.path().join("child.bundle");
    std::fs::write(&bundle, &bytes).unwrap();
    git(
        recipient.path(),
        &["bundle", "unbundle", bundle.to_str().unwrap()],
    )
    .await;
    git(recipient.path(), &["checkout", "--detach", &a]).await;
    let child_file = std::fs::read(recipient.path().join("proof")).unwrap();
    assert_eq!(child_file, b"child A\n");
    let receipt: Uuid = sqlx::query_scalar(
        "SELECT export_id FROM source_child_dependencies WHERE child_project_id=$1",
    )
    .bind(child_project)
    .fetch_one(&env.pool)
    .await
    .unwrap();
    println!(
        "parent={} child_a={a} child_b={b} child_receipt={receipt} bundle_sha256={} parent_file_sha256={} child_file_sha256={}",
        f.base,
        digest.as_str(),
        aq_admission::Digest::of(&parent_file).as_str(),
        aq_admission::Digest::of(&child_file).as_str()
    );
    let wrong =
        format!("/v1/git/workspaces/{child_project}/{parent_repository}/aq-source-bundle?offset=0");
    assert_eq!(get(wrong).await.unwrap().status(), 403);
    let receipt_row: Value =
        sqlx::query_scalar("SELECT export_receipt FROM source_child_pins WHERE export_id=$1")
            .bind(receipt)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    let mut invalid = receipt_row.clone();
    invalid["manifest"]["source"]["hex"] = json!(b);
    let parent_manifest: Value =
        serde_json::from_slice(&download(&prepared, "manifest").await).unwrap();
    let parent_only = json!({
        "artifact_handle":parent_manifest["transfer_id"],
        "retention_handle":parent_manifest["transfer_id"],
        "manifest":parent_manifest
    });
    for bad in [invalid, parent_only] {
        sqlx::query("UPDATE source_child_pins SET export_receipt=$2 WHERE export_id=$1")
            .bind(receipt)
            .bind(bad)
            .execute(&env.pool)
            .await
            .unwrap();
        assert!(!get(list.clone()).await.unwrap().status().is_success());
    }
    sqlx::query("UPDATE source_child_pins SET export_receipt=$2 WHERE export_id=$1")
        .bind(receipt)
        .bind(receipt_row)
        .execute(&env.pool)
        .await
        .unwrap();
    for permissions in [json!([]), share] {
        let authorized = permissions.as_array().unwrap().len() == 1;
        sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{ceilings,permissions}',$2) WHERE project_id=$1")
            .bind(child_project).bind(permissions).execute(&env.pool).await.unwrap();
        assert_eq!(
            get(path.clone()).await.unwrap().status().is_success(),
            authorized
        );
        assert_eq!(
            get(list.clone()).await.unwrap().status().is_success(),
            authorized
        );
        assert_eq!(
            get(asset_url.clone()).await.unwrap().status().is_success(),
            authorized
        );
    }
    stop_git(&mut f.process).await;
}

pub(super) async fn stop_git(process: &mut tokio::process::Child) {
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    kill(Pid::from_raw(process.id().unwrap() as i32), Signal::SIGTERM).unwrap();
    assert!(process.wait().await.unwrap().success());
}
