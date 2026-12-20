//! Task df38e520: a supervisor fetch after AQ publishes to `main` reads the
//! published `main`. aq-git's object store (served by [`FakeGitHttp`]) keeps
//! `refs/heads/main` where its last sync left it. A fast-forward publication
//! moves only the project's remote, so the route must sync `main` (aq-git's
//! `repo.retain_ref`, here [`FakeAqGit`]) before it serves a fetch, or refuse.
use super::*;
use aq_delivery::{
    DeliverRequest, DeliveryOutcome, DeliveryService, OperationContext, PublicationPolicy,
    UnconfiguredGitHub,
};
use aq_worker_protocol::{ObjectAlgorithm, ObjectId};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    },
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// aq-git's operation socket over real repositories: each bound repository's
/// object store (what aq-git serves over smart HTTP) and its remote.
pub(super) struct FakeAqGit {
    pub socket: PathBuf,
    /// Each repository's remote, created from its store's `main`.
    pub remotes: HashMap<Uuid, PathBuf>,
    /// `(operation, repository)` of every request, in order.
    pub calls: Arc<Mutex<Vec<(String, Uuid)>>>,
    /// While set, `repo.retain_ref` fails as an unreachable remote does.
    pub unreachable: Arc<AtomicBool>,
    /// How long `repo.retain_ref` takes, in milliseconds.
    pub delay_ms: Arc<AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for FakeAqGit {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeAqGit {
    /// `skew` is the fixture clock's offset from 1 000 000 ms, which aq-git's
    /// sync times follow.
    pub(super) fn start(dir: &Path, stores: &[(Uuid, PathBuf)], skew: Arc<AtomicI64>) -> Self {
        let mut remotes = HashMap::new();
        for (repository, store) in stores {
            let remote = dir.join("remotes").join(format!("{repository}.git"));
            std::fs::create_dir_all(remote.parent().unwrap()).unwrap();
            let (store, target) = (store.to_str().unwrap(), remote.to_str().unwrap());
            git(dir, &["clone", "--bare", "-q", store, target]);
            remotes.insert(*repository, remote);
        }
        let stores: HashMap<Uuid, PathBuf> = stores.iter().cloned().collect();
        let socket = dir.join("aq-git.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let calls = Arc::new(Mutex::new(vec![]));
        let unreachable = Arc::new(AtomicBool::new(false));
        let delay_ms = Arc::new(AtomicU64::new(0));
        let peer = Peer {
            stores,
            remotes: remotes.clone(),
            calls: calls.clone(),
            unreachable: unreachable.clone(),
            delay_ms: delay_ms.clone(),
            handles: Mutex::default(),
            skew,
        };
        let peer = Arc::new(peer);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(peer.clone().answer(stream));
            }
        });
        Self {
            socket,
            remotes,
            calls,
            unreachable,
            delay_ms,
            task,
        }
    }

    pub(super) fn syncs(&self, repository: Uuid) -> usize {
        let calls = self.calls.lock().unwrap();
        let sync = |(op, id): &&(String, Uuid)| op == "repo.retain_ref" && *id == repository;
        calls.iter().filter(sync).count()
    }
}

struct Peer {
    stores: HashMap<Uuid, PathBuf>,
    remotes: HashMap<Uuid, PathBuf>,
    calls: Arc<Mutex<Vec<(String, Uuid)>>>,
    unreachable: Arc<AtomicBool>,
    delay_ms: Arc<AtomicU64>,
    handles: Mutex<HashMap<String, Uuid>>,
    skew: Arc<AtomicI64>,
}
impl Peer {
    async fn answer(self: Arc<Self>, stream: tokio::net::UnixStream) {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        let operation = request["operation"].as_str().unwrap().to_owned();
        let repository: Uuid = request["repository_id"].as_str().unwrap().parse().unwrap();
        assert_eq!(request["expected_binding_generation"], 1);
        assert_eq!(request["request_id"], request["operation_id"]);
        self.calls
            .lock()
            .unwrap()
            .push((operation.clone(), repository));
        let (store, remote) = (&self.stores[&repository], &self.remotes[&repository]);
        let outcome = match operation.as_str() {
            "repo.retain_ref" => self.retain(store, remote, &request).await,
            "publish" => Ok(publish(store, remote, &request).await),
            other => panic!("unexpected aq-git operation {other}"),
        };
        let mut reply = json!({"protocol_version":1,"request_id":request["request_id"],
            "operation_id":request["operation_id"]});
        match outcome {
            Ok(result) => {
                reply["ok"] = json!(true);
                reply["result"] = result;
                if operation == "publish" {
                    reply["operation_state"] = json!("complete");
                }
            }
            Err(error) => {
                reply["ok"] = json!(false);
                reply["error"] = error;
            }
        }
        let mut reply = serde_json::to_vec(&reply).unwrap();
        reply.push(b'\n');
        reader.get_mut().write_all(&reply).await.unwrap();
    }

