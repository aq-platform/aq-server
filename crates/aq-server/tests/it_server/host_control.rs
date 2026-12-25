//! `server.restart` and `server.deploy`: Settings gate, guards, audit rows,
//! the host's receipt (including a rolled-back deploy, run through the real
//! executor) and what `server.status` reports afterwards.
use aq_host_control::{
    ErrorCode, Kind, Outcome, Receipt,
    executor::{Steps, execute},
    protocol::{Mark, PROGRESS_SCHEMA, Phase, Progress},
    spool::Spool,
};
use aq_role_settings::{self as settings, supervisor::SupervisorLimits};
use aq_server::{
    AppState, config::Config, identity::verifier_from_config, server_control, test_support::TestDb,
};
use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use chrono::{TimeZone, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};
use tower::ServiceExt;
use uuid::Uuid;

const T0: i64 = 1_000_000_000;

struct Fixture {
    _db: TestDb,
    state: AppState,
    pool: sqlx::PgPool,
    app: Router,
    owner: Uuid,
    spool: tempfile::TempDir,
    forge: tempfile::TempDir,
    checkout: tempfile::TempDir,
    /// The server's clock, in milliseconds.
    now: Arc<AtomicI64>,
    main: String,
    side: String,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

async fn started() -> Fixture {
    let db = TestDb::create().await;
    let store = db.store().await;
    let time = Utc.timestamp_millis_opt(T0).unwrap();
    store
        .bootstrap_owner("owner@localhost", "dev", "owner@localhost", time)
        .await
        .unwrap();
    let spool = tempfile::tempdir().unwrap();
    let forge = tempfile::tempdir().unwrap();
    git(forge.path(), &["init", "--quiet", "-b", "main"]);
    git(
        forge.path(),
        &["commit", "--quiet", "--allow-empty", "-m", "one"],
    );
    let main = git(forge.path(), &["rev-parse", "HEAD"]);
    git(forge.path(), &["checkout", "--quiet", "-b", "side"]);
    git(
        forge.path(),
        &["commit", "--quiet", "--allow-empty", "-m", "side"],
    );
    let side = git(forge.path(), &["rev-parse", "HEAD"]);
    git(forge.path(), &["checkout", "--quiet", "main"]);
    let checkout = tempfile::tempdir().unwrap();
    git(
        checkout.path(),
        &["clone", "--quiet", forge.path().to_str().unwrap(), "."],
    );
    let config: Config = toml::from_str(&format!(
        r#"
format_version=1
environment="development"
[server]
admin_bind="127.0.0.1:0"
worker_bind="127.0.0.1:0"
public_origin="http://127.0.0.1:8080"
[auth]
mode="dev"
dev_email="owner@localhost"
[bootstrap]
owner_email="owner@localhost"
enabled=true
[host_control]
spool_dir={:?}
repository={:?}
fetch=false
worker_rollout_enabled=true
"#,
        spool.path().display().to_string(),
        checkout.path().display().to_string()
    ))
    .unwrap();
    let pool = db.pool().await;
    let owner = sqlx::query_scalar("SELECT id FROM users WHERE role='owner'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let now = Arc::new(AtomicI64::new(T0));
    let clock = {
        let now = now.clone();
        Arc::new(move || {
            Utc.timestamp_millis_opt(now.load(Ordering::SeqCst))
                .unwrap()
        })
    };
    let state = AppState {
        internal_work: Default::default(),
        identity: verifier_from_config(&config.auth, reqwest::Client::new()),
        config: Arc::new(config),
        store,
        clock,
        agent_access: None,
        source_retention: None,
    };
    Fixture {
        _db: db,
        app: aq_server::build_admin_router(state.clone()),
        pool,
        state,
        owner,
        spool,
        forge,
        checkout,
        now,
        main,
        side,
    }
}

#[tokio::test]
async fn worker_rollout_requires_a_receiver_for_every_machine_that_needs_the_revision() {
    let f = started().await;
    f.settings(true, true, 0).await;
    let old = "a".repeat(40);
    let new = "b".repeat(40);
    let canary = Uuid::new_v4();
    let fleet = Uuid::new_v4();
    for (id, machine, revision) in [
        (canary, "canary", &old),
        (fleet, "fleet", &old),
        (Uuid::new_v4(), "already-current", &new),
    ] {
        sqlx::query(
            "INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at,machine_key,slot)
             VALUES ($1,$2,$3,$4,1,now(),$2,1)",
        )
        .bind(id)
        .bind(machine)
        .bind(id.to_string())
        .bind(format!("0.1.0+{revision}"))
        .execute(&f.pool)
        .await
        .unwrap();
    }
    let register_receiver = |node| {
        sqlx::query(
            "INSERT INTO worker_diagnostic_receivers(node_id,seen_at_ms,version,features)
             VALUES ($1,$2,1,'[\"receiver_update_v1\"]')",
        )
        .bind(node)
        .bind(T0)
        .execute(&f.pool)
    };
    register_receiver(canary).await.unwrap();
    let operation = Uuid::new_v4();
    let request = json!({"operation_id":operation,"canary_node_id":canary,"revision":new,"reason":"verified release"});
    let (status, body) = f
        .call("POST", "/api/worker-rollouts", Some(request.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body.to_string()
            .contains("fleet needs a hosted update receiver")
    );
    assert!(f.spool().pending().unwrap().is_empty());

    register_receiver(fleet).await.unwrap();
    let (status, body) = f.call("POST", "/api/worker-rollouts", Some(request)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let machines: Vec<_> = body["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|target| target["worker"]["machine"].as_str().unwrap())
        .collect();
    assert_eq!(machines, ["canary", "fleet"]);
    assert_eq!(body["state"], "canary");
    assert_eq!(
        f.restart(Uuid::new_v4(), "open rollout").await.0,
        StatusCode::CONFLICT
    );
}

impl Fixture {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("x-aq-dev-email", "owner@localhost")
            .header("X-AQ-Request", "1")
            .body(Body::from(body.map(|v| v.to_string()).unwrap_or_default()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    async fn settings(&self, restart: bool, deploy: bool, cooldown_ms: u64) {
        let pool = &self.pool;
        let (_, revision) = settings::supervisor_limits(pool).await.unwrap();
        let limits = SupervisorLimits {
            server_restart_enabled: restart.into(),
            server_deploy_enabled: deploy.into(),
            server_control_cooldown_ms: cooldown_ms,
            server_control_health_timeout_ms: 30_000,
            ..SupervisorLimits::default()
        };
        settings::save_supervisor_limits(
            settings::Writer::new(pool, self.owner, T0).edit(revision, Uuid::new_v4()),
            &limits,
        )
        .await
        .unwrap();
    }
    async fn restart(&self, operation: Uuid, reason: &str) -> (StatusCode, Value) {
        let body = json!({"operation_id": operation, "reason": reason});
        self.call("POST", "/api/server/restart", Some(body)).await
    }
    async fn deploy(&self, operation: Uuid, commit: &str) -> (StatusCode, Value) {
        let body = json!({"operation_id": operation, "commit": commit, "reason": "ship the fix"});
        self.call("POST", "/api/server/deploy", Some(body)).await
    }
    fn spool(&self) -> Spool {
        Spool::new(self.spool.path())
    }
    fn request_of(&self, operation: Uuid) -> aq_host_control::Request {
        self.spool()
            .pending()
            .unwrap()
            .into_iter()
            .find(|r| r.operation_id == operation)
            .expect("the request is in the spool")
    }
    async fn row(&self, operation: Uuid) -> Value {
        let (_, all) = self.call("GET", "/api/server/operations", None).await;
        all["operations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["operation_id"] == json!(operation))
            .cloned()
            .unwrap_or(Value::Null)
    }
    async fn control(&self, boot: &server_control::Boot) -> Value {
        server_control::status(&self.state, boot, true).await
    }
    /// The host's receipt for a request it has claimed, then the server's settle.
    async fn host_answers(
        &self,
        operation: Uuid,
        outcome: Outcome,
        error: Option<ErrorCode>,
        commit: Option<&str>,
        boot: &server_control::Boot,
    ) {
        let request = self.request_of(operation);
        assert!(
            self.spool().claim(operation).unwrap(),
            "the host claims it once"
        );
        let receipt = Receipt {
            commit: commit.map(str::to_string),
            detail: "host".into(),
            finished_at_ms: T0,
            ..Receipt::new(&request, outcome, error)
        };
        self.spool().write_receipt(&receipt).unwrap();
        let settled = server_control::settle_open(&self.state, boot)
            .await
            .unwrap();
        assert_eq!(settled, Some(operation));
    }
}

fn restarted() -> server_control::Boot {
    server_control::Boot {
        id: Uuid::new_v4(),
        at_ms: T0 + 5_000,
    }
}

#[tokio::test]
async fn both_commands_are_off_by_default_and_the_refusal_is_audited_with_its_reason() {
    let f = started().await;
    let op = Uuid::new_v4();
    let (status, body) = f.restart(op, "reload credentials").await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::FORBIDDEN, &json!("disabled")),
        "{body}"
    );
    let (status, body) = f.deploy(Uuid::new_v4(), &f.main).await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::FORBIDDEN, &json!("disabled")),
        "{body}"
    );
    assert!(
        f.spool().pending().unwrap().is_empty(),
        "nothing was handed to the host"
    );
    let row = f.row(op).await;
    assert_eq!(row["state"], "refused");
    assert_eq!(row["error"], "disabled");
    assert_eq!(row["reason"], "reload credentials");
    assert_eq!(row["requested_via"], "owner");
    // Each command has its own Setting.
    f.settings(true, false, 0).await;
    assert_eq!(
        f.restart(Uuid::new_v4(), "now on").await.0,
        StatusCode::ACCEPTED
    );
}

#[tokio::test]
async fn a_restart_is_handed_to_the_host_and_settled_by_the_restarted_server() {
    let f = started().await;
    f.settings(true, false, 0).await;
    let before = f.control(server_control::boot()).await;
    assert_eq!(before["restart_enabled"], true);
    assert_eq!(before["deploy_enabled"], false);
    assert_eq!(before["configured"], true);

    let op = Uuid::new_v4();
    let (status, accepted) = f.restart(op, "reload provider credentials").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    assert_eq!(accepted["state"], "requested");
    let waiting = f.spool().pending().unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(
        (
            waiting[0].operation_id,
            waiting[0].kind,
            waiting[0].reason.as_str()
        ),
        (op, Kind::Restart, "reload provider credentials")
    );
    assert_eq!(waiting[0].health_timeout_secs, 30);

    // A retry answers as the first call did; another request is refused meanwhile.
    let (status, again) = f.restart(op, "reload provider credentials").await;
    assert_eq!(
        (status, &again["operation_id"]),
        (StatusCode::OK, &json!(op))
    );
    let (status, busy) = f.restart(Uuid::new_v4(), "again").await;
    assert_eq!(
        (status, &busy["error"]),
        (StatusCode::CONFLICT, &json!("in_progress")),
        "{busy}"
    );
    let (status, reused) = f.deploy(op, &f.main).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reused}");
    assert_eq!(
        f.control(server_control::boot()).await["open_operation"]["operation_id"],
        json!(op)
    );

    // The server was restarted by the host; the new process finds the receipt.
    let after = restarted();
    f.host_answers(op, Outcome::Succeeded, None, None, &after)
        .await;
    let row = f.row(op).await;
    assert_eq!(row["state"], "succeeded");
    assert_eq!(row["error"], Value::Null);
    assert_eq!(row["settled_boot_id"], json!(after.id));
    assert_eq!(
        row["boot_id"],
        json!(server_control::boot().id),
        "asked of the old boot"
    );
    let status = f.control(&after).await;
    assert_eq!(status["boot_id"], json!(after.id));
    assert_eq!(status["booted_at_ms"], json!(after.at_ms));
    assert_ne!(status["boot_id"], before["boot_id"]);
    assert_eq!(status["open_operation"], Value::Null);
    assert_eq!(status["last_operation"]["state"], "succeeded");
    // /api/status carries the same block.
    let (_, whole) = f.call("GET", "/api/status", None).await;
    assert_eq!(whole["control"]["configured"], true);
}

#[tokio::test]
async fn the_cool_down_counts_from_the_last_request_whatever_its_outcome() {
    let f = started().await;
    f.settings(true, true, 60_000).await;
    let op = Uuid::new_v4();
    assert_eq!(f.restart(op, "first").await.0, StatusCode::ACCEPTED);
    f.host_answers(
        op,
        Outcome::Failed,
        Some(ErrorCode::ActivationFailed),
        None,
        &restarted(),
    )
    .await;
    assert_eq!(f.row(op).await["error"], "activation_failed");

    f.now.store(T0 + 20_000, Ordering::SeqCst);
    let (status, body) = f.restart(Uuid::new_v4(), "too soon").await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::CONFLICT, &json!("cooling_down")),
        "{body}"
    );
    assert_eq!(body["retry_after_ms"], json!(40_000));
    let (status, body) = f.deploy(Uuid::new_v4(), &f.main).await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::CONFLICT, &json!("cooling_down")),
        "{body}"
    );

    f.now.store(T0 + 60_000, Ordering::SeqCst);
    assert_eq!(
        f.restart(Uuid::new_v4(), "later").await.0,
        StatusCode::ACCEPTED
    );
}

