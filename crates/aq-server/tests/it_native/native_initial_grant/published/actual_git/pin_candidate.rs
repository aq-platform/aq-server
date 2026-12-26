//! Git submodules M9b against the pinned central aq-git, its Git HTTP socket
//! and disposable local remotes; no recorded peer, no synthetic parent head.
//!
//! A parent P pins child A at `deps/shared`. Child main advanced to B and the
//! child task's tip T was squash-delivered as C (neither B nor T). A real
//! offer seals A -> C and retains C through the child's `repo.retain_commit`.
//! Ordinary Git HTTP refuses a pushed pin change; the pushed parent edit
//! keeps A. Only aq-git's trusted pin candidate, created by the server from
//! that unchanged-pin source (or from P alone), records C, and that candidate
//! is what is published.
use super::*;
use crate::common::native_started;
use aq_admission::{
    Label,
    transport::{Feature, ProcessOutcome, ResultReport},
};
use aq_delivery::{
    CommitMetadata, DeliveryService, OperationContext, PinUpdate, PublishRequest, PublishResult,
    commands::{CheckpointCandidate, GitPort, GitTarget, RefPublication, SocketGit, task_branch},
};

const PATH: &str = "deps/shared";
/// M10: the child tracks an LFS asset; the task's delivery C changes it.
const ASSET: &str = "design/brand logo.bin";

