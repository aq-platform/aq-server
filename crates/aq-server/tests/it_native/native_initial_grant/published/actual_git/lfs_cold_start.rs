//! Git LFS L9d against the pinned aq-git, the official Git LFS client and a
//! disposable loopback HTTPS Git LFS remote: a newly registered project
//! starts with Git objects and pointers only. AQ fetches the tracked bytes
//! through `lfs.fetch` under a completed observation of an allowed ref
//! before the first export, then serves them offline from central custody.
//! The remote is aq-git's own qualification fixture from the pinned source
//! (`AQ_TEST_GIT_HTTPS_FIXTURE`). No peer double is involved. CI runs these
//! cases by name in `tests/check-child-source-custody.sh` and fails if none ran.
use super::*;
use std::path::PathBuf;

const ASSET: &str = "design/brand logo.bin";
const ATTRIBUTES: &[u8] = b"*.bin filter=lfs diff=lfs merge=lfs -text\n";

/// The pinned aq-git the CI script built and hashed, Git LFS beside the
/// selected Git, and the HTTPS fixture from the same pinned source.
fn verify_candidate() -> (PathBuf, PathBuf, PathBuf) {
    let candidate = std::env::var("AQ_TEST_GIT_CANDIDATE").expect("pinned aq-git required");
    let expected =
        std::env::var("AQ_TEST_GIT_CANDIDATE_SHA256").expect("pinned aq-git SHA-256 required");
    let bytes = std::fs::read(&candidate).unwrap();
    assert_eq!(
        Digest::of(&bytes).as_str(),
        expected,
        "aq-git candidate changed"
    );
    let git = PathBuf::from(std::env::var("AQ_TEST_GIT_EXECUTABLE").expect("selected Git"));
    let lfs = git.with_file_name("git-lfs");
    assert!(lfs.exists(), "Git LFS must sit beside the selected Git");
    let fixture = PathBuf::from(
        std::env::var("AQ_TEST_GIT_HTTPS_FIXTURE").expect("pinned aq-git HTTPS fixture required"),
    );
    assert!(fixture.is_file(), "HTTPS fixture missing");
    (git, lfs, fixture)
}

fn private(path: &Path, bytes: &[u8]) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// One loopback HTTPS Git and Git LFS remote serving `<dir>/repo.git` and
/// objects from `<dir>/assets`, with a generated per-run access token.
struct Remote {
    dir: PathBuf,
    child: std::process::Child,
    port: u16,
}

