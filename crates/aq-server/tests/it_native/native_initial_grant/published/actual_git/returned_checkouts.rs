//! Git workspaces X5r against the pinned aq-git: a classified return is
//! prepared with the operations that service registers (`candidate.create`
//! with git-ort-v1, `artifact.export`, `artifact.import`) and one trusted
//! receive-pack of the granted task ref under its lease. No peer double is
//! involved. CI runs these cases by name in
//! `tests/check-child-source-custody.sh` and fails if none ran.
use super::*;
use aq_delivery::commands::{
    GitTarget, ReturnCheckout, ReturnOperations, ReturnRequest, SocketGit,
};

const ASSET: &str = "design/brand logo.bin";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Main {
    /// Main changes an ordinary file.
    Ordinary,
    /// Main adds an LFS rule and the pointer of a tracked asset.
    Asset,
    /// Main declares a direct child and adds its mode 160000 gitlink.
    Child,
    /// Main adds both the LFS asset and the direct child.
    Combined,
    /// Main changes the returned file differently.
    Conflict,
}

fn verify_pins() {
    let candidate = std::env::var("AQ_TEST_GIT_CANDIDATE").expect("pinned aq-git required");
    let expected =
        std::env::var("AQ_TEST_GIT_CANDIDATE_SHA256").expect("pinned aq-git SHA-256 required");
    assert_eq!(
        Digest::of(&std::fs::read(&candidate).unwrap()).as_str(),
        expected,
        "aq-git candidate changed"
    );
}

struct Central {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    socket: std::path::PathBuf,
    process: tokio::process::Child,
    seed: std::path::PathBuf,
    target: GitTarget,
    /// A granted task ref that no task ID of this test derives, as a
    /// delivery repair grants its original task's branch.
    task_ref: String,
    base: String,
    lease: String,
    main: String,
    child: Option<String>,
}

impl Central {
    fn pool(&self) -> std::path::PathBuf {
        self.root
            .join("repositories")
            .join(self.target.repository_id.to_string())
            .join("objects.git")
    }
    fn http(&self) -> std::path::PathBuf {
        self.socket.with_extension("http")
    }
    async fn refs(&self, dir: &Path) -> Vec<String> {
        let all = git(
            dir,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/heads",
            ],
        )
        .await;
        all.lines().map(str::to_owned).collect()
    }
    async fn prepare(&self) -> Result<ReturnCheckout, aq_delivery::commands::GitFailure> {
        SocketGit::new(&self.socket)
            .prepare_return_checkout(
                &self.target,
                ReturnRequest {
                    task_ref: &self.task_ref,
                    lease: &self.lease,
                    main: &self.main,
                    git_root: &self.root,
                    http_socket: &self.http(),
                    max_push_bytes: 104_857_600,
                },
            )
            .await
    }
    fn operations(&self) -> ReturnOperations {
        ReturnOperations::new(&self.target, &self.task_ref, &self.lease, &self.main)
    }
    /// Stop aq-git cleanly, so it also ends its own helper processes.
    async fn stop(&mut self) {
        use nix::{
            sys::signal::{Signal, kill},
            unistd::Pid,
        };
        let pid = Pid::from_raw(self.process.id().unwrap() as i32);
        kill(pid, Signal::SIGTERM).unwrap();
        assert!(self.process.wait().await.unwrap().success());
    }
    async fn restart(&mut self) {
        self.stop().await;
        self.process = spawn_git(&self.root, &self.socket).await;
    }
}

/// One raw receive-pack through aq-git's Git HTTP socket, as a worker push
/// arrives there behind the server: the grant headers and a real pack.
async fn worker_push(c: &Central, old: &str, new: &str, pack: Vec<u8>) -> String {
    let command = format!("{old} {new} {}\0report-status\n", c.task_ref);
    let mut body = format!("{:04x}{command}0000", command.len() + 4).into_bytes();
    body.extend(pack);
    let head = format!(
        "POST /{repo}/git-receive-pack HTTP/1.1\r\nHost: aq-git\r\nContent-Type: application/x-git-receive-pack-request\r\nContent-Length: {}\r\nAQ-Repository: {repo}\r\nAQ-Base: {}\r\nAQ-Task-Ref: {}\r\nAQ-Max-Push-Bytes: 104857600\r\nAQ-Operation: {}\r\nConnection: close\r\n\r\n",
        body.len(),
        c.base,
        c.task_ref,
        Uuid::new_v4(),
        repo = c.target.repository_id,
    );
    let mut stream = tokio::net::UnixStream::connect(c.http()).await.unwrap();
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&body).await.unwrap();
    let mut reply = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut reply)
        .await
        .unwrap();
    String::from_utf8_lossy(&reply).into_owned()
}