/// R5: with the fix task of a repeated deploy failure open, the next deploy
/// is refused with the task's ID. A restart is another operation and still
/// runs; the deploy runs again once the fix has merged.
#[tokio::test]
async fn a_deploy_that_keeps_failing_the_same_way_is_refused_with_its_fix_task() {
    let f = started().await;
    f.settings(true, true, 0).await;
    let (mut limits, revision) = settings::supervisor_limits(&f.pool).await.unwrap();
    limits.repair_project = Some(Uuid::new_v4());
    settings::save_supervisor_limits(
        settings::Writer::new(&f.pool, f.owner, T0).edit(revision, Uuid::new_v4()),
        &limits,
    )
    .await
    .unwrap();
    let task = Uuid::new_v4();
    sqlx::query(
        "WITH repair AS (
           INSERT INTO recovery_repairs(signature,task_id,project_id,workspace_id,graph_body,created_at_ms)
           VALUES('deploy build_failed: host',$1,$1,$1,'{}',$2) RETURNING task_id,signature)
         INSERT INTO recovery_failure_evidence(episode,signature,code,cause,first_seen_ms,last_seen_ms,repair_task_id)
         SELECT 'operation:'||n,signature,'deploy_failed','host',$2,$2,task_id
         FROM repair, generate_series(1,2) n",
    )
    .bind(task)
    .bind(T0)
    .execute(&f.pool)
    .await
    .unwrap();

    let refused = Uuid::new_v4();
    let (status, body) = f.deploy(refused, &f.main).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "repeated_failure");
    let message = body["message"].as_str().unwrap();
    assert!(message.contains(&task.to_string()), "{message}");
    assert_eq!(f.row(refused).await["state"], "refused");
    assert!(f.spool().pending().unwrap().is_empty());
    let restart = Uuid::new_v4();
    assert_eq!(f.restart(restart, "other").await.0, StatusCode::ACCEPTED);
    f.host_answers(restart, Outcome::Succeeded, None, None, &restarted())
        .await;

    sqlx::query(
        "INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,pull_request,target,
            target_ref,expected_head_sha,merge_sha,observed_at_ms)
         VALUES($1,$1,$1,7,'{}','refs/heads/main',repeat('a',40),repeat('f',40),1)",
    )
    .bind(task)
    .execute(&f.pool)
    .await
    .unwrap();
    let (status, body) = f.deploy(Uuid::new_v4(), &f.main).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

