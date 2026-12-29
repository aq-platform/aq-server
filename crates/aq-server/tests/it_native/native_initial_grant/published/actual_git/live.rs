use super::*;
use crate::common::{roles, selection};
use std::{fs, os::unix::fs::OpenOptionsExt, path::PathBuf, time::Duration};
fn save(path: &Path, b: &[u8]) {
    use std::io::Write;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(b)
        .unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 5)]
#[ignore = "real local game qualification only"]
async fn enrolled_live_game() {
    Box::pin(trial()).await;
}
async fn trial() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("aq_refusal=warn,aq_server::profiled_execution=debug")
        .with_ansi(false)
        .try_init();
    let s = PathBuf::from(std::env::var("S").unwrap()).join("scripts/live-game-trial");
    let w = PathBuf::from(std::env::var("W").unwrap()).join("target/debug/aq-worker");
    let r = PathBuf::from(std::env::var("AQ4_ROOT").unwrap());
    assert!(r.canonicalize().unwrap() == r && r.to_str().unwrap().starts_with("/tmp/aq4."));
    assert!(
        std::env::var("DATABASE_URL")
            .unwrap()
            .split_once("://")
            .unwrap()
            .1
            .split('/')
            .next()
            .unwrap()
            .rsplit('@')
            .next()
            .unwrap()
            .starts_with("127.0.0.1:"),
        "loopback qualification database only"
    );
    assert!(r.join("material").is_file());
    let mut a = setup_source_project(
        false,
        None,
        Some(&fs::read_to_string(s.join("prompt")).unwrap()),
    )
    .await;
    let mut central = GitGuard(a.process);
    let case = &mut a.case;
    let (project, workspace, task) = (
        case.env.lineage.project_id,
        case.env.lineage.workspace_id,
        case.env.lineage.task_id,
    );
    let repo = case.env.frozen.project.binding.repository_id;
    let actor = case.env.actor;
    let env = &mut case.env.env;
    let node = env.node;
    let pool = env.pool.clone();
    assert_eq!(sqlx::query("UPDATE worker_settings SET max_agents=1,revision=revision+1 WHERE kind='node' AND id=$1").bind(node.to_string()).execute(&pool).await.unwrap().rows_affected(),1);
    let handle = env
        .state
        .config
        .profiled_execution
        .as_ref()
        .unwrap()
        .projects[0]
        .retention_handle;
    assert!(
        std::process::Command::new("python3")
            .arg("-B")
            .arg(s.join("gen.py"))
            .arg(&r)
            .args([
                project.to_string(),
                workspace.to_string(),
                repo.to_string(),
                node.to_string(),
                a.base.clone(),
                handle.to_string()
            ])
            .status()
            .unwrap()
            .success()
    );
    let b: Value = serde_json::from_slice(&fs::read(r.join("bundle")).unwrap()).unwrap();
    let mut cfg = (*env.state.config).clone();
    let profile: aq_server::profiled_execution::config::ProfiledConfig =
        serde_json::from_value(b["profiled"].clone()).unwrap();
    profile.validate().unwrap();
    cfg.profiled_execution = Some(Arc::new(profile));
    let i: aq_server::intelligence::config::IntelligenceConfig =
        serde_json::from_value(b["intelligence"].clone()).unwrap();
    selection::replace_startup_registry(&mut cfg, i.load().unwrap());
    use aq_server::terminal::{
        config::Loaded,
        protection::{KeyFile, Keyring, ProtectionConfig},
    };
    let mut key = [0u8; 32];
    std::io::Read::read_exact(&mut fs::File::open("/dev/urandom").unwrap(), &mut key).unwrap();
    let file = env._dir.path().join("terminal-key");
    save(&file, &key);
    cfg.terminals = Some(Arc::new(Loaded {
        keyring: Keyring::load(&ProtectionConfig {
            active_key_id: "game-test".into(),
            keys: vec![KeyFile {
                id: "game-test".into(),
                file,
            }],
        })
        .unwrap(),
        epoch_input: false,
        runtime_id: Uuid::new_v4(),
        runtime: Default::default(),
    }));
    cfg.result_media = Some(aq_result_media::config::MediaConfig {
        root: r.join("media"),
        storage_id: Uuid::new_v4(),
        uploads_enabled: true,
    });
    env.state.config = Arc::new(cfg);
    env.state.clock = Arc::new(chrono::Utc::now);
    aq_server::terminal::persistence::install(&env.state)
        .await
        .unwrap();
    env.app = aq_server::build_admin_router(env.state.clone());
    let setup = |path: &str, body: Value| {
        let path = path.to_owned();
        let app = env.app.clone();
        async move {
            let (status, v) = selection::call(&app, &path, Some(body), "owner@localhost").await;
            assert_eq!(status, 200, "{path} {v}");
            v
        }
    };
    setup("/api/intelligence/register", json!({})).await;
    let execution = "---\nid: sandbox\nname: Game\ndescription: Local trial.\nharnesses: [claude]\nenvironment: aq-workstation-godot-live-v1@8\nconfinement: container\n---\n## Credentials\n- claude: owner-claude-subscription\n\n## Limits\n- wall_time_ms: 360000\n- memory_bytes: 4294967296\n- cpu_millis: 2000\n- process_limit: 512\n- startup_context_bytes: 65536\n- max_output_tokens: 32000\n";
    roles::save(
        &pool,
        actor,
        aq_profiles::roles::Kind::Execution,
        "sandbox",
        execution,
    )
    .await;
    let level = roles::level(
        "standard-medium",
        &[("anthropic", "claude-opus-5-6", "default")],
    )
    .replace("gemini", "claude")
        + "\n## Selection\n- unknown_cost: allow_bounded\n- observation_max_age_ms: 30000\n";
    roles::save(
        &pool,
        actor,
        aq_profiles::roles::Kind::Intelligence,
        "standard-medium",
        &level,
    )
    .await;
    setup(
        &selection::path(),
        json!({"operation_id":Uuid::new_v4(),"expected_revision":2,"binding":b["binding"]}),
    )
    .await;
    aq_server::profiled_execution::policies::install(&env.state)
        .await
        .unwrap();
    let cred = &b["intelligence"]["credentials"][0]["credential"];
    let rev: i64 = sqlx::query_scalar("select revision from intelligence_registry where singleton")
        .fetch_one(&pool)
        .await
        .unwrap();
    eprintln!("registry {rev}");
    setup("/api/intelligence/observations",json!({"operation_id":Uuid::new_v4(),"expected_revision":rev,"sequence":100,"scope":{"credential_revision":1,"provider":"anthropic","credential_profile":cred["profile"],"account_reference":cred["account_reference"],"endpoint_reference":"claude-code","model":"claude-opus-5-6","node_id":null},"state":"available","ttl_ms":3600000,"cooldown_ms":0})).await;
    let req = json!([{"id":"fixture-png","policy_revision":"1","kind":"image","scenario":"gate","steps":[],"viewport":{"width_css":640,"height_css":360,"dpr_milli":1000},"environment":"milestone","count":1,"required":true,"applicability":"always","gate_binding":"delivery_playbook"}]);
    sqlx::query("INSERT INTO result_task_policies(project_id,task_id,revision,requirements) VALUES($1,$2,1,$3)").bind(project).bind(task).bind(req).execute(&pool).await.unwrap();
    let st = r.join("node/state");
    let sock = st.join("git.sock");
    let mut local = GitGuard(spawn_git(&st.join("git"), &sock).await);
    rpc(
        &sock,
        repo,
        "repo.register",
        json!({"identity":"native-real-git-fixture","mode":"worker","binding_generation":1}),
    )
    .await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let station = st.join("host/workstation.json");
    let policy = b["workstation"].clone();
    let app = aq_server::build_worker_router(env.state.clone()).layer(axum::middleware::from_fn(
        move |mut request: axum::extract::Request, next: axum::middleware::Next| {
            let station = station.clone();
            let mut policy = policy.clone();
            async move {
                let path = request.uri().path().to_string();
                if path == "/v1/worker/profiled/register" {
                    let (parts, body) = request.into_parts();
                    let bytes = body.collect().await.unwrap().to_bytes();
                    let v: Value = serde_json::from_slice(&bytes).unwrap();
                    policy["boot"] = v["identity"]["boot_id"].clone();
                    if policy["boot"].is_null() {
                        policy["boot"] = v["body"]["identity"]["boot_id"].clone();
                    }
                    eprintln!(
                        "boot {} register fields {:?}",
                        policy["boot"],
                        v.as_object().unwrap().keys()
                    );
                    if !station.exists() {
                        save(&station, &serde_json::to_vec(&policy).unwrap());
                    }
                    request = axum::http::Request::from_parts(parts, axum::body::Body::from(bytes));
                }
                let reply = next.run(request).await;
                if !path.ends_with("/control") || !reply.status().is_success() {
                    eprintln!("route {path} {}", reply.status());
                }
                reply
            }
        },
    ));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    save(
        &r.join("worker.toml"),
        format!(
            "server_url = \"http://{address}\"\nnode_id = \"{node}\"\ncredential = \"{}\"\n",
            env.credential
        )
        .as_bytes(),
    );
    eprintln!("ticket {task} node {node} base {}", a.base);
    let mut worker = tokio::process::Command::new(w)
        .arg("--config")
        .arg(r.join("worker.toml"))
        .arg("run-native")
        .arg("--local-play-trial")
        .arg("--native-config")
        .arg(r.join("node/config/native.json"))
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    for i in 0..235 {
        if let Some(status) = worker.try_wait().unwrap() {
            eprintln!("worker {status}");
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let counts:(i64,i64,i64,i64,i64)=sqlx::query_as("SELECT (select count(*) from profiled_launches),(select count(*) from profiled_started_receipts),(select count(*) from profiled_stopped_receipts),(select count(*) from profiled_result_reports),(select count(*) from source_transfers)").fetch_one(&pool).await.unwrap();
        eprintln!("counts {counts:?}");
        if i == 4 && counts.0 == 0 {
            let app =
                aq_server::agent_access::human::routes(&env.state).with_state(env.state.clone());
            let res = app
                .oneshot(
                    axum::http::Request::get(format!(
                        "/api/human/projects/{project}/tasks/{task}/work"
                    ))
                    .header("x-aq-dev-email", "owner@localhost")
                    .body(axum::body::Body::empty())
                    .unwrap(),
                )
                .await
                .unwrap();
            let v: Value =
                serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            eprintln!("readiness {}", v["data"]["readiness"]);
        }
        if i == 45 && counts.1 == 0 {
            shutdown_test_worker(&mut worker).await;
            break;
        }
    }
    server.abort();
    local.stop().await;
    let bytes: Vec<u8> = sqlx::query_scalar("select report_bytes from profiled_result_reports")
        .fetch_one(&pool)
        .await
        .unwrap();
    let report: Value = serde_json::from_slice(&bytes).unwrap();
    let attempt: Uuid = serde_json::from_value(report["binding"]["attempt_id"].clone()).unwrap();
    let report_id: Uuid = serde_json::from_value(report["report_id"].clone()).unwrap();
    eprintln!(
        "report {report_id} attempt {attempt} outcome {} retained {}",
        report["outcome"], report["source_receipt_ids"]
    );
    assert_eq!(report["outcome"], "success");
    let audit:Value=sqlx::query_scalar("select jsonb_build_object('task',e.task_id,'node',e.node_id,'attempt',e.attempt_id,'offer',e.offer_id,'grant',g.grant_id,'boot',g.boot_id,'grant_digest',g.receipt_digest,'accept_digest',g.accepted_receipt_digest,'manifest',l.manifest_digest,'harness',l.launch_manifest->'harness','model',l.launch_manifest#>'{model,model}','start',a.request_digest,'stop',z.request_digest,'report',r.report_id,'digest',r.report_digest,'transfer',s.transfer_id,'receipt',s.import_operation_id,'stop_proof',z.proof_digest,'checkpoint',s.manifest#>'{checkpoint,hex}') from execution_attempts e join profiled_launches l using(attempt_id) join profiled_phase_execution_grants g using(attempt_id) join profiled_started_receipts a using(attempt_id) join profiled_stopped_receipts z using(attempt_id) join profiled_result_reports r using(attempt_id) join source_transfers s using(attempt_id) where e.attempt_id=$1 and s.state='retained' and r.report_id=$2").bind(attempt).bind(report_id).fetch_one(&pool).await.unwrap();
    eprintln!("audit {audit}");
    assert!(audit["grant"].is_string());
    assert_eq!(audit["task"], json!(task));
    assert_eq!(audit["node"], json!(node));
    assert_eq!(audit["model"], "claude-opus-5-6");
    assert_eq!(
        audit["harness"]["environment"]["id"],
        "aq-workstation-godot-live-v1"
    );
    assert_eq!(report["source_receipt_ids"], json!([audit["receipt"]]));
    let path = format!(
        "/api/v1/results/{report_id}/revisions/{}",
        audit["digest"].as_str().unwrap()
    );
    let resp = env
        .app
        .clone()
        .oneshot(
            axum::http::Request::get(&path)
                .header("x-aq-dev-email", "owner@localhost")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let detail: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let presentation = &detail["data"]["presentation"];
    eprintln!(
        "media {} assessment {}",
        presentation["summary"], detail["data"]["assessment"]["evidence"]["satisfied"]
    );
    assert_eq!(
        presentation["media"][0]["variants"]["render"]["mime"],
        "image/png"
    );
    assert_eq!(detail["data"]["assessment"]["evidence"]["satisfied"], true);
    let media = &presentation["media"][0];
    assert_eq!(media["binding"]["attempt_id"], json!(attempt));
    assert_eq!(media["binding"]["task_id"], json!(task));
    assert_eq!(media["binding"]["report_id"], json!(report_id));
    assert_eq!(media["binding"]["report_revision"], audit["digest"]);
    let runtime = aq_server::result_media::runtime::Runtime::start(
        env.state.clone(),
        env.state.config.result_media.as_ref().unwrap(),
    )
    .await
    .unwrap();
    let owner = aq_server::build_admin_router_with_optional_owners(
        env.state.clone(),
        None,
        None,
        None,
        Some(runtime.clone()),
    );
    let uri = format!(
        "{}/media/{}/content?variant=render",
        path.replace("/api/v1/", "/api/human/"),
        media["artifact_id"].as_str().unwrap()
    );
    let request = axum::http::Request::get(uri)
        .header("x-aq-dev-email", "owner@localhost")
        .header("x-aq-request", "1")
        .body(axum::body::Body::empty())
        .unwrap();
    let reply = owner.oneshot(request).await.unwrap();
    assert_eq!(reply.status(), 200);
    assert_eq!(reply.headers()["content-type"], "image/png");
    let render = reply.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        aq_result_media::Digest::of(&render).as_str(),
        media["variants"]["render"]["digest"]
    );
    save(&r.join("render.png"), &render);
    runtime.shutdown().await.unwrap();
    let remote = a.seed.clone();
    let socket = a.socket.clone();
    let branch = task_branch(task);
    let svc = aq_delivery::DeliveryService::new(pool.clone(), &socket);
    use aq_server::profiled_execution::settlement::publication;
    let held = Box::pin(publication::deliver_then_settle(
        &env.state, &svc, report_id,
    ))
    .await
    .unwrap()
    .unwrap();
    eprintln!("settlement {:?} {:?}", held.disposition, held.reason);
    assert!(publication::awaits_delivery(&held));
    let context = || aq_delivery::OperationContext {
        operation_id: Uuid::new_v4(),
        repository_id: repo,
        binding_generation: 1,
    };
    let base = aq_worker_protocol::ObjectId {
        algorithm: aq_worker_protocol::ObjectAlgorithm::Sha1,
        hex: a.base.clone(),
    };
    let candidate = |id| aq_delivery::CandidateRequest {
        context: context(),
        base: base.clone(),
        source_receipts: vec![id],
        commit: aq_delivery::CommitMetadata {
            name: "Test".into(),
            email: "fixture@example.test".into(),
            message: "Fix gate collision".into(),
        },
        pin_update: None,
    };
    assert!(
        svc.create_candidate(candidate(Uuid::new_v4()))
            .await
            .is_err()
    );
    let request = candidate(serde_json::from_value(audit["receipt"].clone()).unwrap());
    let result = svc.create_candidate(request.clone()).await.unwrap();
    let head = &result
        .outcome
        .as_ref()
        .unwrap()
        .candidate
        .as_ref()
        .unwrap()
        .hex;
    let refusal = svc
        .deliver(
            &serde_json::from_value(b["binding"]["publication"].clone()).unwrap(),
            aq_delivery::DeliverRequest {
                context: context(),
                candidate_id: request.context.operation_id,
                expected_old: base.clone(),
            },
            &aq_delivery::UnconfiguredGitHub,
        )
        .await
        .unwrap();
    eprintln!("policy {refusal:?}");
    assert!(format!("{refusal:?}").contains("PullRequestUnsupported"));
    assert_eq!(git(&remote, &["rev-parse", &branch]).await, a.base);
    let publish = aq_delivery::PublishRequest {
        context: context(),
        candidate_id: request.context.operation_id,
        target: branch.clone(),
        expected_old: base.clone(),
    };
    let mut missing = publish.clone();
    missing.candidate_id = Uuid::new_v4();
    missing.context = context();
    assert!(matches!(
        svc.publish(missing).await,
        Err(aq_delivery::DeliveryError::InvalidInput(
            "candidate has no confirmed creation receipt"
        ))
    ));
    assert_eq!(git(&remote, &["rev-parse", &branch]).await, a.base);
    let applied = svc.publish(publish.clone()).await.unwrap();
    assert!(
        matches!(
            applied.outcome,
            Ok(aq_delivery::PublishResult::Applied { .. })
        ),
        "{applied:?}"
    );
    assert_eq!(svc.publish(publish.clone()).await.unwrap().raw, applied.raw);
    let target = DeliveryTarget {
        git: GitTarget {
            repository_id: repo,
            binding_generation: 1,
        },
        github: GitHubRepository {
            owner: "fixture".into(),
            name: "gate".into(),
        },
        default_branch: "main".into(),
    };
    let delivery = Delivery::new(
        Arc::new(SocketGit::new(&socket)),
        Arc::new(Forge(remote.clone())),
    );
    for _ in 0..2 {
        let Step::Done(done) = delivery
            .pull_request_open(
                &target,
                task,
                OpenPullRequest {
                    title: "Fix gate collision",
                    body: "Private Windows validation",
                    known_pr: None,
                    retired: &[],
                    draft: false,
                },
            )
            .await
        else {
            panic!("unexpected retry")
        };
        assert_eq!(done.outcome, "opened");
    }
    let pr: Value = serde_json::from_slice(&fs::read(remote.join("pr-1.json")).unwrap()).unwrap();
    assert_eq!(pr["pr"]["head_sha"], *head);

    assert_eq!(pr["pr"]["base_sha"], a.base);
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/main"]).await,
        a.base
    );
    git(
        &r,
        &[
            "clone",
            "--no-local",
            "-b",
            branch.strip_prefix("refs/heads/").unwrap(),
            remote.to_str().unwrap(),
            "fresh",
        ],
    )
    .await;
    let fresh = r.join("fresh");
    assert_eq!(git(&fresh, &["rev-parse", "HEAD"]).await, *head);
    assert_eq!(
        git(&fresh, &["diff", "--name-only", &a.base, "HEAD"]).await,
        "gate.gd"
    );
    assert_eq!(audit["checkpoint"], *head);
    let proof = json!({"audit":audit,"base":a.base,"summary":presentation["summary"],"media":presentation["media"][0],"hold":held.reason,"pr":pr,"candidate":request.context.operation_id,"publish":publish.context.operation_id,"missing_candidate_refused":true,"missing_source_refused":true,"result":"success","publication":"PullRequestUnsupported"});
    save(
        &r.join("receipt.json"),
        &serde_json::to_vec_pretty(&proof).unwrap(),
    );
    central.stop().await;
    eprintln!("verified {head}");
}
async fn shutdown_test_worker(w: &mut tokio::process::Child) {
    let pid = w.id().unwrap();
    std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .unwrap();
    w.wait().await.unwrap();
}
use aq_delivery::{
    GitHubAdapter, GitHubRepository, Mergeability, PullRequest, PullRequestState,
    commands::{
        Delivery, DeliveryTarget, GitTarget, OpenPullRequest, SocketGit, Step, task_branch,
    },
    github::GitHubResult,
};
struct Forge(PathBuf);
#[async_trait::async_trait]
impl GitHubAdapter for Forge {
    async fn open_or_find(
        &self,
        repo: &GitHubRepository,
        head: &str,
        base: &str,
        title: &str,
        _: &str,
    ) -> GitHubResult<PullRequest> {
        assert_eq!(repo.owner, "fixture");
        assert_eq!(base, "main");
        let head_sha = git(&self.0, &["rev-parse", &format!("refs/heads/{head}")]).await;
        let base_sha = git(&self.0, &["rev-parse", "refs/heads/main"]).await;
        assert_ne!(head_sha, base_sha);
        let pr = PullRequest {
            number: 1,
            url: "https://fixture.invalid/pull/1".into(),
            head_sha,
            base_sha,
            base_branch: base.to_owned(),
            state: PullRequestState::Open,
            mergeability: Mergeability::Unknown,
        };
        let file = self.0.join("pr-1.json");
        let record = json!({"head":head,"title":title,"pr":pr});
        if file.exists() {
            assert_eq!(
                serde_json::from_slice::<Value>(&fs::read(file).unwrap()).unwrap(),
                record
            );
        } else {
            fs::write(file, serde_json::to_vec(&record).unwrap()).unwrap();
        }
        Ok(pr)
    }
    async fn pull_request(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        unreachable!()
    }
    async fn checks(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: Option<&[String]>,
    ) -> GitHubResult<aq_delivery::Checks> {
        unreachable!()
    }
    async fn merge(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: aq_delivery::MergeMethod,
        _: &str,
        _: &str,
        _: aq_server::delivery::QueueWait<'_>,
    ) -> GitHubResult<aq_delivery::MergeOutcome> {
        unreachable!()
    }
    async fn close(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        unreachable!()
    }
    async fn delete_branch(
        &self,
        _: &GitHubRepository,
        _: &str,
    ) -> GitHubResult<aq_delivery::BranchDeletion> {
        unreachable!()
    }
}

