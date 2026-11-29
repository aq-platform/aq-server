//! Real tmux and PostgreSQL; all policy clocks are explicit and waits observe
//! durable conditions. The test identity does not exercise the production UID.
use aq_session_protocol::Digest;
use aq_supervisor_host::{
    service::{NativeInstallation, ServiceConfig},
    session::Controller,
};
use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt, path::PathBuf};
use uuid::Uuid;

struct Fixture {
    _db: aq_server::test_support::TestDb,
    root: tempfile::TempDir,
    pool: sqlx::PgPool,
    config: ServiceConfig,
    /// The server's versioned login store, for a Codex supervisor.
    login: Option<Logins>,
}

/// A fake of the server's versioned login store behind `/v1/supervisor/login`.
#[derive(Default)]
struct LoginStore {
    version: i64,
    bytes: Vec<u8>,
    leases: usize,
    /// Each write-back: its base version and bytes.
    posts: Vec<(i64, Vec<u8>)>,
}
type Logins = std::sync::Arc<std::sync::Mutex<LoginStore>>;

async fn login_server(store: Logins) -> String {
    use axum::{
        Json,
        body::Bytes,
        extract::{Query, State},
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
    };
    fn session(headers: &HeaderMap) -> bool {
        headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("Bearer aqsv1_"))
    }
    let lease = |State(s): State<Logins>, headers: HeaderMap| async move {
        if !session(&headers) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let mut s = s.lock().unwrap();
        s.leases += 1;
        (
            [("aq-material-version", s.version.to_string())],
            s.bytes.clone(),
        )
            .into_response()
    };
    let refresh = |State(s): State<Logins>,
                   headers: HeaderMap,
                   Query(q): Query<std::collections::HashMap<String, String>>,
                   body: Bytes| async move {
        if !session(&headers) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let mut s = s.lock().unwrap();
        let base: i64 = q["base_version"].parse().unwrap();
        s.posts.push((base, body.to_vec()));
        if base != s.version {
            let current = json!({"accepted":false,"version":s.version,"replayed":false});
            return (StatusCode::CONFLICT, Json(current)).into_response();
        }
        s.version += 1;
        s.bytes = body.to_vec();
        Json(json!({"accepted":true,"version":s.version,"replayed":false})).into_response()
    };
    let app = axum::Router::new()
        .route("/v1/supervisor/login", post(lease))
        .route("/v1/supervisor/login/refresh", post(refresh))
        .with_state(store);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