#[tokio::test]
async fn only_one_of_two_simultaneous_requests_is_admitted() {
    let f = started().await;
    f.settings(true, true, 0).await;
    let (a, b) = tokio::join!(
        f.restart(Uuid::new_v4(), "one"),
        f.restart(Uuid::new_v4(), "two")
    );
    let mut statuses = [a.0, b.0];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::ACCEPTED, StatusCode::CONFLICT],
        "{a:?} {b:?}"
    );
    assert_eq!(f.spool().pending().unwrap().len(), 1);
}

#[tokio::test]
async fn a_deploy_must_be_a_commit_on_main() {
    let f = started().await;
    f.settings(false, true, 0).await;
    for (commit, status, error) in [
        ("main", StatusCode::BAD_REQUEST, "invalid_commit"),
        (&f.main[..12], StatusCode::BAD_REQUEST, "invalid_commit"),
        (f.side.as_str(), StatusCode::FORBIDDEN, "not_on_main"),
        (&"0".repeat(40), StatusCode::FORBIDDEN, "not_on_main"),
    ] {
        let (got, body) = f.deploy(Uuid::new_v4(), commit).await;
        assert_eq!(
            (got, &body["error"]),
            (status, &json!(error)),
            "{commit}: {body}"
        );
    }
    assert!(f.spool().pending().unwrap().is_empty());
    let (status, body) = f.deploy(Uuid::new_v4(), &f.main).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["commit"], json!(f.main));
}

#[tokio::test]
async fn a_deploy_fetch_failure_is_a_typed_refusal() {
    let f = started().await;
    f.settings(false, true, 0).await;
    let missing = f.forge.path().join("missing");
    git(
        f.checkout.path(),
        &["remote", "set-url", "origin", missing.to_str().unwrap()],
    );
    let op = Uuid::new_v4();
    let (status, body) = f.deploy(op, &f.main).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "fetch_failed");
    assert_eq!(body["message"], "could not refresh origin/main from origin");
    assert_eq!(f.row(op).await["error"], "fetch_failed");
    assert!(f.spool().pending().unwrap().is_empty());
}