// aq-git forks a serving engine. SIGKILL on the guard orphans the engine.
// Let the guard forward TERM, reap its descendants and release the state lock.
struct GitGuard(tokio::process::Child);
impl GitGuard {
    fn terminate(&mut self) -> std::io::Result<()> {
        use nix::{
            sys::signal::{Signal, kill},
            unistd::Pid,
        };
        if self.0.try_wait()?.is_none()
            && let Some(id) = self.0.id()
        {
            kill(Pid::from_raw(id as i32), Signal::SIGTERM)?;
        }
        Ok(())
    }
    async fn stop(&mut self) {
        self.terminate().unwrap();
        assert!(self.0.wait().await.unwrap().success());
    }
}
impl Drop for GitGuard {
    fn drop(&mut self) {
        if self.terminate().is_ok() {
            while let Ok(None) = self.0.try_wait() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}
#[tokio::test]
#[ignore = "requires pinned aq-git with the recovery guard"]
async fn local_git_guard_reaps_engine() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("git");
    let socket = dir.path().join("git.sock");
    let mut guard = GitGuard(spawn_git(&root, &socket).await);
    let pid = guard.0.id().unwrap();
    let children = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap();
    let engine = children.split_whitespace().next().expect("forked engine");
    let proc_path = PathBuf::from(format!("/proc/{engine}"));
    assert!(proc_path.exists());
    guard.stop().await;
    assert!(!proc_path.exists());
    drop(GitGuard(spawn_git(&root, &socket).await));
    assert!(tokio::net::UnixStream::connect(&socket).await.is_err());
}