    /// `repo.retain_ref`: sync the ref from the remote into the store, then
    /// pin its head (aq-git reuses a handle while the head is unchanged).
    async fn retain(&self, store: &Path, remote: &Path, request: &Value) -> Result<Value, Value> {
        assert_eq!(request["params"], json!({"ref":"refs/heads/main"}));
        let delay = self.delay_ms.load(Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        if self.unreachable.load(Ordering::SeqCst) {
            return Err(
                json!({"code":"remote_unavailable","message":"the remote did not answer",
                "details":{},"retry":"safe_same_operation"}),
            );
        }
        let remote = remote.to_str().unwrap();
        let refspec = "+refs/heads/main:refs/heads/main";
        run(store, &["fetch", "-q", "--update-head-ok", remote, refspec]).await;
        let head = run(store, &["rev-parse", "refs/heads/main"]).await;
        let mut handles = self.handles.lock().unwrap();
        let handle = *handles.entry(head.clone()).or_insert_with(Uuid::new_v4);
        Ok(
            json!({"ref":"refs/heads/main","head":{"algorithm":"sha1","hex":head},
            "retention_handle":handle,"synced_at_ms":1_000_000 + self.skew.load(Ordering::SeqCst)}),
        )
    }
}

/// `publish`: a fast-forward of the remote's target to the candidate aq-git
/// built and retained, under the lease `expected_old`. The store's own
/// `refs/heads/main` stays where it was, as in aq-git.
async fn publish(store: &Path, remote: &Path, request: &Value) -> Value {
    let params = &request["params"];
    let (target, old) = (params["target"].as_str().unwrap(), &params["expected_old"]);
    let candidate = format!(
        "refs/aq-git/candidates/{}",
        params["candidate_id"].as_str().unwrap()
    );
    let new = run(store, &["rev-parse", &candidate]).await;
    let lease = format!(
        "--force-with-lease={target}:{}",
        old["hex"].as_str().unwrap()
    );
    let remote = remote.to_str().unwrap();
    run(
        store,
        &[
            "push",
            "-q",
            &lease,
            remote,
            &format!("{candidate}:{target}"),
        ],
    )
    .await;
    json!({"outcome":"applied","target":target,"old":old,"new":{"algorithm":"sha1","hex":new},
        "acknowledged_at":"2026-12-05T00:00:00Z"})
}

async fn run(dir: &Path, args: &[&str]) -> String {
    let (dir, args) = (
        dir.to_owned(),
        args.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
    );
    tokio::task::spawn_blocking(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        git(&dir, &args)
    })
    .await
    .unwrap()
}