#[tokio::test]
async fn a_deploy_updates_the_deployed_commit_when_the_host_reports_it() {
    let f = started().await;
    f.settings(false, true, 0).await;
    let op = Uuid::new_v4();
    assert_eq!(f.deploy(op, &f.main).await.0, StatusCode::ACCEPTED);
    let boot = restarted();
    f.host_answers(op, Outcome::Succeeded, None, Some(&f.main), &boot)
        .await;
    let status = f.control(&boot).await;
    assert_eq!(status["deployed_commit"], json!(f.main));
    assert_eq!(f.row(op).await["state"], "succeeded");
}

/// The host's steps for a build that never becomes healthy.
struct Unhealthy {
    previous: String,
    spool: Spool,
}
#[async_trait]
impl Steps for Unhealthy {
    async fn build(&self, _: &aq_host_control::Request, _: &str) -> Result<(), String> {
        Ok(())
    }
    async fn migrate(&self, _: &aq_host_control::Request, _: &str) -> Result<(), String> {
        Ok(())
    }
    async fn activate(&self, _: &aq_host_control::Request, _: &str) -> Result<(), String> {
        Ok(())
    }
    async fn restart(&self, _: &aq_host_control::Request) -> Result<(), String> {
        Ok(())
    }
    async fn rollback(&self, _: &aq_host_control::Request) -> Result<(), String> {
        Ok(())
    }
    async fn healthy(&self, expect: Option<&str>, _: Duration) -> Result<(), String> {
        match expect == Some(self.previous.as_str()) {
            true => Ok(()),
            false => Err(
                "GET http://127.0.0.1:8080/readyz: HTTP 503 Service Unavailable, database \"down\""
                    .into(),
            ),
        }
    }
    fn progress(&self, request: &aq_host_control::Request, phases: &[Mark]) {
        let progress = Progress {
            schema: PROGRESS_SCHEMA.into(),
            operation_id: request.operation_id,
            phases: phases.to_vec(),
        };
        self.spool.write_progress(&progress).unwrap();
    }
    async fn logs(&self, _: &aq_host_control::Request, step: &str) -> String {
        format!("{step}: canary out of credits")
    }
}

#[tokio::test]
async fn a_failing_health_check_rolls_the_deploy_back_with_a_typed_error() {
    let f = started().await;
    f.settings(false, true, 0).await;
    // A first deploy succeeds, so there is a previous commit to go back to.
    let first = Uuid::new_v4();
    assert_eq!(f.deploy(first, &f.main).await.0, StatusCode::ACCEPTED);
    f.host_answers(first, Outcome::Succeeded, None, Some(&f.main), &restarted())
        .await;

    // The next deploy's request names the previous commit; the host's new
    // build is never healthy, so the real executor rolls back.
    git(
        f.forge.path(),
        &["commit", "--quiet", "--allow-empty", "-m", "two"],
    );
    let next = git(f.forge.path(), &["rev-parse", "HEAD"]);
    // Requested after the first, so it is the last operation whatever its id.
    f.now.store(T0 + 1_000, Ordering::SeqCst);
    assert_eq!(
        git(f.checkout.path(), &["rev-parse", "origin/main"]),
        f.main
    );
    let op = Uuid::new_v4();
    let (status, accepted) = f.deploy(op, &next).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    assert_eq!(git(f.checkout.path(), &["rev-parse", "origin/main"]), next);
    assert_eq!(accepted["previous_commit"], json!(f.main));
    let request = f.request_of(op);
    assert!(f.spool().claim(op).unwrap());
    // The host has started building: the open operation shows it before any receipt.
    let building = Progress {
        schema: PROGRESS_SCHEMA.into(),
        operation_id: op,
        phases: vec![Mark {
            phase: Phase::Build,
            at_ms: T0 + 7,
        }],
    };
    f.spool().write_progress(&building).unwrap();
    let boot = restarted();
    assert_eq!(
        server_control::settle_open(&f.state, &boot).await.unwrap(),
        None
    );
    let open = &f.control(&boot).await["open_operation"];
    assert_eq!(open["state"], "requested");
    assert_eq!(
        open["progress"],
        json!([{"phase": "build", "at_ms": T0 + 7}])
    );
    let receipt = execute(
        &Unhealthy {
            previous: f.main.clone(),
            spool: f.spool(),
        },
        &request,
        &|| T0,
    )
    .await;
    assert_eq!(receipt.outcome, Outcome::RolledBack);
    f.spool().write_receipt(&receipt).unwrap();

    assert_eq!(
        server_control::settle_open(&f.state, &boot).await.unwrap(),
        Some(op)
    );
    let row = f.row(op).await;
    assert_eq!(
        (row["state"].as_str(), row["error"].as_str()),
        (Some("rolled_back"), Some("health_check_failed"))
    );
    assert_eq!(
        f.control(&boot).await["deployed_commit"],
        json!(f.main),
        "the failed commit is not deployed"
    );
    // The detail keeps the probe and the host's logs, and server.status shows
    // it to the owner, with every phase the host went through.
    let detail = format!(
        "the server was not healthy as {next} within 30 s; last probe: GET http://127.0.0.1:8080/readyz: HTTP 503 Service Unavailable, database \"down\"\n--- host logs (last lines) ---\nhealth: canary out of credits"
    );
    assert_eq!(row["detail"], json!(detail));
    let (status, whole) = f.call("GET", "/api/status", None).await;
    assert_eq!(status, StatusCode::OK);
    let last = &whole["control"]["last_operation"];
    assert_eq!(last["detail"], json!(detail));
    let phases: Vec<&str> = last["progress"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["phase"].as_str().unwrap())
        .collect();
    assert_eq!(
        phases,
        [
            "build", "migrate", "activate", "health", "rollback", "health"
        ]
    );
    // Anyone but the owner sees the state without the reason or detail.
    let brief = &server_control::status(&f.state, &boot, false).await["last_operation"];
    assert_eq!(brief["state"], "rolled_back");
    assert_eq!(brief["progress"], last["progress"]);
    assert!(
        brief.get("detail").is_none() && brief.get("reason").is_none(),
        "{brief}"
    );
}

