//! Real tmux and PostgreSQL; all policy clocks are explicit and waits observe
//! durable conditions. The test identity does not exercise the production UID.
#[path = "controller/stream.rs"]
mod stream;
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
        // Runtime construction keeps even synthetic authentication material out
        // of source literals. Claude accepts an arbitrary one-line fixture token.
        let login = if harness == "claude" {
            Uuid::new_v4().to_string()
        } else {
            json!({"auth_mode":"chatgpt","tokens":{"id_token":Uuid::new_v4().to_string(),"access_token":Uuid::new_v4().to_string(),"refresh_token":Uuid::new_v4().to_string(),"account_id":"fixture"}}).to_string()
        };
        std::fs::write(&secret, login).unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let config = ServiceConfig {
            database_url: "postgres://unused/test".into(),
            github_profiles: Default::default(),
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
            secret_file: (harness == "codex").then(|| secret.clone()),
            claude: (harness == "claude").then_some(NativeInstallation {
                native,
                native_digest: digest,
                secret_file: secret,
            }),
            server_origin: "http://127.0.0.1:1".into(),
        };
        Self {
            _db: db,
            root,
            pool,
            config,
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
    /// The fixture records a typed command the real container could not run
    /// before it records the input or its Stop, so every wait below fails on it.
    fn assert_runnable(&self) {
        if let Ok(refused) = std::fs::read_to_string(self.home().join("refused.log")) {
            panic!(
                "the fixture CLI refused (a command the container cannot run, or a blocking dialog): {refused}"
            );
        }
    }
    async fn wait_input(&self, text: &str) {
        loop {
            if std::fs::read_to_string(self.home().join("inputs.log"))
                .is_ok_and(|s| s.lines().any(|s| s == text))
            {
                return self.assert_runnable();
            }
            self.assert_runnable();
            tokio::task::yield_now().await;
        }
    }
    async fn wait_idle(&self) {
        loop {
            if self.home().join("stop.json").exists() {
                return self.assert_runnable();
            }
            self.assert_runnable();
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
/// A command line as the real supervisor container runs it, spelled out here
/// rather than shared with the controller.
fn tool(name: &str, params: Value) -> String {
    format!(
        "echo '{}' | /usr/local/bin/aq-supervisor-host tool {name}",
        json!({ "params": params })
    )
}
impl Fixture {
    fn inbox(&self, after: u128) -> String {
        let recipient =
            json!({"kind":"global_supervisor","conversation_id":self.config.conversation_id});
        tool(
            "message.inbox",
            json!({"recipient":recipient,"after":after.to_string(),"limit":32,"unread_only":true}),
        )
    }
    fn start_line(&self) -> String {
        format!(
            "Start: read your notes file, then list your inbox. Run: {}",
            self.inbox(0)
        )
    }
    fn renewed_line(&self, reason: &str) -> String {
        format!(
            "Renewed ({reason}). Read notes.md and the latest digest; list your inbox. Run: {}",
            self.inbox(0)
        )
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
    f.wait_input(&f.start_line()).await;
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

/// Claude Code asks about Bypass Permissions on every launch that does not
/// carry its skip setting, and takes typed input as the answer. A fresh start
/// and a crash resume both reach the start line with no key press.
#[tokio::test]
async fn first_start_and_resume_reach_the_start_line_without_a_key_press() {
    let f = Fixture::new("claude").await;
    std::fs::write(f.config.workspace.join("bypass-prompt"), "").unwrap();
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_input(&f.start_line()).await;
    f.wait_idle().await;
    c.step(1001).await.unwrap();
    f.input("CRASH").await;
    f.wait_dead().await;
    c.step(1002).await.unwrap();
    f.wait_idle().await;
    let inputs = std::fs::read_to_string(f.home().join("inputs.log")).unwrap();
    assert_eq!(
        inputs.lines().filter(|l| *l == f.start_line()).count(),
        2,
        "{inputs}"
    );
    assert!(
        std::fs::read_to_string(f.home().join("argv.log"))
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .contains("--resume ")
    );
    f.stop(&mut c, 1003).await;
}

#[tokio::test]
async fn crashloop_guard_is_cleared_by_owner_control_revision() {
    let f = Fixture::new("claude").await;
    std::fs::write(f.config.workspace.join("no-idle"), "").unwrap();
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    for now in 1001..=1003 {
        f.wait_input(&f.start_line()).await;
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
    f.wait_input(&f.renewed_line("resume failed")).await;
    f.stop(&mut c, 1004).await;
}

#[path = "deliver.rs"]
mod deliver;
#[path = "controller/settings_skew.rs"]
mod settings_skew;

impl Fixture {
    async fn limits(
        &self,
        change: impl FnOnce(&mut aq_role_settings::supervisor::SupervisorLimits),
    ) {
        let owner: Uuid = sqlx::query_scalar(
            "SELECT approved_by FROM supervisor_controls WHERE conversation_id=$1",
        )
        .bind(self.config.conversation_id)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        let (mut limits, revision) = aq_role_settings::supervisor_limits(&self.pool)
            .await
            .unwrap();
        change(&mut limits);
        aq_role_settings::save_supervisor_limits(
            aq_role_settings::Writer::new(&self.pool, owner, 1000).edit(revision, Uuid::new_v4()),
            &limits,
        )
        .await
        .unwrap();
    }
    async fn notes(&self) -> (String, Option<i64>) {
        sqlx::query_as("SELECT notes,notes_at_ms FROM supervisor_sessions WHERE conversation_id=$1")
            .bind(self.config.conversation_id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    fn inputs(&self, line: &str) -> usize {
        std::fs::read_to_string(self.home().join("inputs.log"))
            .unwrap()
            .lines()
            .filter(|l| *l == line)
            .count()
    }
    fn last_launch(&self) -> String {
        std::fs::read_to_string(self.home().join("argv.log"))
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .to_owned()
    }
}

#[tokio::test]
async fn context_over_the_threshold_warns_then_renews_fresh() {
    let f = Fixture::new("claude").await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    let cli = f.state()["cli_id"].as_str().unwrap().to_owned();
    // Claude's transcript of this CLI session, 11 tokens over the default.
    let transcript = f.home().join(format!("projects/-workspace/{cli}.jsonl"));
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let records = [
        json!({"type":"user","message":{"role":"user","content":"start"}}),
        json!({"type":"assistant","message":{"usage":{"input_tokens":10,"cache_creation_input_tokens":40000,"cache_read_input_tokens":110000,"output_tokens":1}}}),
    ]
    .map(|r| r.to_string())
    .join("\n")
        + "\n";
    std::fs::write(&transcript, &records).unwrap();
    c.step(1001).await.unwrap();
    f.wait_input("Update notes.md now; you will be renewed")
        .await;
    assert!(f.last_launch().contains(&format!("--session-id {cli}")));
    f.wait_idle().await;
    c.step(1002).await.unwrap();
    f.wait_input(&f.renewed_line("context 150011 tokens")).await;
    let launch = f.last_launch();
    let fresh = f.state()["cli_id"].as_str().unwrap().to_owned();
    assert_ne!(fresh, cli);
    assert!(
        launch.contains(&format!("--session-id {fresh}")),
        "{launch}"
    );
    assert!(!launch.contains("--resume"), "{launch}");
    assert_eq!(f.state()["restarts"], 1);
    let reason: String = sqlx::query_scalar(
        "SELECT last_restart_reason FROM supervisor_sessions WHERE conversation_id=$1",
    )
    .bind(f.config.conversation_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(reason, "renewed (context 150011 tokens)");
    let markers = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT kind,detail->>'mode' FROM supervisor_telemetry WHERE conversation_id=$1
         AND (kind IN ('restart','renewal') OR (kind='launch_completed' AND detail->>'mode'='renewal'))
         ORDER BY sequence",
    )
    .bind(f.config.conversation_id)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        markers,
        [
            ("restart".into(), Some("fresh".into())),
            ("renewal".into(), None),
            ("launch_completed".into(), Some("renewal".into())),
        ]
    );
    // The old transcript moved to the archive with its digest.
    assert!(!transcript.exists());
    let archive = f.config.root.join("transcripts");
    let name = std::fs::read_dir(&archive)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .find(|n| n.ends_with(&format!("{cli}.jsonl")))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(archive.join(&name)).unwrap(),
        records
    );
    let record: Value = serde_json::from_slice(
        &std::fs::read(archive.join(name.replace(".jsonl", ".json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(record["sha256"], Digest::of(records.as_bytes()).as_str());
    assert_eq!(record["cli_session_id"], cli);
    // The fresh session's own idle point does not renew again.
    f.wait_idle().await;
    c.step(1003).await.unwrap();
    assert_eq!(f.state()["restarts"], 1);
    assert_eq!(f.inputs("Update notes.md now; you will be renewed"), 1);
    f.stop(&mut c, 1004).await;
}

#[tokio::test]
async fn notes_are_copied_and_over_the_bound_only_asked_to_be_shortened() {
    let f = Fixture::new("claude").await;
    f.limits(|l| l.notes_max_bytes = 16).await;
    let notes = f.config.workspace.join("notes.md");
    std::fs::write(&notes, "open: none\n").unwrap();
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    c.step(1001).await.unwrap();
    assert_eq!(f.notes().await, ("open: none\n".into(), Some(1001)));
    let long = "x".repeat(17);
    std::fs::write(&notes, &long).unwrap();
    f.input("next").await;
    f.wait_input("next").await;
    f.wait_idle().await;
    c.step(1002).await.unwrap();
    let shorten = "notes.md is over 16 bytes; shorten it";
    f.wait_input(shorten).await;
    f.wait_idle().await;
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), long);
    assert_eq!(f.notes().await, ("open: none\n".into(), Some(1001)));
    // The same oversized file is not asked about again at later idle points.
    c.step(1003).await.unwrap();
    f.input("again").await;
    f.wait_input("again").await;
    f.wait_idle().await;
    c.step(1004).await.unwrap();
    assert_eq!(f.inputs(shorten), 1);
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), long);
    std::fs::write(&notes, "short\n").unwrap();
    f.input("shortened").await;
    f.wait_input("shortened").await;
    f.wait_idle().await;
    c.step(1005).await.unwrap();
    assert_eq!(f.notes().await, ("short\n".into(), Some(1005)));
    f.stop(&mut c, 1006).await;
}

#[tokio::test]
async fn a_supervisor_renew_starts_fresh_at_the_next_idle_point() {
    let f = Fixture::new("claude").await;
    f.limits(|l| l.context_renew_tokens = 0).await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    c.step(1001).await.unwrap();
    let cli = f.state()["cli_id"].as_str().unwrap().to_owned();
    // The control row supervisor.renew writes for the calling supervisor.
    let request = aq_supervisor_control::global_tools::RestartRequest {
        operation_id: Uuid::new_v4(),
        fresh: true,
        renew: true,
        requested_by: Uuid::new_v4(),
        requested_at_ms: 1001,
    };
    let pending = || {
        sqlx::query_scalar::<_, Option<Value>>(
            "SELECT restart_request FROM supervisor_controls WHERE conversation_id=$1",
        )
        .bind(f.config.conversation_id)
        .fetch_one(&f.pool)
    };
    sqlx::query("UPDATE supervisor_controls SET restart_request=$2 WHERE conversation_id=$1")
        .bind(f.config.conversation_id)
        .bind(json!(request))
        .execute(&f.pool)
        .await
        .unwrap();
    c.step(1002).await.unwrap();
    f.wait_input(&f.renewed_line("requested by the supervisor"))
        .await;
    let renewed = f.state()["cli_id"].clone();
    assert_ne!(renewed, cli);
    assert!(!f.last_launch().contains("--resume"));
    assert_eq!(f.inputs("Update notes.md now; you will be renewed"), 0);
    // The request is handled once: the next step clears it and keeps the CLI.
    f.wait_idle().await;
    c.step(1003).await.unwrap();
    assert!(pending().await.unwrap().is_none());
    assert_eq!(f.state()["cli_id"], renewed);
    f.stop(&mut c, 1004).await;
}

/// Long-running supervisors P5: the server's versioned login store as the
/// controller sees it (`/v1/supervisor/login`), in process. A write-back on a
/// version that is no longer the newest is refused with `409`, as the server
/// does; bumping `version` stands for a task attempt's write-back.
#[derive(Default)]
struct LoginStore {
    version: i64,
    login: Vec<u8>,
    /// The `base_version` of each write-back.
    posts: Vec<i64>,
}
type SharedStore = std::sync::Arc<std::sync::Mutex<LoginStore>>;

fn codex_login() -> Vec<u8> {
    json!({"auth_mode":"chatgpt","tokens":{"id_token":Uuid::new_v4().to_string(),"access_token":Uuid::new_v4().to_string(),"refresh_token":Uuid::new_v4().to_string(),"account_id":"fixture"}}).to_string().into_bytes()
}

async fn login_service(store: SharedStore) -> String {
    use axum::{
        Json,
        body::Bytes,
        extract::{Query, State},
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        routing::post,
    };
    fn authorized(headers: &HeaderMap) -> bool {
        headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.len() > "Bearer ".len() && v.starts_with("Bearer "))
    }
    async fn lease(State(store): State<SharedStore>, headers: HeaderMap) -> Response {
        assert!(authorized(&headers));
        let store = store.lock().unwrap();
        let version = store.version.to_string();
        (
            StatusCode::OK,
            [("aq-material-version", version)],
            store.login.clone(),
        )
            .into_response()
    }
    async fn refresh(
        State(store): State<SharedStore>,
        Query(query): Query<std::collections::HashMap<String, i64>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        assert!(authorized(&headers));
        let mut store = store.lock().unwrap();
        let base = query["base_version"];
        store.posts.push(base);
        if base != store.version {
            let lost = json!({"accepted":false,"version":store.version,"replayed":false});
            return (StatusCode::CONFLICT, Json(lost)).into_response();
        }
        store.version += 1;
        store.login = body.to_vec();
        Json(json!({"accepted":true,"version":store.version,"replayed":false})).into_response()
    }
    let app = axum::Router::new()
        .route("/v1/supervisor/login", post(lease))
        .route("/v1/supervisor/login/refresh", post(refresh))
        .with_state(store);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}/")
}

impl Fixture {
    /// A Codex supervisor without a login file, leasing from `store`.
    async fn leased() -> (Self, SharedStore) {
        let mut f = Fixture::new("codex").await;
        let store = SharedStore::default();
        store.lock().unwrap().login = codex_login();
        f.config.secret_file = None;
        f.config.server_origin = login_service(store.clone()).await;
        (f, store)
    }
    fn auth(&self) -> Vec<u8> {
        std::fs::read(self.home().join("auth.json")).unwrap()
    }
    fn pid(&self) -> String {
        std::fs::read_to_string(self.home().join("pid")).unwrap()
    }
    fn last_argv(&self) -> String {
        let args = std::fs::read_to_string(self.home().join("argv.log")).unwrap();
        args.lines().last().unwrap().to_owned()
    }
    /// Codex refreshing its login: a new whole file, as the CLI's own uid.
    fn refresh_login(&self) -> Vec<u8> {
        let login = codex_login();
        std::fs::write(self.home().join("auth.json"), &login).unwrap();
        login
    }
}

#[tokio::test]
async fn a_changed_codex_login_is_posted_once_and_a_conflict_resumes_at_idle() {
    let (f, store) = Fixture::leased().await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    c.step(1001).await.unwrap();
    // The newest stored version is leased into the private home.
    assert_eq!(f.auth(), store.lock().unwrap().login);
    assert_eq!(f.state()["login_version"], 0);
    // Codex refreshes: the change is written back once, on the leased version.
    let refreshed = f.refresh_login();
    c.step(1002).await.unwrap();
    c.step(1003).await.unwrap();
    assert_eq!(store.lock().unwrap().posts, [0]);
    assert_eq!(store.lock().unwrap().login, refreshed);
    assert_eq!(f.state()["login_version"], 1);
    // A task attempt writes a newer version while the CLI is busy; the CLI's
    // next refresh is refused and posted only once.
    std::fs::write(f.config.workspace.join("no-idle"), "").unwrap();
    f.input("busy").await;
    f.wait_input("busy").await;
    let newest = codex_login();
    {
        let mut store = store.lock().unwrap();
        store.version = 2;
        store.login = newest.clone();
    }
    let pid = f.pid();
    f.refresh_login();
    c.step(1004).await.unwrap();
    // A controller restart retains both the pending idle restart and the
    // digest of the refused file, so it does not post that change again.
    drop(c);
    let mut c = f.controller();
    c.step(1005).await.unwrap();
    assert_eq!(store.lock().unwrap().posts, [0, 1]);
    assert_eq!(f.state()["login_stale"], true);
    assert_eq!(f.pid(), pid, "no restart while the CLI is busy");
    // At the next idle point it resumes on the store's newest login.
    std::fs::remove_file(f.config.workspace.join("no-idle")).unwrap();
    f.input("done").await;
    f.wait_idle().await;
    c.step(1006).await.unwrap();
    f.wait_idle().await;
    assert_ne!(f.pid(), pid);
    assert!(f.last_argv().contains(" resume "));
    assert_eq!(f.auth(), newest);
    assert_eq!(f.state()["login_version"], 2);
    assert_eq!(f.state()["login_stale"], false);
    assert_eq!(f.state()["reason"], "Codex login superseded");
    assert_eq!(store.lock().unwrap().posts, [0, 1], "nothing posted twice");
    f.stop(&mut c, 1007).await;
    assert_eq!(store.lock().unwrap().posts, [0, 1]);
}

#[tokio::test]
async fn a_newer_stored_codex_login_resumes_the_cli_on_it_at_the_next_idle_point() {
    let (f, store) = Fixture::leased().await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    c.step(1001).await.unwrap();
    let pid = f.pid();
    // A task attempt of the same login refreshed it: version 1 in the store.
    let newest = codex_login();
    {
        let mut store = store.lock().unwrap();
        store.version = 1;
        store.login = newest.clone();
    }
    c.step(1002).await.unwrap();
    assert_eq!(f.pid(), pid, "only an idle point checks the store");
    f.input("next").await;
    f.wait_input("next").await;
    f.wait_idle().await;
    c.step(1003).await.unwrap();
    f.wait_idle().await;
    assert_ne!(f.pid(), pid);
    assert!(f.last_argv().contains(" resume "));
    assert_eq!(f.auth(), newest);
    assert_eq!(f.state()["login_version"], 1);
    assert!(store.lock().unwrap().posts.is_empty());
    // A refresh of the newest login is then accepted on its version.
    let refreshed = f.refresh_login();
    c.step(1004).await.unwrap();
    assert_eq!(store.lock().unwrap().posts, [1]);
    assert_eq!(store.lock().unwrap().login, refreshed);
    f.stop(&mut c, 1005).await;
}

#[tokio::test]
async fn requested_restarts_prove_stop_resume_or_start_fresh_and_replay_once() {
    let f = Fixture::new("claude").await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    c.step(1001).await.unwrap();
    let original = f.state()["cli_id"].clone();
    for (now, fresh) in [(1002, false), (1004, true)] {
        // Explicit restart works while busy, unlike idle-only context renewal.
        std::fs::write(f.config.workspace.join("no-idle"), "").unwrap();
        f.input("busy").await;
        f.wait_input("busy").await;
        // A queued idle-only renewal must not turn a resume request fresh.
        c.request_renewal("pending context renewal").unwrap();
        let cli = f.state()["cli_id"].as_str().unwrap().to_owned();
        let transcript = f.home().join(format!("projects/-workspace/{cli}.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "{}\n").unwrap();
        let old_instance = f.state()["instance"].clone();
        let operation = Uuid::new_v4();
        let request = json!({"operation_id":operation,"fresh":fresh,"requested_by":Uuid::new_v4(),"requested_at_ms":now});
        sqlx::query("UPDATE supervisor_controls SET restart_request=$2 WHERE conversation_id=$1")
            .bind(f.config.conversation_id)
            .bind(&request)
            .execute(&f.pool)
            .await
            .unwrap();
        c.step(now).await.unwrap();
        let marker = format!("after restart {now}");
        f.input(&marker).await;
        f.wait_input(&marker).await;
        assert_ne!(f.state()["instance"], old_instance);
        assert_eq!(f.state()["consecutive"], 0);
        if fresh {
            assert_ne!(f.state()["cli_id"], original);
            assert!(
                !transcript.exists(),
                "fresh restart archives the old context"
            );
            f.wait_input(&f.renewed_line("Requested restart")).await;
        } else {
            assert_eq!(f.state()["cli_id"], original);
            assert!(transcript.exists(), "resume keeps its context");
        }
        assert!(f.state()["renewal"].is_null());
        let pending: Option<Value> = sqlx::query_scalar(
            "SELECT restart_request FROM supervisor_controls WHERE conversation_id=$1",
        )
        .bind(f.config.conversation_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert!(pending.is_none());
        let instance = f.state()["instance"].clone();
        // Recreate a crash between launch and acknowledgement, then adopt.
        sqlx::query("UPDATE supervisor_controls SET restart_request=$2 WHERE conversation_id=$1")
            .bind(f.config.conversation_id)
            .bind(request)
            .execute(&f.pool)
            .await
            .unwrap();
        drop(c);
        c = f.controller();
        c.step(now + 1).await.unwrap();
        assert_eq!(
            f.state()["instance"],
            instance,
            "handled request survives adoption"
        );
        let args = std::fs::read_to_string(f.home().join("argv.log")).unwrap();
        assert_eq!(args.lines().last().unwrap().contains("--resume"), !fresh);
        std::fs::remove_file(f.config.workspace.join("no-idle")).unwrap();
    }
    assert_eq!(f.state()["restarts"], 2);
    f.stop(&mut c, 1006).await;
}

#[tokio::test]
async fn inspect_terminal_snapshot_is_bounded_and_redacted() {
    let f = Fixture::new("claude").await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    // Construct synthetic secret material only at runtime.
    let secret = format!("{}{}", "sk-ant-", Uuid::new_v4().simple());
    let line = format!("PRINT fixture output Authorization: Bearer {secret}");
    f.input(&line).await;
    f.wait_input(&line).await;
    f.wait_idle().await;
    // Wait for tmux to consume the fixture's stdout, independently of the hook.
    loop {
        c.step(1001).await.unwrap();
        let (tail, at): (String, Option<i64>) = sqlx::query_as(
            "SELECT terminal_tail,terminal_at_ms FROM supervisor_sessions WHERE conversation_id=$1",
        )
        .bind(f.config.conversation_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        if tail.contains("fixture output") {
            assert_eq!(at, Some(1001));
            assert!(!tail.contains(&secret));
            assert!(tail.contains("[redacted]"));
            assert!(
                tail.len()
                    <= aq_role_settings::supervisor::SupervisorLimits::default()
                        .inspect_terminal_max_bytes as usize
            );
            break;
        }
        tokio::task::yield_now().await;
    }
    f.stop(&mut c, 1002).await;
}

#[tokio::test]
async fn supervisor_telemetry_persists_wake_transcript_and_adoption() {
    let f = Fixture::new("claude").await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    let wake = f.mail(true).await;
    c.step(1100).await.unwrap();
    let prompt = f.mail_input(&[wake]).await;
    f.wait_input(&prompt).await;
    f.wait_idle().await;

    let cli = f.state()["cli_id"].as_str().unwrap().to_owned();
    let transcript = f.home().join(format!("projects/-workspace/{cli}.jsonl"));
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let turn = Uuid::new_v4();
    let records = [
        json!({"type":"user","timestamp":"1970-01-01T00:00:01.150Z","uuid":turn,
               "message":{"content":prompt}}),
        json!({"type":"assistant","timestamp":"1970-01-01T00:00:01.180Z",
               "message":{"usage":{"input_tokens":10,"cache_read_input_tokens":20,"output_tokens":3}}}),
    ];
    std::fs::write(&transcript, records.map(|v| format!("{v}\n")).concat()).unwrap();
    c.step(1200).await.unwrap();
    drop(c);
    let mut c = f.controller();
    c.step(1300).await.unwrap();
    let events = sqlx::query_as::<_, (String, Value)>(
        "SELECT kind,detail FROM supervisor_telemetry WHERE conversation_id=$1 ORDER BY sequence",
    )
    .bind(f.config.conversation_id)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    for kind in [
        "launch_started",
        "launch_completed",
        "adopted",
        "wake_ready",
        "wake_delivered",
        "turn_started",
        "model_span",
    ] {
        assert_eq!(
            events.iter().filter(|(event, _)| event == kind).count(),
            1,
            "{events:?}"
        );
    }
    let detail = |kind| &events.iter().find(|(name, _)| name == kind).unwrap().1;
    assert_eq!(detail("wake_ready")["messages"][0]["cause"], "owner_mail");
    assert_eq!(detail("wake_ready")["messages"][0]["cause_at_ms"], 1000);
    assert_eq!(
        detail("wake_ready")["messages"][0]["message_id"],
        json!(wake)
    );
    assert!(
        !serde_json::to_string(&events)
            .unwrap()
            .contains("fixture mail")
    );
    assert_eq!(detail("wake_delivered")["wake_id"], json!(wake));
    assert_eq!(detail("turn_started")["wake_id"], json!(wake));
    assert_eq!(detail("model_span")["turn_id"], json!(turn));
    assert_eq!(detail("model_span")["usage"]["context_tokens"], 33);
    f.stop(&mut c, 1400).await;
}