/// AQ's fast-forward publication of `new` (a commit aq-git built on `old`)
/// to `refs/heads/main`: the candidate receipt AQ holds once aq-git created it,
/// then [`DeliveryService::deliver`] under the fast-forward policy.
async fn publish_fast_forward(g: &Git, aq_git: &FakeAqGit, old: &str, new: &str) {
    let candidate = Uuid::new_v4();
    git(
        &g.fake.repository,
        &[
            "update-ref",
            &format!("refs/aq-git/candidates/{candidate}"),
            new,
        ],
    );
    let oid = json!({"algorithm":"sha1","hex":new});
    let receipt = json!({"protocol_version":1,"request_id":candidate,"operation_id":candidate,
        "ok":true,"result":{"candidate_id":candidate,"state":"ready","candidate":oid,
        "clean_prefix":oid,"retention_handle":candidate,"conflict_step":null,
        "conflicting_paths":[],"conflict_path_count":0,"conflict_paths_truncated":false}});
    let pool = &g.o.f.pool;
    sqlx::query("INSERT INTO delivery_intents(operation_id,repository_id,binding_generation,operation,inputs,input_digest,payload_digest,request) VALUES($1,$2,1,'candidate.create','{}',$3,$3,$4)")
        .bind(candidate).bind(g.mine).bind("a".repeat(64)).bind(br#"{"params":{}}"#.as_slice())
        .execute(pool).await.unwrap();
    sqlx::query("INSERT INTO delivery_receipts(operation_id,response) VALUES($1,$2)")
        .bind(candidate)
        .bind(serde_json::to_vec(&receipt).unwrap())
        .execute(pool)
        .await
        .unwrap();
    let policy: PublicationPolicy =
        serde_json::from_value(json!({"mode":"fast_forward","target":"refs/heads/main"})).unwrap();
    let request = DeliverRequest {
        context: OperationContext {
            operation_id: Uuid::new_v4(),
            repository_id: g.mine,
            binding_generation: 1,
        },
        candidate_id: candidate,
        expected_old: ObjectId {
            algorithm: ObjectAlgorithm::Sha1,
            hex: old.to_owned(),
        },
    };
    let delivery = DeliveryService::new(pool.clone(), &aq_git.socket);
    let outcome = delivery
        .deliver(&policy, request, &UnconfiguredGitHub)
        .await
        .unwrap();
    let DeliveryOutcome::Published { old: o, new: n, .. } = outcome else {
        panic!("not published: {outcome:?}");
    };
    assert_eq!((o.hex.as_str(), n.hex.as_str()), (old, new));
}

/// A commit on `parent` in `store` that adds `path` with `text`.
fn commit_adding(store: &Path, parent: &str, path: &str, text: &str) -> String {
    let file = store.join("blob.tmp");
    std::fs::write(&file, text).unwrap();
    let blob = git(store, &["hash-object", "-w", file.to_str().unwrap()]);
    std::fs::remove_file(&file).unwrap();
    let tree = format!(
        "{}\n100644 blob {blob}\t{path}",
        git(store, &["ls-tree", parent])
    );
    let tree = mktree(store, tree.trim_start());
    git(
        store,
        &["commit-tree", &tree, "-p", parent, "-m", "published"],
    )
}

fn mktree(store: &Path, entries: &str) -> String {
    use std::io::Write as _;
    let mut child = std::process::Command::new("git")
        .arg("-C")
        .arg(store)
        .arg("mktree")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(entries.as_bytes()).unwrap();
    stdin.write_all(b"\n").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// The supervisor host's `repo_sync` fetch and `repo_read` reads
/// (`aq-supervisor-host/src/repo.rs`) through the machine listener on TCP.
struct Supervisor {
    remote: String,
    auth: String,
    checkout: tempfile::TempDir,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}
impl Drop for Supervisor {
    fn drop(&mut self) {
        self.server.abort();
    }
}
impl Supervisor {
    async fn start(g: &Git, repository: Uuid) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let machine = g.o.machine.clone();
        let checkout = tempfile::tempdir().unwrap();
        git(checkout.path(), &["init", "--bare", "-q", "--template="]);
        Self {
            remote: format!("http://{address}/v1/supervisor/git/{repository}"),
            auth: format!("http.extraHeader=Authorization: Bearer {}", g.o.token),
            checkout,
            server: tokio::spawn(async move { axum::serve(listener, machine).await }),
        }
    }

    /// `repo_sync`: the fetched `main`, or git's error output.
    async fn sync(&self) -> Result<String, String> {
        let (dir, remote, auth) = (
            self.checkout.path().to_owned(),
            self.remote.clone(),
            self.auth.clone(),
        );
        tokio::task::spawn_blocking(move || {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", &auth, "-c", "http.followRedirects=false"])
                .args(["fetch", "--quiet", "--prune", "--depth=1", "--no-tags"])
                .args(["--no-auto-maintenance", "--", &remote])
                .args(["+refs/heads/main:refs/remotes/origin/main"])
                .args(["+refs/heads/aq/*:refs/remotes/origin/aq/*"])
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .unwrap();
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).into_owned());
            }
            Ok(git(&dir, &["rev-parse", "refs/remotes/origin/main"]))
        })
        .await
        .unwrap()
    }

    /// `repo_read` of a tracked file at `main`.
    fn read(&self, path: &str) -> String {
        let object = format!("refs/remotes/origin/main:{path}");
        assert_eq!(
            git(self.checkout.path(), &["cat-file", "-t", &object]),
            "blob"
        );
        git(self.checkout.path(), &["cat-file", "blob", &object])
    }

    fn entries(&self) -> String {
        let main = "refs/remotes/origin/main";
        git(self.checkout.path(), &["ls-tree", "--name-only", main])
    }
}