impl Remote {
    fn start(dir: &Path, tls: &Path, fixture: &Path, git: &Path) -> Self {
        use std::io::BufRead;
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        for file in ["cert.pem", "key.pem"] {
            std::fs::copy(tls.join(file), dir.join(file)).unwrap();
        }
        let token = format!("fixture-{}", Uuid::new_v4().simple());
        private(&dir.join("token"), token.as_bytes());
        private(&dir.join("accepted-token"), token.as_bytes());
        let mut child = std::process::Command::new("python3")
            .arg(fixture)
            .arg(dir)
            .arg(git)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let port = line.split_whitespace().next().unwrap().parse().unwrap();
        Self {
            dir: dir.to_owned(),
            child,
            port,
        }
    }
    fn url(&self) -> String {
        format!("https://127.0.0.1:{}/repo.git", self.port)
    }
    fn profile(&self) -> Value {
        json!({"kind":"https_token","remote_url":self.url(),"token_path":self.dir.join("token")})
    }
    fn mode(&self, mode: &str) {
        std::fs::write(self.dir.join("lfs-mode"), mode).unwrap();
    }
    fn events(&self) -> String {
        std::fs::read_to_string(self.dir.join("events")).unwrap_or_default()
    }
    /// The upstream disappears (`true`) or returns (`false`): its
    /// repository and objects are moved aside, so any request fails.
    fn disconnect(&self, gone: bool) {
        for name in ["repo.git", "assets"] {
            let (from, to) = (self.dir.join(name), self.dir.join(format!("{name}.away")));
            let (from, to) = if gone { (from, to) } else { (to, from) };
            std::fs::rename(from, to).unwrap();
        }
    }
    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
    /// Publish `seed` as the remote's repository and its LFS objects.
    async fn publish(&self, seed: &Path, objects: &[&[u8]]) {
        git(
            seed,
            &[
                "clone",
                "--quiet",
                "--bare",
                ".",
                self.dir.join("repo.git").to_str().unwrap(),
            ],
        )
        .await;
        for bytes in objects {
            std::fs::write(
                self.dir.join("assets").join(Digest::of(bytes).as_str()),
                bytes,
            )
            .unwrap();
        }
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A Git wrapper that trusts only the fixture certificate, with the
/// official client beside it, as aq-git's own HTTPS qualification uses.
fn trusting_git(dir: &Path, git: &Path, lfs: &Path, ca: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    let wrapper = dir.join("git");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexec '{}' -c http.sslCAInfo='{}' \"$@\"\n",
            git.display(),
            ca.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(lfs, dir.join("git-lfs")).unwrap();
    wrapper
}

async fn serve(root: &Path, socket: &Path, git: &Path) -> tokio::process::Child {
    let mut process = tokio::process::Command::new(
        std::env::var("AQ_TEST_GIT_CANDIDATE").expect("explicit aq-git candidate required"),
    )
    .args([
        "--state-dir",
        root.to_str().unwrap(),
        "--git-executable",
        git.to_str().unwrap(),
        "--listen",
        socket.to_str().unwrap(),
        "--git-http-socket",
        socket.with_extension("http").to_str().unwrap(),
        "serve",
    ])
    .kill_on_drop(true)
    .stdout(Stdio::null())
    .spawn()
    .unwrap();
    wait_for_git(&mut process, socket).await;
    process
}

async fn stop(process: &mut tokio::process::Child) {
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    kill(Pid::from_raw(process.id().unwrap() as i32), Signal::SIGTERM).unwrap();
    assert!(process.wait().await.unwrap().success());
}

/// `design/.gitattributes` and the pointer of `design/brand logo.bin`.
async fn track(seed: &Path, bytes: &[u8], message: &str) -> String {
    std::fs::create_dir_all(seed.join("design")).unwrap();
    std::fs::write(seed.join("design/.gitattributes"), ATTRIBUTES).unwrap();
    std::fs::write(seed.join(ASSET), native_offer::lfs_pointer(bytes)).unwrap();
    // Only the tracked directory: a gitlink has no checkout to stage.
    git(seed, &["add", "design"]).await;
    git(seed, &["commit", "--quiet", "-m", message]).await;
    git(seed, &["rev-parse", "HEAD"]).await
}

fn object_file(root: &Path, repo: Uuid, sha256: &str) -> PathBuf {
    root.join("repositories")
        .join(repo.to_string())
        .join("objects.git/lfs/objects")
        .join(&sha256[..2])
        .join(&sha256[2..4])
        .join(sha256)
}

/// How many `lfs.fetch` operations aq-git journaled for `repo` by source kind.
fn fetches(root: &Path, repo: Uuid, kind: &str) -> usize {
    let Ok(entries) = std::fs::read_dir(root.join("operations")) else {
        return 0;
    };
    entries
        .filter_map(|entry| std::fs::read(entry.ok()?.path()).ok())
        .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|record| {
            let payload = &record["payload"];
            payload["operation"] == "lfs.fetch"
                && payload["repository_id"] == json!(repo)
                && payload["params"]["source"]["kind"] == kind
        })
        .count()
}

async fn poll_once(case: &Case) -> Option<aq_admission::startup::NativeOffer> {
    let response = aq_server::build_worker_router(case.env.env.state.clone())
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
    page.offers.into_iter().next().map(|entry| entry.native)
}

struct Upstreams {
    primary: Remote,
    sibling: Remote,
    child: Remote,
}

/// Identities and revisions of the three upstreams.
struct Facts {
    primary: Uuid,
    sibling: (Uuid, Uuid),
    child: (Uuid, Uuid),
    seed: PathBuf,
    /// Primary main: tracked asset, revision 2, then its revert.
    history: [String; 3],
    approved: String,
    sibling_head: String,
    child_head: String,
    main_handle: Uuid,
    approved_handle: Uuid,
    asset: Vec<u8>,
    sha256: String,
    revised: Vec<u8>,
}

struct Fixture {
    case: Case,
    process: tokio::process::Child,
    socket: PathBuf,
    root: PathBuf,
    git: PathBuf,
    remotes: Upstreams,
    facts: Facts,
}

async fn retain(socket: &Path, repo: Uuid, reference: &str) -> (String, Uuid) {
    let retained = rpc(socket, repo, "repo.retain_ref", json!({"ref":reference})).await;
    (
        retained["head"]["hex"].as_str().unwrap().to_owned(),
        serde_json::from_value(retained["retention_handle"].clone()).unwrap(),
    )
}

/// Three registered HTTPS repositories whose central stores hold Git objects
/// and pointers only: the primary, a read-only sibling and a mapped direct
/// child of the primary's gitlink. AQ follows `refs/heads/main` of each.
async fn setup() -> Fixture {
    let (selected, lfs, https) = verify_candidate();
    let mut case = native_offer::setup_source_features().await;
    let dir = case.env.env._dir.path().to_owned();
    let tls = dir.join("lfs-tls");
    std::fs::create_dir(&tls).unwrap();
    let generated = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=127.0.0.1",
            "-addext",
            "subjectAltName=IP:127.0.0.1",
            "-keyout",
        ])
        .arg(tls.join("key.pem"))
        .arg("-out")
        .arg(tls.join("cert.pem"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(generated.success(), "fixture certificate");
    let remotes = Upstreams {
        primary: Remote::start(&dir.join("lfs-primary"), &tls, &https, &selected),
        sibling: Remote::start(&dir.join("lfs-sibling"), &tls, &https, &selected),
        child: Remote::start(&dir.join("lfs-child"), &tls, &https, &selected),
    };
    let asset = native_offer::lfs_fixture_bytes();
    let sha256 = Digest::of(&asset).as_str().to_owned();
    let revised = [asset.as_slice(), b"revision 2"].concat();
    let unrelated = b"approved branch asset outside main\n".to_vec();

    let child_seed = dir.join("lfs-child-seed");
    std::fs::create_dir(&child_seed).unwrap();
    git(&child_seed, &["init", "--quiet", "-b", "main"]).await;
    let child_head = track(&child_seed, &asset, "child asset").await;
    remotes.child.publish(&child_seed, &[&asset]).await;

    let sibling_seed = dir.join("lfs-sibling-seed");
    std::fs::create_dir(&sibling_seed).unwrap();
    git(&sibling_seed, &["init", "--quiet", "-b", "main"]).await;
    let sibling_head = track(&sibling_seed, &asset, "sibling asset").await;
    remotes.sibling.publish(&sibling_seed, &[&asset]).await;

    let seed = dir.join("lfs-primary-seed");
    std::fs::create_dir(&seed).unwrap();
    git(&seed, &["init", "--quiet", "-b", "main"]).await;
    std::fs::write(seed.join("source"), b"actual source bytes\n").unwrap();
    std::fs::write(
        seed.join(".gitmodules"),
        b"[submodule \"shared\"]\n  path = deps/shared\n  url = ../child\n",
    )
    .unwrap();
    git(&seed, &["add", "source", ".gitmodules"]).await;
    git(
        &seed,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{child_head},deps/shared"),
        ],
    )
    .await;
    let first = track(&seed, &asset, "brand asset").await;
    let second = track(&seed, &revised, "revision 2").await;
    git(&seed, &["revert", "--no-edit", &second]).await;
    // Revision 2 is also an allowed ref of its own, so it can be retained
    // exactly; gitlink trees cannot be retained by commit.
    git(&seed, &["branch", "revision", &second]).await;
    let reverted = git(&seed, &["rev-parse", "HEAD"]).await;
    git(&seed, &["switch", "--quiet", "--orphan", "approved"]).await;
    let approved = track(&seed, &unrelated, "approved asset").await;
    git(&seed, &["switch", "--quiet", "-f", "main"]).await;
    remotes
        .primary
        .publish(&seed, &[&asset, &revised, &unrelated])
        .await;

    let root = dir.join("actual-git");
    let socket = dir.join("actual-git.sock");
    let wrapper = trusting_git(&dir.join("lfs-bin"), &selected, &lfs, &tls.join("cert.pem"));
    let process = serve(&root, &socket, &wrapper).await;
    private(
        &root.join("credential_profiles.json"),
        json!({"primary":remotes.primary.profile(),"sibling":remotes.sibling.profile(),
            "child":remotes.child.profile()})
        .to_string()
        .as_bytes(),
    );
    let primary = case.env.frozen.project.binding.repository_id;
    let sibling = (Uuid::new_v4(), Uuid::new_v4());
    let child = (Uuid::new_v4(), Uuid::new_v4());
    for (repo, profile, remote, refs) in [
        (
            primary,
            "primary",
            &remotes.primary,
            json!([
                "refs/heads/main",
                "refs/heads/approved",
                "refs/heads/revision"
            ]),
        ),
        (
            sibling.1,
            "sibling",
            &remotes.sibling,
            json!(["refs/heads/main"]),
        ),
        (child.1, "child", &remotes.child, json!(["refs/heads/main"])),
    ] {
        rpc(
            &socket,
            repo,
            "repo.register",
            json!({"identity":format!("lfs-cold-start/{profile}"),
            "mode":"central","remote_url":remote.url(),"allowed_refs":refs,
            "allowed_targets":["refs/heads/main"],"allowed_target_prefixes":["refs/heads/aq/"],"credential_profile":profile,
            "feature_profile":"lfs_v1"}),
        )
        .await;
    }
    let (head, main_handle) = retain(&socket, primary, "refs/heads/main").await;
    assert_eq!(head, reverted);
    let (head, approved_handle) = retain(&socket, primary, "refs/heads/approved").await;
    assert_eq!(head, approved);
    let (head, sibling_handle) = retain(&socket, sibling.1, "refs/heads/main").await;
    assert_eq!(head, sibling_head);
    let (head, child_handle) = retain(&socket, child.1, "refs/heads/main").await;
    assert_eq!(head, child_head);
    // Git objects and pointers only: no tracked bytes in central custody.
    for repo in [primary, sibling.1, child.1] {
        assert!(!object_file(&root, repo, &sha256).exists());
    }
    assert!(
        !root.join("artifacts").exists()
            || root.join("artifacts").read_dir().unwrap().next().is_none()
    );

    let home = case.env.lineage.project_id;
    let task = case.env.lineage.task_id;
    let pool = case.env.env.pool.clone();
    let mut config = (*case.env.env.state.config).clone();
    let mut profiled = (**config.profiled_execution.as_ref().unwrap()).clone();
    profiled.revision += 1;
    profiled.projects[0].retention_handle = main_handle;
    profiled.projects[0].source = aq_admission::SourceSelection::NamedRef {
        reference: aq_admission::Label::new("refs/heads/main").unwrap(),
    };
    config.profiled_execution = Some(Arc::new(profiled));
    config.delivery = Some(aq_delivery::github::DeliveryConfig {
        git_http_socket: Some(socket.with_extension("http")),
        task_allowlist: Some(Default::default()),
        ..Default::default()
    });
    case.env.env.state.config = Arc::new(config);
    crate::common::set_source_limits(&pool, 4_194_304, 1_048_576).await;
    case.env.env.state.source_retention = Some(Arc::new(
        aq_server::source_retention::Runtime::new(
            aq_server::source_retention::SourceRetentionConfig {
                keep_per_task: 2,
                max_age: 30 * 86400,
                git_root: root.clone(),
                git_socket: socket.clone(),
                staging_root: dir.join("actual-staging"),
                bulk_concurrency: 1,
                incomplete_ttl_secs: 60,
                git_deadline_ms: 30_000,
            },
        )
        .unwrap(),
    ));
    aq_server::profiled_execution::policies::install(&case.env.env.state)
        .await
        .unwrap();
    // A named ref's observation is fresh in wall time: switch the clock
    // and refresh the synthetic provider sample that predates it.
    case.env.env.state.clock = Arc::new(chrono::Utc::now);
    super::worker_assembly::record_operator_availability(&case).await;

    // The mapped direct child of `deps/shared`, read-shared with the home
    // project, and a read-only sibling source of the task.
    let mut binding: Value =
        sqlx::query_scalar("SELECT binding FROM project_execution_bindings WHERE project_id=$1")
            .bind(home)
            .fetch_one(&pool)
            .await
            .unwrap();
    binding["project_id"] = json!(child.0);
    binding["repository_id"] = json!(child.1);
    binding["ceilings"]["permissions"] =
        json!([{"operation":"workspace.share.read","scope_reference":format!("project:{home}")}]);
    sqlx::query("INSERT INTO project_execution_bindings (project_id,revision,binding,validated_at_ms,binding_observation)
        VALUES ($1,1,$2,1,'{}')").bind(child.0).bind(binding).execute(&pool).await.unwrap();
    let declaration = Digest::of(
        &serde_json::to_vec(&json!({
            "name":"shared","path":"deps/shared","keys":{"url":"../child"}
        }))
        .unwrap(),
    );
    sqlx::query("INSERT INTO project_submodule_mappings (mapping_id,parent_project_id,path,declaration_sha256,
        child_project_id,child_repository_id,child_binding_generation,configured_at_ms)
        VALUES ($1,$2,'deps/shared',$3,$4,$5,1,1)")
        .bind(Uuid::new_v4()).bind(home).bind(declaration.as_str()).bind(child.0).bind(child.1)
        .execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO project_execution_bindings
       (project_id,revision,binding,validated_at_ms,binding_observation)
       VALUES($1,1,jsonb_build_object('enabled',true,'repository_id',$2::text,
                                      'repository_binding_generation',1),1,'{}')",
    )
    .bind(sibling.0)
    .bind(sibling.1.to_string())
    .execute(&pool)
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
    .bind(sibling.0)
    .bind(sibling.1)
    .bind(&sibling_head)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_workspace_retained_bases
      (repository_id,binding_generation,commit_oid,source_handle) VALUES($1,1,$2,$3)",
    )
    .bind(sibling.1)
    .bind(&sibling_head)
    .bind(sibling_handle)
    .execute(&pool)
    .await
    .unwrap();
    // AQ follows each project's main; the child's retained main also
    // supplies its historical custody handle.
    for (project, repo, handle, head) in [
        (sibling.0, sibling.1, sibling_handle, &sibling_head),
        (child.0, child.1, child_handle, &child_head),
    ] {
        sqlx::query("INSERT INTO profiled_main_syncs (project_id,repository_id,binding_generation,reference,
            retention_handle,head,synced_at_ms,recorded_at_ms) VALUES ($1,$2,1,'refs/heads/main',$3,$4,1,1)")
            .bind(project).bind(repo).bind(handle).bind(head).execute(&pool).await.unwrap();
    }
    Fixture {
        case,
        process,
        socket,
        root,
        git: wrapper,
        remotes,
        facts: Facts {
            primary,
            sibling,
            child,
            seed,
            history: [first, second, reverted],
            approved,
            sibling_head,
            child_head,
            main_handle,
            approved_handle,
            asset,
            sha256,
            revised,
        },
    }
}