/// The host's steps for a build that fails; records every step it is asked for.
#[derive(Default)]
struct BuildFails {
    calls: std::sync::Mutex<Vec<&'static str>>,
}
impl BuildFails {
    fn step(&self, name: &'static str) -> Result<(), String> {
        self.calls.lock().unwrap().push(name);
        Ok(())
    }
}
#[async_trait]
impl Steps for BuildFails {
    async fn build(&self, _: &aq_host_control::Request, _: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push("build");
        Err("build: release.py exit code 1".into())
    }
    async fn migrate(&self, _: &aq_host_control::Request, _: &str) -> Result<(), String> {
        self.step("migrate")
    }
    async fn activate(&self, _: &aq_host_control::Request, _: &str) -> Result<(), String> {
        self.step("activate")
    }
    async fn restart(&self, _: &aq_host_control::Request) -> Result<(), String> {
        self.step("restart")
    }
    async fn rollback(&self, _: &aq_host_control::Request) -> Result<(), String> {
        self.step("rollback")
    }
    async fn healthy(&self, _: Option<&str>, _: Duration) -> Result<(), String> {
        self.step("healthy")
    }
}

/// Incident 8a30c0f0: the host's build failed and the old boot settled the
/// deploy as `build_failed`, yet the commit then booted live through another
/// path on the host. The boot that runs it corrects the record to `succeeded`
/// under its own boot id; a boot that still runs the previous build does not.
#[tokio::test]
async fn a_failed_build_whose_commit_still_boots_live_is_recorded_as_succeeded_by_that_boot() {
    let f = started().await;
    f.settings(false, true, 0).await;
    let first = Uuid::new_v4();
    assert_eq!(f.deploy(first, &f.main).await.0, StatusCode::ACCEPTED);
    let old = server_control::Boot {
        id: Uuid::new_v4(),
        at_ms: T0 - 60_000,
    };
    f.host_answers(first, Outcome::Succeeded, None, Some(&f.main), &old)
        .await;

    git(
        f.forge.path(),
        &["commit", "--quiet", "--allow-empty", "-m", "two"],
    );
    let next = git(f.forge.path(), &["rev-parse", "HEAD"]);
    f.now.store(T0 + 1_000, Ordering::SeqCst);
    let op = Uuid::new_v4();
    let (status, accepted) = f.deploy(op, &next).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let request = f.request_of(op);
    assert!(f.spool().claim(op).unwrap());
    let host = BuildFails::default();
    let receipt = execute(&host, &request, &|| T0 + 2_000).await;
    assert_eq!(
        (receipt.outcome, receipt.error),
        (Outcome::Failed, Some(ErrorCode::BuildFailed))
    );
    assert_eq!(
        *host.calls.lock().unwrap(),
        ["build"],
        "a failed build never activates the new commit"
    );
    f.spool().write_receipt(&receipt).unwrap();

    // The old boot, still running the previous commit, settles the receipt.
    assert_eq!(
        server_control::settle_open(&f.state, &old).await.unwrap(),
        Some(op)
    );
    let row = f.row(op).await;
    assert_eq!(
        (row["state"].as_str(), row["error"].as_str()),
        (Some("failed"), Some("build_failed"))
    );
    assert_eq!(row["settled_boot_id"], json!(old.id));
    assert_eq!(
        server_control::reconcile_live(&f.state, &old, &f.main)
            .await
            .unwrap(),
        None,
        "the old boot runs the previous commit: the failure stands"
    );
    // A new boot that came back on the previous build changes nothing either.
    let back = restarted();
    assert_eq!(
        server_control::reconcile_live(&f.state, &back, &f.main)
            .await
            .unwrap(),
        None
    );
    assert_eq!(f.row(op).await["state"], "failed");

    // The commit boots live anyway: that boot records the deploy as succeeded.
    let live = restarted();
    assert_eq!(
        server_control::reconcile_live(&f.state, &live, &next)
            .await
            .unwrap(),
        Some(op)
    );
    let row = f.row(op).await;
    assert_eq!(row["state"], "succeeded");
    assert_eq!(row["error"], Value::Null);
    assert_eq!(row["settled_boot_id"], json!(live.id));
    let detail = row["detail"].as_str().unwrap();
    assert!(
        detail.starts_with(&format!("{next} booted live as boot {}", live.id))
            && detail.contains("the host reported failed (build_failed)")
            && detail.contains("release.py exit code 1"),
        "{detail}"
    );
    let status = f.control(&live).await;
    assert_eq!(status["last_operation"]["state"], "succeeded");
    assert_eq!(status["last_operation"]["settled_boot_id"], json!(live.id));
    // Once corrected, it stays as it is.
    assert_eq!(
        server_control::reconcile_live(&f.state, &live, &next)
            .await
            .unwrap(),
        None
    );
    let notices: Vec<String> = sqlx::query_scalar(
        "SELECT body FROM mailbox_messages WHERE sender->>'kind'='system' AND body LIKE '%booted live%'",
    )
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains(&format!("server.deploy of {next} succeeded")));
}