async fn latest_sync(g: &Git, project: Uuid, repository: Uuid) -> String {
    let scope = aq_delivery::main_sync::Scope::new(project, repository, 1, "refs/heads/main");
    let latest = aq_delivery::main_sync::latest(&g.o.f.pool, &scope).await;
    latest.unwrap().expect("a recorded main sync").head
}

/// The acceptance scenario: aq-git's store starts at A; AQ publishes B (which
/// adds `app.txt`) by its fast-forward path; the project supervisor's next
/// `repo_sync` and `repo_read` show B and the file, with no owner `repo.sync`.
#[tokio::test]
async fn a_sync_after_a_fast_forward_publication_reads_the_published_main() {
    let g = serve(project_owner().await).await;
    let aq_git = &g.aq_git;
    let store = &g.fake.repository;
    let a = g.fake.base.clone();
    let supervisor = Supervisor::start(&g, g.mine).await;
    assert_eq!(supervisor.sync().await.unwrap(), a);
    assert_eq!(supervisor.entries(), "");

    let b = commit_adding(store, &a, "app.txt", "the application\n");
    publish_fast_forward(&g, aq_git, &a, &b).await;
    // As observed in Review Marketplace: the remote advertises B while aq-git's
    // `refs/heads/main` still names A.
    let remote = &aq_git.remotes[&g.mine];
    assert_eq!(git(remote, &["rev-parse", "refs/heads/main"]), b);
    assert_eq!(git(store, &["rev-parse", "refs/heads/main"]), a);
    let (syncs, served) = (aq_git.syncs(g.mine), g.fake.seen.lock().unwrap().len());
    g.o.f.skew.store(1_000, Ordering::SeqCst);

    let observed = supervisor.sync().await.unwrap();
    eprintln!("supervisor main before publication {a}, after {observed} (published {b})");
    assert_eq!(
        observed, b,
        "the sync after publication reads the published main"
    );
    assert_eq!(supervisor.entries(), "app.txt");
    assert_eq!(supervisor.read("app.txt"), "the application");
    // The returned revision is aq-git's `refs/heads/main`, synced from the remote by
    // this fetch's one `repo.retain_ref` and recorded as the project's main sync.
    // One refresh for the fetch's ref advertisement, none for its pack request.
    assert_eq!(aq_git.syncs(g.mine), syncs + 1);
    assert!(g.fake.seen.lock().unwrap().len() >= served + 2);
    assert_eq!(git(store, &["rev-parse", "refs/heads/main"]), b);
    assert_eq!(latest_sync(&g, g.o.project, g.mine).await, b);

    // Repeated reads are local; a repeated sync refreshes once more and keeps B.
    let seen = g.fake.seen.lock().unwrap().len();
    for _ in 0..3 {
        assert_eq!(supervisor.read("app.txt"), "the application");
    }
    assert_eq!(
        g.fake.seen.lock().unwrap().len(),
        seen,
        "reads fetch nothing"
    );
    assert_eq!(aq_git.syncs(g.mine), syncs + 1);
    assert_eq!(supervisor.sync().await.unwrap(), b);
    assert_eq!(aq_git.syncs(g.mine), syncs + 2, "one refresh per fetch");
}