async fn get(prepared: &Prepared, path: &str) -> (u16, Vec<u8>) {
    let env = &prepared.case.env.env;
    let response = aq_server::build_worker_router(env.state.clone())
        .oneshot(
            axum::http::Request::get(path)
                .header("authorization", format!("Bearer {}", env.credential))
                .header(
                    "aq-attempt",
                    prepared.request.binding.attempt_id.to_string(),
                )
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = match response.into_body().collect().await {
        Ok(body) => body.to_bytes().to_vec(),
        Err(error) => format!("<interrupted: {error}>").into_bytes(),
    };
    (status, bytes)
}

/// Read one LFS descriptor's manifest and object through the registered
/// workspace grant paths; returns the object path for later rereads.
async fn read_asset(
    prepared: &Prepared,
    f: &Facts,
    descriptor: &Value,
    repo: Uuid,
    head: &str,
    seed_blob: &str,
) -> String {
    let attempt = prepared.request.binding.attempt_id;
    let prefix = format!("/v1/git/grants/{attempt}/workspaces/lfs/{repo}");
    assert_eq!(descriptor["repository_id"], json!(repo));
    assert_eq!(descriptor["binding_generation"], 1);
    assert_eq!(descriptor["checkout_head"], head);
    let digest = descriptor["manifest_sha256"].as_str().unwrap();
    let (status, bytes) = get(prepared, &format!("{prefix}/{digest}")).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(Digest::of(&bytes).as_str(), digest);
    assert_eq!(descriptor["manifest_size"], bytes.len());
    let manifest: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        manifest,
        json!({"repository_id":repo,"binding_generation":1,"checkout_head":head,
            "entries":[{"path":ASSET,"mode":"100644","blob_oid":seed_blob,"sha256":f.sha256,
            "size":f.asset.len()}]})
    );
    let path = format!(
        "{prefix}/{}/object?binding_generation=1&checkout_head={head}&size={}",
        f.sha256,
        f.asset.len()
    );
    let (status, body) = get(prepared, &path).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(
        body == f.asset,
        "{repo} object bytes differ: {} bytes {:?}",
        body.len(),
        String::from_utf8_lossy(&body[..body.len().min(200)])
    );
    path
}

