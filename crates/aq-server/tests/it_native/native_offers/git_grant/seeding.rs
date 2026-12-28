//! Worker repository seeding (aq-worker `aq-node-git` `seed.rs`): the node's
//! report to `POST /v1/git/seeds`, the reply listing the repositories of the
//! projects routable to it, blob-less seed fetches authorized by
//! `AQ-Node-Seed`, and routing that reads the report.
use super::{client, configure, granted_offer, other_node, refused};
use crate::common::native_offer::{Case, assembled, poll, poll_offered, post, setup};
use aq_delivery::git_grant::fake::{FakeGitHttp, git};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::path::Path;
use uuid::Uuid;

/// `POST /v1/git/seeds` with `credential` and the report `repositories`.
async fn seeds(c: &Case, credential: &str, repositories: Value) -> (u16, Value) {
    let body = json!({"schema_version": 1, "repositories": repositories});
    seeds_raw(c, credential, body).await
}
async fn seeds_raw(c: &Case, credential: &str, body: Value) -> (u16, Value) {
    let bytes = serde_json::to_vec(&body).unwrap();
    let response = post(&c.env.env.state, credential, "/v1/git/seeds", bytes).await;
    let status = response.status().as_u16();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}
fn report(repository: Uuid, state: &str) -> Value {
    json!([{"repository_id": repository, "state": state, "partial": true, "bytes": 4096}])
}
fn repository(c: &Case) -> Uuid {
    c.env.frozen.project.binding.repository_id
}
/// Restricts the project's binding to the listed nodes.
async fn restrict(c: &Case, nodes: &[Uuid]) {
    sqlx::query(
        "UPDATE project_execution_bindings SET binding=binding \
         || jsonb_build_object('allow_enrolled_nodes',false,'allowed_node_ids',$2::jsonb, \
         'allowed_worker_groups','[]'::jsonb) WHERE project_id=$1",
    )
    .bind(c.env.lineage.project_id)
    .bind(json!(nodes))
    .execute(&c.env.env.pool)
    .await
    .unwrap();
}
/// The fake aq-git's main ref at a commit with one file, `source`.
fn commit_with_blob(fake: &FakeGitHttp) -> (String, String) {
    let bare = &fake.repository;
    let blob = hash_object(bare, b"seeded source bytes\n");
    let tree = git_stdin(
        bare,
        &["mktree"],
        format!("100644 blob {blob}\tsource\n").as_bytes(),
    );
    let commit = git(bare, &["commit-tree", &tree, "-m", "source"]);
    git(bare, &["update-ref", "refs/heads/main", &commit]);
    (commit, blob)
}
fn hash_object(bare: &Path, bytes: &[u8]) -> String {
    git_stdin(bare, &["hash-object", "-w", "--stdin"], bytes)
}
fn git_stdin(dir: &Path, args: &[&str], input: &[u8]) -> String {
    use std::io::Write;
    let mut child = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}
/// The worker router on a loopback port, and its origin.
async fn serve(c: &Case) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = aq_server::build_worker_router(c.env.env.state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (origin, server)
}
async fn fake(c: &mut Case) -> FakeGitHttp {
    let git_root = (c.env.env.state.source_retention.as_ref().unwrap().config)
        .git_root
        .clone();
    let fake = FakeGitHttp::start(&git_root, repository(c), "refs/heads/main").await;
    configure(c, &fake, [c.env.lineage.project_id], None);
    fake
}