/// The real host commands, except that the server answers healthy only as
/// `previous`, so a failed activation rolls back.
struct RollingHost {
    host: aq_host_control::host::CommandHost,
    previous: String,
}
#[async_trait]
impl Steps for RollingHost {
    async fn build(&self, r: &aq_host_control::Request, c: &str) -> Result<(), String> {
        self.host.build(r, c).await
    }
    async fn migrate(&self, _: &aq_host_control::Request, _: &str) -> Result<(), String> {
        Ok(())
    }
    async fn activate(&self, r: &aq_host_control::Request, c: &str) -> Result<(), String> {
        self.host.activate(r, c).await
    }
    async fn restart(&self, _: &aq_host_control::Request) -> Result<(), String> {
        Ok(())
    }
    async fn rollback(&self, r: &aq_host_control::Request) -> Result<(), String> {
        self.host.rollback(r).await
    }
    async fn healthy(&self, expect: Option<&str>, _: Duration) -> Result<(), String> {
        match expect == Some(self.previous.as_str()) {
            true => Ok(()),
            false => Err("not the previous build".into()),
        }
    }
    fn take_rollout_failure(&self) -> Option<aq_host_control::rollout::RolloutFailure> {
        self.host.take_rollout_failure()
    }
}

/// Task b5baa037: a deploy whose supervisor rollout exits 1 on a failing
/// `prove_delivery` probe (a Codex canary out of credits) is recorded with
/// that probe as its cause and a bounded, redacted tail of the rollout log,
/// in the operation, `server.status` and the owner notice. A failure with no
/// identifiable probe keeps the generic cause and the tail.
#[tokio::test]
async fn a_failed_supervisor_rollout_is_recorded_with_its_probe_and_log_tail() {
    use aq_host_control::rollout::{LOG_TAIL_MAX_BYTES, LOG_TAIL_MAX_LINES};
    let f = started().await;
    f.settings(false, true, 0).await;
    let first = Uuid::new_v4();
    assert_eq!(f.deploy(first, &f.main).await.0, StatusCode::ACCEPTED);
    f.host_answers(first, Outcome::Succeeded, None, Some(&f.main), &restarted())
        .await;
    git(
        f.forge.path(),
        &["commit", "--quiet", "--allow-empty", "-m", "two"],
    );
    let next = git(f.forge.path(), &["rev-parse", "HEAD"]);

    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("roll-supervisors.log");
    let script = dir.path().join("activate.sh");
    let secret = ["hunter", "2", "hunter", "2"].concat();
    let host = aq_host_control::host::HostConfig::from_toml(&format!(
        "spool_dir={spool:?}\nhealth_url='http://127.0.0.1:9/readyz'\nbuild=['true']\nrollback=['true']\n\
         activate=['sh',{script:?}]\nsupervisor_rollout_log={log:?}",
        spool = f.spool.path().display().to_string(),
        script = script.display().to_string(),
        log = log.display().to_string(),
    ))
    .unwrap();
    let host = RollingHost {
        host: aq_host_control::host::CommandHost::new(host).unwrap(),
        previous: f.main.clone(),
    };
    let deploy = |rollout_log: String| {
        std::fs::write(
            &script,
            format!(
                "cat > {} <<'LOG'\n{rollout_log}LOG\necho 'Supervisor rollout exited 1' >&2\nexit 1\n",
                log.display()
            ),
        )
        .unwrap();
        let (f, host, next) = (&f, &host, &next);
        async move {
            // Each request later than the last, so it is `last_operation`.
            f.now.fetch_add(10_000, Ordering::SeqCst);
            let op = Uuid::new_v4();
            let (status, accepted) = f.deploy(op, next).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
            let request = f.request_of(op);
            assert!(f.spool().claim(op).unwrap());
            let receipt = execute(host, &request, &|| T0).await;
            assert_eq!(receipt.outcome, Outcome::RolledBack);
            f.spool().write_receipt(&receipt).unwrap();
            let boot = restarted();
            assert_eq!(
                server_control::settle_open(&f.state, &boot).await.unwrap(),
                Some(op)
            );
            op
        }
    };

    let mut failing: String = (1..=200).map(|i| format!("roll: step {i}\n")).collect();
    failing.push_str("prove_delivery cursor_advanced ok\n");
    failing.push_str(
        "prove_delivery fresh_command: FAIL canary=codex-canary (insufficient credits)\n",
    );
    failing.push_str(&format!("codex: OPENAI_API_KEY={secret}\n"));
    let op = deploy(failing).await;
    let row = f.row(op).await;
    assert_eq!(
        (row["state"].as_str(), row["error"].as_str()),
        (Some("rolled_back"), Some("activation_failed"))
    );
    let cause = "supervisor rollout failed: prove_delivery probe fresh_command (canary codex-canary) failed";
    assert!(
        row["detail"]
            .as_str()
            .unwrap()
            .starts_with(&format!("activate: {cause}\n")),
        "{row}"
    );
    let rollout = &row["rollout"];
    assert_eq!(rollout["probe"], "fresh_command");
    assert_eq!(rollout["canary"], "codex-canary");
    let tail = rollout["log_tail"].as_str().unwrap();
    assert!(tail.len() <= LOG_TAIL_MAX_BYTES && tail.lines().count() == LOG_TAIL_MAX_LINES);
    assert!(
        tail.contains("prove_delivery fresh_command: FAIL"),
        "{tail}"
    );
    assert!(
        tail.contains("OPENAI_API_KEY=[redacted]") && !tail.contains(&secret),
        "{tail}"
    );
    assert!(!tail.contains("roll: step 100\n"), "only the last lines");

    // server.status (the owner's /api/status) shows the probe and the tail.
    let (_, whole) = f.call("GET", "/api/status", None).await;
    let last = &whole["control"]["last_operation"];
    assert_eq!(last["operation_id"], json!(op));
    assert_eq!(last["rollout"]["probe"], "fresh_command");
    assert_eq!(last["rollout"]["log_tail"], tail);
    // A viewer and server.deployment see the probe but not the log.
    let boot = server_control::boot();
    let brief = &server_control::status(&f.state, boot, false).await["last_operation"];
    assert_eq!(brief["rollout"]["probe"], "fresh_command");
    assert_eq!(brief["rollout"]["canary"], "codex-canary");
    assert!(
        brief["rollout"].get("log_tail").is_none(),
        "a viewer does not see the log: {brief}"
    );

    // The owner notice names the probe and carries the tail.
    let notice: String = sqlx::query_scalar(
        "SELECT body FROM mailbox_messages WHERE sender->>'kind'='system' AND body LIKE $1",
    )
    .bind(format!("%{op}%"))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(notice.contains(&format!("Cause: {cause}.")), "{notice}");
    assert!(
        notice.contains("Supervisor rollout log (last lines, redacted):\n")
            && notice.contains("prove_delivery fresh_command: FAIL")
            && !notice.contains(&secret),
        "{notice}"
    );

    // Nothing identifies a probe: the generic cause and the tail.
    let op = deploy("roll: pulling images\nroll: canary did not answer\n".into()).await;
    let row = f.row(op).await;
    let detail = row["detail"].as_str().unwrap();
    assert!(
        detail.starts_with("activate: `sh ") && detail.contains("Supervisor rollout exited 1"),
        "{detail}"
    );
    assert_eq!(row["rollout"]["probe"], Value::Null);
    assert_eq!(
        row["rollout"]["log_tail"],
        "roll: pulling images\nroll: canary did not answer"
    );
    let (_, whole) = f.call("GET", "/api/status", None).await;
    assert_eq!(
        whole["control"]["last_operation"]["rollout"]["log_tail"],
        row["rollout"]["log_tail"]
    );
    let notice: String = sqlx::query_scalar(
        "SELECT body FROM mailbox_messages WHERE sender->>'kind'='system' AND body LIKE $1",
    )
    .bind(format!("%{op}%"))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(
        notice.contains("Supervisor rollout exited 1")
            && notice.contains("no failing prove_delivery probe was identified")
            && notice.contains("roll: canary did not answer"),
        "{notice}"
    );
}