async fn prepare(
    state: &aq_server::AppState,
    repo: (Uuid, u64),
    head: &str,
    handle: Uuid,
    operation: Uuid,
    reference: Option<&str>,
) -> Result<(), String> {
    aq_server::test_support::lfs_prepare(state, repo, head, handle, operation, reference).await
}

fn refused(result: Result<(), String>, code: &str) -> String {
    let refusal = result.expect_err(code);
    assert!(refusal.contains(&format!("({code})")), "{code}: {refusal}");
    refusal
}

#[tokio::test]
#[ignore = "qualification requires the pinned aq-git, Git, Git LFS and its HTTPS fixture"]
async fn lfs_cold_start_fetches_before_first_export_and_serves_offline() {
    let Fixture {
        case,
        mut process,
        socket,
        root,
        git: wrapper,
        remotes,
        facts: f,
    } = setup().await;
    let task = case.env.lineage.task_id;
    let pool = case.env.env.pool.clone();
    let state = case.env.env.state.clone();
    let main = Some("refs/heads/main");
    let repo = (f.primary, 1);
    let repos = [f.primary, f.sibling.1, f.child.1];
    let upstream_fetches = |root: &Path| -> Vec<usize> {
        repos
            .iter()
            .map(|repo| fetches(root, *repo, "observation"))
            .collect()
    };

    // Missing upstream content: only this task is refused, with the exact
    // cause. Nothing is fetched, exported or offered, and the poll answers.
    remotes.primary.mode("missing");
    assert!(poll_once(&case).await.is_none());
    let shown = aq_role_settings::refusals::shown(&pool, task)
        .await
        .map(|r| r.to_string())
        .unwrap_or_default();
    assert!(
        shown.contains("(lfs_object_unavailable)") && shown.contains("via refs/heads/main"),
        "{shown}"
    );
    assert!(!object_file(&root, f.primary, &f.sha256).exists());
    assert!(
        !root.join("artifacts").exists()
            || root.join("artifacts").read_dir().unwrap().next().is_none(),
        "no export after a refused fetch"
    );
    let refused_fetches = upstream_fetches(&root);

    // Repaired upstream: the same path fetches, then exports and offers.
    remotes.primary.mode("available");
    let mut offered = None;
    for _ in 0..6 {
        if let Some(offer) = poll_once(&case).await {
            offered = Some(offer);
            break;
        }
        native_offer::assembled(&case).await;
    }
    let offered = match offered {
        Some(offered) => offered,
        None => panic!(
            "no offer after repair: {:?}",
            aq_role_settings::refusals::shown(&pool, task).await
        ),
    };
    let cold = upstream_fetches(&root);
    for (remote, repo) in [
        (&remotes.primary, f.primary),
        (&remotes.sibling, f.sibling.1),
        (&remotes.child, f.child.1),
    ] {
        let file = object_file(&root, repo, &f.sha256);
        assert!(std::fs::read(&file).unwrap() == f.asset, "{repo} custody");
        let events = remote.events();
        assert!(
            events.contains("authenticated_batch") && events.contains("verified_fixture_action"),
            "{repo}: {events}"
        );
    }
    // One upstream fetch operation per repository: the refused primary
    // fetch stayed pending and the repaired poll completed that same
    // operation identity instead of starting another transfer.
    assert_eq!(refused_fetches, [1, 0, 0]);
    assert_eq!(cold, [1, 1, 1]);

    // The accepted attempt keeps the fixture's fixed plan clock, so its
    // short offer window spans the aq-git restarts below.
    let prepared = setup_from(case, offered).await;
    // The worker downloads the exported base and takes the initial grant.
    for member in ["manifest", "bundle"] {
        assert!(!download(&prepared, member).await.is_empty());
    }
    grant(&prepared).await.unwrap();
    let attempt = prepared.request.binding.attempt_id;
    let list = format!("/v1/git/grants/{attempt}/workspaces");
    let (status, grants) = get(&prepared, &list).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&grants));
    let grants: Value = serde_json::from_slice(&grants).unwrap();
    let workspace = |repo: Uuid| {
        grants["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["repository_id"] == json!(repo))
            .unwrap_or_else(|| panic!("{repo} missing: {grants}"))
            .clone()
    };
    // Path, mode, pointer, length and SHA-256 agree with Git and with an
    // independent hash. The pointer blob is identical in all three.
    let blob = git(
        &f.seed,
        &["rev-parse", &format!("{}:{ASSET}", f.history[2])],
    )
    .await;
    let pointer = git(&f.seed, &["cat-file", "blob", &blob]).await;
    assert_eq!(format!("{pointer}\n"), native_offer::lfs_pointer(&f.asset));
    {
        use sha2::{Digest as _, Sha256};
        assert_eq!(format!("{:x}", Sha256::digest(&f.asset)), f.sha256);
        assert_eq!(f.asset.len(), 256 * 4096);
    }
    let child = workspace(f.child.1);
    assert_eq!(child["submodule_v1"]["parent_commit"], f.history[2]);
    assert_eq!(child["submodule_v1"]["gitlink_oid"], f.child_head);
    let primary_lfs = &grants["primary_lfs_v1"];
    let sibling_lfs = &workspace(f.sibling.1)["lfs_v1"];
    let paths = [
        read_asset(&prepared, &f, primary_lfs, f.primary, &f.history[2], &blob).await,
        read_asset(
            &prepared,
            &f,
            sibling_lfs,
            f.sibling.1,
            &f.sibling_head,
            &blob,
        )
        .await,
        read_asset(
            &prepared,
            &f,
            &child["lfs_v1"],
            f.child.1,
            &f.child_head,
            &blob,
        )
        .await,
    ];

    // The upstreams disappear and aq-git restarts: repeated reads and a
    // second consumer use local retention without any upstream request.
    let events: Vec<String> = [&remotes.primary, &remotes.sibling, &remotes.child]
        .iter()
        .map(|remote| remote.events())
        .collect();
    for remote in [&remotes.primary, &remotes.sibling, &remotes.child] {
        remote.disconnect(true);
    }
    stop(&mut process).await;
    process = serve(&root, &socket, &wrapper).await;
    for path in &paths {
        let (status, body) = get(&prepared, path).await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        assert!(body == f.asset, "offline bytes differ");
    }
    assert_eq!(get(&prepared, &list).await.0, 200);
    for consumer in [attempt, Uuid::new_v4()] {
        prepare(&state, repo, &f.history[2], f.main_handle, consumer, main)
            .await
            .unwrap();
    }
    // A local unpublished checkpoint works offline from local custody, even
    // under the main authority: its revision is never fetched upstream.
    let local = b"local unpublished checkpoint asset\n".to_vec();
    let local_sha = Digest::of(&local).as_str().to_owned();
    let oid = json!({"algorithm":"sha1","hex":f.history[2]});
    let created = rpc(&socket, f.primary, "workspace.create", json!({"base":oid})).await;
    let checkout = PathBuf::from(created["path"].as_str().unwrap());
    std::fs::write(
        checkout.join("design/local.bin"),
        native_offer::lfs_pointer(&local),
    )
    .unwrap();
    let cached = checkout
        .join(".git/lfs/objects")
        .join(&local_sha[..2])
        .join(&local_sha[2..4]);
    std::fs::create_dir_all(&cached).unwrap();
    std::fs::write(cached.join(&local_sha), &local).unwrap();
    git(&checkout, &["add", "design/local.bin"]).await;
    git(&checkout, &["commit", "--quiet", "-m", "local asset"]).await;
    let unpublished = git(&checkout, &["rev-parse", "HEAD"]).await;
    let checkpoint = rpc(
        &socket,
        f.primary,
        "workspace.checkpoint",
        json!({"workspace_id":created["workspace_id"],"expected_generation":1,
            "expected_head":{"algorithm":"sha1","hex":unpublished},"quiescent":true,"mode":"head"}),
    )
    .await;
    let handle: Uuid = serde_json::from_value(checkpoint["retention_handle"].clone()).unwrap();
    for reference in [None, main] {
        prepare(
            &state,
            repo,
            &unpublished,
            handle,
            Uuid::new_v4(),
            reference,
        )
        .await
        .unwrap();
    }
    assert_eq!(upstream_fetches(&root), cold, "no upstream fetch offline");
    for (index, remote) in [&remotes.primary, &remotes.sibling, &remotes.child]
        .into_iter()
        .enumerate()
    {
        assert_eq!(
            remote.events(),
            events[index],
            "no upstream request offline"
        );
        remote.disconnect(false);
    }

    // Revisions whose bytes are not yet local: revision 2 (an ancestor of
    // the observed main, held by its own exact handle) and the approved
    // branch, which main does not contain.
    let (head, second) = retain(&socket, f.primary, "refs/heads/revision").await;
    assert_eq!(head, f.history[1]);
    let revised = Digest::of(&f.revised).as_str().to_owned();
    let operation = Uuid::new_v4();
    let unlisted = Some("refs/heads/unlisted");
    let mut causes = vec![
        refused(
            prepare(
                &state,
                (f.primary, 2),
                &f.history[1],
                second,
                operation,
                main,
            )
            .await,
            "binding_conflict",
        ),
        refused(
            prepare(&state, repo, &f.history[1], second, operation, unlisted).await,
            "invalid_request",
        ),
        refused(
            prepare(
                &state,
                repo,
                &f.approved,
                f.approved_handle,
                operation,
                main,
            )
            .await,
            "lfs_scope_denied",
        ),
        refused(
            prepare(&state, repo, &f.history[1], second, operation, None).await,
            "lfs_object_unavailable",
        ),
    ];
    let wrong = aq_server::test_support::lfs_fetch_inventory(
        &state,
        repo,
        &f.history[2],
        f.main_handle,
        &"0".repeat(64),
    )
    .await;
    assert_eq!(wrong, Err("lfs_inventory_mismatch".into()));
    let token_file = remotes.primary.dir.join("token");
    let accepted = remotes.primary.dir.join("accepted-token");
    let token = std::fs::read(&token_file).unwrap();
    for (label, code) in [
        ("missing", "lfs_object_unavailable"),
        ("corrupt", "lfs_object_corrupt"),
        ("credential", "lfs_credentials_unavailable"),
        ("denied", "lfs_remote_denied"),
    ] {
        match label {
            "missing" | "corrupt" => remotes.primary.mode(label),
            "credential" => std::fs::remove_file(&token_file).unwrap(),
            _ => private(&accepted, b"fixture-rotated"),
        }
        causes.push(refused(
            prepare(&state, repo, &f.history[1], second, operation, main).await,
            code,
        ));
        // No partial or unverified bytes enter custody.
        assert!(!object_file(&root, f.primary, &revised).exists(), "{label}");
        remotes.primary.mode("available");
        private(&token_file, &token);
        private(&accepted, &token);
    }
    // The refused operation stays pending in aq-git. After an interruption
    // (aq-git restarts) the same operation recovers once the cause is fixed,
    // and a replay verifies the same bytes again.
    stop(&mut process).await;
    process = serve(&root, &socket, &wrapper).await;
    for _ in 0..2 {
        prepare(&state, repo, &f.history[1], second, operation, main)
            .await
            .unwrap();
    }
    assert!(std::fs::read(object_file(&root, f.primary, &revised)).unwrap() == f.revised);
    // The approved branch authorizes its own revision.
    let approved = Some("refs/heads/approved");
    prepare(
        &state,
        repo,
        &f.approved,
        f.approved_handle,
        operation,
        approved,
    )
    .await
    .unwrap();

    // An ordinary repository needs no Git LFS request at all.
    let ordinary = Uuid::new_v4();
    let plain = root.with_file_name("lfs-ordinary-seed");
    std::fs::create_dir(&plain).unwrap();
    git(&plain, &["init", "--quiet", "-b", "main"]).await;
    std::fs::write(plain.join("readme"), b"no tracked assets\n").unwrap();
    git(&plain, &["add", "."]).await;
    git(&plain, &["commit", "--quiet", "-m", "plain"]).await;
    rpc(
        &socket,
        ordinary,
        "repo.register",
        json!({"identity":"lfs-cold-start/ordinary",
        "mode":"central","remote_url":plain,"allow_file_transport":true,
        "allowed_refs":["refs/heads/main"],"allowed_targets":["refs/heads/main"]}),
    )
    .await;
    let (head, ordinary_handle) = retain(&socket, ordinary, "refs/heads/main").await;
    prepare(
        &state,
        (ordinary, 1),
        &head,
        ordinary_handle,
        Uuid::new_v4(),
        main,
    )
    .await
    .unwrap();
    let requests = fetches(&root, ordinary, "observation") + fetches(&root, ordinary, "retention");
    assert_eq!(requests, 0);
    stop(&mut process).await;
    println!(
        "LFS_COLD_START primary={} sibling={} child={} head={} sibling_head={} child_head={} sha256={} size={} blob={} upstream_fetches={cold:?} revision2={} approved={} unpublished={unpublished}",
        f.primary,
        f.sibling.1,
        f.child.1,
        f.history[2],
        f.sibling_head,
        f.child_head,
        f.sha256,
        f.asset.len(),
        blob,
        f.history[1],
        f.approved,
    );
    for cause in causes {
        println!("LFS_COLD_START_REFUSAL {cause}");
    }
}

