use super::*;
use crate::common::selection::call;
use std::path::Path;

const ASSET: &[u8] = b"retained child asset bytes\n";

#[tokio::test]
#[ignore = "qualification uses the exact protected aq-git and real Git LFS executables"]
async fn parent_restore_requires_exact_child_receipt_and_asset_after_restart() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let mut h = Harness::new().await;
    let upstream = tempfile::tempdir().unwrap();
    let path = upstream.path();
    let asset = hash(ASSET);
    git_fixture::git_cmd(path, &["init", "-b", "main"]).await;
    tokio::fs::write(path.join("proof"), b"child A\n")
        .await
        .unwrap();
    tokio::fs::write(
        path.join(".gitattributes"),
        b"*.asset filter=lfs diff=lfs merge=lfs -text\n",
    )
    .await
    .unwrap();
    tokio::fs::write(
        path.join("proof.asset"),
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{asset}\nsize {}\n",
            ASSET.len()
        ),
    )
    .await
    .unwrap();
    git_fixture::git_cmd(path, &["add", "."]).await;
    git_fixture::git_cmd(path, &["commit", "-m", "A"]).await;
    let a = git_fixture::git_cmd(path, &["rev-parse", "HEAD"]).await;
    tokio::fs::write(path.join("proof"), b"child B\n")
        .await
        .unwrap();
    git_fixture::git_cmd(path, &["commit", "-am", "B"]).await;
    let b = git_fixture::git_cmd(path, &["rev-parse", "HEAD"]).await;
    let parent = WorkerBundle::with_gitlink(&mut h, Some(&a)).await;
    let (socket, git) = start_real_import(&h).await;
    let home = h.offer.spec.project_id;
    let parent_repo = h.manifest.source.repository_id;
    let child_project = Uuid::new_v4();
    let child_repo = Uuid::new_v4();
    register(
        &socket,
        parent_repo,
        &h.manifest.source.logical_identity,
        &parent.seed,
        "no_attributes_v1",
    )
    .await;
    register(
        &socket,
        child_repo,
        "retained-child-fixture",
        path,
        "lfs_v1",
    )
    .await;
    let observed = real_call(
        &socket,
        child_repo,
        "repo.retain_ref",
        json!({"ref":"refs/heads/main"}),
    )
    .await;
    assert_eq!(observed["head"]["hex"], b);
    let child_handle: Uuid = serde_json::from_value(observed["retention_handle"].clone()).unwrap();
    sqlx::query(
        "INSERT INTO profiled_main_syncs (project_id,repository_id,binding_generation,reference,
          retention_handle,head,synced_at_ms,recorded_at_ms) VALUES ($1,$2,1,'refs/heads/main',$3,$4,1,1)",
    ).bind(child_project).bind(child_repo).bind(child_handle).bind(&b).execute(&h.pool).await.unwrap();

    let asset_path = h
        .dir
        .path()
        .join("git/repositories")
        .join(child_repo.to_string())
        .join("objects.git/lfs/objects")
        .join(&asset[..2])
        .join(&asset[2..4])
        .join(&asset);
    tokio::fs::create_dir_all(asset_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&asset_path, ASSET).await.unwrap();

    for (project, repo, permissions) in [
        (home, parent_repo, json!([])),
        (
            child_project,
            child_repo,
            json!([{"operation":"workspace.share.read","scope_reference":format!("project:{home}")}]),
        ),
    ] {
        sqlx::query(
            "INSERT INTO project_execution_bindings
         (project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')",
        )
        .bind(project)
        .bind(
            json!({"enabled":true,"project_id":project,"repository_id":repo,
                "repository_binding_generation":1,"ceilings":{"permissions":permissions}}),
        )
        .execute(&h.pool)
        .await
        .unwrap();
    }
    let declaration = hash(
        &serde_json::to_vec(&json!({
            "name":"shared","path":"deps/shared","keys":{"url":"../child"}
        }))
        .unwrap(),
    );
    sqlx::query("INSERT INTO project_submodule_mappings (mapping_id,parent_project_id,path,
       declaration_sha256,child_project_id,child_repository_id,child_binding_generation,configured_at_ms)
       VALUES($1,$2,'deps/shared',$3,$4,$5,1,1)")
        .bind(Uuid::new_v4()).bind(home).bind(declaration).bind(child_project).bind(child_repo)
        .execute(&h.pool).await.unwrap();

    let state = harness::source_state(h.db.store().await, h.dir.path());
    let a_task = Uuid::new_v4();
    let another_a = Uuid::new_v4();
    let b_task = Uuid::new_v4();
    let repository = aq_delivery::source_checks::Repository {
        id: parent_repo,
        generation: 1,
    };
    let parent_b = tempfile::tempdir().unwrap();
    git_fixture::git_cmd(parent_b.path(), &["init", "-b", "main"]).await;
    tokio::fs::copy(
        parent.seed.join(".gitmodules"),
        parent_b.path().join(".gitmodules"),
    )
    .await
    .unwrap();
    git_fixture::git_cmd(parent_b.path(), &["add", ".gitmodules"]).await;
    git_fixture::git_cmd(
        parent_b.path(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{b},deps/shared"),
        ],
    )
    .await;
    git_fixture::git_cmd(parent_b.path(), &["commit", "-m", "parent B"]).await;
    let parent_b_head = git_fixture::git_cmd(parent_b.path(), &["rev-parse", "HEAD"]).await;
    let parent_b_repository = aq_delivery::source_checks::Repository {
        id: Uuid::new_v4(),
        generation: 1,
    };
    register(
        &socket,
        parent_b_repository.id,
        "second-parent-fixture",
        parent_b.path(),
        "no_attributes_v1",
    )
    .await;
    real_call(
        &socket,
        parent_b_repository.id,
        "repo.retain_ref",
        json!({"ref":"refs/heads/main"}),
    )
    .await;
    real_call(
        &socket,
        parent_repo,
        "repo.retain_ref",
        json!({"ref":"refs/heads/main"}),
    )
    .await;
    let (first_a, second_a, only_b) = tokio::try_join!(
        aq_server::test_support::checkpoint_child_receipts(
            &state,
            home,
            a_task,
            repository,
            &parent.base,
            true
        ),
        aq_server::test_support::checkpoint_child_receipts(
            &state,
            home,
            another_a,
            repository,
            &parent.base,
            true
        ),
        aq_server::test_support::checkpoint_child_receipts(
            &state,
            home,
            b_task,
            parent_b_repository,
            &parent_b_head,
            true
        ),
    )
    .unwrap();
    let retained_a: Uuid =
        serde_json::from_value(first_a[0]["receipt"]["retention_handle"].clone()).unwrap();
    let retained_b: Uuid =
        serde_json::from_value(only_b[0]["receipt"]["retention_handle"].clone()).unwrap();
    assert_eq!(first_a, second_a);
    assert_ne!(retained_a, retained_b);
    assert_eq!(only_b[0]["submodule_v1"]["gitlink_oid"], b);
    // The Git export finished while its SQL acknowledgement was interrupted.
    sqlx::query("UPDATE source_child_pins SET export_receipt=NULL WHERE export_id=$1")
        .bind(retained_a)
        .execute(&h.pool)
        .await
        .unwrap();
    let replay = aq_server::test_support::checkpoint_child_receipts(
        &state,
        home,
        a_task,
        repository,
        &parent.base,
        true,
    )
    .await
    .unwrap();
    assert_eq!(first_a, replay);
    for task in [a_task, b_task, b_task] {
        aq_server::test_support::release_settled_child_receipts(&state, task)
            .await
            .unwrap();
    }
    assert_eq!(
        real_call(
            &socket,
            child_repo,
            "retention.inspect",
            json!({"handle_id":retained_b})
        )
        .await["state"],
        "released"
    );
    assert_eq!(
        real_call(
            &socket,
            child_repo,
            "retention.inspect",
            json!({"handle_id":retained_a})
        )
        .await["state"],
        "active"
    );
    assert_eq!(
        aq_server::test_support::checkpoint_child_receipts(
            &state,
            home,
            another_a,
            repository,
            &parent.base,
            false
        )
        .await
        .unwrap(),
        first_a
    );
    let parent_receipt = parent.retain(&h).await;
    let transfer = h.manifest.transfer_id;
    let route = format!("/api/projects/{home}/source-transfers/{transfer}");
    let (status, before) = call(&h.admin, &route, None, "owner@localhost").await;
    assert_eq!(status, StatusCode::OK, "{before}");
    let child = &before["child_source_receipts"][0];
    assert_eq!(child["submodule_v1"]["gitlink_oid"], a);
    assert_eq!(child["repository_id"], json!(child_repo));
    assert_eq!(child["receipt"]["lfs"]["objects"], 1);
    let export: Uuid =
        serde_json::from_value(child["receipt"]["retention_handle"].clone()).unwrap();
    let child_bundle = h
        .dir
        .path()
        .join("git/artifacts")
        .join(export.to_string())
        .join("objects.bundle");
    let saved_pins: Value =
        sqlx::query_scalar("SELECT jsonb_agg(to_jsonb(p)) FROM source_child_pins p")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    let saved_deps: Value =
        sqlx::query_scalar("SELECT jsonb_agg(to_jsonb(d)) FROM source_child_dependencies d")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    sqlx::query("DELETE FROM source_child_dependencies")
        .execute(&h.pool)
        .await
        .unwrap();
    let (status, missing) = call(&h.admin, &route, None, "owner@localhost").await;
    assert_ne!(status, StatusCode::OK, "{missing}");
    sqlx::query("DELETE FROM source_child_pins")
        .execute(&h.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO source_child_pins SELECT * FROM jsonb_populate_recordset(NULL::source_child_pins,$1)")
        .bind(saved_pins).execute(&h.pool).await.unwrap();
    sqlx::query("INSERT INTO source_child_dependencies SELECT * FROM jsonb_populate_recordset(NULL::source_child_dependencies,$1)")
        .bind(saved_deps).execute(&h.pool).await.unwrap();

    upstream.close().unwrap();
    git.stop().await;
    let root = h.dir.path().join("git");
    let (restored_db, metrics) = crate::common::git_backup::restore_backup(&h.db, &root).await;
    let restored_state = harness::source_state(restored_db.store().await, h.dir.path());
    let admin = aq_server::build_admin_router(restored_state);
    let (_, git) = start_real_import(&h).await;
    let (status, restored) = call(&admin, &route, None, "owner@localhost").await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(
        restored["child_source_receipts"],
        before["child_source_receipts"]
    );
    let fresh = tempfile::tempdir().unwrap();
    git_fixture::git_cmd(fresh.path(), &["init"]).await;
    git_fixture::git_cmd(
        fresh.path(),
        &["bundle", "unbundle", child_bundle.to_str().unwrap()],
    )
    .await;
    git_fixture::git_cmd(fresh.path(), &["checkout", "--detach", &a]).await;
    assert_eq!(
        git_fixture::git_cmd(fresh.path(), &["rev-parse", "HEAD"]).await,
        a
    );
    let child_file = tokio::fs::read(fresh.path().join("proof")).await.unwrap();
    assert_eq!(child_file, b"child A\n");
    assert_eq!(hash(&tokio::fs::read(&asset_path).await.unwrap()), asset);
    println!(
        "parent_receipt={} parent={} child_a={a} child_b={b} child_receipt={export} child_file_sha256={} bundle_sha256={} asset_sha256={asset} coverage_sha256={}",
        parent_receipt["receipt"]["receipt_id"],
        h.manifest.checkpoint.hex,
        hash(&child_file),
        child["receipt"]["bundle_sha256"],
        child["receipt"]["lfs"]["coverage_sha256"]
    );
    let parent_pool = root
        .join("repositories")
        .join(parent_repo.to_string())
        .join("objects.git");
    let edited_source = format!("{}:source", h.manifest.checkpoint.hex);
    assert_eq!(
        git_fixture::git_cmd(&parent_pool, &["show", &edited_source]).await,
        "survives complete worker loss"
    );

    tokio::fs::remove_file(&asset_path).await.unwrap();
    let (status, missing) = call(&admin, &route, None, "owner@localhost").await;
    assert_ne!(status, StatusCode::OK, "{missing}");
    tokio::fs::write(&asset_path, ASSET).await.unwrap();

    // Contents left in the repository and surviving bundle bytes cannot replace
    // an absent dependency handle.
    let handle = root.join("retention").join(format!("{export}.json"));
    tokio::fs::remove_file(handle).await.unwrap();
    let (status, missing) = call(&admin, &route, None, "owner@localhost").await;
    assert_ne!(status, StatusCode::OK, "{missing}");
    git.stop().await;
    crate::common::git_backup::record(
        "parent-and-child-assets",
        metrics,
        json!({
            "parent_receipt":parent_receipt["receipt"]["receipt_id"], "parent":h.manifest.checkpoint.hex,
            "child":child, "child_main_after":b, "child_file_sha256":hash(&child_file),
            "child_asset_sha256":asset, "reused_child_pins":1,
        }),
    );
}

async fn register(socket: &Path, repo: Uuid, identity: &str, path: &Path, profile: &str) {
    real_call(socket,repo,"repo.register",json!({
        "identity":identity,"mode":"central","remote_url":path,
        "allow_file_transport":true,"allowed_refs":["refs/heads/main"],"feature_profile":profile,
    })).await;
}