#[tokio::test]
async fn the_seed_reply_lists_only_repositories_of_projects_routable_to_the_node() {
    let c = setup().await;
    let repo = repository(&c);
    let credential = c.env.env.credential.clone();
    let (status, body) = seeds(&c, &credential, report(repo, "seeding")).await;
    assert_eq!(status, 200, "{body}");
    // aq-worker `Seeds`: exactly these three fields, schema_version 1.
    assert_eq!(
        body,
        json!({
            "schema_version": 1,
            "repositories": [{"repository_id": repo}],
            "retention_secs": aq_server::repository_seeds::RETENTION_SECS,
        })
    );
    let stored: (String, bool, i64) = sqlx::query_as(
        "SELECT state,partial,bytes FROM node_repository_seeds WHERE node_id=$1 AND repository_id=$2",
    )
    .bind(c.env.env.node)
    .bind(repo)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(stored, ("seeding".into(), true, 4096));

    // A node the binding does not admit is listed nothing, and an empty report
    // replaces this node's stored one.
    restrict(&c, &[c.env.env.node]).await;
    let other = other_node(&c).await;
    let (status, body) = seeds(&c, &other, json!([])).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["repositories"], json!([]), "{body}");
    restrict(&c, &[]).await;
    let (status, body) = seeds(&c, &credential, json!([])).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["repositories"], json!([]), "{body}");
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM node_repository_seeds WHERE node_id=$1")
            .bind(c.env.env.node)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(rows, 0);

    // Another contract version or no node credential is refused.
    let (status, _) = seeds_raw(&c, &credential, json!({"schema_version": 2})).await;
    assert_eq!(status, 400);
    let (status, _) = seeds(&c, "aqn_not-a-credential", json!([])).await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn a_seed_fetch_is_authorized_only_for_a_repository_listed_for_the_node() {
    let mut c = setup().await;
    let fake = fake(&mut c).await;
    let repo = repository(&c);
    let (origin, server) = serve(&c).await;
    let url = format!("{origin}/v1/git/{repo}");
    let credential = format!("Authorization: Bearer {}", c.env.env.credential);
    let seed = format!("AQ-Node-Seed: {repo}");
    let dir = tempfile::tempdir().unwrap();
    let headers = vec![credential.clone(), seed.clone()];
    let out = client(dir.path(), &headers, &["ls-remote", &url]).await;
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("refs/heads/main"));
    // Forwarded under the fixed read grant, without the node's headers.
    let seen = fake.seen.lock().unwrap().clone();
    let last = seen.last().unwrap();
    assert_eq!(last["aq-task-ref"], aq_delivery::git_grant::READ_TASK_REF);
    assert!(last.get("authorization").is_none() && last.get("aq-node-seed").is_none());

    // Not listed: another node the binding does not admit, an unlisted
    // repository, a header naming another repository, a push, or a seed that
    // also names an attempt.
    restrict(&c, &[c.env.env.node]).await;
    let other = format!("Authorization: Bearer {}", other_node(&c).await);
    let unlisted = Uuid::new_v4();
    let elsewhere = format!("{origin}/v1/git/{unlisted}");
    for (headers, url, status) in [
        (vec![other, seed.clone()], &url, "403"),
        (
            vec![credential.clone(), format!("AQ-Node-Seed: {unlisted}")],
            &elsewhere,
            "403",
        ),
        (
            vec![credential.clone(), format!("AQ-Node-Seed: {unlisted}")],
            &url,
            "403",
        ),
        (
            vec![
                credential.clone(),
                seed.clone(),
                format!("AQ-Attempt: {}", Uuid::new_v4()),
            ],
            &url,
            "400",
        ),
    ] {
        refused(
            &client(dir.path(), &headers, &["ls-remote", url]).await,
            status,
        );
    }
    let work = dir.path().join("work");
    let out = client(
        dir.path(),
        &headers,
        &["clone", "-q", &url, work.to_str().unwrap()],
    )
    .await;
    assert!(out.status.success(), "{out:?}");
    git(&work, &["commit", "-q", "--allow-empty", "-m", "seed push"]);
    let push = ["push", "-q", &url, "HEAD:refs/heads/aq/seed"];
    refused(&client(&work, &headers, &push).await, "403");
    // Once the binding no longer admits the node, its seed fetch is refused.
    restrict(&c, &[]).await;
    refused(
        &client(dir.path(), &headers, &["ls-remote", &url]).await,
        "403",
    );
    server.abort();
}

