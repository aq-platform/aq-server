//! `attempt.activity` with PostgreSQL through a project supervisor's own
//! command surface (the owner bridge). The supervisor tells known activity
//! from missing telemetry without the owner's terminal: a connected worker
//! without agent progress, active work, expired evidence, declared waits, a
//! nudge followed by a stopped receipt, a stale assignment and its actual
//! replacement start. Peer contact never counts as provider progress, and
//! another project's attempts, manual sessions, terminal bytes, question text
//! and credentials stay outside the read.
use crate::common;
use aq_server::profiled_execution::{started, stopped};
use axum::http::StatusCode;
use common::{
    native_started::{activate_observation_transport, context, setup, stop_request},
    profiled::{Fixture, NOW},
};
use serde_json::{Value, json};
use uuid::Uuid;

const MIN: u64 = 60_000;
const QUESTION: &str = "Which database schema should the migration target?";

struct Case {
    f: Fixture,
    pool: sqlx::PgPool,
    machine: axum::Router,
    token: String,
    project: Uuid,
    task: Uuid,
    attempt: Uuid,
    session: Uuid,
    start: aq_admission::started::Request,
}

impl Case {
    async fn read(&self, params: Value) -> (StatusCode, Value) {
        common::supervisor::supervised(&self.machine, &self.token, "attempt.activity", params).await
    }
    /// The attempt's entry in an unfiltered read of the supervisor's project.
    async fn own(&self) -> Value {
        let (status, body) = self.read(json!({"project_id": self.project})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let attempts = body["attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), 1, "{body}");
        assert_eq!(attempts[0]["attempt_id"], json!(self.attempt));
        attempts[0].clone()
    }
    async fn observed(&self, observed: u64, progress: u64) {
        sqlx::query("INSERT INTO observation_attempt_projections(attempt_id,projection,last_observed_at_ms,last_progress_at_ms) VALUES($1,'{}',$2,$3) ON CONFLICT(attempt_id) DO UPDATE SET last_observed_at_ms=$2,last_progress_at_ms=$3")
            .bind(self.attempt).bind(observed as i64).bind(progress as i64)
            .execute(&self.pool).await.unwrap();
    }
    async fn terminal(&self, peer: u64, output: u64) {
        sqlx::query("UPDATE terminal_sessions SET observed_at_ms=$2,last_output_at_ms=$3 WHERE attempt_id=$1")
            .bind(self.attempt).bind(peer as i64).bind(output as i64)
            .execute(&self.pool).await.unwrap();
    }
    async fn command(&self, name: &str, params: Value) -> Value {
        let (status, body) =
            common::supervisor::supervised(&self.machine, &self.token, name, params).await;
        assert_eq!(status, StatusCode::OK, "{name}: {body}");
        body
    }
}

/// A started attempt of the supervisor's project with a live mailbox and a
/// registered terminal whose peer has just made contact.
async fn case() -> Case {
    let (f, start) = setup(true).await;
    activate_observation_transport(&f).await;
    let auth = context(&f).await;
    started::record(&f.state, &auth, &start).await.unwrap();
    let pool = f.db.pool().await;
    let l = f.selection.lineage.clone();
    let attempt = start.binding.attempt_id;
    let session: Uuid =
        sqlx::query_scalar("SELECT session_id FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO agent_launch_bindings(attempt_id,node_id,binding,profile,context) VALUES($1,$2,$3,'{}','{}')")
        .bind(attempt).bind(f.node.node_id)
        .bind(json!({"task_id":l.task_id,"project_id":l.project_id,"workspace_id":l.workspace_id,"attempt_id":attempt,"session_id":session,"generation":1}))
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO terminal_sessions(terminal_id,attempt_id,node_id,boot_id,session_id,assignment_generation,terminal_epoch,identity,authority_revision,execution_spec_digest,launch_manifest_digest,input_mode,ledger_revision,runtime_id,protection_version,key_id,nonce,ciphertext,controller_generation,pending_bytes,operation_count,observed_at_ms) VALUES($1,$2,$3,$4,$5,1,1,'{}',1,$6,$6,'finite_v1',0,$7,1,'k',$8,$9,0,0,0,$10)")
        .bind(Uuid::new_v4()).bind(attempt).bind(f.node.node_id).bind(f.node.boot_id).bind(session).bind("0".repeat(64)).bind(Uuid::new_v4())
        .bind(vec![0u8; 12]).bind(vec![0u8; 16]).bind(NOW as i64).execute(&pool).await.unwrap();
    sqlx::query(
        "UPDATE nodes SET last_seen_at=to_timestamp($2::double precision/1000) WHERE id=$1",
    )
    .bind(f.node.node_id)
    .bind(NOW as i64)
    .execute(&pool)
    .await
    .unwrap();
    // The node registered on slot 1, but this launch ran on slot 2.
    let mut tx = common::sealed::replica(&pool).await;
    sqlx::query("INSERT INTO execution_attempt_slots(attempt_id,node_id,slot) VALUES($1,$2,2) ON CONFLICT(attempt_id) DO UPDATE SET slot=2")
        .bind(attempt).bind(f.node.node_id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let token = common::supervisor::supervisor_token(&f.state, &pool, Some(l.project_id)).await;
    let owner = aq_server::build_admin_router(f.state.clone());
    let machine = aq_server::build_worker_router_with_owner_app(f.state.clone(), owner);
    Case {
        pool,
        machine,
        token,
        project: l.project_id,
        task: l.task_id,
        attempt,
        session,
        start,
        f,
    }
}

async fn heartbeat(c: &Case, now: u64) {
    c.f.time
        .store(now as i64, std::sync::atomic::Ordering::SeqCst);
    c.f.state
        .store
        .record_heartbeat(c.f.node.node_id, "fixture-worker", 2, (c.f.state.clock)())
        .await
        .unwrap();
}

#[tokio::test]
async fn stall_sweep_observes_a_setting_changed_without_restart() {
    use aq_server::stall::{runtime::Sweep, settings};
    use aq_settings::{Actor, Backends, Caller, Service, Set};
    let c = case().await;
    let mut sweep = Sweep::default();
    let now = NOW + 3 * MIN;
    heartbeat(&c, now).await;
    c.terminal(now, NOW).await;
    sweep.tick_current(&c.f.state, now).await.unwrap();
    assert_eq!(
        common::native_started::state(&c.f, &c.start).await["status"],
        "granted"
    );
    let service = Service::new(&c.pool).with(Backends::new(
        settings::PATTERNS,
        vec![Box::new(settings::Store(c.pool.clone()))],
    ));
    let key = "global.stall_limits.harness_silence_secs";
    let read = service.get(Caller::Owner, key, None).await.unwrap();
    service
        .set(
            Actor {
                caller: Caller::Owner,
                id: Uuid::new_v4(),
                on_behalf_of: None,
            },
            &Set {
                key: key.into(),
                value: json!(120),
                expected_revision: read["revision"].as_str().unwrap().into(),
                operation_id: Uuid::new_v4(),
                reason: Some("Runtime sweep test".into()),
            },
            now as i64,
        )
        .await
        .unwrap();
    // Same state, sweep, clock and evidence; only the setting changed.
    for _ in 0..4 {
        // The bounded sweep wraps its page cursor on every other call.
        sweep.tick_current(&c.f.state, now).await.unwrap();
    }
    let work = aq_human_work::holding_executions(&c.pool, c.project, &[c.task])
        .await
        .unwrap();
    assert_eq!(work[0]["status"], "cancelling");
    let stop: String =
        sqlx::query_scalar("SELECT reason FROM profiled_cancellations WHERE attempt_id=$1")
            .bind(c.attempt)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(stop, "harness_silence");
}

/// The stall replacements `task`'s lineage has spent.
async fn spent(pool: &sqlx::PgPool, task: Uuid) -> Option<i32> {
    sqlx::query_scalar("SELECT replacements FROM stall_lineage_budgets WHERE lineage_id=$1")
        .bind(task)
        .fetch_optional(pool)
        .await
        .unwrap()
}

/// Below the replacement ceiling a silence stop only stops: no quarantine and
/// no hold, so the stopped attempt is replaced like any other. The stop spends
/// one replacement of the lineage.
#[tokio::test]
async fn a_silence_stop_below_the_replacement_ceiling_leaves_the_task_to_be_offered_again() {
    use aq_server::{
        profiled_execution::replacement::{self, Assessment},
        stall::{policy::ExecutionPolicy, runtime::Sweep},
    };
    let c = case().await;
    let policy = ExecutionPolicy {
        silence_bound_ms: 2 * MIN,
        ..ExecutionPolicy::v1()
    };
    assert_eq!(policy.replacement_ceiling, 1);
    let now = NOW + policy.silence_bound_ms;
    heartbeat(&c, now).await;
    for _ in 0..2 {
        Sweep::default()
            .tick(&c.f.state, &policy, now)
            .await
            .unwrap();
    }
    assert_eq!(
        common::native_started::state(&c.f, &c.start).await["status"],
        "cancelling"
    );
    let (rung, quarantined): (String, bool) = sqlx::query_as(
        "SELECT rung,EXISTS(SELECT 1 FROM stall_quarantines q WHERE q.attempt_id=e.attempt_id)
         FROM stall_episodes e WHERE attempt_id=$1",
    )
    .bind(c.attempt)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!((rung.as_str(), quarantined), ("replaced", false));
    assert_eq!(spent(&c.pool, c.task).await, Some(1));
    let hold = aq_machine_control::holds::current(&c.pool, c.project, c.task)
        .await
        .unwrap();
    assert!(hold.is_none(), "{:?}", hold.map(|h| h.reason));
    // Nothing of the stall ladder stands between the stop's proof and the replacement.
    let auth = context(&c.f).await;
    stopped::record(&c.f.state, &auth, &stop_request(&c.start))
        .await
        .unwrap();
    let assessed = replacement::assess_task(&c.f.state, c.task, now)
        .await
        .unwrap();
    assert_ne!(assessed, Assessment::Blocked("stall_quarantined"));
}

/// At the replacement ceiling a silence stop holds the task, and the hold names
/// what ends it.
#[tokio::test]
async fn harness_silence_at_the_replacement_ceiling_holds_the_task_without_releasing_its_claim() {
    use aq_server::{
        profiled_execution::replacement::{self, Assessment},
        stall::{policy::ExecutionPolicy, runtime::Sweep},
    };

    let c = case().await;
    let bound = 2 * MIN;
    let policy = ExecutionPolicy {
        silence_bound_ms: bound,
        ..ExecutionPolicy::v1()
    };
    // An earlier attempt of this task was already replaced after a stall.
    sqlx::query(
        "INSERT INTO stall_lineage_budgets(lineage_id,replacements,updated_at_ms) VALUES($1,$2,0)",
    )
    .bind(c.task)
    .bind(policy.replacement_ceiling as i32)
    .execute(&c.pool)
    .await
    .unwrap();
    let status = || common::native_started::state(&c.f, &c.start);
    let tick = async |now| {
        Sweep::default()
            .tick(&c.f.state, &policy, now)
            .await
            .unwrap();
    };

    tick(NOW + bound).await;
    assert_eq!(status().await["status"], "granted", "worker offline");

    // Real worker contact and terminal output, with no configured transcript source.
    let output = NOW + bound;
    heartbeat(&c, output).await;
    c.terminal(output, output).await;
    heartbeat(&c, output + bound - 1).await;
    tick(output + bound - 1).await;
    assert_eq!(
        status().await["status"],
        "granted",
        "output just inside the bound"
    );

    let now = output + bound;
    heartbeat(&c, now).await;
    tick(now).await;
    tick(now).await;
    let work =
        || aq_human_work::holding_executions(&c.pool, c.project, std::slice::from_ref(&c.task));
    let work_before_stop = work().await.unwrap().remove(0);
    assert_eq!(work_before_stop["status"], "cancelling");
    assert!(work_before_stop["last_event_at_ms"].is_null());
    let stall = &work_before_stop["stall"];
    assert_eq!(stall["reason"], "harness_silence");
    assert_eq!(stall["silence_bound_ms"], bound);
    assert_eq!(stall["observation"]["source"], "terminal_output");
    assert_eq!(stall["observation"]["last_output_at_ms"], output);
    assert_eq!(stall["observation"]["heartbeat_at_ms"], now);
    assert_eq!(
        stall["workspace_id"],
        json!(c.f.selection.lineage.workspace_id)
    );
    assert_eq!(stall["stop"]["kind"], "running");
    assert_ne!(stall["retention"]["kind"], "retained");
    let hold = aq_machine_control::holds::current(&c.pool, c.project, c.task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (hold.attempt_id, hold.reason.as_str()),
        (Some(c.attempt), "stall_quarantined")
    );
    // The hold names what ends it: new input, such as a supervisor's comment.
    let ends_on = &hold.ends_on;
    let comment: String =
        sqlx::query_scalar("SELECT comment_body FROM task_holds_current WHERE task_id=$1")
            .bind(c.task)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(ends_on["on"], "input", "{ends_on}");
    assert!(ends_on["input"].is_string(), "{ends_on}");
    assert!(
        aq_machine_control::holds::ends_on_words(ends_on)
            .contains("a comment by a person or supervisor"),
        "{ends_on}"
    );
    assert!(
        comment.contains("It is offered again when the task's input changes"),
        "{comment}"
    );
    assert_eq!(
        spent(&c.pool, c.task).await,
        Some(1),
        "a hold spends nothing"
    );
    let reason =
        aq_human_work::recorded_hold(&c.pool, c.project, c.task, Some(&hold), &work_before_stop)
            .await;
    let holding = aq_human_work::attempt_hold(&c.pool, &json!(c.attempt))
        .await
        .unwrap();
    assert_eq!(
        aq_human_work::readiness(
            Some("active"),
            holding.as_ref(),
            reason,
            aq_human_work::TaskDependencies::new(vec![], true),
        )["state"],
        "held"
    );
    let rung: String = sqlx::query_scalar("SELECT rung FROM stall_episodes WHERE attempt_id=$1")
        .bind(c.attempt)
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert_eq!(rung, "quarantined");

    // A real Stopped receipt records proof and keeps the workspace and task claim
    // under the original attempt while its final source still needs retention.
    let auth = context(&c.f).await;
    let stop = stopped::record(&c.f.state, &auth, &stop_request(&c.start))
        .await
        .unwrap();
    tick(now).await;
    let settled = work().await.unwrap().remove(0);
    assert_eq!(
        settled["stall"]["stop"]["receipt"],
        json!(stop.artifact().unwrap())
    );
    assert_eq!(settled["stall"]["task_claim"], json!(c.attempt));
    assert!(settled["stall"]["retained_commit"].is_null());

    // Simulate the source owner's retained receipt after stopped-work recovery.
    let report = Uuid::new_v4();
    let head = aq_admission::Digest::of(b"retained contents").as_str()[..40].to_owned();
    let receipt = common::profiled::artifact(&format!("aq.git-task-ref/{report}"), b"receipt");
    sqlx::query("INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head) VALUES($1,$2,$3,$4)")
        .bind(report).bind(c.attempt).bind(format!("refs/heads/aq/{}", c.task)).bind(&head)
        .execute(&c.pool).await.unwrap();
    sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(state,'{retention}',$2) WHERE attempt_id=$1")
        .bind(c.attempt).bind(json!({"kind":"retained","receipt":receipt})).execute(&c.pool).await.unwrap();
    let retained = work().await.unwrap().remove(0);
    assert_eq!(retained["stall"]["retained_commit"], head);
    assert_eq!(retained["stall"]["retention"]["receipt"], json!(receipt));
    assert_eq!(
        replacement::assess_task(&c.f.state, c.task, now)
            .await
            .unwrap(),
        Assessment::Blocked("stall_quarantined")
    );
    let actions: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM stall_actions ORDER BY ordinal")
            .fetch_all(&c.pool)
            .await
            .unwrap();
    assert_eq!(actions, ["monitoring_incident", "stop"]);
}

#[tokio::test]
async fn pending_silence_stop_rechecks_output_before_cancelling() {
    use aq_server::stall::{
        engine::{self, Ports, Target, Tick},
        ladder::{self, Intent},
        policy::ExecutionPolicy,
        ports::DbPorts,
        store,
    };
    let c = case().await;
    let target = Target {
        attempt_id: c.attempt,
        session_id: c.session,
        task_id: c.task,
        project_id: c.project,
        workspace_id: c.f.selection.lineage.workspace_id,
        generation: 1,
    };
    let policy = ExecutionPolicy::v1();
    let now = NOW + policy.silence_bound_ms;
    heartbeat(&c, now).await;
    let ports = DbPorts {
        state: c.f.state.clone(),
    };
    let ep = store::open(&c.pool, &target, &policy, now).await.unwrap();
    let evidence = ports.evidence(&target, &policy, now).await.unwrap();
    let (next, intent) = ladder::step(&ep, &evidence, &policy, now);
    let intent = intent.unwrap();
    assert_eq!(
        intent,
        Intent::SilenceStop {
            ordinal: 2,
            hold: false
        }
    );
    let action = engine::Action::new(Uuid::new_v4(), &intent);
    assert!(
        store::commit(&c.pool, (&next, ep.revision), Some(action), now)
            .await
            .unwrap()
    );

    c.terminal(now, now).await;
    engine::tick(&c.pool, &ports, &target, Tick::new(&policy, now))
        .await
        .unwrap();
    let receipt: Value = sqlx::query_scalar("SELECT receipt FROM stall_actions WHERE action_id=$1")
        .bind(action.id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert_eq!(receipt["kind"], "silence_cleared");
    assert_eq!(
        common::native_started::state(&c.f, &c.start).await["status"],
        "granted"
    );
    assert!(
        aq_machine_control::holds::current(&c.pool, c.project, c.task)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn inactive_transport_is_signal_missing_and_blocks_pending_silence_stop() {
    use aq_observation_admission::CursorGap;
    use aq_server::{
        observations::transport,
        stall::{
            engine::{self, Ports, Target, Tick},
            evidence::Explanation,
            ladder::{self, Intent},
            policy::ExecutionPolicy,
            ports::DbPorts,
            store,
        },
    };
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let c = case().await;
    let target = Target {
        attempt_id: c.attempt,
        session_id: c.session,
        task_id: c.task,
        project_id: c.project,
        workspace_id: c.f.selection.lineage.workspace_id,
        generation: 1,
    };
    let policy = ExecutionPolicy::v1();
    let now = NOW + policy.silence_bound_ms;
    heartbeat(&c, now).await;
    let ports = DbPorts {
        state: c.f.state.clone(),
    };
    let ep = store::open(&c.pool, &target, &policy, now).await.unwrap();
    let evidence = ports.evidence(&target, &policy, now).await.unwrap();
    assert_eq!(evidence.explanation, Some(Explanation::SessionSilent));
    let (next, intent) = ladder::step(&ep, &evidence, &policy, now);
    let intent = intent.unwrap();
    assert_eq!(
        intent,
        Intent::SilenceStop {
            ordinal: 2,
            hold: false
        }
    );
    let action = engine::Action::new(Uuid::new_v4(), &intent);
    assert!(
        store::commit(&c.pool, (&next, ep.revision), Some(action), now)
            .await
            .unwrap()
    );

    let status = transport::status(&c.f.state, c.f.node.node_id)
        .await
        .unwrap();
    let owner = status.owner.unwrap();
    let report = CursorGap {
        node_id: c.f.node.node_id,
        owner_id: owner.marker.owner_id,
        store_id: owner.marker.store_id,
        admitted_boot_id: status.admitted_node_boot_id,
        server_owner_revision: owner.revision,
        worker_owner_revision: owner.revision,
        server_through: status.accepted_through,
        worker_acknowledged_through: 1,
        retained: None,
    };
    let response = c
        .machine
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/worker/observations/transport/cursor-gap")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", c.f.credential))
                .body(Body::from(serde_json::to_vec(&report).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let evidence = ports.evidence(&target, &policy, now).await.unwrap();
    assert_eq!(evidence.explanation, Some(Explanation::SignalMissing));
    assert_eq!(evidence.silence_since_ms, None);
    let (_, intent) = ladder::step(&ep, &evidence, &policy, now);
    assert!(matches!(intent, Some(Intent::MonitoringIncident { .. })));

    // The stored intent was created while the signal was active. Its effect
    // must recheck the transport and clear the old silence observation.
    engine::tick(&c.pool, &ports, &target, Tick::new(&policy, now))
        .await
        .unwrap();
    let receipt: Value = sqlx::query_scalar("SELECT receipt FROM stall_actions WHERE action_id=$1")
        .bind(action.id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert_eq!(receipt["kind"], "silence_cleared");
    let effects: (i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM profiled_cancellations WHERE attempt_id=$1),(SELECT count(*) FROM stall_quarantines WHERE attempt_id=$1)")
        .bind(c.attempt).fetch_one(&c.pool).await.unwrap();
    assert_eq!(effects, (0, 0));
}

#[tokio::test]
async fn digest_reports_silence_from_a_live_worker_without_a_transcript_source() {
    use aq_playbook_domain::supervisor_digest::{
        self as digest, Scope, Settings, Signal, WorkerScope,
    };

    let c = case().await;
    project_launch(&c).await;
    let limits = aq_role_settings::supervisor::SupervisorLimits::default();
    let now = NOW + limits.digest_no_progress_ms;
    let settings = Settings {
        limits,
        longest_merge_queue_wait_ms: 0,
    };
    let gather = || {
        digest::store::gather(
            &c.pool,
            now as i64,
            &settings.limits,
            WorkerScope {
                #[cfg(feature = "project_environments")]
                boot: None,
                projects: &c.f.state.config.projects,
                offline_after_secs: c.f.state.config.workers.offline_after_secs,
            },
        )
    };
    let offline = gather().await.unwrap();
    assert!(
        digest::compose(Scope::Project(c.project), now as i64, &settings, &offline)
            .iter()
            .any(|f| f.cause == "no_observation_source")
    );

    heartbeat(&c, now).await;
    let live = gather().await.unwrap();
    let findings = digest::compose(Scope::Project(c.project), now as i64, &settings, &live);
    assert!(findings.iter().all(|f| f.signal != Signal::ObservationGap));
    assert!(findings.iter().any(|f| f.signal == Signal::NoProgress
        && f.cause == "no harness activity observed on a heartbeating worker"));

    c.terminal(now, now - 1).await;
    let active = gather().await.unwrap();
    let findings = digest::compose(Scope::Project(c.project), now as i64, &settings, &active);
    assert!(findings.iter().all(|f| f.signal != Signal::NoProgress));
}

// The Started fixture's synthetic spec omits the lifecycle section read
// by the digest. Install that projection after recording the real start.
async fn project_launch(c: &Case) {
    let mut tx = common::sealed::replica(&c.pool).await;
    sqlx::query("UPDATE profiled_launches SET execution_spec=execution_spec || jsonb_build_object('lifecycle',jsonb_build_object('project_id',$2::uuid)) WHERE attempt_id=$1")
        .bind(c.attempt).bind(c.project).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn parser_refusal_and_quota_exhaustion_keep_live_peers_out_of_quarantine() {
    use aq_playbook_domain::supervisor_digest::{
        self as digest, Scope, Settings, Signal, WorkerScope,
    };
    use aq_server::stall::{policy::ExecutionPolicy, runtime::Sweep};

    let settings = Settings {
        limits: Default::default(),
        longest_merge_queue_wait_ms: 0,
    };
    let policy = ExecutionPolicy::v1();
    let now = NOW
        + policy
            .silence_bound_ms
            .max(settings.limits.digest_no_progress_ms)
        + 1;
    for cause in ["observation_quota_exhausted", "observation_refused: parser"] {
        let c = case().await;
        project_launch(&c).await;
        heartbeat(&c, now).await;
        c.terminal(now, NOW + 1).await;
        let events = if cause == "observation_quota_exhausted" {
            aq_role_settings::observation::ObservationLimits::default().max_events_per_node as i64
        } else {
            0
        };
        sqlx::query("INSERT INTO observation_nodes(node_id,event_count) VALUES($1,$2) ON CONFLICT(node_id) DO UPDATE SET event_count=$2")
            .bind(c.f.node.node_id).bind(events).execute(&c.pool).await.unwrap();
        if events == 0 {
            let source = Uuid::new_v4();
            sqlx::query("INSERT INTO observation_sources(node_id,source_id,generation,attempt_id,authority,authority_digest) VALUES($1,$2,1,$3,'{}',$4)")
                .bind(c.f.node.node_id).bind(source).bind(c.attempt).bind("0".repeat(64))
                .execute(&c.pool).await.unwrap();
            sqlx::query("INSERT INTO observation_source_refusals(node_id,source_id,generation,reason,message_id,sequence,refused_at_ms) VALUES($1,$2,1,'parser',$3,1,$4)")
                .bind(c.f.node.node_id).bind(source).bind(Uuid::new_v4()).bind((NOW + 1) as i64)
                .execute(&c.pool).await.unwrap();
        }
        let scope = WorkerScope {
            #[cfg(feature = "project_environments")]
            boot: None,
            projects: &c.f.state.config.projects,
            offline_after_secs: c.f.state.config.workers.offline_after_secs,
        };
        let sources = digest::store::gather(&c.pool, now as i64, &settings.limits, scope)
            .await
            .unwrap();
        assert!(
            sources
                .active
                .iter()
                .any(|a| a.attempt == c.attempt && a.worker_heartbeating)
        );
        let findings = digest::compose(Scope::Project(c.project), now as i64, &settings, &sources);
        assert!(findings.iter().any(|f| f.cause == cause), "{findings:?}");
        assert!(
            findings.iter().all(|f| f.signal != Signal::NoProgress),
            "{findings:?}"
        );
        assert_eq!(
            Sweep::default()
                .tick(&c.f.state, &policy, now)
                .await
                .unwrap(),
            1
        );
        let quarantined: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM stall_quarantines WHERE attempt_id=$1)",
        )
        .bind(c.attempt)
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert!(!quarantined, "{cause}");
        assert_eq!(
            common::native_started::state(&c.f, &c.start).await["status"],
            "granted"
        );
    }
}

/// Another attempt copied from `from` with fresh identities, holding `task`,
/// launched in `project` when given (a copy of the source observation there)
/// and not started. Triggers are off for the copy, as for the other
/// synthetic records of these fixtures.
async fn synthetic_attempt(
    pool: &sqlx::PgPool,
    from: Uuid,
    task: Uuid,
    project: Option<Uuid>,
) -> Uuid {
    let attempt = Uuid::new_v4();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,kind,state,execution_deadline_ms) SELECT $2,$3,node_id,$4,$5,kind,state,execution_deadline_ms FROM execution_attempts WHERE attempt_id=$1")
        .bind(from).bind(attempt).bind(task).bind(Uuid::new_v4()).bind(Uuid::new_v4())
        .execute(&mut *tx).await.unwrap();
    let observation = Uuid::new_v4();
    sqlx::query("INSERT INTO admission_source_observations(observation_id,project_id,source_policy_revision,observation,observed_at_ms,expires_at_ms) SELECT $2,COALESCE($3,o.project_id),o.source_policy_revision,o.observation,o.observed_at_ms,o.expires_at_ms FROM admission_source_observations o JOIN profiled_launches l ON l.source_observation_id=o.observation_id WHERE l.attempt_id=$1")
        .bind(from).bind(observation).bind(project)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO profiled_launches(attempt_id,decision_id,source_observation_id,launch_binding,launch_manifest,manifest_digest,execution_spec,execution_spec_digest,graph_task_observation,source_binding,offer_expires_at_ms) SELECT $2,decision_id,$3,launch_binding,launch_manifest,manifest_digest,execution_spec,execution_spec_digest,graph_task_observation,source_binding,offer_expires_at_ms FROM profiled_launches WHERE attempt_id=$1")
        .bind(from).bind(attempt).bind(observation)
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    attempt
}

async fn record_start(pool: &sqlx::PgPool, attempt: Uuid, at_ms: u64) {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_started_receipts(attempt_id,node_id,operation_id,request_bytes,request_digest,receipt_bytes,before_record_revision) SELECT $1,node_id,$2,$3,encode(sha256($3),'hex'),$4,1 FROM execution_attempts WHERE attempt_id=$1")
        .bind(attempt).bind(Uuid::new_v4()).bind(b"{}".to_vec())
        .bind(json!({"recorded_at_ms":at_ms}).to_string().into_bytes())
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn a_project_supervisor_tells_known_activity_from_missing_telemetry_before_recovery() {
    let c = case().await;

    // A connected worker without agent progress: the peer made contact just
    // now, but no provider event was ever observed. Unknown, never working,
    // and told apart from an attempt whose worker went silent too.
    let a = c.own().await;
    assert_eq!(a["task_id"], json!(c.task));
    assert_eq!(a["session_id"], json!(c.session));
    assert_eq!(a["assignment_generation"], 1);
    assert_eq!(a["mailbox"], true);
    assert_eq!(a["holds_task"], true);
    assert_eq!(a["started_at_ms"], NOW);
    assert_eq!(a["worker"]["node_id"], json!(c.f.node.node_id));
    assert_eq!(a["worker"]["slot"], 2);
    assert_eq!(a["worker"]["boot_id"], json!(c.f.node.boot_id));
    assert_eq!(a["worker"]["last_seen_at_ms"], NOW);
    assert_eq!(a["assessment"], "running_unobserved", "{a}");
    let activity = &a["activity"];
    assert_eq!(activity["telemetry"], "missing");
    assert_eq!(activity["state"], "unknown");
    assert_eq!(activity["reason"], "no_observation_source");
    assert_eq!(activity["peer_seen_at_ms"], NOW);
    assert_eq!(activity["peer_age_ms"], 0);
    assert_eq!(activity["peer_live"], true);
    assert!(activity["observation_refusal"].is_null());
    assert!(activity["last_progress_at_ms"].is_null());
    assert!(activity["last_output_at_ms"].is_null());
    assert_eq!(activity["output_recent"], false);
    assert_eq!(a["recovery"]["nudges"], 0);
    assert!(a["declared_waits"].as_array().unwrap().is_empty());

    // Active work: provider progress inside the evidence window.
    c.observed(NOW - 30_000, NOW - MIN).await;
    let a = c.own().await;
    assert_eq!(a["assessment"], "working", "{a}");
    assert_eq!(a["activity"]["telemetry"], "fresh");
    assert_eq!(a["activity"]["last_progress_at_ms"], NOW - MIN);
    assert_eq!(a["activity"]["progress_age_ms"], MIN);
    assert_eq!(a["activity"]["observation_age_ms"], 30_000);

    // Observations still arrive but none is progress: quiet. A fresh peer
    // heartbeat and fresh terminal output change neither the state nor the
    // last progress time.
    let stale_progress = NOW - 16 * MIN;
    c.observed(NOW, stale_progress).await;
    c.terminal(NOW, NOW - 1_000).await;
    let a = c.own().await;
    assert_eq!(a["assessment"], "quiet", "{a}");
    assert_eq!(a["activity"]["state"], "quiet");
    assert_eq!(a["activity"]["last_progress_at_ms"], stale_progress);
    assert_eq!(a["activity"]["peer_seen_at_ms"], NOW);
    assert_eq!(a["activity"]["output_recent"], true);

    // Expired evidence: the last observation is older than the grace window.
    // Fresh terminal output (a long compile) is reported apart, so the
    // supervisor sees activity without the provider telemetry counting it.
    // The live peer keeps it apart from a silent worker.
    c.observed(1_000, 1_000).await;
    let a = c.own().await;
    assert_eq!(a["assessment"], "running_unobserved", "{a}");
    assert_eq!(a["activity"]["telemetry"], "expired");
    assert_eq!(a["activity"]["state"], "stale");
    assert_eq!(a["activity"]["reason"], "no_observation_within_grace");
    assert_eq!(a["activity"]["observation_age_ms"], NOW - 1_000);
    assert_eq!(a["activity"]["last_output_at_ms"], NOW - 1_000);
    assert_eq!(a["activity"]["output_age_ms"], 1_000);
    assert_eq!(a["activity"]["output_recent"], true);
    // No output for longer than the evidence window: not recent.
    c.terminal(NOW, NOW - 16 * MIN).await;
    assert_eq!(c.own().await["activity"]["output_recent"], false);

    declared_waits(&c).await;
    nudge_then_stop(&c).await;
    stale_assignment_and_replacement(&c).await;
    other_projects_and_manual_sessions(&c).await;
}

/// Task 1c58ee9c: a Claude attempt shows terminal output for about ten
/// seconds after its start, then nothing, and no provider event is ever
/// admitted, while its terminal peer keeps making contact. Such attempts
/// finished successfully, so the read reports them as `running_unobserved`,
/// not as the `telemetry_missing` of an attempt whose worker went silent too,
/// and names a durable ingest refusal of the attempt's newest source.
#[tokio::test]
async fn a_live_peer_without_telemetry_is_running_unobserved_not_stalled() {
    use std::sync::atomic::Ordering::SeqCst;
    let c = case().await;
    let read = async |now: u64| {
        c.f.time.store(now as i64, SeqCst);
        // A fresh credential at the moved clock (it lives one minute).
        let token =
            common::supervisor::supervisor_token(&c.f.state, &c.pool, Some(c.project)).await;
        let (status, body) = common::supervisor::supervised(
            &c.machine,
            &token,
            "attempt.activity",
            json!({"project_id": c.project, "attempt_id": c.attempt}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["attempts"][0].clone()
    };
    let output = NOW + 10_000;
    let now = NOW + 36 * MIN;
    c.terminal(now - 80, output).await;
    let a = read(now).await;
    assert_eq!(a["assessment"], "running_unobserved", "{a}");
    let activity = &a["activity"];
    assert_eq!(activity["telemetry"], "missing");
    assert!(activity["last_observation_at_ms"].is_null());
    assert!(activity["last_progress_at_ms"].is_null());
    assert_eq!(activity["last_output_at_ms"], output);
    assert_eq!(activity["output_recent"], false);
    assert_eq!(activity["peer_age_ms"], 80);
    assert_eq!(activity["peer_live"], true);
    assert!(activity["observation_refusal"].is_null());

    // An enrolled source whose records ingest refused: the read names the
    // refusal of the newest generation instead of leaving the gap unexplained.
    let (old, newest) = (Uuid::new_v4(), Uuid::new_v4());
    sqlx::query("INSERT INTO observation_nodes(node_id) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(c.f.node.node_id)
        .execute(&c.pool)
        .await
        .unwrap();
    for (source, generation) in [(old, 1_i64), (newest, 2)] {
        sqlx::query("INSERT INTO observation_sources(node_id,source_id,generation,attempt_id,authority,authority_digest) VALUES($1,$2,$3,$4,'{}',$5)")
            .bind(c.f.node.node_id).bind(source).bind(generation).bind(c.attempt).bind("0".repeat(64))
            .execute(&c.pool).await.unwrap();
    }
    let refuse = async |source: Uuid, generation: i64, reason: &str, at: u64| {
        sqlx::query("INSERT INTO observation_source_refusals(node_id,source_id,generation,reason,message_id,sequence,refused_at_ms) VALUES($1,$2,$3,$4,$5,1,$6)")
            .bind(c.f.node.node_id).bind(source).bind(generation).bind(reason).bind(Uuid::new_v4()).bind(at as i64)
            .execute(&c.pool).await.unwrap();
    };
    // A superseded generation's refusal no longer explains the newest source.
    refuse(old, 1, "provenance", output).await;
    let a = read(now).await;
    assert_eq!(a["activity"]["state"], "awaiting", "{a}");
    assert_eq!(a["activity"]["observation_source"], true);
    assert!(a["activity"]["observation_refusal"].is_null(), "{a}");
    refuse(newest, 2, "parser", output + 1).await;
    let a = read(now).await;
    assert_eq!(a["assessment"], "running_unobserved", "{a}");
    assert_eq!(
        a["activity"]["observation_refusal"],
        json!({"reason": "parser", "refused_at_ms": output + 1})
    );

    // Observations that arrived once and stopped: stale, still a live peer.
    c.observed(output, output).await;
    let a = read(now).await;
    assert_eq!(a["activity"]["state"], "stale", "{a}");
    assert_eq!(a["assessment"], "running_unobserved", "{a}");

    // The peer made no contact within the grace window either: nothing shows
    // the attempt still runs.
    let grace = aq_server::stall::policy::ExecutionPolicy::v1().grace_ms;
    c.terminal(now - grace - 1, output).await;
    let a = read(now).await;
    assert_eq!(a["assessment"], "telemetry_missing", "{a}");
    assert_eq!(a["activity"]["peer_live"], false);
    assert_eq!(a["activity"]["telemetry"], "expired");

    // Declared work and progress still decide before peer contact does.
    c.terminal(now, output).await;
    c.observed(now, now).await;
    assert_eq!(read(now).await["assessment"], "working");
}

/// An open agent wait and a pending owner question explain the silence;
/// neither the question text nor the wait's predicate is read.
async fn declared_waits(c: &Case) {
    let l = &c.f.selection.lineage;
    let wait = Uuid::new_v4();
    sqlx::query("INSERT INTO agent_waits(wait_id,caller_key,operation_id,project_id,workspace_id,task_id,attempt_id,node_id,wait_generation,continuation_generation,predicate_digest,request_digest,phase,revision,next_due_ms,deadline_ms,created_at_ms,snapshot,response) VALUES($1,'k',$2,$3,$4,$5,$6,$7,1,1,'p','r','pending',1,$8,$8,$9,'\\x00','{}')")
        .bind(wait).bind(Uuid::new_v4()).bind(l.project_id).bind(l.workspace_id).bind(l.task_id).bind(c.attempt).bind(c.f.node.node_id)
        .bind((NOW + 10 * MIN) as i64).bind((NOW - MIN) as i64)
        .execute(&c.pool).await.unwrap();
    let decision = Uuid::new_v4();
    sqlx::query("INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,project_id,workspace_id,task_id,session,attempt_generation,question,question_digest,subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,'{}',1,$8,'d','1',1,'pending',$9,$10,$11)")
        .bind(decision).bind(c.attempt).bind(Uuid::new_v4()).bind(c.f.node.node_id).bind(l.project_id).bind(l.workspace_id).bind(l.task_id)
        .bind(QUESTION).bind((NOW + 20 * MIN) as i64).bind(Uuid::new_v4()).bind((NOW - 2 * MIN) as i64)
        .execute(&c.pool).await.unwrap();
    let a = c.own().await;
    assert_eq!(a["assessment"], "declared_wait", "{a}");
    let waits = a["declared_waits"].as_array().unwrap();
    assert_eq!(waits.len(), 2, "{a}");
    assert_eq!(waits[0]["kind"], "agent_wait");
    assert_eq!(waits[0]["id"], json!(wait));
    assert_eq!(waits[0]["state"], "pending");
    assert_eq!(waits[0]["due_at_ms"], NOW + 10 * MIN);
    assert_eq!(waits[1]["kind"], "owner_question");
    assert_eq!(waits[1]["id"], json!(decision));
    assert!(!a.to_string().contains(QUESTION));

    // The wait ended and the question's deadline passed: nothing explains
    // the silence any more.
    sqlx::query("UPDATE agent_waits SET phase='terminal' WHERE wait_id=$1")
        .bind(wait)
        .execute(&c.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE question_decisions SET expires_at_ms=$2 WHERE decision_id=$1")
        .bind(decision)
        .bind((NOW - 1) as i64)
        .execute(&c.pool)
        .await
        .unwrap();
    let a = c.own().await;
    assert_eq!(a["assessment"], "running_unobserved", "{a}");
    assert_eq!(a["declared_waits"].as_array().unwrap().len(), 1);
}

/// The supervisor nudges and stops through its existing guarded operations;
/// the read then shows the nudge, the stop request and the stopped receipt.
async fn nudge_then_stop(c: &Case) {
    c.observed(NOW, NOW - 16 * MIN).await;
    assert_eq!(c.own().await["assessment"], "quiet");
    c.command(
        "session.nudge",
        json!({"operation_id":Uuid::new_v4(),"session_id":c.session,"project_id":c.project,
            "expected_generation":"1","body":"No progress for 16 minutes: continue or report the blocker."}),
    )
    .await;
    let a = c.own().await;
    assert_eq!(a["recovery"]["nudges"], 1, "{a}");
    assert_eq!(a["recovery"]["last_nudge_at_ms"], NOW);
    assert_eq!(a["recovery"]["last_nudge_inbox_only"], false);
    assert_eq!(a["assessment"], "quiet");

    c.command(
        "attempt.cancel",
        json!({"attempt_id":c.attempt,"operation_id":Uuid::new_v4(),"reason":"No progress after a nudge"}),
    )
    .await;
    let a = c.own().await;
    assert_eq!(a["recovery"]["cancel_requested_at_ms"], NOW, "{a}");
    assert!(a["recovery"]["stopped_at_ms"].is_null());

    let auth = context(&c.f).await;
    stopped::record(&c.f.state, &auth, &stop_request(&c.start))
        .await
        .unwrap();
    let a = c.own().await;
    assert_eq!(a["assessment"], "ended", "{a}");
    assert_eq!(a["worker"]["slot"], 2);
    assert_eq!(a["worker"]["boot_id"], json!(c.f.node.boot_id));
    assert_eq!(a["recovery"]["stopped_at_ms"], NOW);
    assert_eq!(a["recovery"]["nudges"], 1);
    // Stopped but unsettled: it still holds its task.
    assert_eq!(a["holds_task"], true);
    assert!(a["replacement"].is_null());
}

/// A stale assignment leaves the unfiltered read; the task read follows it to
/// a replacement and shows whether that replacement actually started.
async fn stale_assignment_and_replacement(c: &Case) {
    c.command(
        "attempt.abandon",
        json!({"attempt_id":c.attempt,"operation_id":Uuid::new_v4(),"reason":"Retire the stopped run"}),
    )
    .await;
    let (status, body) = c.read(json!({"project_id": c.project})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["attempts"], json!([]), "{body}");
    let by_task = || c.read(json!({"project_id": c.project, "task_id": c.task}));
    let (_, body) = by_task().await;
    let attempts = body["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 1, "{body}");
    assert_eq!(attempts[0]["holds_task"], false);
    assert_eq!(attempts[0]["recovery"]["abandoned"], true);
    assert!(attempts[0]["replacement"].is_null());
    let (status, one) = c
        .read(json!({"project_id": c.project, "attempt_id": c.attempt}))
        .await;
    assert_eq!(status, StatusCode::OK, "{one}");
    assert_eq!(one["attempts"][0]["attempt_id"], json!(c.attempt));

    // A replacement holds the task but has not started.
    let replacement = synthetic_attempt(&c.pool, c.attempt, c.task, None).await;
    let (_, body) = by_task().await;
    let attempts = body["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2, "{body}");
    assert_eq!(attempts[0]["attempt_id"], json!(replacement));
    assert!(attempts[0]["worker"]["slot"].is_null());
    assert!(attempts[0]["started_at_ms"].is_null());
    let old = &attempts[1];
    assert_eq!(old["attempt_id"], json!(c.attempt));
    assert_eq!(old["replacement"]["attempt_id"], json!(replacement));
    assert_eq!(old["replacement"]["holds_task"], true);
    assert!(old["replacement"]["started_at_ms"].is_null(), "{old}");

    // It actually starts.
    record_start(&c.pool, replacement, NOW + 1_000).await;
    let (_, body) = by_task().await;
    assert_eq!(
        body["attempts"][1]["replacement"]["started_at_ms"],
        NOW + 1_000,
        "{body}"
    );
    let (_, body) = c.read(json!({"project_id": c.project})).await;
    let attempts = body["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 1, "{body}");
    assert_eq!(attempts[0]["attempt_id"], json!(replacement));
    assert_eq!(attempts[0]["started_at_ms"], NOW + 1_000);
}

/// Another project's attempt and a manual session are never read: an ID
/// naming one is not found, and the other project's path is refused.
async fn other_projects_and_manual_sessions(c: &Case) {
    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
        SELECT $1,1,jsonb_set(binding,'{project_id}',to_jsonb($1::text)),validated_at_ms,binding_observation
        FROM project_execution_bindings WHERE project_id=$2")
        .bind(other).bind(c.project).execute(&c.pool).await.unwrap();
    let foreign_task = Uuid::new_v4();
    let foreign = synthetic_attempt(&c.pool, c.attempt, foreign_task, Some(other)).await;
    let manual = Uuid::new_v4();
    sqlx::query("INSERT INTO manual_agent_sessions(id,actor_id,node_id,project_id,spec,status,stage,created_at_ms,updated_at_ms,worker_seen_at_ms) VALUES($1,$2,$3,$4,'{}','running','running',$5,$5,$5)")
        .bind(manual).bind(c.f.actor).bind(c.f.node.node_id).bind(c.project).bind(NOW as i64)
        .execute(&c.pool).await.unwrap();

    let (status, body) = c.read(json!({"project_id": c.project})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = body.to_string();
    for hidden in [foreign, foreign_task, other, manual] {
        assert!(!text.contains(&hidden.to_string()), "{hidden} in {body}");
    }
    for id in [foreign, manual] {
        let (status, body) = c
            .read(json!({"project_id": c.project, "attempt_id": id}))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}: {body}");
    }
    let (status, body) = c
        .read(json!({"project_id": c.project, "task_id": foreign_task}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["attempts"], json!([]));
    let (status, body) = c.read(json!({"project_id": other})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "supervisor_refused", "{body}");

    // The other project's supervisor reads its own attempt, and only it.
    let token = common::supervisor::supervisor_token(&c.f.state, &c.pool, Some(other)).await;
    let (status, body) = common::supervisor::supervised(
        &c.machine,
        &token,
        "attempt.activity",
        json!({"project_id": other}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let attempts = body["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 1, "{body}");
    assert_eq!(attempts[0]["attempt_id"], json!(foreign));
    assert!(!body.to_string().contains(&c.project.to_string()));
}

#[tokio::test]
async fn refused_ingress_with_a_live_peer_and_fresh_output_holds_the_stall_ladder() {
    use aq_server::stall::{
        engine::{self, Ports, Target, Tick},
        evidence::Explanation,
        ladder::Intent,
        policy::ExecutionPolicy,
        ports::DbPorts,
    };
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let mut c = case().await;
    let policy = ExecutionPolicy::v1();
    let now = NOW + 2 * policy.silence_bound_ms;
    heartbeat(&c, now).await;
    c.token = common::supervisor::supervisor_token(&c.f.state, &c.pool, Some(c.project)).await;
    c.terminal(now, now).await;
    let upload_pool = c.f.state.store.terminal_upload_pool_for_testing();
    let mut held = Vec::new();
    for _ in 0..upload_pool.options().get_max_connections() {
        held.push(upload_pool.acquire().await.unwrap());
    }
    // Body extraction happens before authentication's bounded pool acquisition.
    let request = json!({
        "version":1,"capability":"terminal-relay-v1", "exchange_id":Uuid::new_v4(),"cursor":0,
        "peer":{"kind":"remote","node_id":c.f.node.node_id,"boot_id":c.f.node.boot_id},
        "receipts":[],"epoch_receipts":[],"resize_receipts":[],"fence_acks":[],"frames":[],"snapshots":[],
        "gaps":[{"terminal":{"terminal_id":Uuid::new_v4(),"epoch":1,
            "session":{"kind":"remote","node_id":c.f.node.node_id,"boot_id":c.f.node.boot_id,
                "attempt_id":c.attempt,"session_id":c.session,"assignment_generation":1}},
            "first_missing":1,"last_missing":1}]
    });
    let response = c
        .machine
        .clone()
        .oneshot(
            Request::post("/v1/terminal-relay/upload")
                .header("authorization", format!("Bearer {}", c.f.credential))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(held);
    let activity = c.own().await;
    assert_eq!(activity["activity"]["peer_live"], true);
    assert_eq!(activity["activity"]["output_age_ms"], 0);
    assert_eq!(activity["activity"]["reason"], "telemetry_ingress_refused");
    assert_eq!(
        activity["activity"]["telemetry_ingress_refusal"]["reason"],
        "database_busy"
    );
    assert_eq!(
        activity["activity"]["telemetry_ingress_refusal"]["identity"],
        "claimed"
    );

    let target = Target {
        attempt_id: c.attempt,
        session_id: c.session,
        task_id: c.task,
        project_id: c.project,
        workspace_id: c.f.selection.lineage.workspace_id,
        generation: 1,
    };
    let ports = DbPorts {
        state: c.f.state.clone(),
    };
    let evidence = ports.evidence(&target, &policy, now).await.unwrap();
    assert_eq!(
        evidence.explanation,
        Some(Explanation::TelemetryIngressRefused)
    );
    for time in [
        now,
        now + policy.evidence_window_ms,
        now + 2 * policy.evidence_window_ms,
    ] {
        heartbeat(&c, time).await;
        c.terminal(time, time).await;
        let intent = engine::tick(&c.pool, &ports, &target, Tick::new(&policy, time))
            .await
            .unwrap();
        assert!(intent.is_none() || matches!(intent, Some(Intent::MonitoringIncident { .. })));
    }
    let rung: String = sqlx::query_scalar("SELECT rung FROM stall_episodes WHERE attempt_id=$1")
        .bind(c.attempt)
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert_eq!(rung, "observing");

    // A crash may have left a nudge intent pending before the refusal arrived.
    // Resuming it must not advance the ladder while ingress is unavailable.
    let time = now + 2 * policy.evidence_window_ms;
    let ep = aq_server::stall::store::open(&c.pool, &target, &policy, time)
        .await
        .unwrap();
    let nudge = Intent::Nudge {
        ordinal: 1,
        defer: false,
    };
    let action = engine::Action::new(Uuid::new_v4(), &nudge);
    assert!(
        aq_server::stall::store::commit(&c.pool, (&ep, ep.revision), Some(action), time)
            .await
            .unwrap()
    );
    assert!(
        engine::tick(&c.pool, &ports, &target, Tick::new(&policy, time))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        aq_server::stall::store::pending(&c.pool, ep.episode_id)
            .await
            .unwrap()
            .is_some()
    );
}