#[tokio::test]
async fn an_operation_the_host_never_answers_times_out_and_is_withdrawn() {
    let f = started().await;
    f.settings(true, false, 0).await;
    let op = Uuid::new_v4();
    assert_eq!(f.restart(op, "host is down").await.0, StatusCode::ACCEPTED);
    let boot = restarted();
    assert_eq!(
        server_control::settle_open(&f.state, &boot).await.unwrap(),
        None,
        "not yet due"
    );
    f.now.store(T0 + 1_800_001, Ordering::SeqCst);
    assert_eq!(
        server_control::settle_open(&f.state, &boot).await.unwrap(),
        Some(op)
    );
    let row = f.row(op).await;
    assert_eq!(
        (row["state"].as_str(), row["error"].as_str()),
        (Some("timed_out"), Some("host_timeout"))
    );
    assert!(
        f.spool().pending().unwrap().is_empty(),
        "a late host does not run it"
    );
    // The next request is no longer blocked by it.
    assert_eq!(
        f.restart(Uuid::new_v4(), "again").await.0,
        StatusCode::ACCEPTED
    );
}

#[tokio::test]
async fn a_claimed_deploy_keeps_its_restart_guard_after_the_request_deadline() {
    let f = started().await;
    f.settings(true, true, 0).await;
    let operation = Uuid::new_v4();
    assert_eq!(f.deploy(operation, &f.main).await.0, StatusCode::ACCEPTED);
    let request = f.request_of(operation);
    assert!(f.spool().claim(operation).unwrap());
    f.now.store(T0 + 1_800_001, Ordering::SeqCst);
    let boot = restarted();
    assert_eq!(
        server_control::settle_open(&f.state, &boot).await.unwrap(),
        None
    );
    let (status, refusal) = f.restart(Uuid::new_v4(), "independent restart").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(refusal["error"], "in_progress");
    let receipt = Receipt::new(&request, Outcome::Failed, Some(ErrorCode::BuildFailed));
    f.spool().write_receipt(&receipt).unwrap();
    assert_eq!(
        server_control::settle_open(&f.state, &boot).await.unwrap(),
        Some(operation)
    );
    assert_eq!(
        f.restart(Uuid::new_v4(), "deploy settled").await.0,
        StatusCode::ACCEPTED
    );
}

#[tokio::test]
async fn every_outcome_is_told_to_the_global_supervisor_for_the_owner() {
    let f = started().await;
    f.settings(true, false, 0).await;
    let op = Uuid::new_v4();
    assert_eq!(
        f.restart(op, "reload credentials").await.0,
        StatusCode::ACCEPTED
    );
    f.host_answers(op, Outcome::Succeeded, None, None, &restarted())
        .await;
    let notices: Vec<String> = sqlx::query_scalar(
        "SELECT body FROM mailbox_messages WHERE sender->>'kind'='system' AND body LIKE '%server.restart%'",
    )
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].contains("succeeded") && notices[0].contains("reload credentials"),
        "{notices:?}"
    );
    assert!(notices[0].contains(&op.to_string()));
}