/// The tracked child asset at A; revision 2 (the task's change) appends bytes.
fn asset(revision2: bool) -> Vec<u8> {
    let mut bytes: Vec<u8> = (0..4096).flat_map(|_| 0u8..=255).collect();
    if revision2 {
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

#[path = "pin_candidate/joined.rs"]
mod joined;
#[path = "pin_candidate/mixed_custody.rs"]
mod mixed_custody;

struct ChildCommits {
    upstream: tempfile::TempDir,
    a: String,
    b: String,
    t: String,
    c: String,
    latest: String,
}

async fn commit_file(dir: &Path, name: &str, text: &str, message: &str) -> String {
    std::fs::write(dir.join(name), text).unwrap();
    git(dir, &["add", name]).await;
    git(dir, &["commit", "-q", "-m", message]).await;
    git(dir, &["rev-parse", "HEAD"]).await
}

/// A child remote: main A -> B -> C, where C squashes the task tip T onto B.
async fn child_remote(mixed: bool) -> ChildCommits {
    let upstream = tempfile::tempdir().unwrap();
    let dir = upstream.path();
    git(dir, &["init", "-q", "-b", "main"]).await;
    mixed_custody::write_pointer(dir, &asset(false));
    git(dir, &["add", "design"]).await;
    let a = commit_file(dir, "shared.txt", "child A\n", "A").await;
    let b = commit_file(dir, "shared.txt", "child main B\n", "B").await;
    git(dir, &["switch", "-q", "-c", "task"]).await;
    mixed_custody::write_pointer(dir, &asset(true));
    git(dir, &["add", "design"]).await;
    let t = commit_file(dir, "shared.txt", "child task T\n", "T").await;
    git(dir, &["switch", "-q", "main"]).await;
    git(dir, &["merge", "-q", "--squash", "task"]).await;
    git(dir, &["commit", "-q", "-m", "Squash child task"]).await;
    let c = git(dir, &["rev-parse", "HEAD"]).await;
    assert!(
        c != t && c != b,
        "the protected delivery is neither B nor T"
    );
    if mixed {
        git(dir, &["revert", "--no-edit", &c]).await;
    }
    let latest = git(dir, &["rev-parse", "HEAD"]).await;
    ChildCommits {
        upstream,
        a,
        b,
        t,
        c,
        latest,
    }
}

/// One aq-git call whose answer may be a refusal.
async fn reply(socket: &Path, repo: Uuid, operation: &str, params: Value) -> Value {
    let id = Uuid::new_v4();
    let body = json!({"protocol_version":1,"request_id":id.to_string(),"repository_id":repo,
        "operation_id":id,"expected_binding_generation":1,"operation":operation,"params":params});
    let stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let mut reader = BufReader::new(stream);
    reader
        .get_mut()
        .write_all(format!("{body}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        reader.read_line(&mut line),
    )
    .await
    .unwrap()
    .unwrap();
    serde_json::from_str(&line).unwrap()
}

/// A Git client run that may fail (a refused push).
async fn git_output(path: &Path, args: &[&str]) -> std::process::Output {
    tokio::process::Command::new(std::env::var("AQ_TEST_GIT_EXECUTABLE").unwrap())
        .current_dir(path)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .output()
        .await
        .unwrap()
}

struct Node {
    url: String,
    headers: Vec<String>,
}
impl Node {
    async fn run(&self, dir: &Path, args: &[&str]) -> std::process::Output {
        let mut all: Vec<String> = Vec::new();
        for header in &self.headers {
            all.push("-c".into());
            all.push(format!("http.extraHeader={header}"));
        }
        all.extend(args.iter().map(|a| (*a).to_owned()));
        let all: Vec<&str> = all.iter().map(String::as_str).collect();
        git_output(dir, &all).await
    }
    async fn push(&self, work: &Path, refspec: &str) -> std::process::Output {
        self.run(work, &["push", "--porcelain", &self.url, refspec])
            .await
    }
}

async fn stop(process: &mut tokio::process::Child) {
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    kill(Pid::from_raw(process.id().unwrap() as i32), Signal::SIGTERM).unwrap();
    assert!(process.wait().await.unwrap().success());
}

/// The actual Started owner for the granted parent attempt.
async fn started(c: &Prepared, grant: &InitialGrantDelivery) -> aq_admission::started::Request {
    let state = &c.case.env.env.state;
    let g = &grant.original;
    let mut start: aq_admission::started::Request = serde_json::from_str(include_str!(
        "../../../../../../aq-admission/artifacts/started.fixture.json"
    ))
    .unwrap();
    let runtime = &state
        .config
        .profiled_execution
        .as_ref()
        .unwrap()
        .qualified_runtimes[0];
    start.operation_id = Uuid::new_v4();
    start.binding = g.grant.binding.clone();
    start.grant_id = g.grant.grant_id;
    (start.guardian_id, start.launch_id) = (g.guardian_id, g.launch_id);
    start.reservation_id = g.reservation_id;
    start.runtime = runtime.runtime.clone();
    start.qualification = runtime.qualification.clone();
    start.journal_revision = 3;
    let intent = &mut start.observation.guardian.intent;
    intent.launch_id = g.launch_id;
    intent.session = start.binding.session.clone();
    intent.manifest_digest = start.binding.launch_manifest_digest.clone();
    start.observation_digest = start.observation.digest().unwrap();
    aq_server::profiled_execution::started::record(state, &auth(c).await, &start)
        .await
        .unwrap();
    start
}

/// Each attempt on this boot owns a distinct, replayable stop operation.
fn stop_request(start: &aq_admission::started::Request) -> aq_admission::stopped::Request {
    let mut request = native_started::stop_request(start);
    request.evidence.stop_operation_id =
        Uuid::new_v5(&start.binding.attempt_id, b"pin-candidate-stop");
    request
}

/// The synthetic host advertises stop evidence for the stop and result
/// owners; the original registration is restored afterwards.
async fn with_stop_evidence<F: std::future::Future<Output = ()>>(c: &Case, body: F) {
    use aq_server::profiled_execution::registration;
    let pool = &c.env.env.pool;
    let node = c.request.identity.node_id;
    let native: Value =
        sqlx::query_scalar("SELECT state->'native' FROM execution_nodes WHERE node_id=$1")
            .bind(node)
            .fetch_one(pool)
            .await
            .unwrap();
    let mut capable: registration::NativeRegistration =
        serde_json::from_value(native.clone()).unwrap();
    if !capable
        .request
        .features
        .contains(&Feature::HostStopEvidenceV1)
    {
        capable.request.features.push(Feature::HostStopEvidenceV1);
    }
    capable.semantic_digest = registration::semantic_digest(&capable.request).unwrap();
    let set = |value: Value| async move {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE execution_nodes SET state=jsonb_set(state,'{native}',$2) WHERE node_id=$1",
        )
        .bind(node)
        .bind(value)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    };
    set(json!(capable)).await;
    body.await;
    set(native).await;
}

fn sha1(hex: &str) -> aq_worker_protocol::ObjectId {
    serde_json::from_value(json!({"algorithm":"sha1","hex":hex})).unwrap()
}

#[tokio::test]
#[ignore = "qualification requires the exact protected aq-git executable"]
async fn authorized_pin_update_is_published_only_through_the_real_aq_git_candidate() {
    qualify_pin_update(false, 1, false).await;
}

#[tokio::test]
#[ignore = "qualification requires the protected aq-git and Git LFS executables"]
async fn delivered_mixed_child_restores_a_and_c_offline_under_independent_custody() {
    qualify_pin_update(true, 1, false).await;
}

#[tokio::test]
#[ignore = "qualification requires the protected aq-git and Git LFS executables"]
async fn six_children_keep_other_pins_while_delivered_mixed_child_restores_a_and_c_offline() {
    qualify_pin_update(true, 6, false).await;
}

#[test]
#[ignore = "qualification requires the exact protected aq-git executable"]
fn child_delivery_and_graph_completion_unblock_one_parent_and_settle_once() {
    crate::common::on_large_stack(|| qualify_pin_update(false, 1, true));
}

async fn qualify_pin_update(mixed: bool, count: usize, joined: bool) {
    let mut child = child_remote(mixed).await;
    if joined {
        git(child.upstream.path(), &["reset", "--hard", &child.b]).await;
        child.latest.clone_from(&child.b);
    }
    let Unpublished {
        mut case,
        mut process,
        socket,
        seed,
        mut base,
    } = setup_actual_project(true, Some(&child.a)).await;
    let home = case.env.lineage.project_id;
    let task = case.env.lineage.task_id;
    let parent_repository = case.env.frozen.project.binding.repository_id;
    let root = case.env.env._dir.path().join("actual-git");
    let others = mixed_custody::additional_children(&case, &socket, &seed, count - 1).await;
    if !others.is_empty() {
        base = git(&seed, &["rev-parse", "HEAD"]).await;
        let held = rpc(
            &socket,
            parent_repository,
            "repo.retain_ref",
            json!({"ref":"refs/heads/main"}),
        )
        .await;
        child_replay::select_parent_source(
            &mut case,
            &base,
            serde_json::from_value(held["retention_handle"].clone()).unwrap(),
        )
        .await;
    }
    let parent_pool = root
        .join("repositories")
        .join(parent_repository.to_string())
        .join("objects.git");
    let modules = git(&seed, &["rev-parse", "HEAD:.gitmodules"]).await;
    let pool = case.env.env.pool.clone();

    // The approved child repository. In the mixed history main has reverted
    // the asset change after C, but the authorized delivered pin is still C.
    let (child_project, child_repository) = (Uuid::new_v4(), Uuid::new_v4());
    rpc(&socket, child_repository, "repo.register", json!({
        "identity":"pin-update-child-fixture","mode":"central","remote_url":child.upstream.path(),
        "allow_file_transport":true,"allowed_refs":["refs/heads/main"],
        "allowed_target_prefixes":["refs/heads/aq/"],"feature_profile":"lfs_v1"
    }))
    .await;
    // Seed verified central LFS bytes for both revisions, as the custody
    // fixtures do; the cold reads below never reach the upstream.
    let child_pool = root
        .join("repositories")
        .join(child_repository.to_string())
        .join("objects.git");
    let lfs_object = |bytes: &[u8]| {
        let sha = Digest::of(bytes);
        let sha = sha.as_str();
        child_pool
            .join("lfs/objects")
            .join(&sha[..2])
            .join(&sha[2..4])
            .join(sha)
    };
    for bytes in [asset(false), asset(true)] {
        let object = lfs_object(&bytes);
        std::fs::create_dir_all(object.parent().unwrap()).unwrap();
        std::fs::write(&object, &bytes).unwrap();
    }
    let main = rpc(
        &socket,
        child_repository,
        "repo.retain_ref",
        json!({"ref":"refs/heads/main"}),
    )
    .await;
    assert_eq!(main["head"]["hex"], child.latest);
    if mixed {
        // Qualify the retained-source join, separately from upstream fetching.
        for delivered in [false, true] {
            mixed_custody::store_asset(&root, child_repository, delivered);
        }
    }
    let main_handle: Uuid = serde_json::from_value(main["retention_handle"].clone()).unwrap();
    let mut binding: Value =
        sqlx::query_scalar("SELECT binding FROM project_execution_bindings WHERE project_id=$1")
            .bind(home)
            .fetch_one(&pool)
            .await
            .unwrap();
    binding["project_id"] = json!(child_project);
    binding["repository_id"] = json!(child_repository);
    let share =
        json!([{"operation":"workspace.share.read","scope_reference":format!("project:{home}")}]);
    if joined {
        for permission in binding["ceilings"]["permissions"].as_array_mut().unwrap() {
            if permission["scope_reference"] == format!("project:{home}") {
                permission["scope_reference"] = json!(format!("project:{child_project}"));
            }
        }
        binding["ceilings"]["permissions"]
            .as_array_mut()
            .unwrap()
            .extend(share.as_array().unwrap().clone());
    } else {
        binding["ceilings"]["permissions"] = share.clone();
    }
    sqlx::query("INSERT INTO project_execution_bindings (project_id,revision,binding,validated_at_ms,binding_observation)
        VALUES ($1,1,$2,1,'{}')").bind(child_project).bind(binding).execute(&pool).await.unwrap();
    if joined {
        let mut observation: Value = sqlx::query_scalar(
            "SELECT binding_observation FROM project_execution_bindings WHERE project_id=$1",
        )
        .bind(home)
        .fetch_one(&pool)
        .await
        .unwrap();
        observation["repository_id"] = json!(child_repository);
        observation["repository_generation"] = json!(1);
        sqlx::query(
            "UPDATE project_execution_bindings SET binding_observation=$2 WHERE project_id=$1",
        )
        .bind(child_project)
        .bind(observation)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO profiled_main_syncs (project_id,repository_id,binding_generation,reference,
        retention_handle,head,synced_at_ms,recorded_at_ms) VALUES ($1,$2,1,'refs/heads/main',$3,$4,1,1)")
        .bind(child_project).bind(child_repository).bind(main_handle).bind(&child.latest)
        .execute(&pool).await.unwrap();
    let declaration = aq_admission::Digest::of(
        &serde_json::to_vec(&json!({
            "name":"shared","path":PATH,"keys":{"url":"../child"}
        }))
        .unwrap(),
    );
    let mapping = Uuid::new_v4();
    sqlx::query("INSERT INTO project_submodule_mappings (mapping_id,parent_project_id,path,declaration_sha256,
        child_project_id,child_repository_id,child_binding_generation,configured_at_ms)
        VALUES ($1,$2,$3,$4,$5,$6,1,1)")
        .bind(mapping).bind(home).bind(PATH).bind(declaration.as_str()).bind(child_project)
        .bind(child_repository).execute(&pool).await.unwrap();

    // The writable child task is squash-delivered as C; its Graph task is
    // still open, so the blocked parent must wait for it.
    let child_task = Uuid::new_v4();
    case.blockers.lock().unwrap().push((child_task, "active"));
    let merge_receipt = Uuid::new_v4();
    if !joined {
        sqlx::query(
        "INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,pull_request,target,
           target_ref,expected_head_sha,merge_sha,observed_at_ms) VALUES($1,$2,$3,7,$4,'refs/heads/main',$5,$6,1)",
    )
    .bind(merge_receipt)
    .bind(child_project)
    .bind(child_task)
    .bind(json!({"git":{"repository_id":child_repository,"binding_generation":1}}))
    .bind(&child.t)
    .bind(&child.c)
    .execute(&pool)
    .await
    .unwrap();
    }
    let pin_operation = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO submodule_pin_updates(parent_task_id,parent_project_id,parent_repository_id,
           parent_binding_generation,path,old_oid,modules_blob_oid,declaration_sha256,mapping_id,
           child_task_id,child_project_id,child_repository_id,child_binding_generation,operation_id,
           requested_by,requested_at_ms) VALUES($1,$2,$3,1,$4,$5,$6,$7,$8,$9,$10,$11,1,$12,$13,1)",
    )
    .bind(task)
    .bind(home)
    .bind(parent_repository)
    .bind(PATH)
    .bind(&child.a)
    .bind(&modules)
    .bind(declaration.as_str())
    .bind(mapping)
    .bind(child_task)
    .bind(child_project)
    .bind(child_repository)
    .bind(pin_operation)
    .bind(Uuid::new_v4())
    .execute(&pool)
    .await
    .unwrap();
    Arc::make_mut(&mut case.env.env.state.config).delivery =
        Some(aq_delivery::github::DeliveryConfig {
            project_allowlist: [home].into(),
            task_allowlist: Some([task].into()),
            git_http_socket: Some(socket.with_extension("http")),
            ..Default::default()
        });

    let graph = if joined {
        Some(joined::Graph::install(&mut case, child_project, child_task).await)
    } else {
        None
    };

    // M10: the open Graph dependency keeps the parent unavailable and
    // authorizes nothing, before any source is prepared.
    let mut app = aq_server::build_worker_router(case.env.env.state.clone());
    let poll_page = |app: axum::Router, case: &Case| {
        let request = axum::http::Request::post("/v1/worker/profiled/poll")
            .header(
                "authorization",
                format!("Bearer {}", case.env.env.credential),
            )
            .header("aq-workspace-expansion", "1")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                serde_json::to_vec(&case.request).unwrap(),
            ))
            .unwrap();
        async move {
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), 200);
            response.into_body().collect().await.unwrap().to_bytes()
        }
    };
    for _ in 0..2 {
        let bytes = poll_page(app.clone(), &case).await;
        let page = aq_profiled_state::git_author::decode_poll_reply(&bytes, &case.request).unwrap();
        assert!(page.offers.is_empty(), "the open child blocks the parent");
        native_offer::assembled(&case).await;
    }
    let attempts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(attempts, 0, "the open child prevents a parent attempt");
    let unauthorized: Option<String> = sqlx::query_scalar(
        "SELECT delivered_oid FROM submodule_pin_updates WHERE parent_task_id=$1",
    )
    .bind(task)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(unauthorized, None);
    // The child completes. Then the child upstream disappears and aq-git
    // restarts: only central custody can supply C and its asset.
    let merge_receipt = if let Some(graph) = &graph {
        let delivered = Box::pin(joined::deliver_child(
            case,
            &mut child,
            child_project,
            child_repository,
            &socket,
            graph,
        ))
        .await;
        case = delivered.0;
        delivered.1
    } else {
        case.blockers.lock().unwrap()[0].1 = "completed";
        merge_receipt
    };
    if joined {
        app = aq_server::build_worker_router(case.env.env.state.clone());
    }
    aq_machine_control::skip_memo::forget(task);
    std::fs::remove_dir_all(child.upstream.path()).unwrap();
    stop(&mut process).await;
    process = spawn_git(&root, &socket).await;

    // A real offer seals A -> C and retains C for this parent commit.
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
    let refusal: Option<Value> =
        sqlx::query_scalar("SELECT refusal FROM submodule_pin_updates WHERE parent_task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    if joined && offered.is_none() {
        let reason = aq_role_settings::refusals::shown(&pool, task).await;
        let attempts: Vec<(Uuid, bool, Option<String>)> =
            sqlx::query_as("SELECT task_id,holds_task,state->>'status' FROM execution_attempts")
                .fetch_all(&pool)
                .await
                .unwrap();
        panic!(
            "parent not offered: {reason:?}; attempts={attempts:?}; blockers={:?}",
            case.blockers.lock().unwrap()
        );
    }
    let prepared = setup_from(
        case,
        offered.unwrap_or_else(|| panic!("the authorized parent must be offered: {refusal:?}")),
    )
    .await;
    let granted = grant(&prepared).await.unwrap();
    let env = &prepared.case.env.env;
    let state = env.state.clone();
    let attempt = prepared.request.binding.attempt_id;
    let authorized: (String, Uuid) = sqlx::query_as(
        "SELECT delivered_oid,delivery_receipt_id FROM submodule_pin_updates WHERE parent_task_id=$1",
    )
    .bind(task)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(authorized, (child.c.clone(), merge_receipt));
    let workspaces = app
        .clone()
        .oneshot(
            axum::http::Request::get(format!("/v1/git/grants/{attempt}/workspaces"))
                .header("authorization", format!("Bearer {}", env.credential))
                .header("aq-attempt", attempt.to_string())
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(workspaces.status(), 200);
    let workspaces: Value =
        serde_json::from_slice(&workspaces.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let workspaces_list = workspaces["workspaces"].as_array().unwrap();
    assert_eq!(workspaces_list.len(), count);
    assert_eq!(
        workspaces_list
            .iter()
            .find(|w| w["repository_id"] == json!(child_repository))
            .unwrap()["checkout_head"],
        child.c
    );
    let envelope = &workspaces["submodule_pin_update_v1"];
    assert_eq!(envelope["payload"]["parent_commit"], base);
    assert_eq!(envelope["payload"]["old_oid"], child.a);
    assert_eq!(envelope["payload"]["delivered_oid"], child.c);
    assert_eq!(
        envelope["payload"]["delivery_receipt_id"],
        json!(merge_receipt)
    );

    // M10 cold restore of the delivered revision C under the child's own read
    // grant: a fresh receiver gets C's bytes from central custody (the
    // upstream is gone), and the asset at revision 2 is served exactly.
    let mounted = workspaces_list
        .iter()
        .find(|w| w["repository_id"] == json!(child_repository))
        .unwrap();
    assert_eq!(mounted["project_id"], json!(child_project));
    assert_eq!(mounted["repository_id"], json!(child_repository));
    assert_eq!(mounted["binding_generation"], 1);
    assert_eq!(mounted["access"], "read");
    let link = &mounted["submodule_v1"];
    assert_eq!(link["parent_repository_id"], json!(parent_repository));
    assert_eq!(link["parent_commit"], base);
    assert_eq!(link["modules_blob_oid"], modules);
    assert_eq!(link["path"], PATH);
    assert_eq!(link["gitlink_oid"], child.a);
    let get = |path: String| {
        app.clone().oneshot(
            axum::http::Request::get(path)
                .header("authorization", format!("Bearer {}", env.credential))
                .header("aq-attempt", attempt.to_string())
                .body(axum::body::Body::empty())
                .unwrap(),
        )
    };
    let child_route =
        format!("/v1/git/workspaces/{child_project}/{child_repository}/aq-source-bundle?offset=0");
    let response = get(child_route.clone()).await.unwrap();
    assert_eq!(response.status(), 200);
    let bundle_sha = response.headers()["aq-workspace-bundle-sha256"]
        .to_str()
        .unwrap()
        .to_owned();
    let bundle = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(Digest::of(&bundle).as_str(), bundle_sha);
    let receiver = tempfile::tempdir().unwrap();
    std::fs::write(receiver.path().join("c.bundle"), &bundle).unwrap();
    git(receiver.path(), &["init", "-q"]).await;
    git(receiver.path(), &["bundle", "unbundle", "c.bundle"]).await;
    git(receiver.path(), &["checkout", "-q", "--detach", &child.c]).await;
    assert_eq!(
        std::fs::read(receiver.path().join("shared.txt")).unwrap(),
        b"child task T\n"
    );
    assert_eq!(
        std::fs::read_to_string(receiver.path().join(ASSET)).unwrap(),
        pointer(&asset(true)),
        "the Git blob stays the revision 2 pointer"
    );
    let lfs = &mounted["lfs_v1"];
    assert_eq!(lfs["checkout_head"], child.c);
    let list = format!("/v1/git/grants/{attempt}/workspaces");
    let response = get(format!(
        "{list}/lfs/{child_repository}/{}",
        lfs["manifest_sha256"].as_str().unwrap()
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), 200);
    let manifest: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let revision2 = asset(true);
    let revision2_sha = Digest::of(&revision2);
    assert_eq!(manifest["entries"][0]["path"], ASSET);
    assert_eq!(manifest["entries"][0]["sha256"], revision2_sha.as_str());
    assert_eq!(manifest["entries"][0]["size"], revision2.len());
    let object_url = format!(
        "{list}/lfs/{child_repository}/{}/object?binding_generation=1&checkout_head={}&size={}",
        revision2_sha.as_str(),
        child.c,
        revision2.len()
    );
    let response = get(object_url.clone()).await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        &response.into_body().collect().await.unwrap().to_bytes()[..],
        &revision2[..]
    );
    // A revoked share or missing bytes block this assignment's child asset
    // (and its workspace listing, 409) but not the child's Git objects.
    // Repair recovers the same reads under the same assignment.
    sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{ceilings,permissions}','[]') WHERE project_id=$1")
        .bind(child_project).execute(&pool).await.unwrap();
    assert_eq!(get(object_url.clone()).await.unwrap().status(), 403);
    sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{ceilings,permissions}',$2) WHERE project_id=$1")
        .bind(child_project).bind(&share).execute(&pool).await.unwrap();
    std::fs::remove_file(lfs_object(&revision2)).unwrap();
    assert!(!get(object_url.clone()).await.unwrap().status().is_success());
    assert_eq!(get(list.clone()).await.unwrap().status(), 409);
    assert_eq!(get(child_route.clone()).await.unwrap().status(), 200);
    std::fs::write(lfs_object(&revision2), &revision2).unwrap();
    assert_eq!(get(object_url).await.unwrap().status(), 200);
    assert_eq!(get(list).await.unwrap().status(), 200);
    assert_eq!(get(child_route).await.unwrap().status(), 200);

    // The retention handle aq-git trusts is the child's completed
    // repo.retain_commit for C, distinct from the delivery proof.
    let (retention_receipt, export): (Uuid, Uuid) = sqlx::query_as(
        "SELECT p.pin_id,p.export_id FROM source_child_dependencies d JOIN source_child_pins p USING(export_id)
         WHERE d.task_id=$1 AND d.path=$2 AND d.role='delivered' AND d.parent_oid=$3 AND p.release_intent IS NULL",
    )
    .bind(task)
    .bind(PATH)
    .bind(&base)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_ne!(retention_receipt, merge_receipt);
    let journal = rpc(
        &socket,
        child_repository,
        "operation.show",
        json!({"target_operation_id":retention_receipt}),
    )
    .await;
    assert_eq!(journal["status"], "complete");
    assert_eq!(journal["payload"]["operation"], "repo.retain_commit");
    assert_eq!(journal["result"]["commit"]["hex"], child.c);

    if mixed {
        mixed_custody::restore(
            &prepared,
            &child,
            child_project,
            child_repository,
            &root,
            &socket,
            &mut process,
            &others,
        )
        .await;
    }

    // Ordinary Git HTTP: a pushed pin change is refused, even A -> C; an
    // edit that keeps A is accepted on the task ref.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = aq_server::build_worker_router(state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let node = Node {
        url: format!(
            "{origin}{}",
            aq_delivery::git_grant::endpoint(parent_repository)
        ),
        headers: vec![
            format!("Authorization: Bearer {}", env.credential),
            format!("AQ-Attempt: {attempt}"),
        ],
    };
    let task_ref = task_branch(task);
    let try_ref = format!("refs/heads/aq-try/{attempt}");
    let scratch = tempfile::tempdir().unwrap();
    let work = scratch.path().join("work");
    let cloned = node
        .run(
            scratch.path(),
            &["clone", "-q", &node.url, work.to_str().unwrap()],
        )
        .await;
    assert!(cloned.status.success(), "clone: {cloned:?}");
    git(&work, &["checkout", "-q", "--detach", &base]).await;
    git(
        &work,
        &[
            "update-index",
            "--cacheinfo",
            &format!("160000,{},{PATH}", child.c),
        ],
    )
    .await;
    git(&work, &["commit", "-q", "-m", "forged pin"]).await;
    for target in [&task_ref, &try_ref] {
        let pushed = node.push(&work, &format!("HEAD:{target}")).await;
        assert!(
            !pushed.status.success(),
            "a pushed pin change must be refused at {target}: {pushed:?}"
        );
    }
    let git_port = SocketGit::new(&socket);
    let target = GitTarget {
        repository_id: parent_repository,
        binding_generation: 1,
    };
    assert_eq!(git_port.show_ref(&target, &task_ref).await.unwrap(), None);
    git(&work, &["reset", "-q", "--hard", &base]).await;
    let edit = commit_file(&work, "parent-edit.txt", "parent edit\n", "parent edit").await;
    let pushed = node.push(&work, &format!("HEAD:{task_ref}")).await;
    assert!(pushed.status.success(), "ordinary push: {pushed:?}");
    assert_eq!(
        git_port.show_ref(&target, &task_ref).await.unwrap(),
        Some(edit.clone())
    );

    // Pin plus parent edit: the server's candidate from the unchanged-pin
    // transport source records exactly A -> C on top of the edit.
    let report = Uuid::new_v4();
    let (candidate_id, source, head) =
        aq_server::test_support::pin_candidate(&state, attempt, report, Some(&edit))
            .await
            .unwrap()
            .expect("sealed transition");
    assert_eq!(source, edit);
    assert_ne!(head, edit);
    assert_eq!(
        git(&parent_pool, &["show", "-s", "--format=%P", &head]).await,
        edit,
        "the trusted pin commit has the source as its only parent"
    );
    assert_eq!(
        git(
            &parent_pool,
            &["diff-tree", "-r", "--name-status", &edit, &head]
        )
        .await,
        format!("M\t{PATH}")
    );
    assert_eq!(
        git(&parent_pool, &["ls-tree", &head, PATH]).await,
        format!("160000 commit {}\t{PATH}", child.c)
    );
    let record: (Uuid, Uuid, Value, String, String) = sqlx::query_as(
        "SELECT retention_receipt_id,delivery_receipt_id,pin_update,source_head,candidate_head
         FROM submodule_pin_candidates WHERE report_id=$1",
    )
    .bind(report)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (record.0, record.1, record.3.as_str(), record.4.as_str()),
        (
            retention_receipt,
            merge_receipt,
            edit.as_str(),
            head.as_str()
        )
    );
    let pin: PinUpdate = serde_json::from_value(record.2).unwrap();
    assert_eq!(pin.delivery_receipt_id, retention_receipt);
    assert_eq!(pin.parent_commit.hex, base);

    // A replay of the same result, a lost answer and a parent retry with
    // the same source all reuse the original operation: one candidate.
    let again = aq_server::test_support::pin_candidate(&state, attempt, report, Some(&edit))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again, (candidate_id, edit.clone(), head.clone()));
    let retry =
        aq_server::test_support::pin_candidate(&state, attempt, Uuid::new_v4(), Some(&edit))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(retry, (candidate_id, edit.clone(), head.clone()));
    let shown = rpc(
        &socket,
        parent_repository,
        "candidate.show",
        json!({"candidate_id":candidate_id}),
    )
    .await;
    assert_eq!(shown["candidate"]["hex"], head);
    assert_eq!(shown["pin_update"], serde_json::to_value(&pin).unwrap());

    // The real result path: the parent's actual Started and Stopped owners,
    // then a successful report naming the task ref pushed at the edit.
    // Recording it replays the original candidate operation and binds the
    // checked candidate (not the transport source) as the delivery head that
    // protected publication, its checks and settlement read.
    let start = started(&prepared, &granted).await;
    let node_auth = auth(&prepared).await;
    let real_report = ResultReport {
        agent_turns: None,
        provider_limit: None,
        started_head: None,
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        report_id: Uuid::new_v4(),
        identity: prepared.case.request.identity.clone(),
        binding: start.binding.clone(),
        supersedes: None,
        outcome: ProcessOutcome::Success,
        stop: stop_request(&start).evidence,
        source_receipt_ids: vec![],
        pending_effect_ids: vec![],
        conclusion: Label::new("Parent edit with the authorized pin update").unwrap(),
    };
    let mut pushed_headers = axum::http::HeaderMap::new();
    pushed_headers.insert("aq-pushed-ref", task_ref.parse().unwrap());
    pushed_headers.insert("aq-pushed-head", edit.parse().unwrap());
    with_stop_evidence(&prepared.case, async {
        aq_server::profiled_execution::stopped::record(&state, &node_auth, &stop_request(&start))
            .await
            .unwrap();
        for _ in 0..2 {
            aq_server::profiled_execution::results::record_pushed(
                &state,
                &node_auth,
                &real_report,
                &pushed_headers,
            )
            .await
            .unwrap();
        }
    })
    .await;
    let real: (Uuid, String, String) = sqlx::query_as(
        "SELECT candidate_id,source_head,candidate_head FROM submodule_pin_candidates
         WHERE report_id=$1",
    )
    .bind(real_report.report_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(real, (candidate_id, edit.clone(), head.clone()));
    let (bound, digest): (Option<String>, String) = sqlx::query_as(
        "SELECT p.head,r.report_digest::text FROM delivery_pushed_results p
         JOIN profiled_result_reports r USING(report_id) WHERE p.report_id=$1",
    )
    .bind(real_report.report_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(bound.as_deref(), Some(head.as_str()), "the delivery head");
    let identity = {
        let mut db = pool.acquire().await.unwrap();
        aq_delivery::retained_publication::identity(
            &mut db,
            home,
            real_report.report_id,
            &digest,
            parent_repository,
        )
        .await
        .unwrap()
    };
    assert_eq!(
        (identity.head.as_str(), identity.pin_candidate),
        (head.as_str(), Some(candidate_id)),
        "protected publication binds the checked candidate"
    );
    assert_eq!(
        git_port.show_ref(&target, &task_ref).await.unwrap(),
        Some(edit.clone()),
        "the transport source stays on the task ref until publication"
    );

    if let Some(graph) = &graph {
        joined::assert_child_settled(&pool, child_task, graph).await;
    }

    // Interrupted creation: aq-git is down after the intent is recorded.
    // The same report resumes under its original operation once it is back.
    stop(&mut process).await;
    let interrupted = Uuid::new_v4();
    let down = aq_server::test_support::pin_candidate(&state, attempt, interrupted, None).await;
    assert!(down.is_err(), "no answer is not a candidate: {down:?}");
    process = spawn_git(&root, &socket).await;
    let pin_only = aq_server::test_support::pin_candidate(&state, attempt, interrupted, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pin_only.1, base);
    assert_eq!(
        git(&parent_pool, &["show", "-s", "--format=%P", &pin_only.2]).await,
        base
    );
    assert_eq!(
        git(
            &parent_pool,
            &["diff-tree", "-r", "--name-status", &base, &pin_only.2]
        )
        .await,
        format!("M\t{PATH}"),
        "a pin-only update is not a no-op: exactly one A -> C change"
    );
    let pin_refs = git(
        &parent_pool,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/aq-git/candidates/",
        ],
    )
    .await;
    assert_eq!(
        pin_refs.lines().filter(|r| r.ends_with("/pin")).count(),
        2,
        "one trusted pin commit per distinct source: {pin_refs}"
    );

    // Protected task-branch publication of the candidate, a lost
    // publication answer, and a fresh tree from the remote.
    let task_publish = Uuid::new_v4();
    // The publication reads the recorded result's identity: its candidate.
    let candidate = CheckpointCandidate {
        id: identity.pin_candidate.unwrap(),
        head: &identity.head,
    };
    for _ in 0..2 {
        assert_eq!(
            git_port
                .publish_checkpoint(task_publish, &target, &task_ref, None, candidate)
                .await
                .unwrap(),
            RefPublication::Published { head: head.clone() }
        );
    }
    assert_eq!(git(&seed, &["rev-parse", &task_ref]).await, head);
    let fresh = scratch.path().join("fresh");
    git(
        scratch.path(),
        &[
            "clone",
            "-q",
            "--no-local",
            seed.to_str().unwrap(),
            fresh.to_str().unwrap(),
        ],
    )
    .await;
    git(&fresh, &["checkout", "-q", "--detach", &head]).await;
    assert_eq!(
        git(&fresh, &["diff", "--name-status", &base, "HEAD"]).await,
        format!("M\t{PATH}\nA\tparent-edit.txt")
    );
    assert_eq!(
        git(&fresh, &["ls-tree", "HEAD", PATH]).await,
        format!("160000 commit {}\t{PATH}", child.c)
    );
    assert_eq!(
        std::fs::read_to_string(fresh.join("parent-edit.txt")).unwrap(),
        "parent edit\n"
    );
    assert_eq!(
        git(&fresh, &["show", "HEAD:.gitmodules"]).await,
        git(&seed, &["show", &format!("{base}:.gitmodules")]).await
    );
    // The parent checkpoint holds the gitlink only: no expanded child files.
    let tracked = git(&fresh, &["ls-tree", "-r", "--name-only", "HEAD"]).await;
    assert!(
        !tracked.lines().any(|p| p.starts_with("deps/shared/")),
        "{tracked}"
    );

    if let Some(graph) = &graph {
        joined::settle_parent(&state, &pool, &seed, &socket, &real_report, &head, graph).await;
    }

    // M10 parent restart: a fresh server over the same database, and a
    // restarted aq-git, replay the recorded result and the publication.
    // Nothing of the child is republished and the pin is authorized once.
    let child_refs = || {
        git(
            &child_pool,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
    };
    let counts = || {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM delivery_intents WHERE repository_id=$1),
                    (SELECT count(*) FROM submodule_pin_updates WHERE child_task_id=$2),
                    (SELECT count(*) FROM submodule_pin_candidates WHERE attempt_id=$3)",
        )
        .bind(child_repository)
        .bind(child_task)
        .bind(attempt)
        .fetch_one(&pool)
    };
    let (refs_before, counts_before) = (child_refs().await, counts().await.unwrap());
    assert_eq!(counts_before.0, 0, "the parent never publishes the child");
    assert_eq!(counts_before.1, 1);
    stop(&mut process).await;
    process = spawn_git(&root, &socket).await;
    let mut restarted = state.clone();
    restarted.internal_work = Default::default();
    with_stop_evidence(&prepared.case, async {
        aq_server::profiled_execution::results::record_pushed(
            &restarted,
            &node_auth,
            &real_report,
            &pushed_headers,
        )
        .await
        .unwrap();
    })
    .await;
    assert_eq!(
        aq_server::test_support::pin_candidate(&restarted, attempt, report, Some(&edit))
            .await
            .unwrap()
            .unwrap(),
        (candidate_id, edit.clone(), head.clone())
    );
    assert_eq!(
        git_port
            .publish_checkpoint(task_publish, &target, &task_ref, None, candidate)
            .await
            .unwrap(),
        RefPublication::Published { head: head.clone() }
    );
    assert_eq!(git(&seed, &["rev-parse", &task_ref]).await, head);
    assert_eq!(child_refs().await, refs_before, "no child republish");
    assert_eq!(counts().await.unwrap(), counts_before);
    if let Some(graph) = &graph {
        joined::assert_settlements(&restarted, &pool, child_task, real_report.report_id, graph)
            .await;
        joined::assert_no_offers(&restarted, &prepared.case).await;
        assert_eq!(child_refs().await, refs_before);
        assert_eq!(counts().await.unwrap(), counts_before);
        // A stale parent pin must keep the concurrent B and delivered C.
        git(
            &seed,
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{},{PATH}", child.b),
            ],
        )
        .await;
        git(&seed, &["commit", "-qm", "Concurrent parent pin B"]).await;
        let conflicting = git(&seed, &["rev-parse", "HEAD"]).await;
        rpc(&socket, parent_repository, "repo.sync", json!({})).await;
        let held =
            aq_server::test_support::pin_for_base(&restarted, attempt, task, &conflicting).await;
        assert!(
            held.as_ref().is_err_and(|error| error.contains(&child.b)),
            "{held:?}"
        );
        for commit in [&child.a, &child.b, &child.c] {
            git(
                &child_pool,
                &["cat-file", "-e", &format!("{commit}^{{commit}}")],
            )
            .await;
        }
        assert_eq!(
            child_refs().await,
            refs_before,
            "stale pin preserves retained revisions"
        );
        assert_eq!(
            git(&seed, &["ls-tree", "HEAD", PATH]).await,
            format!("160000 commit {}\t{PATH}", child.b)
        );
        println!(
            "M10_JOINED_PIN old_a={} concurrent_b={} delivered_c={} candidate={} stale_pin_refused=true",
            child.a, child.b, child.c, head
        );
        server.abort();
        stop(&mut process).await;
        return;
    }

    // Central automatic candidate path: the same transition, frozen with
    // the delivery intent, and its publication under one operation.
    let auto = aq_server::test_support::pin_for_base(&state, attempt, task, &base)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(auto, pin);
    let delivery = DeliveryService::new(pool.clone(), &socket);
    let create = Uuid::new_v4();
    let context = |operation_id| OperationContext {
        operation_id,
        repository_id: parent_repository,
        binding_generation: 1,
    };
    let created = delivery
        .create_candidate(aq_delivery::CandidateRequest {
            context: context(create),
            base: sha1(&base),
            source_receipts: vec![],
            commit: CommitMetadata {
                name: "AQ".into(),
                email: "aq@aq.invalid".into(),
                message: "automatic pin candidate".into(),
            },
            pin_update: Some(auto.clone()),
        })
        .await
        .unwrap();
    let ready = created.outcome.unwrap();
    assert_eq!(ready.pin_update.as_ref(), Some(&auto));
    let automatic = ready.candidate.unwrap();
    assert_eq!(
        git(
            &parent_pool,
            &["diff-tree", "-r", "--name-status", &base, &automatic.hex]
        )
        .await,
        format!("M\t{PATH}")
    );
    let branch = format!("refs/heads/aq/{}", Uuid::new_v4());
    let publish = Uuid::new_v4();
    for _ in 0..2 {
        let published = delivery
            .publish(PublishRequest {
                context: context(publish),
                candidate_id: create,
                target: branch.clone(),
                expected_old: sha1(&"0".repeat(40)),
            })
            .await
            .unwrap();
        match published.outcome.unwrap() {
            PublishResult::Applied { new, .. } => assert_eq!(new, automatic),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(git(&seed, &["rev-parse", &branch]).await, automatic.hex);

    // Main moved safely (an edit keeping A): the transition is rebuilt on it.
    git(&seed, &["switch", "-q", "main"]).await;
    let moved = commit_file(&seed, "main-edit.txt", "main moved\n", "main moved").await;
    rpc(&socket, parent_repository, "repo.sync", json!({})).await;
    let rebuilt = aq_server::test_support::pin_for_base(&state, attempt, task, &moved)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rebuilt.parent_commit.hex, moved);
    assert_eq!(rebuilt.delivery_receipt_id, retention_receipt);
    // Main moved the pin itself (to B): both pins are kept, nothing rebuilt.
    git(
        &seed,
        &[
            "update-index",
            "--cacheinfo",
            &format!("160000,{},{PATH}", child.b),
        ],
    )
    .await;
    git(&seed, &["commit", "-q", "-m", "main pins B"]).await;
    let conflicting = git(&seed, &["rev-parse", "HEAD"]).await;
    rpc(&socket, parent_repository, "repo.sync", json!({})).await;
    let held = aq_server::test_support::pin_for_base(&state, attempt, task, &conflicting).await;
    assert!(
        held.as_ref().is_err_and(|e| e.contains(&child.b)),
        "{held:?}"
    );

    // The conflicting target move must preserve both retained revisions,
    // including across another service restart after publication.
    if mixed {
        mixed_custody::after_publication(
            &prepared,
            &child,
            child_repository,
            &root,
            &socket,
            &mut process,
        )
        .await;
    }

    // aq-git refuses every altered transition.
    let refused = |mutate: &dyn Fn(&mut PinUpdate)| {
        let mut altered = pin.clone();
        mutate(&mut altered);
        let socket = socket.clone();
        let base = base.clone();
        async move {
            let answer = reply(
                &socket,
                parent_repository,
                "candidate.create",
                json!({"base":{"algorithm":"sha1","hex":base},"sources":[],
                    "commit":{"name":"AQ","email":"aq@example.invalid","message":"refused"},
                    "pin_update":altered}),
            )
            .await;
            assert_eq!(answer["ok"], false, "{answer}");
            (
                answer["error"]["code"].as_str().unwrap().to_owned(),
                answer["error"]["details"]["reason"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        }
    };
    let stale_old = child.b.clone();
    assert_eq!(
        refused(&|p| p.old_oid = sha1(&stale_old)).await.0,
        "pin_conflict",
        "stale A"
    );
    assert_eq!(
        refused(&|p| p.path = "deps/other".into()).await,
        ("pin_update_denied".into(), "path_not_declared".into())
    );
    let other_blob = git(&seed, &["rev-parse", "HEAD:main-edit.txt"]).await;
    assert_eq!(
        refused(&|p| p.modules_blob_oid = sha1(&other_blob)).await,
        ("pin_update_denied".into(), "metadata_mismatch".into())
    );
    assert_eq!(
        refused(&|p| p.delivery_receipt_id = main_handle).await,
        ("pin_update_denied".into(), "receipt_mismatch".into()),
        "a retained ref is not the delivered commit's receipt"
    );
    assert_eq!(
        refused(&|p| p.delivery_receipt_id = merge_receipt).await,
        ("pin_update_denied".into(), "receipt_not_found".into()),
        "the delivery proof is not an aq-git retention receipt"
    );
    assert_eq!(
        refused(&|p| p.child_binding_generation = 2).await.0,
        "binding_conflict"
    );
    let tip = child.t.clone();
    assert_eq!(
        refused(&|p| p.delivered_oid = sha1(&tip)).await.0,
        "pin_update_denied",
        "the child task tip is not the delivered commit"
    );

    // Server refusals keep the work and record evidence: a revoked child
    // read share, then a released child receipt.
    sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{ceilings,permissions}','[]') WHERE project_id=$1")
        .bind(child_project).execute(&pool).await.unwrap();
    let revoked =
        aq_server::test_support::pin_candidate(&state, attempt, Uuid::new_v4(), Some(&edit)).await;
    assert!(
        matches!(
            &revoked,
            Err(aq_server::error::AppError::WorkspaceSource(_))
        ),
        "{revoked:?}"
    );
    let code: String = sqlx::query_scalar(
        "SELECT refusal->>'code' FROM submodule_pin_updates WHERE parent_task_id=$1",
    )
    .bind(task)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(code, "submodule_unauthorized");
    sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{ceilings,permissions}',$2) WHERE project_id=$1")
        .bind(child_project).bind(share).execute(&pool).await.unwrap();
    let held = rpc(
        &socket,
        child_repository,
        "retention.inspect",
        json!({"handle_id":retention_receipt}),
    )
    .await;
    rpc(&socket, child_repository, "retention.release", json!({"handle_id":retention_receipt,
        "expected_generation":held["generation"],"refs":held["refs"],"reason":"qualification released receipt"}))
        .await;
    assert_eq!(
        refused(&|_| {}).await,
        ("pin_update_denied".into(), "receipt_released".into())
    );
    let released =
        aq_server::test_support::pin_candidate(&state, attempt, Uuid::new_v4(), Some(&edit)).await;
    assert!(
        matches!(
            &released,
            Err(aq_server::error::AppError::WorkspaceSource(_))
        ),
        "{released:?}"
    );
    let code: String = sqlx::query_scalar(
        "SELECT refusal->>'code' FROM submodule_pin_updates WHERE parent_task_id=$1",
    )
    .bind(task)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(code, "submodule_delivery_unverified");
    // The recovered work is intact: the task ref, both candidates and the
    // published branch still hold their commits.
    assert_eq!(
        git_port.show_ref(&target, &task_ref).await.unwrap(),
        Some(edit.clone())
    );
    assert_eq!(git(&seed, &["rev-parse", &task_ref]).await, head);
    println!(
        "{}",
        json!({"evidence":"m10-child-first","child_task":child_task,"parent_task":task,
            "child_delivery_receipts":1,"parent_task_ref_publications":1,
            "child_republished":false,"old_pin_a":child.a,"child_main_b":child.b,
            "task_tip_t":child.t,"delivered_c":child.c,"parent_candidate":head,
            "asset_path":ASSET,"asset_a_sha256":Digest::of(&asset(false)).as_str(),
            "asset_c_sha256":revision2_sha.as_str(),"asset_c_size":revision2.len(),
            "child_bundle_c_sha256":bundle_sha})
    );
    println!(
        "M9B_PIN_CANDIDATE parent={base} edit={edit} candidate={head} pin_only={} automatic={} child_a={} child_b={} child_t={} child_c={} retention_receipt={retention_receipt} delivery_receipt={merge_receipt} export={export}",
        pin_only.2, automatic.hex, child.a, child.b, child.t, child.c
    );
    server.abort();
    stop(&mut process).await;
}