/// Stage `design/.gitattributes` and the pointer of the tracked asset.
async fn add_asset(seed: &Path) {
    std::fs::create_dir(seed.join("design")).unwrap();
    std::fs::write(
        seed.join("design/.gitattributes"),
        b"*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let asset = native_offer::lfs_fixture_bytes();
    std::fs::write(seed.join(ASSET), native_offer::lfs_pointer(&asset)).unwrap();
    git(seed, &["add", "design"]).await;
}

/// Stage the committed declaration and gitlink of a direct child at commit A.
async fn add_child(dir: &Path, seed: &Path) -> String {
    let other = dir.join("child");
    std::fs::create_dir(&other).unwrap();
    git(&other, &["init", "-b", "main"]).await;
    std::fs::write(other.join("file"), b"child A\n").unwrap();
    git(&other, &["add", "file"]).await;
    git(&other, &["commit", "-m", "A"]).await;
    let pinned = git(&other, &["rev-parse", "HEAD"]).await;
    std::fs::write(
        seed.join(".gitmodules"),
        b"[submodule \"shared\"]\n  path = deps/shared\n  url = ../child\n",
    )
    .unwrap();
    git(seed, &["add", ".gitmodules"]).await;
    let link = format!("160000,{pinned},deps/shared");
    git(seed, &["update-index", "--add", "--cacheinfo", &link]).await;
    pinned
}

async fn central(main: Main) -> Central {
    verify_pins();
    let dir = tempfile::tempdir().unwrap();
    let seed = dir.path().join("seed");
    std::fs::create_dir(&seed).unwrap();
    git(&seed, &["init", "-b", "main"]).await;
    std::fs::write(seed.join("README"), b"approved base\n").unwrap();
    git(&seed, &["add", "README"]).await;
    git(&seed, &["commit", "-m", "base"]).await;
    let base = git(&seed, &["rev-parse", "HEAD"]).await;
    let task_ref = format!("refs/heads/aq/{}", Uuid::new_v4());
    git(&seed, &["switch", "-c", "returned"]).await;
    std::fs::write(seed.join("returned.txt"), b"work from review\n").unwrap();
    git(&seed, &["add", "returned.txt"]).await;
    git(&seed, &["commit", "-m", "returned work"]).await;
    let lease = git(&seed, &["rev-parse", "HEAD"]).await;
    git(&seed, &["switch", "main"]).await;
    let mut child = None;
    if main == Main::Combined {
        add_asset(&seed).await;
        child = Some(add_child(dir.path(), &seed).await);
    }
    match main {
        Main::Combined => {}
        Main::Ordinary => {
            std::fs::write(seed.join("main.txt"), b"main moved\n").unwrap();
            git(&seed, &["add", "main.txt"]).await;
        }
        Main::Asset => add_asset(&seed).await,
        Main::Child => child = Some(add_child(dir.path(), &seed).await),
        Main::Conflict => {
            std::fs::write(seed.join("returned.txt"), b"main wrote this differently\n").unwrap();
            git(&seed, &["add", "returned.txt"]).await;
        }
    }
    git(&seed, &["commit", "-m", "main advances"]).await;
    let main_head = git(&seed, &["rev-parse", "HEAD"]).await;
    // The returned branch exists only centrally until delivery publishes it.
    git(&seed, &["branch", "-D", "returned"]).await;
    let pack = {
        let mut command =
            tokio::process::Command::new(std::env::var("AQ_TEST_GIT_EXECUTABLE").unwrap());
        let mut child = command
            .current_dir(&seed)
            .args(["pack-objects", "--stdout", "--revs"])
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(format!("{lease}\n^{base}\n").as_bytes())
            .await
            .unwrap();
        drop(stdin);
        child.wait_with_output().await.unwrap().stdout
    };
    let root = dir.path().join("aq-git");
    let socket = dir.path().join("aq-git.sock");
    let process = spawn_git(&root, &socket).await;
    let repo = Uuid::new_v4();
    rpc(
        &socket,
        repo,
        "repo.register",
        json!({"identity":"returned-checkout-qualification","mode":"central","remote_url":seed,
            "allow_file_transport":true,"allowed_refs":["refs/heads/main"],"allowed_targets":[],
            "allowed_target_prefixes":["refs/heads/aq/"]}),
    )
    .await;
    rpc(&socket, repo, "repo.sync", json!({})).await;
    let c = Central {
        _dir: dir,
        root,
        socket,
        process,
        seed,
        target: GitTarget {
            repository_id: repo,
            binding_generation: 1,
        },
        task_ref,
        base,
        lease,
        main: main_head,
        child,
    };
    let pushed = worker_push(&c, &"0".repeat(40), &c.lease, pack).await;
    assert!(pushed.contains(&format!("ok {}", c.task_ref)), "{pushed}");
    if matches!(main, Main::Asset | Main::Combined) {
        // The asset enters central custody the way a worker supplies it.
        let oid = json!({"algorithm":"sha1","hex":c.main});
        let workspace = rpc(&c.socket, repo, "workspace.create", json!({"base":oid})).await;
        let checkout = std::path::PathBuf::from(workspace["path"].as_str().unwrap());
        let asset = native_offer::lfs_fixture_bytes();
        let sha256 = Digest::of(&asset).as_str().to_owned();
        let cached = checkout
            .join(".git/lfs/objects")
            .join(&sha256[..2])
            .join(&sha256[2..4]);
        std::fs::create_dir_all(&cached).unwrap();
        std::fs::write(cached.join(&sha256), &asset).unwrap();
        rpc(
            &c.socket,
            repo,
            "workspace.checkpoint",
            json!({
            "workspace_id":workspace["workspace_id"],"expected_generation":1,"expected_head":oid,
            "quiescent":true,"mode":"head"}),
        )
        .await;
    }
    c
}

/// The prepared checkout holds the returned edits and the exact main, only
/// the task ref moved, and every operation was one aq-git registers.
async fn prepared(main: Main) -> (Central, String) {
    let mut c = central(main).await;
    let pool_before = c.refs(&c.pool()).await;
    let seed_before = c.refs(&c.seed).await;
    let ReturnCheckout::Prepared { checkout } = c.prepare().await.unwrap() else {
        panic!("{main:?} must merge cleanly");
    };
    let shown = rpc(
        &c.socket,
        c.target.repository_id,
        "ref.show",
        json!({"ref":c.task_ref}),
    )
    .await;
    assert_eq!(shown["oid"]["hex"], checkout);
    let pool = c.pool();
    assert_eq!(
        git(&pool, &["rev-parse", &format!("{checkout}^1")]).await,
        c.main
    );
    assert_eq!(
        git(&pool, &["rev-parse", &format!("{checkout}^2")]).await,
        c.lease
    );
    assert_eq!(
        git(&pool, &["show", &format!("{checkout}:returned.txt")]).await,
        "work from review"
    );
    let expected: Vec<_> = pool_before
        .iter()
        .map(|line| match line.split_once(' ') {
            Some((name, _)) if name == c.task_ref => format!("{name} {checkout}"),
            _ => line.clone(),
        })
        .collect();
    assert_eq!(c.refs(&pool).await, expected, "only the task ref moves");
    assert_eq!(c.refs(&c.seed).await, seed_before, "nothing is published");
    let registered: Value = serde_json::from_str(include_str!(
        "../../../../../../../vendor/git-candidate.json"
    ))
    .unwrap();
    let registered = &registered["contract"]["operations"];
    let ids = c.operations();
    for (id, operation) in [
        (ids.retain, "candidate.create"),
        (ids.merge, "candidate.create"),
        (ids.export, "artifact.export"),
        (ids.import, "artifact.import"),
    ] {
        let shown = rpc(
            &c.socket,
            c.target.repository_id,
            "operation.show",
            json!({"target_operation_id":id}),
        )
        .await;
        assert_eq!(shown["payload"]["operation"], operation);
        assert_eq!(shown["status"], "complete", "{shown}");
        assert!(registered.as_array().unwrap().contains(&json!(operation)));
    }
    for handle in [ids.retain, ids.merge, ids.export] {
        let record = rpc(
            &c.socket,
            c.target.repository_id,
            "retention.inspect",
            json!({"handle_id":handle}),
        )
        .await;
        assert_ne!(record["state"], "active", "{record}");
    }
    // A retry after an aq-git restart replays nothing onto the moved ref.
    c.restart().await;
    let again = c.prepare().await.unwrap_err();
    assert_eq!(again.code, "task_ref_moved");
    assert_eq!(c.refs(&pool).await, expected);
    (c, checkout)
}

#[tokio::test]
#[ignore = "qualification requires the pinned aq-git, Git and Git LFS executables"]
async fn returned_ordinary_branch_merges_latest_main_on_its_granted_task_ref() {
    let (mut c, checkout) = prepared(Main::Ordinary).await;
    assert_eq!(
        git(&c.pool(), &["show", &format!("{checkout}:main.txt")]).await,
        "main moved"
    );
    c.stop().await;
}

#[tokio::test]
#[ignore = "qualification requires the pinned aq-git, Git and Git LFS executables"]
async fn returned_branch_takes_mains_new_lfs_rule_and_asset_pointer() {
    let (mut c, checkout) = prepared(Main::Asset).await;
    assert_asset(&c, &checkout).await;
    c.stop().await;
}

#[tokio::test]
#[ignore = "qualification requires the pinned aq-git, Git and Git LFS executables"]
async fn returned_branch_takes_mains_new_direct_child_pin() {
    let (mut c, checkout) = prepared(Main::Child).await;
    assert_child(&c, &checkout).await;
    c.stop().await;
}

#[tokio::test]
#[ignore = "qualification requires the pinned aq-git, Git and Git LFS executables"]
async fn returned_branch_takes_mains_new_asset_and_direct_child_together() {
    let (mut c, checkout) = prepared(Main::Combined).await;
    assert_asset(&c, &checkout).await;
    assert_child(&c, &checkout).await;
    c.stop().await;
}

async fn assert_asset(c: &Central, checkout: &str) {
    let asset = native_offer::lfs_fixture_bytes();
    let blob = git(&c.pool(), &["rev-parse", &format!("{}:{ASSET}", c.main)]).await;
    let inventory = rpc(
        &c.socket,
        c.target.repository_id,
        "lfs.inventory",
        json!({"commit":{"algorithm":"sha1","hex":checkout}}),
    )
    .await;
    assert_eq!(inventory["commit"]["hex"], checkout);
    let entries = inventory["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{inventory}");
    assert_eq!(entries[0]["path"]["value"], ASSET);
    assert_eq!(entries[0]["mode"], "100644");
    assert_eq!(entries[0]["blob_oid"]["hex"], blob);
    assert_eq!(entries[0]["size"], asset.len());
    use sha2::Digest as _;
    assert_eq!(
        entries[0]["sha256"],
        format!("{:x}", sha2::Sha256::digest(&asset))
    );
}

async fn assert_child(c: &Central, checkout: &str) {
    let link = git(&c.pool(), &["ls-tree", checkout, "deps/shared"]).await;
    assert_eq!(
        link,
        format!("160000 commit {}\tdeps/shared", c.child.as_deref().unwrap())
    );
    assert!(
        git(&c.pool(), &["show", &format!("{checkout}:.gitmodules")])
            .await
            .contains("path = deps/shared")
    );
}

#[tokio::test]
#[ignore = "qualification requires the pinned aq-git, Git and Git LFS executables"]
async fn conflicting_return_moves_nothing_and_an_old_peer_command_is_refused() {
    let mut c = central(Main::Conflict).await;
    let before = c.refs(&c.pool()).await;
    let ReturnCheckout::Conflicted {
        candidate,
        paths,
        count,
    } = c.prepare().await.unwrap()
    else {
        panic!("conflict expected");
    };
    assert_eq!((paths, count), (vec!["returned.txt".to_owned()], 1));
    assert_eq!(candidate, c.operations().merge);
    assert_eq!(c.refs(&c.pool()).await, before);
    // The conflicted candidate stays retained as evidence.
    let record = rpc(
        &c.socket,
        c.target.repository_id,
        "retention.inspect",
        json!({"handle_id":candidate}),
    )
    .await;
    assert_eq!(record["state"], "active");
    // The command the server used before X5r is not registered.
    let id = Uuid::new_v4();
    let body = json!({"protocol_version":1,"request_id":id.to_string(),"operation_id":id,
        "repository_id":c.target.repository_id,"expected_binding_generation":1,
        "operation":"source.prepare_return","params":{}});
    let stream = tokio::net::UnixStream::connect(&c.socket).await.unwrap();
    let mut reader = BufReader::new(stream);
    reader
        .get_mut()
        .write_all(format!("{body}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "unsupported_feature", "{reply}");
    c.stop().await;
}