#[tokio::test]
async fn a_request_needs_a_reason() {
    let f = started().await;
    f.settings(true, false, 0).await;
    let (status, body) = f.restart(Uuid::new_v4(), "  ").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = f
        .call(
            "POST",
            "/api/server/restart",
            Some(json!({"operation_id": Uuid::new_v4()})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// `server.release_checks` is read-only and refuses before it reads GitHub:
/// a partial commit, then a server without `[host_control.release_checks]`.
/// Qualification itself is tested against run records in aq-delivery
/// (`github::tests::release_checks`).
#[tokio::test]
async fn release_checks_need_a_full_commit_and_their_configuration() {
    let f = started().await;
    let (status, body) = f
        .call("GET", "/api/server/release-checks/abc123", None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_commit");
    let path = format!("/api/server/release-checks/{}", f.main);
    let (status, body) = f.call("GET", &path, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "not_configured");
    // Nothing was requested of the host.
    assert!(f.spool().pending().unwrap().is_empty());
    let (_, all) = f.call("GET", "/api/server/operations", None).await;
    assert!(all["operations"].as_array().unwrap().is_empty());
}

/// `server.logs` through the real host side: a bounded tail with a credential
/// removed, the list of sources, and no operation recorded for either.
#[tokio::test]
async fn a_host_log_is_read_bounded_and_redacted_through_the_command() {
    use aq_host_control::logs;
    let f = started().await;
    let log = f.forge.path().join("worker.log");
    let secret = ["ghs", "_", "A1b2C3d4E5f6G7h8I9j0"].concat();
    let text = format!("older\nguardian exited\nfetch with {secret}\n");
    std::fs::write(&log, text).unwrap();
    let config: logs::Config = toml::from_str(&format!(
        "max_lines=2\n[sources]\nworker=['tail','-n','{{lines}}',{log:?}]"
    ))
    .unwrap();
    let read = async {
        let one = f
            .call("GET", "/api/server/logs?source=worker&lines=50", None)
            .await;
        (one, f.call("GET", "/api/server/logs", None).await)
    };
    let ((status, body), (_, list)) = tokio::select! {
        read = read => read,
        () = logs::serve(f.spool(), config, Vec::new()) => unreachable!(),
    };
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["available"], true, "{body}");
    assert_eq!(body["text"], "guardian exited\nfetch with [redacted]");
    assert_eq!(list["sources"], json!(["worker"]));
    let (_, all) = f.call("GET", "/api/server/operations", None).await;
    assert!(all["operations"].as_array().unwrap().is_empty());
}

/// Criterion: a restart keeps running attempts. Attempts run on the workers;
/// the server keeps their state in the database, so the restarted server (a
/// new connection pool under a new boot) takes the same worker back: it
/// re-registers, renews the grant it held and reports its result, which is
/// accepted, not cancelled.
#[tokio::test]
async fn a_running_attempt_survives_a_restart_and_its_worker_reconnects() {
    use aq_server::{
        store::{NewNode, Store},
        tokens::{new_node_credential, verifier},
    };
    use aq_worker_protocol::*;
    const NOW: u64 = 1_000_000;
    let f = started().await;
    f.settings(true, false, 0).await;
    let store = &f.state.store;
    let now = Utc::now();
    store
        .create_enrollment(
            "host-code",
            f.owner,
            now,
            now + chrono::Duration::minutes(5),
        )
        .await
        .unwrap();
    let node = store
        .redeem_enrollment(
            "host-code",
            NewNode {
                name: "worker".into(),
                credential_hash: verifier(&new_node_credential()),
                worker_version: "0.1.0".into(),
                protocol_version: 1,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
    let identity = NodeIdentity {
        node_id: node.id,
        boot_id: Uuid::new_v4(),
    };
    let register = || RegisterRequest {
        identity: identity.clone(),
        operation_id: Uuid::new_v4(),
        protocol_version: EXECUTION_PROTOCOL_VERSION,
        worker_version: "0.1.0".into(),
        capabilities: vec![FAKE_HARNESS_CAPABILITY.into()],
    };
    store.execution_register(&register()).await.unwrap();
    let spec = ExecutionSpec {
        bindings: None,
        project_id: Uuid::new_v4(),
        harness: FAKE_HARNESS_CAPABILITY.into(),
        resolved_spec_digest: String::new(),
        fixture_output: "fixture finished".into(),
        resources: Resources {
            slots: 1,
            cpu_millis: 100,
            memory_bytes: 1024,
            disk_bytes: 1024,
        },
        required_capabilities: vec![FAKE_HARNESS_CAPABILITY.into()],
    }
    .seal();
    let offer = Offer {
        offer_id: Uuid::new_v4(),
        identity: identity.clone(),
        attempt: AttemptRef {
            attempt_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            generation: 1,
        },
        spec,
        offer_expires_at_ms: NOW + 30_000,
        reservation_ttl_ms: 30_000,
    };
    store.execution_offer(Uuid::new_v4(), &offer).await.unwrap();
    let accepted = store
        .execution_accept(
            &AcceptRequest {
                identity: identity.clone(),
                operation_id: Uuid::new_v4(),
                offer_id: offer.offer_id,
                attempt: offer.attempt.clone(),
                resolved_spec_digest: offer.spec.resolved_spec_digest.clone(),
                reservation_id: Uuid::new_v4(),
                reservation_deadline_ms: 500_000,
                reservation_remaining_ms: 20_000,
            },
            NOW,
        )
        .await
        .unwrap();

    // The restart, handed to the host and settled by the restarted server.
    let op = Uuid::new_v4();
    assert_eq!(
        f.restart(op, "reload provider credentials").await.0,
        StatusCode::ACCEPTED
    );
    let after = restarted();
    f.host_answers(op, Outcome::Succeeded, None, None, &after)
        .await;
    assert_eq!(f.row(op).await["state"], "succeeded");

    // The restarted process has its own pool; the worker, which kept running,
    // reconnects with the identity and grant it had.
    let restarted_store = Store::connect_with(f._db.options()).await.unwrap();
    restarted_store
        .execution_register(&register())
        .await
        .unwrap();
    let renewed = restarted_store
        .execution_renew(
            &RenewRequest {
                identity: identity.clone(),
                operation_id: Uuid::new_v4(),
                attempt: offer.attempt.clone(),
                grant_sequence: accepted.grant.grant_sequence,
            },
            NOW + 10_000,
        )
        .await
        .unwrap();
    assert_eq!(
        renewed.grant.grant_sequence,
        accepted.grant.grant_sequence + 1,
        "the attempt's grant continues"
    );
    let result = restarted_store
        .execution_result(
            &ResultReport {
                identity: identity.clone(),
                report_id: Uuid::new_v4(),
                supersedes_report_id: None,
                attempt: offer.attempt.clone(),
                resolved_spec_digest: offer.spec.resolved_spec_digest.clone(),
                outcome: ProcessOutcome::Success,
                stop_certainty: StopCertainty::ConfirmedStopped,
                claimed_success: true,
                output: "finished".into(),
                artifacts: vec![],
                pending_operation_ids: vec![],
            },
            NOW + 20_000,
        )
        .await
        .unwrap();
    assert_eq!(result.disposition, ResultDisposition::Accepted);
}