/// Runtime construction keeps even synthetic authentication material out of
/// source literals.
fn chatgpt_login() -> Vec<u8> {
    json!({"auth_mode":"chatgpt","tokens":{"id_token":Uuid::new_v4().to_string(),"access_token":Uuid::new_v4().to_string(),"refresh_token":Uuid::new_v4().to_string(),"account_id":"fixture"}}).to_string().into_bytes()
}
impl Fixture {
    async fn new(harness: &str) -> Self {
        let db = aq_server::test_support::TestDb::create().await;
        drop(db.store().await);
        let pool = db.pool().await;
        let owner = Uuid::new_v4();
        sqlx::query("INSERT INTO users(id,email,role,created_at) VALUES($1,'session-owner@localhost','owner',now())").bind(owner).execute(&pool).await.unwrap();
        if harness == "codex" {
            let kind = aq_profiles::roles::Kind::Intelligence;
            let mut document = aq_role_settings::get(&pool, kind, "standard-medium")
                .await
                .unwrap()
                .unwrap();
            document
                .markdown
                .push_str("\n| openai | gpt-6 | high | codex |\n");
            aq_role_settings::save(
                aq_role_settings::Writer::new(&pool, owner, 0)
                    .edit(document.revision, Uuid::new_v4()),
                kind,
                &document.id,
                &document.markdown,
            )
            .await
            .unwrap();
        }
        let snapshot = aq_role_settings::active_snapshot(&pool)
            .await
            .unwrap()
            .unwrap()
            .snapshot;
        let (level, candidate) = snapshot
            .intelligence_profiles()
            .find_map(|level| {
                level
                    .candidates
                    .iter()
                    .find(|c| c.harnesses.iter().any(|h| h == harness))
                    .map(|c| (level, c))
            })
            .unwrap();
        let profile = json!({"profile_id":level.id,"candidate_id":candidate.derived_id(),"provider":candidate.provider,"model":candidate.model,"reasoning":candidate.reasoning,"harness":harness});
        let id: Uuid = sqlx::query_scalar("UPDATE supervisor_controls c SET enabled=true,approved_by=$1,revision=1,profile=$2 FROM supervisor_conversation_ids i WHERE c.conversation_id=i.conversation_id AND i.project_id IS NULL RETURNING c.conversation_id")
            .bind(owner).bind(profile).fetch_one(&pool).await.unwrap();
        sqlx::raw_sql("CREATE TABLE phase_log(phase TEXT); CREATE FUNCTION log_phase() RETURNS TRIGGER LANGUAGE plpgsql AS $$ BEGIN INSERT INTO phase_log VALUES(NEW.phase); RETURN NEW; END $$; CREATE TRIGGER log_phase AFTER INSERT OR UPDATE ON supervisor_sessions FOR EACH ROW EXECUTE FUNCTION log_phase();").execute(&pool).await.unwrap();
        let root = tempfile::Builder::new()
            .prefix("aq-p3-")
            .tempdir_in("/tmp")
            .unwrap();
        for name in ["host", "homes", "workspace"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        let native = root.path().join("fake-cli");
        std::fs::write(&native, include_bytes!("../fixtures/fake-cli.sh")).unwrap();
        std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o700)).unwrap();
        let digest = Digest::of(&std::fs::read(&native).unwrap());
        let secret = root.path().join("login");
        // Claude accepts an arbitrary one-line fixture token; a Codex login is
        // leased from the server's store, not a file.
        std::fs::write(&secret, Uuid::new_v4().to_string()).unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let login = (harness == "codex").then(|| {
            std::sync::Arc::new(std::sync::Mutex::new(LoginStore {
                version: 3,
                bytes: chatgpt_login(),
                ..Default::default()
            }))
        });
        let server_origin = match &login {
            Some(store) => login_server(store.clone()).await,
            None => "http://127.0.0.1:1".into(),
        };
        let config = ServiceConfig {
            database_url: "postgres://unused/test".into(),
            conversation_id: id,
            authority_id: Uuid::new_v4(),
            root: root.path().join("host"),
            workspace: root.path().join("workspace"),
            homes: root.path().join("homes"),
            helper: "/bin/true".into(),
            tmux: "/usr/bin/tmux".into(),
            tmux_version: "fixture".into(),
            native: (harness == "codex").then(|| native.clone()),
            native_digest: (harness == "codex").then(|| digest.clone()),
            image_digest: format!("sha256:{}", Digest::of(b"fixture").as_str()),
            secret_file: None,
            claude: (harness == "claude").then_some(NativeInstallation {
                native,
                native_digest: digest,
                secret_file: secret,
            }),
            server_origin,
            automatic_turn_retries: 1,
        };
        Self {
            _db: db,
            root,
            pool,
            config,
            login,
        }
    }
    fn controller(&self) -> Controller {
        Controller::new(self.config.clone(), self.pool.clone())
            .unwrap()
            .with_launcher(PathBuf::from(env!("CARGO_BIN_EXE_aq-supervisor-host")))
    }
    fn state(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.config.root.join("session.json")).unwrap())
            .unwrap()
    }
    fn home(&self) -> PathBuf {
        self.config
            .homes
            .join(self.state()["home"].as_str().unwrap())
    }
    async fn phase(&self) -> String {
        sqlx::query_scalar("SELECT phase FROM supervisor_sessions WHERE conversation_id=$1")
            .bind(self.config.conversation_id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    async fn input(&self, line: &str) {
        let state = self.state();
        let session = aq_manual_session::Session::adopt(
            aq_manual_session::Tmux::local(&self.config.tmux, &self.config.root.join("tmux.sock")),
            "aq-supervisor",
            Uuid::parse_str(state["instance"].as_str().unwrap()).unwrap(),
            &self.home().join("stop.json"),
        )
        .await
        .unwrap();
        session
            .type_line(Uuid::new_v4(), &self.config.root, line)
            .await
            .unwrap();
    }
    async fn wait_input(&self, text: &str) {
        loop {
            if std::fs::read_to_string(self.home().join("inputs.log"))
                .is_ok_and(|s| s.lines().any(|s| s == text))
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    }
    async fn wait_idle(&self) {
        loop {
            if self.home().join("stop.json").exists() {
                return;
            }
            tokio::task::yield_now().await;
        }
    }
    async fn wait_dead(&self) {
        loop {
            let output = tokio::process::Command::new(&self.config.tmux)
                .arg("-S")
                .arg(self.config.root.join("tmux.sock"))
                .args([
                    "display-message",
                    "-p",
                    "-t",
                    "aq-supervisor",
                    "#{pane_dead}",
                ])
                .output()
                .await
                .unwrap();
            if output.status.success() && output.stdout == b"1\n" {
                return;
            }
            tokio::task::yield_now().await;
        }
    }
    async fn stop(&self, controller: &mut Controller, now: u64) {
        if !controller.stop(now).await.unwrap() {
            self.wait_dead().await;
            while !controller.stop(now).await.unwrap() {
                tokio::task::yield_now().await;
            }
        }
        assert!(controller.stop_proven().await.unwrap());
        assert_eq!(self.phase().await, "stopped");
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::process::Command::new(&self.config.tmux)
            .arg("-S")
            .arg(self.config.root.join("tmux.sock"))
            .arg("kill-server")
            .output();
        // Keep the fixture root alive until after killing the dedicated server.
        let _ = self.root.path();
    }
}

#[tokio::test]
async fn starts_adopts_many_inputs_and_resumes_a_crashed_cli() {
    let f = Fixture::new("claude").await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_input("Start: read your notes file, then run aq message inbox.")
        .await;
    f.wait_idle().await;
    c.step(1001).await.unwrap();
    let phases: Vec<String> = sqlx::query_scalar("SELECT phase FROM phase_log")
        .fetch_all(&f.pool)
        .await
        .unwrap();
    assert_eq!(phases.first().unwrap(), "starting");
    assert_eq!(f.phase().await, "running");
    // Keep the health projection independent of the machine's wall clock.
    sqlx::query("UPDATE supervisor_sessions SET heartbeat_at_ms=$2 WHERE conversation_id=$1")
        .bind(f.config.conversation_id)
        .bind(i64::MAX)
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(aq_supervisor_control::connected(&f.pool, f.config.conversation_id).await);
    let pid = std::fs::read_to_string(f.home().join("pid")).unwrap();
    drop(c);
    let mut c = f.controller();
    c.step(1002).await.unwrap();
    assert_eq!(std::fs::read_to_string(f.home().join("pid")).unwrap(), pid);
    assert_eq!(
        std::fs::read_to_string(f.home().join("inputs.log"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    for line in ["one", "two", "literal ; $(text)"] {
        f.input(line).await;
        f.wait_input(line).await;
        f.wait_idle().await;
        c.step(1003).await.unwrap();
    }
    let cli = f.state()["cli_id"].as_str().unwrap().to_owned();
    f.input("CRASH").await;
    f.wait_dead().await;
    c.step(1004).await.unwrap();
    f.wait_idle().await;
    assert!(
        std::fs::read_to_string(f.home().join("argv.log"))
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .contains(&format!("--resume {cli}"))
    );
    assert_eq!(f.state()["restarts"], 1);
    f.stop(&mut c, 1005).await;
    assert!(
        std::fs::read_to_string(f.home().join("inputs.log"))
            .unwrap()
            .lines()
            .any(|l| l == "/exit")
    );
}

#[tokio::test]
async fn crashloop_guard_is_cleared_by_owner_control_revision() {
    let f = Fixture::new("claude").await;
    std::fs::write(f.config.workspace.join("no-idle"), "").unwrap();
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    for now in 1001..=1003 {
        f.wait_input("Start: read your notes file, then run aq message inbox.")
            .await;
        f.input("CRASH").await;
        f.wait_dead().await;
        c.step(now).await.unwrap();
    }
    assert_eq!(f.phase().await, "crashlooping");
    let launches = std::fs::read_to_string(f.home().join("argv.log"))
        .unwrap()
        .lines()
        .count();
    c.step(1004).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(f.home().join("argv.log"))
            .unwrap()
            .lines()
            .count(),
        launches
    );
    sqlx::query("UPDATE supervisor_controls SET revision=revision+1 WHERE conversation_id=$1")
        .bind(f.config.conversation_id)
        .execute(&f.pool)
        .await
        .unwrap();
    c.step(1005).await.unwrap();
    c.step(1006).await.unwrap();
    assert_eq!(f.phase().await, "running");
    f.stop(&mut c, 1007).await;
}

#[tokio::test]
async fn credentials_renew_atomically_expire_and_revoke_at_stop() {
    let f = Fixture::new("claude").await;
    let owner: Uuid =
        sqlx::query_scalar("SELECT approved_by FROM supervisor_controls WHERE conversation_id=$1")
            .bind(f.config.conversation_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let mut changed = aq_role_settings::supervisor::SupervisorLimits {
        credential_ttl_ms: 4000,
        ..Default::default()
    };
    aq_role_settings::save_supervisor_limits(
        aq_role_settings::Writer::new(&f.pool, owner, 1000).edit(0, Uuid::new_v4()),
        &changed,
    )
    .await
    .unwrap();
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    let path = f.config.root.join("session/supervisor.credential");
    let before = std::fs::read_to_string(&path).unwrap();
    let (limits, limits_revision) = aq_role_settings::supervisor_limits(&f.pool).await.unwrap();
    let half = 1000 + limits.credential_ttl_ms / 2 + 1;
    changed.credential_ttl_ms = 8000;
    aq_role_settings::save_supervisor_limits(
        aq_role_settings::Writer::new(&f.pool, owner, half as i64)
            .edit(limits_revision, Uuid::new_v4()),
        &changed,
    )
    .await
    .unwrap();
    c.step(half).await.unwrap();
    assert_eq!(
        f.state()["expires"],
        half + 8000,
        "owner edits apply without a deploy"
    );
    let after = std::fs::read_to_string(&path).unwrap();
    assert_ne!(before, after);
    assert_eq!(
        after,
        std::fs::read_to_string(f.home().join("supervisor.credential")).unwrap()
    );
    assert!(
        aq_supervisor_control::authority::authenticate(&f.pool, &before, "owner", half)
            .await
            .is_ok()
    );
    assert!(
        aq_supervisor_control::authority::authenticate(
            &f.pool,
            &before,
            "owner",
            1000 + limits.credential_ttl_ms
        )
        .await
        .is_err()
    );
    assert!(
        aq_supervisor_control::authority::authenticate(&f.pool, &after, "owner", half)
            .await
            .is_ok()
    );
    f.stop(&mut c, half + 1).await;
    assert!(
        aq_supervisor_control::authority::authenticate(&f.pool, &after, "owner", half + 2)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn database_error_preserves_phase_and_next_step_recovers() {
    let f = Fixture::new("claude").await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    let refused = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(50))
        .connect_lazy("postgres://unused@127.0.0.1:1/unavailable")
        .unwrap();
    c.set_pool_for_testing(refused);
    assert!(c.step(1001).await.is_err());
    assert_eq!(f.phase().await, "running");
    c.set_pool_for_testing(f.pool.clone());
    c.step(1002).await.unwrap();
    assert_eq!(f.phase().await, "running");
    f.stop(&mut c, 1003).await;
}

#[tokio::test]
async fn supervisors_have_capacity_separate_from_worker_cells() {
    let f = Fixture::new("claude").await;
    let profile: Value =
        sqlx::query_scalar("SELECT profile FROM supervisor_controls WHERE conversation_id=$1")
            .bind(f.config.conversation_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("UPDATE swarm_settings SET limits=$1,normal=$2 WHERE singleton")
        .bind(json!({"supervisor_capacity":1})).bind(json!([{"provider":profile["provider"],"intelligence_class":profile["profile_id"],"limit":1}])).execute(&f.pool).await.unwrap();
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        aq_swarm_settings::admission::supervisor_check(
            &mut tx,
            profile["provider"].as_str().unwrap()
        )
        .await
        .unwrap()
        .is_some()
    );
    let cell = aq_swarm_settings::admission::pinned_cell(&profile).unwrap();
    assert!(
        aq_swarm_settings::admission::check(&mut tx, Some(&cell))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        aq_swarm_settings::admission::counts(&mut tx)
            .await
            .unwrap()
            .iter()
            .all(|c| c.running == 0)
    );
    tx.rollback().await.unwrap();
    let owner: Uuid =
        sqlx::query_scalar("SELECT approved_by FROM supervisor_controls WHERE conversation_id=$1")
            .bind(f.config.conversation_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let revision: String =
        sqlx::query_scalar("SELECT revision::TEXT FROM swarm_settings WHERE singleton")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let request = serde_json::from_value(json!({"operation_id":Uuid::new_v4(),"expected_revision":revision,"supervisor_capacity":0,"supervisor_provider":{"provider":profile["provider"],"limit":1}})).unwrap();
    let saved = aq_swarm_settings::set_limits(&f.pool, owner, request)
        .await
        .unwrap();
    assert_eq!(
        saved.settings.limits.supervisor_provider_limits[0].limit,
        Some(1)
    );
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        aq_swarm_settings::admission::supervisor_check(
            &mut tx,
            profile["provider"].as_str().unwrap()
        )
        .await
        .unwrap()
        .is_some(),
        "the supervisor provider's own capacity applies even with its total guard off"
    );
    tx.rollback().await.unwrap();
    f.stop(&mut c, 1001).await;
}

#[tokio::test]
async fn changed_claude_login_waits_for_idle_then_resumes() {
    let f = Fixture::new("claude").await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    c.step(1001).await.unwrap();
    std::fs::write(f.config.workspace.join("no-idle"), "").unwrap();
    f.input("busy").await;
    f.wait_input("busy").await;
    let before = std::fs::read_to_string(f.home().join("pid")).unwrap();
    std::fs::write(
        &f.config.claude.as_ref().unwrap().secret_file,
        Uuid::new_v4().to_string(),
    )
    .unwrap();
    c.step(1002).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(f.home().join("pid")).unwrap(),
        before
    );
    std::fs::remove_file(f.config.workspace.join("no-idle")).unwrap();
    f.input("done").await;
    f.wait_idle().await;
    c.step(1003).await.unwrap();
    f.wait_idle().await;
    assert!(
        std::fs::read_to_string(f.home().join("argv.log"))
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .contains("--resume")
    );
    assert_ne!(
        std::fs::read_to_string(f.home().join("pid")).unwrap(),
        before
    );
    f.stop(&mut c, 1004).await;
}

#[tokio::test]
async fn codex_resumes_the_id_written_by_the_cli() {
    let f = Fixture::new("codex").await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    c.step(1001).await.unwrap();
    let actual: Value =
        serde_json::from_slice(&std::fs::read(f.home().join("sessions/current.jsonl")).unwrap())
            .unwrap();
    assert_eq!(f.state()["cli_id"], actual["payload"]["id"]);
    f.input("CRASH").await;
    f.wait_dead().await;
    c.step(1002).await.unwrap();
    f.wait_idle().await;
    let args = std::fs::read_to_string(f.home().join("argv.log")).unwrap();
    assert!(args.lines().last().unwrap().contains(&format!(
        "resume {}",
        actual["payload"]["id"].as_str().unwrap()
    )));
    assert!(args.lines().last().unwrap().contains("notify="));
    assert!(!args.lines().last().unwrap().contains("--ephemeral"));
    f.stop(&mut c, 1003).await;
}

#[tokio::test]
async fn failed_resume_falls_back_to_a_fresh_cli_session() {
    let f = Fixture::new("claude").await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    c.step(1001).await.unwrap();
    let prior = f.state()["cli_id"].as_str().unwrap().to_owned();
    std::fs::write(f.config.workspace.join("fail-resume"), "").unwrap();
    f.input("CRASH").await;
    f.wait_dead().await;
    c.step(1002).await.unwrap();
    f.wait_dead().await;
    c.step(1003).await.unwrap();
    f.wait_idle().await;
    assert_ne!(f.state()["cli_id"], prior);
    let args = std::fs::read_to_string(f.home().join("argv.log")).unwrap();
    assert!(args.lines().last().unwrap().contains("--session-id"));
    assert!(!args.lines().last().unwrap().contains("--resume"));
    f.stop(&mut c, 1004).await;
}

#[tokio::test]
async fn codex_login_is_leased_written_back_once_and_renewed_at_idle() {
    let f = Fixture::new("codex").await;
    let store = f.login.clone().unwrap();
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    c.step(1001).await.unwrap();
    let auth = f.home().join("auth.json");
    let leased = store.lock().unwrap().bytes.clone();
    assert_eq!(std::fs::read(&auth).unwrap(), leased);
    assert_eq!(store.lock().unwrap().leases, 1);
    // Codex refreshes its private copy: posted once, based on the leased version.
    let refreshed = chatgpt_login();
    std::fs::write(&auth, &refreshed).unwrap();
    c.step(1002).await.unwrap();
    c.step(1003).await.unwrap();
    assert_eq!(store.lock().unwrap().posts, vec![(3, refreshed)]);
    assert_eq!(store.lock().unwrap().version, 4);
    // A task attempt of the same login stores a newer version while the
    // supervisor is busy and refreshes its own copy: the write-back is a 409.
    let newest = chatgpt_login();
    {
        let mut s = store.lock().unwrap();
        s.version = 9;
        s.bytes = newest.clone();
    }
    std::fs::write(f.config.workspace.join("no-idle"), "").unwrap();
    f.input("busy").await;
    f.wait_input("busy").await;
    let pid = std::fs::read_to_string(f.home().join("pid")).unwrap();
    let lost = chatgpt_login();
    std::fs::write(&auth, &lost).unwrap();
    c.step(1004).await.unwrap();
    c.step(1005).await.unwrap();
    assert_eq!(store.lock().unwrap().posts.len(), 2);
    assert_eq!(store.lock().unwrap().posts[1], (4, lost));
    assert_eq!(f.state()["codex_login"]["superseded"], true);
    assert_eq!(
        std::fs::read_to_string(f.home().join("pid")).unwrap(),
        pid,
        "no restart while the CLI is busy"
    );
    // At the next idle point the CLI resumes on the store's newest login.
    std::fs::remove_file(f.config.workspace.join("no-idle")).unwrap();
    f.input("done").await;
    f.wait_idle().await;
    c.step(1006).await.unwrap();
    f.wait_idle().await;
    let args = std::fs::read_to_string(f.home().join("argv.log")).unwrap();
    assert!(args.lines().last().unwrap().contains(" resume "));
    assert_ne!(std::fs::read_to_string(f.home().join("pid")).unwrap(), pid);
    assert_eq!(std::fs::read(&auth).unwrap(), newest);
    assert_eq!(f.state()["codex_login"]["version"], 9);
    assert_eq!(f.state()["codex_login"]["superseded"], false);
    assert_eq!(store.lock().unwrap().leases, 2);
    f.stop(&mut c, 1007).await;
    assert_eq!(store.lock().unwrap().posts.len(), 2, "nothing new to post");
    assert!(!auth.exists(), "stop removes the private copy");
}