#[tokio::test]
async fn a_blob_less_seed_completes_a_normal_attempt_checkout() {
    let mut c = setup().await;
    let fake = fake(&mut c).await;
    let (commit, blob) = commit_with_blob(&fake);
    let repo = repository(&c);
    let (origin, server) = serve(&c).await;
    let url = format!("{origin}/v1/git/{repo}");
    let credential = format!("Authorization: Bearer {}", c.env.env.credential);
    let seed_headers = vec![credential.clone(), format!("AQ-Node-Seed: {repo}")];
    let (status, body) = seeds(&c, &c.env.env.credential, json!([])).await;
    assert_eq!(
        (status, &body["repositories"]),
        (200, &json!([{"repository_id": repo}]))
    );

    // The background seed: a partial clone without blobs and no attempt.
    let dir = tempfile::tempdir().unwrap();
    let seeded = dir.path().join("seeded");
    let clone = [
        "-c",
        "protocol.version=2",
        "clone",
        "-q",
        "--no-checkout",
        "--filter=blob:none",
        &url,
        seeded.to_str().unwrap(),
    ];
    let out = client(dir.path(), &seed_headers, &clone).await;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(git(&seeded, &["rev-parse", "origin/main"]), commit);
    assert_eq!(git(&seeded, &["config", "remote.origin.promisor"]), "true");
    assert_eq!(
        git(&seeded, &["config", "remote.origin.partialclonefilter"]),
        "blob:none"
    );
    let objects = git(
        &seeded,
        &["rev-list", "--objects", "--missing=print", "origin/main"],
    );
    assert!(objects.contains(&format!("?{blob}")), "{objects}");
    let ready = json!([{"repository_id": repo, "state": "ready", "partial": true, "bytes": 1}]);
    assert_eq!(seeds(&c, &c.env.env.credential, ready).await.0, 200);

    // The attempt's checkout from the seeded clone: only the missing blob is
    // fetched, under the attempt's own grant.
    let (offer, _) = granted_offer(&mut c, &fake).await;
    let attempt = offer.offered.lifecycle_binding.attempt_id;
    let attempt_headers = vec![credential, format!("AQ-Attempt: {attempt}")];
    let before = fake.seen.lock().unwrap().len();
    let checkout = [
        "-c",
        "protocol.version=2",
        "checkout",
        "-q",
        "-B",
        "work",
        "origin/main",
    ];
    let out = client(&seeded, &attempt_headers, &checkout).await;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        std::fs::read(seeded.join("source")).unwrap(),
        b"seeded source bytes\n"
    );
    let objects = git(
        &seeded,
        &["rev-list", "--objects", "--missing=print", "origin/main"],
    );
    assert!(!objects.contains('?'), "{objects}");
    let seen = fake.seen.lock().unwrap().clone();
    assert!(seen.len() > before, "the blob was fetched lazily");
    for headers in &seen[before..] {
        assert_eq!(
            headers["aq-task-ref"],
            format!("refs/heads/aq/{}", c.env.lineage.task_id)
        );
    }
    server.abort();
}

