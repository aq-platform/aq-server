//! Git workspaces X5r: a classified return prepared with the operations the
//! pinned aq-git registers, against the in-process peer. Wire compatibility
//! with the real service is proved separately by
//! `native_initial_grant::published::actual_git::returned_checkouts`.
use super::*;

/// Main adds an LFS rule and pointer after the task branch was returned.
struct Returned {
    _work: tempfile::TempDir,
    task_ref: String,
    base: String,
    retained: String,
    upstream: String,
    merged: String,
    bare: std::path::PathBuf,
    http: aq_delivery::git_grant::fake::FakeGitHttp,
}

async fn returned(case: &mut Case, pinned_main: bool) -> Returned {
    let work = tempfile::tempdir().unwrap();
    let dir = work.path();
    git(dir, &["init", "-b", "main"]);
    git(
        dir,
        &["commit", "--allow-empty", "-m", "approved plain base"],
    );
    let base = git(dir, &["rev-parse", "HEAD"]);
    let task_ref = aq_delivery::commands::task_branch(case.env.lineage.task_id);
    git(
        dir,
        &["switch", "-c", task_ref.trim_start_matches("refs/heads/")],
    );
    std::fs::write(dir.join("returned.txt"), "work from review\n").unwrap();
    git(dir, &["add", "returned.txt"]);
    git(dir, &["commit", "-m", "returned work"]);
    let retained = git(dir, &["rev-parse", "HEAD"]);
    git(dir, &["switch", "main"]);
    std::fs::create_dir(dir.join("design")).unwrap();
    std::fs::write(
        dir.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let asset = native_offer::lfs_fixture_bytes();
    std::fs::write(
        dir.join("design/brand logo.bin"),
        native_offer::lfs_pointer(&asset),
    )
    .unwrap();
    git(dir, &["add", "design"]);
    git(dir, &["commit", "-m", "main adds LFS"]);
    let upstream = git(dir, &["rev-parse", "HEAD"]);
    git(dir, &["switch", "-c", "fixture-merge", &retained]);
    git(dir, &["merge", "--no-ff", "-m", "merge", &upstream]);
    let merged = git(dir, &["rev-parse", "HEAD"]);
    let bare = repository_path(case);
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    git(dir, &["clone", "--bare", ".", bare.to_str().unwrap()]);
    git(&bare, &["update-ref", "refs/heads/main", &upstream]);
    let source = if pinned_main { &upstream } else { &base };
    case.pin_source(source.clone()).await;
    enroll(case, true);
    let repository = case.env.frozen.project.binding.repository_id;
    let http = serve_git_http(case, repository, &base).await;
    for head in [&base, &retained] {
        install_inventory(case, repository, head, vec![], false);
    }
    install_inventory(case, repository, &upstream, vec![], true);
    install_inventory(case, repository, &merged, vec![], true);
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms,update_from_main)
                 VALUES ($1,$2,'returned','merge_conflict',1,true)")
        .bind(Uuid::new_v4()).bind(case.env.lineage.task_id).execute(&case.env.env.pool).await.unwrap();
    Returned {
        _work: work,
        task_ref,
        base,
        retained,
        upstream,
        merged,
        bare,
        http,
    }
}