/// An unreachable remote fails the sync with a reason the supervisor can act on, and
/// serves nothing it could not bring up to date. Without aq-git's operation socket
/// the route refuses the same way.
#[tokio::test]
async fn an_unavailable_remote_fails_the_sync_with_an_actionable_reason() {
    let g = serve(project_owner().await).await;
    let aq_git = &g.aq_git;
    let supervisor = Supervisor::start(&g, g.mine).await;
    let a = g.fake.base.clone();
    assert_eq!(supervisor.sync().await.unwrap(), a);
    let b = commit_adding(&g.fake.repository, &a, "app.txt", "the application\n");
    publish_fast_forward(&g, aq_git, &a, &b).await;

    aq_git.unreachable.store(true, Ordering::SeqCst);
    let error = supervisor.sync().await.unwrap_err();
    assert!(
        error.contains("remote: AQ could not bring this repository's main up to date"),
        "{error}"
    );
    assert!(error.contains("remote: Retry repo_sync shortly"), "{error}");
    let served = g.fake.seen.lock().unwrap().len();
    let (status, _) = call(
        &g.o.machine,
        "GET",
        &refs(g.mine),
        As::Supervisor(&g.o.token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        g.fake.seen.lock().unwrap().len(),
        served,
        "nothing stale was served"
    );

    aq_git.unreachable.store(false, Ordering::SeqCst);
    assert_eq!(supervisor.sync().await.unwrap(), b);
}

#[tokio::test]
async fn without_the_aq_git_operation_socket_a_fetch_is_refused() {
    let mut g = serve(owner().await).await;
    g.o.f.state.source_retention = None;
    g.o.machine =
        aq_server::build_worker_router_with_owner_app(g.o.f.state.clone(), g.o.owner.clone());
    let path = refs(g.mine);
    let request = Request::get(&path)
        .header("authorization", format!("Bearer {}", g.o.token))
        .body(Body::empty())
        .unwrap();
    let response = g.o.machine.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let plain = response.headers()["content-type"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(plain.starts_with("text/plain"), "{plain}");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("operation socket is not set"), "{body}");
    assert!(g.fake.seen.lock().unwrap().is_empty());
}

/// Concurrent fetches share refreshes instead of each syncing, and all read
/// the published head.
#[tokio::test]
async fn concurrent_syncs_share_a_refresh_and_never_read_an_older_main() {
    let g = serve(project_owner().await).await;
    let aq_git = &g.aq_git;
    let a = g.fake.base.clone();
    let b = commit_adding(&g.fake.repository, &a, "app.txt", "the application\n");
    publish_fast_forward(&g, aq_git, &a, &b).await;
    aq_git.delay_ms.store(300, Ordering::SeqCst);
    let mut supervisors = vec![];
    for _ in 0..6 {
        supervisors.push(Supervisor::start(&g, g.mine).await);
    }
    let syncs = supervisors.iter().map(Supervisor::sync);
    for observed in futures_util::future::join_all(syncs).await {
        assert_eq!(observed.unwrap(), b);
    }
    let refreshes = aq_git.syncs(g.mine);
    assert!(
        (1..=2).contains(&refreshes),
        "{refreshes} refreshes for 6 syncs"
    );
    assert_eq!(latest_sync(&g, g.o.project, g.mine).await, b);
}

/// A project supervisor's fetch refreshes only its own project's repository,
/// under its own project's scope; another project's repository is refused
/// before anything is synced.
#[tokio::test]
async fn a_project_supervisor_refreshes_only_its_own_repository() {
    let g = serve(project_owner().await).await;
    let aq_git = &g.aq_git;
    let supervisor = Supervisor::start(&g, g.other).await;
    let error = supervisor.sync().await.unwrap_err();
    assert!(error.contains("403"), "{error}");
    assert!(aq_git.calls.lock().unwrap().is_empty(), "nothing synced");

    let own = Supervisor::start(&g, g.mine).await;
    assert_eq!(own.sync().await.unwrap(), g.fake.base);
    assert_eq!(aq_git.syncs(g.mine), 1);
    assert_eq!(aq_git.syncs(g.other), 0);
    assert_eq!(latest_sync(&g, g.o.project, g.mine).await, g.fake.base);
    let scopes: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT DISTINCT project_id,repository_id FROM profiled_main_syncs")
            .fetch_all(&g.o.f.pool)
            .await
            .unwrap();
    assert_eq!(
        scopes,
        [(g.o.project, g.mine)],
        "only its own project's scope"
    );
}

/// The global supervisor's fetch of another project's repository refreshes
/// that repository under that project's binding.
#[tokio::test]
async fn the_global_supervisor_refreshes_the_repository_it_fetches() {
    let g = serve(owner().await).await;
    let aq_git = &g.aq_git;
    let supervisor = Supervisor::start(&g, g.other).await;
    let head = git(&aq_git.remotes[&g.other], &["rev-parse", "refs/heads/main"]);
    assert_eq!(supervisor.sync().await.unwrap(), head);
    assert_eq!((aq_git.syncs(g.other), aq_git.syncs(g.mine)), (1, 0));
    assert_eq!(latest_sync(&g, g.o.other, g.other).await, head);
}