#[tokio::test]
async fn a_node_seeding_the_repository_is_not_offered_its_work_until_ready() {
    let c = setup().await;
    let repo = repository(&c);
    let credential = c.env.env.credential.clone();
    assert_eq!(seeds(&c, &credential, report(repo, "seeding")).await.0, 200);
    for _ in 0..2 {
        let (status, body) = poll(&c).await;
        assert_eq!(status, 200, "{body}");
        assembled(&c).await;
        assert_eq!(body["body"]["offers"], json!([]), "{body}");
    }
    assert_eq!(seeds(&c, &credential, report(repo, "ready")).await.0, 200);
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn a_node_without_the_repository_yields_to_an_online_ready_peer() {
    let c = setup().await;
    let (pool, repo) = (&c.env.env.pool, repository(&c));
    let peer = crate::common::sealed::node(pool).await;
    sqlx::query("INSERT INTO intelligence_node_snapshots(node_id,boot_id,sequence,revision,snapshot) VALUES($1,$2,1,1,$3)")
        .bind(peer)
        .bind(Uuid::new_v4())
        .bind(json!({"expires_at_ms": i64::MAX / 2}))
        .execute(pool)
        .await
        .unwrap();
    let ready = aq_server::repository_seeds::Reported {
        repository_id: repo,
        state: aq_server::repository_seeds::SeedState::Ready,
        partial: true,
        bytes: 1,
    };
    let mut conn = pool.acquire().await.unwrap();
    aq_server::repository_seeds::record(&mut conn, peer, std::slice::from_ref(&ready))
        .await
        .unwrap();
    // This node reports nothing: the ready peer is preferred.
    for _ in 0..2 {
        let (status, body) = poll(&c).await;
        assert_eq!(status, 200, "{body}");
        assembled(&c).await;
        assert_eq!(body["body"]["offers"], json!([]), "{body}");
    }
    // A revoked peer is no reason to wait.
    sqlx::query("UPDATE nodes SET revoked_at=now() WHERE id=$1")
        .bind(peer)
        .execute(pool)
        .await
        .unwrap();
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn a_ready_node_is_offered_the_work_beside_a_ready_peer() {
    let c = setup().await;
    let (pool, repo) = (&c.env.env.pool, repository(&c));
    let peer = crate::common::sealed::node(pool).await;
    sqlx::query("INSERT INTO intelligence_node_snapshots(node_id,boot_id,sequence,revision,snapshot) VALUES($1,$2,1,1,$3)")
        .bind(peer)
        .bind(Uuid::new_v4())
        .bind(json!({"expires_at_ms": i64::MAX / 2}))
        .execute(pool)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let ready = aq_server::repository_seeds::Reported {
        repository_id: repo,
        state: aq_server::repository_seeds::SeedState::Ready,
        partial: true,
        bytes: 1,
    };
    aq_server::repository_seeds::record(&mut conn, peer, std::slice::from_ref(&ready))
        .await
        .unwrap();
    assert_eq!(
        seeds(&c, &c.env.env.credential, report(repo, "ready"))
            .await
            .0,
        200
    );
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
}

/// The node's stored episode of `repository`: state, seeding_started_at and
/// ready_at (epoch ms), or `None` when no row is stored.
type Episode = (String, Option<i64>, Option<i64>);
async fn episode(c: &Case, repository: Uuid) -> Option<Episode> {
    sqlx::query_as(
        "SELECT state,(extract(epoch FROM seeding_started_at)*1000)::bigint, \
         (extract(epoch FROM ready_at)*1000)::bigint \
         FROM node_repository_seeds WHERE node_id=$1 AND repository_id=$2",
    )
    .bind(c.env.env.node)
    .bind(repository)
    .fetch_optional(&c.env.env.pool)
    .await
    .unwrap()
}
/// Moves the stored episode times of `repository` to fixed past instants, so a
/// later report visibly keeps or replaces them.
const STARTED_MS: i64 = 946_684_800_000; // 2000-01-01T00:00:00Z
const READY_MS: i64 = 946_688_400_000; // an hour later
async fn backdate(c: &Case, repository: Uuid) {
    sqlx::query(
        "UPDATE node_repository_seeds SET \
         seeding_started_at=CASE WHEN seeding_started_at IS NOT NULL \
         THEN to_timestamp($3::double precision/1000) END, \
         ready_at=CASE WHEN ready_at IS NOT NULL THEN to_timestamp($4::double precision/1000) END \
         WHERE node_id=$1 AND repository_id=$2",
    )
    .bind(c.env.env.node)
    .bind(repository)
    .bind(STARTED_MS as f64)
    .bind(READY_MS as f64)
    .execute(&c.env.env.pool)
    .await
    .unwrap();
}
fn entries(entries: &[(Uuid, &str)]) -> Value {
    let list: Vec<Value> = (entries.iter())
        .map(
            |(id, state)| json!({"repository_id": id, "state": state, "partial": true, "bytes": 1}),
        )
        .collect();
    Value::Array(list)
}

#[tokio::test]
async fn a_seeding_episode_records_when_it_started_and_became_ready() {
    let c = setup().await;
    let repo = repository(&c);
    let credential = c.env.env.credential.clone();
    // First reported seeding: started now, not ready.
    assert_eq!(seeds(&c, &credential, report(repo, "seeding")).await.0, 200);
    let (state, started, ready) = episode(&c, repo).await.unwrap();
    assert_eq!((state.as_str(), ready), ("seeding", None));
    assert!(started.is_some());
    backdate(&c, repo).await;
    // Still seeding: the start is kept.
    assert_eq!(seeds(&c, &credential, report(repo, "seeding")).await.0, 200);
    assert_eq!(
        episode(&c, repo).await.unwrap(),
        ("seeding".into(), Some(STARTED_MS), None)
    );
    // First reported ready: ready now, the start kept.
    assert_eq!(seeds(&c, &credential, report(repo, "ready")).await.0, 200);
    let (state, started, ready) = episode(&c, repo).await.unwrap();
    assert_eq!((state.as_str(), started), ("ready", Some(STARTED_MS)));
    assert!(ready.is_some_and(|ready| ready > STARTED_MS), "{ready:?}");
}

#[tokio::test]
async fn a_repository_first_reported_ready_has_no_known_start() {
    let c = setup().await;
    let repo = repository(&c);
    let credential = c.env.env.credential.clone();
    assert_eq!(seeds(&c, &credential, report(repo, "ready")).await.0, 200);
    let (state, started, ready) = episode(&c, repo).await.unwrap();
    assert_eq!((state.as_str(), started), ("ready", None));
    assert!(ready.is_some());
}

#[tokio::test]
async fn report_replacement_keeps_the_episode_times() {
    let c = setup().await;
    let repo = repository(&c);
    let other = Uuid::new_v4();
    let credential = c.env.env.credential.clone();
    assert_eq!(seeds(&c, &credential, report(repo, "seeding")).await.0, 200);
    assert_eq!(seeds(&c, &credential, report(repo, "ready")).await.0, 200);
    backdate(&c, repo).await;
    // Later reports replace the node's rows (another repository joins, then
    // leaves, the size changes): the episode of `repo` is kept.
    let both = entries(&[(other, "seeding"), (repo, "ready")]);
    assert_eq!(seeds(&c, &credential, both).await.0, 200);
    assert_eq!(seeds(&c, &credential, report(repo, "ready")).await.0, 200);
    assert_eq!(
        episode(&c, repo).await.unwrap(),
        ("ready".into(), Some(STARTED_MS), Some(READY_MS))
    );
    assert_eq!(episode(&c, other).await, None);
}

#[tokio::test]
async fn dropping_or_reseeding_a_repository_starts_a_new_episode() {
    let c = setup().await;
    let repo = repository(&c);
    let credential = c.env.env.credential.clone();
    assert_eq!(seeds(&c, &credential, report(repo, "seeding")).await.0, 200);
    assert_eq!(seeds(&c, &credential, report(repo, "ready")).await.0, 200);
    backdate(&c, repo).await;
    // Ready, then seeding again: a new start, not ready.
    assert_eq!(seeds(&c, &credential, report(repo, "seeding")).await.0, 200);
    let (state, started, ready) = episode(&c, repo).await.unwrap();
    assert_eq!((state.as_str(), ready), ("seeding", None));
    assert!(started.is_some_and(|s| s > READY_MS), "{started:?}");
    // Dropped, then seeding again: a new episode as well.
    assert_eq!(seeds(&c, &credential, report(repo, "ready")).await.0, 200);
    backdate(&c, repo).await;
    assert_eq!(seeds(&c, &credential, json!([])).await.0, 200);
    assert_eq!(episode(&c, repo).await, None);
    assert_eq!(seeds(&c, &credential, report(repo, "seeding")).await.0, 200);
    let (state, started, ready) = episode(&c, repo).await.unwrap();
    assert_eq!((state.as_str(), ready), ("seeding", None));
    assert!(started.is_some_and(|s| s > READY_MS), "{started:?}");
}

/// The node's readiness row for `repository`, as the swarm page reads it.
async fn readiness(c: &Case, repository: Uuid) -> aq_server::repository_seeds::Readiness {
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let nodes = [c.env.env.node];
    let rows = aq_server::repository_seeds::current(&mut conn, &nodes, Some(repository));
    rows.await.unwrap().pop().unwrap()
}
async fn attempts_on_node(c: &Case) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE node_id=$1")
        .bind(c.env.env.node)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn routing_records_each_poll_it_excludes_a_seeding_repository() {
    let c = setup().await;
    let repo = repository(&c);
    let credential = c.env.env.credential.clone();
    assert_eq!(seeds(&c, &credential, report(repo, "seeding")).await.0, 200);
    let fresh = readiness(&c, repo).await;
    assert_eq!(
        (fresh.seeding_exclusions, fresh.last_excluded_at_ms),
        (0, None)
    );
    for _ in 0..2 {
        let (status, body) = poll(&c).await;
        assert_eq!(status, 200, "{body}");
        assembled(&c).await;
        assert_eq!(body["body"]["offers"], json!([]), "{body}");
    }
    // Not admitted while seeding, and each exclusion is on the episode.
    assert_eq!(attempts_on_node(&c).await, 0);
    let seeding = readiness(&c, repo).await;
    assert!(seeding.seeding_exclusions >= 2, "{seeding:?}");
    let (first, last) = (seeding.first_excluded_at_ms, seeding.last_excluded_at_ms);
    assert!(first.is_some() && first <= last, "{seeding:?}");
    assert!(first >= seeding.seeding_started_at_ms, "{seeding:?}");

    // Admitted once ready; the exclusions of the episode stay readable and
    // all precede ready_at.
    assert_eq!(seeds(&c, &credential, report(repo, "ready")).await.0, 200);
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(attempts_on_node(&c).await, 1);
    let ready = readiness(&c, repo).await;
    assert_eq!(
        (ready.seeding_exclusions, ready.last_excluded_at_ms),
        (seeding.seeding_exclusions, seeding.last_excluded_at_ms)
    );
    assert!(ready.ready_at_ms >= ready.last_excluded_at_ms, "{ready:?}");

    // Seeding again starts a new episode with no exclusions yet.
    assert_eq!(seeds(&c, &credential, report(repo, "seeding")).await.0, 200);
    let again = readiness(&c, repo).await;
    assert_eq!((again.seeding_exclusions, again.ready_at_ms), (0, None));
}