/// Poll until the task is offered or its wait is recorded.
async fn poll(case: &Case) -> Result<NativeOffer, (Value, String)> {
    for _ in 0..4 {
        let response = aq_server::build_worker_router(case.env.env.state.clone())
            .oneshot(
                Request::post("/v1/worker/profiled/poll")
                    .header(
                        "authorization",
                        format!("Bearer {}", case.env.env.credential),
                    )
                    .header("aq-workspace-expansion", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&case.request).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = to_bytes(response.into_body(), 2_097_152).await.unwrap();
        let page = aq_profiled_state::git_author::decode_poll_reply(&bytes, &case.request).unwrap();
        if let Some(entry) = page.offers.into_iter().next() {
            return Ok(entry.native);
        }
        native_offer::assembled(case).await;
        let reason: Option<Value> =
            sqlx::query_scalar("SELECT refusal FROM task_offer_refusals WHERE task_id=$1")
                .bind(case.env.lineage.task_id)
                .fetch_optional(&case.env.env.pool)
                .await
                .unwrap();
        if let Some(reason) = reason {
            let message = aq_role_settings::refusals::OfferRefusal::message(
                &serde_json::from_value(reason.clone()).unwrap(),
            );
            return Err((reason, message));
        }
    }
    panic!("neither an offer nor a recorded wait");
}

fn operations(case: &Case) -> Vec<String> {
    case.lfs_peer
        .return_operations
        .lock()
        .unwrap()
        .iter()
        .map(|r| r["operation"].as_str().unwrap().to_owned())
        .collect()
}

fn pushes(http: &aq_delivery::git_grant::fake::FakeGitHttp) -> usize {
    http.seen
        .lock()
        .unwrap()
        .iter()
        .filter(|h| {
            h.get("content-type")
                .is_some_and(|v| v == "application/x-git-receive-pack-request")
        })
        .count()
}

#[tokio::test]
async fn an_aq_git_without_the_operations_gives_an_actionable_wait_and_moves_nothing() {
    let mut case = native_offer::setup_source_features().await;
    let r = returned(&mut case, false).await;
    case.lfs_peer
        .return_heads
        .lock()
        .unwrap()
        .insert((r.retained.clone(), r.upstream.clone()), r.merged.clone());
    case.lfs_peer
        .refuse_returns
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let refs_before = refs(&r.bare);
    let (reason, message) = poll(&case).await.unwrap_err();
    assert_eq!(reason["code"], "workspace_source_unavailable", "{reason}");
    for expected in [
        case.env
            .frozen
            .project
            .binding
            .repository_id
            .to_string()
            .as_str(),
        r.retained.as_str(),
        r.upstream.as_str(),
        "unsupported_feature: operation is not implemented or enabled",
        "Responsible: central Git service (aq-git).",
        "candidate.create (git-ort-v1), artifact.export, artifact.import",
        "The task branch keeps the returned work",
    ] {
        assert!(message.contains(expected), "{expected}: {message}");
    }
    assert_eq!(operations(&case), ["candidate.create", "candidate.create"]);
    assert_eq!(pushes(&r.http), 0);
    assert_eq!(refs(&r.bare), refs_before);
    assert_eq!(attempts(&case).await, 0);
}

#[tokio::test]
async fn a_task_ref_moved_during_preparation_is_kept_and_the_offer_replans() {
    let mut case = native_offer::setup_source_features().await;
    let r = returned(&mut case, false).await;
    case.lfs_peer
        .return_heads
        .lock()
        .unwrap()
        .insert((r.retained.clone(), r.upstream.clone()), r.merged.clone());
    // Another push lands on the task branch after the offer read its lease.
    *case.lfs_peer.push_during_return.lock().unwrap() = Some((r.task_ref.clone(), r.base.clone()));
    let mut expected = refs(&r.bare);
    expected.insert(r.task_ref.clone(), r.base.clone());
    let (reason, message) = poll(&case).await.unwrap_err();
    assert_eq!(reason["code"], "workspace_source_unavailable", "{reason}");
    assert!(
        message.contains("Returned checkout changed or could not be merged"),
        "{message}"
    );
    // The compare and swap refused the update: the concurrent head stays.
    assert_eq!(pushes(&r.http), 1);
    assert_eq!(refs(&r.bare), expected);
    assert_eq!(
        operations(&case),
        ["candidate.create", "candidate.create", "artifact.import"]
    );
    assert_eq!(attempts(&case).await, 0);
}

#[tokio::test]
async fn a_conflicting_return_keeps_the_lease_for_the_worker_repair_path() {
    let mut case = native_offer::setup_source_features().await;
    let r = returned(&mut case, true).await;
    case.lfs_peer
        .return_heads
        .lock()
        .unwrap()
        .insert((r.retained.clone(), r.upstream.clone()), "conflict".into());
    let refs_before = refs(&r.bare);
    let offer = poll(&case).await.expect("the conflicted return is offered");
    let c = setup_from(case, offer).await;
    // aq-git keeps the conflicted candidate as evidence; nothing is released.
    assert_eq!(
        operations(&c.case),
        ["candidate.create", "candidate.create"]
    );
    assert_eq!(pushes(&r.http), 0);
    assert_eq!(refs(&r.bare), refs_before);
    let lease: (String, Option<String>, bool) = sqlx::query_as(
        "SELECT task_ref,lease,update_from_main FROM delivery_git_grants WHERE attempt_id=$1",
    )
    .bind(c.request.binding.attempt_id)
    .fetch_one(&c.case.env.env.pool)
    .await
    .unwrap();
    assert_eq!(lease, (r.task_ref.clone(), Some(r.retained.clone()), true));
    // Main adds an LFS rule the lease lacks: the worker's merge cannot launch
    // from a plan of the lease alone.
    let path = format!("/v1/git/grants/{}/workspaces", c.request.binding.attempt_id);
    let (status, bytes) = get(&c.case, &path).await;
    assert_eq!(status, 409, "{}", String::from_utf8_lossy(&bytes));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("workspace source requirements changed by main"),
        "{body}"
    );
    assert_eq!(git(&r.bare, &["rev-parse", &r.task_ref]), r.retained);
}

async fn attempts(case: &Case) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
        .bind(case.env.lineage.task_id)
        .fetch_one(&case.env.env.pool)
        .await
        .unwrap()
}