/// The branch must be independently readable before any PR or protected merge.
/// A denied LFS upload cannot create it; losing the first successful push's
/// reply and restarting aq-git must reconcile the same operation, without a
/// second publication. Protected CI supplies the real Git/LFS/HTTPS peers.
#[tokio::test]
#[ignore = "qualification requires the pinned aq-git, Git, Git LFS and its HTTPS fixture"]
async fn lfs_first_branch_publication_uploads_reverted_history_before_ref_and_recovers_lost_reply()
{
    use aq_delivery::commands::{
        CheckpointCandidate, GitPort, GitTarget, RefPublication, SocketGit,
    };
    let Fixture {
        case,
        mut process,
        socket,
        root,
        git: wrapper,
        remotes,
        facts: f,
    } = setup().await;
    let state = &case.env.env.state;
    let repo = (f.primary, 1);
    let second = retain(&socket, f.primary, "refs/heads/revision").await.1;
    for (head, handle, reference) in [
        (&f.history[2], f.main_handle, "refs/heads/main"),
        (&f.history[1], second, "refs/heads/revision"),
    ] {
        aq_server::test_support::lfs_prepare(
            state,
            repo,
            head,
            handle,
            Uuid::new_v4(),
            Some(reference),
        )
        .await
        .unwrap();
    }
    // Remove upstream bytes after custody: only the central publisher can
    // supply them now, including revision 2 which is absent from the tip.
    for bytes in [&f.asset, &f.revised] {
        std::fs::remove_file(
            remotes
                .primary
                .dir
                .join("assets")
                .join(Digest::of(bytes).as_str()),
        )
        .unwrap();
    }
    // aq-git uploads only for commits newly reachable from the published
    // branch, excluding the upstream main. Upstream main therefore must not
    // already hold the asset history: point it at the unrelated approved
    // commit, so the asset, revision 2 and its revert are all new upstream.
    git(
        &remotes.primary.dir.join("repo.git"),
        &["update-ref", "refs/heads/main", &f.approved],
    )
    .await;
    let candidate = rpc(&socket, f.primary, "candidate.create", json!({
        "base":{"algorithm":"sha1","hex":f.history[0]},
        "sources":[{"oid":{"algorithm":"sha1","hex":f.history[2]},"retention_handle":f.main_handle}],
        "merge_profile":"git-ort-v1","commit":{"name":"Fixture","email":"fixture@example.test","message":"publish asset history"}
    })).await;
    assert_eq!(candidate["state"], "ready");
    let id: Uuid = serde_json::from_value(candidate["candidate_id"].clone()).unwrap();
    let head = candidate["candidate"]["hex"].as_str().unwrap();
    let target = GitTarget {
        repository_id: f.primary,
        binding_generation: 1,
    };
    let task = case.env.lineage.task_id;
    let branch = aq_delivery::commands::task_branch(task);
    let operation = Uuid::new_v4();
    let central = SocketGit::new(&socket);
    let pinned = CheckpointCandidate { id, head };
    // Deny only the upstream object upload. Git access stays valid, so aq-git
    // keeps the refused publication pending for replay under the same
    // operation (a Git authentication failure would be terminal instead).
    remotes.primary.mode("upload-denied");
    let denied = central
        .publish_checkpoint(operation, &target, &branch, None, pinned)
        .await
        .expect_err("a denied LFS upload must refuse the publication");
    assert_eq!(denied.code, "lfs_remote_denied", "{denied:?}");
    let remote_git = remotes.primary.dir.join("repo.git");
    git(&remote_git, &["config", "core.logAllRefUpdates", "true"]).await;
    let absent = tokio::process::Command::new(&wrapper)
        .current_dir(&remote_git)
        .args(["show-ref", "--verify", "--quiet", &branch])
        .status()
        .await
        .unwrap();
    assert!(!absent.success(), "denied upload created the task branch");
    remotes.primary.mode("available");

    // Forward the actual successful request to aq-git, consume its reply,
    // then close without acknowledging it to the server's normal Git port.
    let proxy = case.env.env._dir.path().join("lost-publication.sock");
    let listener = tokio::net::UnixListener::bind(&proxy).unwrap();
    let upstream = socket.clone();
    let lost = tokio::spawn(async move {
        let (downstream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(downstream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let mut peer = BufReader::new(tokio::net::UnixStream::connect(upstream).await.unwrap());
        peer.get_mut().write_all(line.as_bytes()).await.unwrap();
        let mut reply = String::new();
        peer.read_line(&mut reply).await.unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["result"]["outcome"], "applied");
        // Drop downstream with the real reply retained only by aq-git.
    });
    assert!(
        SocketGit::new(proxy)
            .publish_checkpoint(operation, &target, &branch, None, pinned)
            .await
            .is_err()
    );
    lost.await.unwrap();
    assert_eq!(git(&remote_git, &["rev-parse", &branch]).await, head);
    for bytes in [&f.asset, &f.revised] {
        let digest = Digest::of(bytes);
        let published =
            std::fs::read(remotes.primary.dir.join("assets").join(digest.as_str())).unwrap();
        assert!(published == *bytes);
        assert_eq!(Digest::of(&published), digest);
    }
    stop(&mut process).await;
    process = serve(&root, &socket, &wrapper).await;
    let central = SocketGit::new(&socket);
    let proof = central
        .inspect_checkpoint_publication(operation, &target, &branch, None, pinned)
        .await
        .unwrap();
    assert_eq!(proof["published"], true);
    assert!(
        matches!(central.publish_checkpoint(operation, &target, &branch, None, pinned).await.unwrap(), RefPublication::Published { head: seen } if seen == head)
    );

    let updates = git(&remote_git, &["reflog", "show", "--format=%H", &branch]).await;
    assert_eq!(
        updates.lines().collect::<Vec<_>>(),
        [head],
        "branch updated more than once"
    );

    // A clean PR-head checkout has neither central nor worker object caches.
    // It uses the real official LFS filter and only this fixture's authority.
    let fresh = case.env.env._dir.path().join("fresh-pr-head");
    let lfs = wrapper.with_file_name("git-lfs");
    let access = std::fs::read_to_string(remotes.primary.dir.join("token")).unwrap();
    let cloned = tokio::process::Command::new(&wrapper)
        .env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", wrapper.parent().unwrap().display()),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_COUNT", "1")
        // Scoped to the remote: the signed object origin refuses any
        // request that carries the repository credential.
        .env(
            "GIT_CONFIG_KEY_0",
            format!("http.{}.extraHeader", remotes.primary.url()),
        )
        .env(
            "GIT_CONFIG_VALUE_0",
            // The fixture accepts the token as GitHub-style Basic access.
            format!(
                "Authorization: Basic {}",
                base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    format!("x-access-token:{}", access.trim()),
                )
            ),
        )
        .args([
            "-c",
            &format!("filter.lfs.process={} filter-process", lfs.display()),
            "-c",
            "filter.lfs.required=true",
            "clone",
            "--quiet",
            "--branch",
            &format!("aq/{task}"),
            &remotes.primary.url(),
        ])
        .arg(&fresh)
        .output()
        .await
        .unwrap();
    assert!(
        cloned.status.success(),
        "fresh PR-head Git LFS checkout failed: {}",
        String::from_utf8_lossy(&cloned.stderr)
    );
    let bytes = std::fs::read(fresh.join(ASSET)).unwrap();
    assert!(bytes == f.asset);
    assert_eq!(Digest::of(&bytes).as_str(), f.sha256);
    let pointer = git(&fresh, &["show", &format!("HEAD:{ASSET}")]).await;
    assert_eq!(format!("{pointer}\n"), native_offer::lfs_pointer(&bytes));
    stop(&mut process).await;
}
