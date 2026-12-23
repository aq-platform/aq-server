//! Research loops wired to playbooks (epic research-loops, task B8): a policy
//! playbook triggered by `aq.research.round_started` runs one round as
//! batches it starts with `research.batch.start` and joins by their handle.
//!
//! Real here: the owner route of `research.loop.start` (and the supervisor
//! owner bridge), the playbook driver (`Driver::quantum`), the engine on
//! protected PostgreSQL, the host's research commands, batch creation and
//! finishing, the owner's task cancel at a deadline and the source edit path.
//! Synthetic: the Graph peer and the aq-git socket (`research_batch`'s
//! fixture), where a test completes tasks and pushes their output files, and
//! the clock, which each quantum moves one second and a test may move past a
//! deadline.
use super::research_batch::Fixture;
use aq_playbook_authoring::{
    self as authoring, Deployer, SourceKind, SourceRecord, compiler::draft, request,
};
use aq_server::{
    AppState,
    playbooks::{
        driver::Driver,
        host_adapters::GatewayGraph,
        inspection::RunView,
        review_domain::CatalogProfile,
        service::{Namespace, Service},
    },
    protected_storage::{KeyFile, Keyring, ProtectionConfig},
};
use axum::{body::Body, http::Request};
use chrono::DateTime;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::PermissionsExt,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
};
use tower::ServiceExt;
use uuid::Uuid;

mod example;

const SOURCE: &str = "policy";
const BINDING: &str = "aq.research.policy";
const MARKDOWN: &str = "Plan experiments, run and score them, review the best one, and stop.\n";
const RESEARCH: [&str; 4] = [
    "research.batch.start",
    "research.round.start",
    "research.loop.stop",
    "research.policy.revise",
];
/// One hour, the plan and review batches' deadline.
const HOUR: i64 = 3_600_000;

/// What the fixture policy is told: how many rounds it runs, the run
/// stage's deadline, and how many planned items get a run task.
#[derive(Clone, Copy)]
struct Policy {
    rounds: u32,
    run_deadline_ms: i64,
    max_items: u32,
    /// A loop ID to name in commands instead of the event's loop ID.
    named_loop: Option<Uuid>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            rounds: 1,
            run_deadline_ms: HOUR,
            max_items: 8,
            named_loop: None,
        }
    }
}

fn input(field: &str) -> Value {
    json!({"op": "ref", "root": "input", "path": [field]})
}
fn bound(root: &str, path: &[&str]) -> Value {
    json!({"op": "ref", "root": root, "path": path})
}
fn literal(value: Value) -> Value {
    json!({"op": "literal", "value": value})
}
fn object(fields: Value) -> Value {
    json!({"op": "object", "fields": fields})
}
fn template(title: &str, body: &str) -> Value {
    literal(json!({"title": title, "body": body,
        "acceptance_criteria": "Write the result to .aq/research/output.json."}))
}
fn invoke(command: &str, bind: &str, input: Value, edges: Value, on_error: &str) -> Value {
    json!({"op": {"kind": "invoke", "command": command, "bind": bind, "retry": null,
        "input": input}, "edges": edges, "on_error": on_error})
}
/// `research.batch.start`: `accepted` goes to `next`, every other outcome
/// and an error stop the loop.
fn batch(bind: &str, mut fields: Value, next: &str) -> Value {
    fields["loop"] = input("loop");
    invoke(
        "research.batch.start",
        bind,
        object(fields),
        json!({"accepted": next, "finished": "abandon", "timed_out": "abandon",
            "refused": "abandon"}),
        "abandon",
    )
}
/// The join on a batch's handle, accepting both of its outcomes.
fn join(handle: &str, key: &str, bind: &str, deadline_ms: i64, next: &str) -> Value {
    json!({"op": {"kind": "join", "members": [bound(handle, &[])], "member_keys": [key],
        "mode": "all", "accepted_outcomes": ["finished", "timed_out"],
        "deadline_ms": deadline_ms, "remaining": "track", "bind": bind},
        "edges": {"completed": next, "no_match": "abandon", "timeout": "abandon"},
        "on_error": "abandon"})
}
fn ret(outcome: &str) -> Value {
    json!({"op": {"kind": "return", "outcome": outcome, "output": literal(Value::Null)},
        "edges": {}, "on_error": null})
}

/// The policy: compare the event's project with its own (return if it is
/// another's) → plan batch → join → run batch of the plan's items, scored →
/// join with a deadline → review batch from the best run → join → revise the
/// policy from the review → start the next round, or stop.
fn policy(project: Uuid, p: Policy) -> Value {
    let event_loop = p.named_loop.map_or_else(
        || json!({"op": "ref", "root": "event", "path": ["loop"]}),
        |id| literal(json!(id)),
    );
    let outcomes: Value = [
        "elsewhere",
        "continued",
        "stopped",
        "abandoned",
        "ended",
        "failed",
    ]
    .iter()
    .map(|outcome| (outcome.to_string(), json!({"type": "null"})))
    .collect::<serde_json::Map<_, _>>()
    .into();
    json!({
        "purpose": "Run one round of a research loop",
        "entries": {"main": {
            "input": {"type": "object", "properties": {
                "project": {"type": "string", "max_length": 4096},
                "loop": {"type": "string", "max_length": 4096},
                "round": {"type": "integer", "minimum": 0, "maximum": 2147483647}},
                "required": ["project", "loop", "round"]},
            "outcomes": outcomes,
            "start": "mine"}},
        "triggers": [{"id": "round", "event": "aq.research.round_started", "entry": "main",
            "input": object(json!({
                "project": {"op": "ref", "root": "event", "path": ["project"]},
                "loop": event_loop,
                "round": {"op": "ref", "root": "event", "path": ["round"]}}))}],
        "steps": {
            "mine": {"op": {"kind": "decide", "predicate": {"op": "eq", "left": input("project"),
                    "right": literal(json!(project.to_string()))}},
                "edges": {"true": "plan", "false": "elsewhere", "unknown": "failed"},
                "on_error": null},
            "plan": batch("plan_op", json!({"batch": literal(json!("plan")),
                "stage": literal(json!("plan")),
                "run": template("Plan the round", "Plan the experiments."),
                "deadline_ms": literal(json!(HOUR))}), "await_plan"),
            "await_plan": join("plan_op", "p", "planned", 2 * HOUR, "run"),
            "run": batch("run_op", json!({"batch": literal(json!("run")),
                "stage": literal(json!("run")),
                "run": template("Run {{item}}", "Try {{item}}."),
                "score": template("Score {{run_task}}", "Score run {{run_task}}."),
                "items_from": bound("planned", &["p", "output", "batch"]),
                "max_items": literal(json!(p.max_items)),
                "deadline_ms": literal(json!(p.run_deadline_ms))}), "await_run"),
            "await_run": join("run_op", "r", "ran", p.run_deadline_ms + HOUR, "review"),
            "review": batch("review_op", json!({"batch": literal(json!("review")),
                "stage": literal(json!("review")),
                "run": template("Review the best run", "Review it and revise the policy."),
                "base_task": bound("ran", &["r", "output", "top", "0", "task"]),
                "deadline_ms": literal(json!(HOUR))}), "await_review"),
            "await_review": join("review_op", "v", "reviewed", 2 * HOUR, "revise"),
            "revise": invoke("research.policy.revise", "revised",
                object(json!({"loop": input("loop"),
                    "review_task": bound("reviewed", &["v", "output", "batch"])})),
                json!({"completed": "next"}), "abandon"),
            "next": {"op": {"kind": "decide", "predicate": {"op": "lt", "left": input("round"),
                    "right": literal(json!(p.rounds))}},
                "edges": {"true": "again", "false": "stop", "unknown": "failed"},
                "on_error": null},
            "again": invoke("research.round.start", "started",
                object(json!({"loop": input("loop")})),
                json!({"started": "continued", "refused": "ended"}), "failed"),
            "stop": invoke("research.loop.stop", "halted",
                object(json!({"loop": input("loop"),
                    "reason": literal(json!("The policy's rounds are done"))})),
                json!({"stopped": "stopped"}), "failed"),
            "abandon": invoke("research.loop.stop", "dropped",
                object(json!({"loop": input("loop"),
                    "reason": literal(json!("A stage of the round could not run"))})),
                json!({"stopped": "abandoned"}), "failed"),
            "elsewhere": ret("elsewhere"),
            "continued": ret("continued"),
            "stopped": ret("stopped"),
            "abandoned": ret("abandoned"),
            "ended": ret("ended"),
            "failed": ret("failed"),
        }
    })
}

/// The policy source as `playbook.source.register` records it.
fn source() -> SourceRecord {
    let commands: BTreeSet<String> = RESEARCH.iter().map(|c| c.to_string()).collect();
    let events = BTreeSet::from(["aq.research.round_started".to_string()]);
    let (_, capabilities) = request::registration_catalog(&commands, &events).unwrap();
    SourceRecord {
        id: SOURCE.into(),
        kind: SourceKind::Registered,
        binding: BINDING.into(),
        scope: "project".into(),
        purpose: "Run a research loop".into(),
        judgment_purpose: aq_internal_work::Purpose::PlaybookCall,
        commands,
        events,
        capabilities,
        facts: vec![],
        callees: vec![],
        revision: 0,
    }
}

fn protection_keys(directory: &std::path::Path) -> Keyring {
    let path = directory.join("key");
    std::fs::write(&path, [9_u8; 32]).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    Keyring::load(&ProtectionConfig {
        active_key_id: "test".into(),
        keys: vec![KeyFile {
            id: "test".into(),
            file: path,
        }],
    })
    .unwrap()
}

async fn start_driver(service: Service, url: reqwest::Url) -> Arc<Driver> {
    let factory = move || {
        let config = url
            .as_str()
            .parse::<aq_playbook_host::postgres_client::Config>();
        let client = (config.unwrap()).connect(aq_playbook_host::postgres_client::NoTls);
        let keys = aq_playbook_host::postgres_storage::ProtectionKeyring::new(
            "research",
            BTreeMap::from([("research".into(), [9; 32])]),
        );
        aq_playbook_host::protected::storage(
            client.map_err(|_| aq_playbook_host::Error::Unknown)?,
            keys.unwrap(),
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(500),
        )
    };
    let limits = aq_playbook_host::Limits::default();
    Arc::new(Driver::start(service, limits, factory).await.unwrap())
}

/// A Host10 namespace on the fixture's project whose policy playbook is in
/// effect, and a clock the test moves.
struct Research {
    f: Fixture,
    state: AppState,
    clock: Arc<AtomicI64>,
    driver: Arc<Driver>,
    owner: Uuid,
    _keys: tempfile::TempDir,
}

impl Research {
    async fn start(p: Policy) -> Self {
        let mut f = Fixture::without_loop().await;
        let clock = Arc::new(AtomicI64::new(1_800_000_000_000));
        let at = clock.clone();
        f.state.clock =
            Arc::new(move || DateTime::from_timestamp_millis(at.load(Ordering::SeqCst)).unwrap());
        let mut state = f.state.clone();
        state.internal_work =
            aq_server::InternalWork::new(f.pool.clone(), state.clock.clone(), None, None).unwrap();
        f.state = state.clone();
        let owner: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE role='owner'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        let keys = tempfile::tempdir().unwrap();
        let namespace = Namespace {
            namespace_id: Uuid::new_v4(),
            generation: 1,
            name: format!("research-{}", Uuid::new_v4()),
            workspace_id: f.workspace,
            project_id: f.project,
            owner_user_id: owner,
        };
        let graph = Arc::new(GatewayGraph(state.agent_access.clone().unwrap()));
        let service = Service::new_host2(
            &state,
            namespace,
            Arc::new(protection_keys(keys.path())),
            CatalogProfile::Host10,
            graph,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        // It collects rounds for every project. Unscoped policies check the
        // project themselves. Scoped activations use the event's project.
        let mut service = service;
        service.installation_routing = true;
        service.initialize(owner).await.unwrap();
        let mut url = reqwest::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
        url.set_path(f._db.options().get_database().unwrap());
        let driver = start_driver(service, url).await;
        state.internal_work.test_engine(driver.clone());

        // The policy source, its grant, and its playbook in effect on its binding.
        let record = source();
        authoring::register(&f.pool, &record, MARKDOWN)
            .await
            .unwrap();
        let catalog = request::pinned_catalog(&record).unwrap();
        let artifact = draft::seal(&draft::Workspace {
            markdown: MARKDOWN.into(),
            record: request::engine_record(&record, "research-loop"),
            catalog: request::catalog_for(&record, &catalog).unwrap(),
            facts: BTreeMap::new(),
            draft: serde_json::from_value(policy(f.project, p)).unwrap(),
        })
        .unwrap_or_else(|faults| panic!("{faults:?}"));
        state
            .ensure_grant(SOURCE, &record.capabilities)
            .await
            .unwrap();
        #[cfg(not(feature = "scoped_playbooks"))]
        {
            state.install(&artifact).await.unwrap();
            state
                .activate(SOURCE, BINDING, &artifact.digest)
                .await
                .unwrap();
        }
        // A scoped installation activates a project's playbooks by role, and
        // has a role for delivery and routing only: the research project
        // (delivery `not_required`) runs its policy in the delivery role. The
        // saved run is put into effect by the next quantum's reconciliation.
        #[cfg(feature = "scoped_playbooks")]
        {
            sqlx::query("INSERT INTO scoped_playbook_settings(key,value,revision) VALUES($1,$2,1)")
                .bind(format!("project.{}.playbooks.delivery", f.project))
                .bind(json!(SOURCE))
                .execute(&f.pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO playbook_authoring_runs(source_id,source_revision,source_digest,
                    facts_digest,record_digest,status,active,artifact_digest,artifact,
                    created_at_ms,finished_at_ms)
                 VALUES($1,1,$2,$2,$2,'saved',true,$3,$4,1,2)",
            )
            .bind(SOURCE)
            .bind(&artifact.content.source.digest)
            .bind(&artifact.digest)
            .bind(sqlx::types::Json(&artifact))
            .execute(&f.pool)
            .await
            .unwrap();
        }
        Self {
            f,
            state,
            clock,
            driver,
            owner,
            _keys: keys,
        }
    }

    /// `research.loop.start` as the owner sends it.
    async fn start_loop(&self, project: Uuid) -> (u16, Value) {
        let app = aq_server::build_admin_router(self.state.clone());
        let body = json!({"source_id": SOURCE, "direction": "higher_is_better"});
        let request = Request::builder()
            .method("POST")
            .uri(format!("/api/projects/{project}/research/loops"))
            .header("content-type", "application/json")
            .header("X-AQ-Request", "1")
            .header("x-aq-dev-email", "owner@localhost")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn started(&self) -> Uuid {
        let (status, body) = self.start_loop(self.f.project).await;
        assert_eq!(status, 200, "{body}");
        body["loop"].as_str().unwrap().parse().unwrap()
    }

    /// One quantum, one second later.
    async fn quantum(&self) {
        self.clock.fetch_add(1000, Ordering::SeqCst);
        self.driver.quantum().await.unwrap();
    }

    /// Quanta until `done` holds.
    async fn until<F, Fut>(&self, what: &str, done: F)
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        for _ in 0..40 {
            self.quantum().await;
            if done().await {
                return;
            }
        }
        let effects: Vec<(String, String, Value)> = sqlx::query_as(
            "SELECT command_name,status,receipt FROM playbook_effects ORDER BY created_at_ms",
        )
        .fetch_all(&self.f.pool)
        .await
        .unwrap();
        let operations: Vec<(String, String, Option<Value>)> = sqlx::query_as(
            "SELECT command_name,status,output FROM playbook_host_operations ORDER BY created_at_ms",
        )
        .fetch_all(&self.f.pool)
        .await
        .unwrap();
        panic!(
            "{what}: batches {:?}, runs {:?}, effects {effects:?}, operations {operations:?}, drive {:?}",
            self.batches().await,
            self.runs().await,
            self.driver.quantum().await,
        );
    }

    /// The loop's batches, oldest first: (id, stage, state).
    async fn batches(&self) -> Vec<(Uuid, String, String)> {
        sqlx::query_as("SELECT id,stage,state FROM research_batches ORDER BY created_at,id")
            .fetch_all(&self.f.pool)
            .await
            .unwrap()
    }

    async fn until_batches(&self, what: &str, count: usize) -> Vec<(Uuid, String, String)> {
        self.until(what, || async { self.batches().await.len() >= count })
            .await;
        self.batches().await
    }

    /// The batch's (run, score) task ids by item; the score is nil in an
    /// unscored batch.
    async fn pairs(&self, batch: Uuid) -> Vec<(Uuid, Uuid)> {
        let rows: Vec<(Uuid, String, Option<Uuid>)> = sqlx::query_as(
            "SELECT task_id,kind,pair_run FROM research_tasks WHERE batch_id=$1
             ORDER BY item_index,kind",
        )
        .bind(batch)
        .fetch_all(&self.f.pool)
        .await
        .unwrap();
        rows.iter()
            .filter(|(_, kind, _)| kind == "run")
            .map(|(run, _, _)| {
                let score = rows.iter().find(|(_, _, pair)| *pair == Some(*run));
                (*run, score.map_or(Uuid::nil(), |(score, _, _)| *score))
            })
            .collect()
    }

    /// The single task of an unscored batch, finished with `output`.
    async fn finish_one(&self, batch: Uuid, output: Value) -> Uuid {
        let pairs = self.pairs(batch).await;
        assert_eq!(pairs.len(), 1, "{pairs:?}");
        let task = pairs[0].0;
        self.f.push(task, Some(output.to_string().as_bytes())).await;
        self.f.complete(task);
        task
    }

    /// The run finished and its score task wrote `score`.
    async fn score(&self, (run, score): (Uuid, Uuid), value: f64) {
        self.f.complete(run);
        self.f
            .push(
                score,
                Some(json!({ "score": value }).to_string().as_bytes()),
            )
            .await;
        self.f.complete(score);
    }

    async fn runs(&self) -> Vec<RunView> {
        let page = self.driver.inspect_runs(self.owner, Default::default());
        page.await.unwrap().items
    }

    /// The operation of the batch's `research.batch.start`: status and output.
    async fn operation(&self, batch: Uuid) -> (String, Option<Value>) {
        sqlx::query_as(
            "SELECT status,output FROM playbook_host_operations
             WHERE command_name='research.batch.start' AND subject_id=$1",
        )
        .bind(batch.to_string())
        .fetch_one(&self.f.pool)
        .await
        .unwrap()
    }

    async fn loop_state(&self, id: Uuid) -> String {
        sqlx::query_scalar("SELECT state FROM research_loops WHERE id=$1")
            .bind(id)
            .fetch_one(&self.f.pool)
            .await
            .unwrap()
    }

    async fn until_stopped(&self, id: Uuid) {
        self.until("the loop stops", || async {
            self.loop_state(id).await == "stopped"
        })
        .await;
    }

    /// Quanta until `count` runs have ended; the runs that ended, newest first.
    async fn until_runs_end(&self, count: usize) -> Vec<RunView> {
        let ended = || async {
            let runs = self.runs().await;
            let ended: Vec<RunView> = runs
                .into_iter()
                .filter(|run| run.status == "completed")
                .collect();
            ended
        };
        self.until("the runs end", || async { ended().await.len() >= count })
            .await;
        ended().await
    }

    /// Plans three items: the plan batch's task writes them.
    async fn plan(&self) -> Uuid {
        let batches = self.until_batches("the plan batch starts", 1).await;
        assert_eq!(batches[0].1, "plan");
        self.finish_one(batches[0].0, json!({"items": ["a", "b", "c"]}))
            .await;
        batches[0].0
    }

    /// The source's stored document and its revision.
    async fn document(&self) -> (String, u64) {
        authoring::stored_markdown(&self.f.pool, SOURCE)
            .await
            .unwrap()
            .unwrap()
    }

    async fn active_artifact(&self) -> String {
        #[cfg(feature = "scoped_playbooks")]
        let binding = authoring::scoped_activations::binding(self.f.project, BINDING);
        #[cfg(not(feature = "scoped_playbooks"))]
        let binding = BINDING.to_owned();
        self.driver.inspect_binding(binding).await.unwrap()["artifact"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// One whole round whose review task writes `review`; returns the loop.
    async fn one_round(&self, review: Value) -> Uuid {
        let id = self.started().await;
        self.plan().await;
        let batches = self.until_batches("the run batch starts", 2).await;
        let pairs = self.pairs(batches[1].0).await;
        for (pair, score) in pairs.iter().zip([0.25, 0.75, 0.5]) {
            self.score(*pair, score).await;
        }
        let batches = self.until_batches("the review batch starts", 3).await;
        self.finish_one(batches[2].0, review).await;
        self.until_runs_end(1).await;
        id
    }
}

#[tokio::test]
async fn a_loop_runs_one_round_end_to_end() {
    let r = Research::start(Policy::default()).await;
    let id = r.started().await;
    let plan = r.plan().await;

    let batches = r.until_batches("the run batch starts", 2).await;
    let run = batches[1].0;
    let pairs = r.pairs(run).await;
    assert_eq!(
        pairs.len(),
        3,
        "one run and one score task per planned item"
    );
    // The plan batch's operation completed `finished` before the run started.
    let (status, output) = r.operation(plan).await;
    assert_eq!(status, "finished");
    let output = output.unwrap();
    assert_eq!(
        (&output["tasks"], &output["finished"], &output["dropped"]),
        (&json!(1), &json!(1), &json!(0))
    );
    for (pair, score) in pairs.iter().zip([0.25, 0.75, 0.5]) {
        r.score(*pair, score).await;
    }

    let batches = r.until_batches("the review batch starts", 3).await;
    // The run stage's join output: counts, the ranked top in millionths and
    // the loop's facts after the scored stage.
    let (status, output) = r.operation(run).await;
    assert_eq!(status, "finished");
    let output = output.unwrap();
    assert_eq!(
        output,
        json!({"batch": run, "tasks": 6, "dropped": 0, "finished": 3, "failed": 0,
            "cancelled": 0, "unscored": 0,
            "top": [{"task": pairs[1].0, "score": 750_000}, {"task": pairs[2].0, "score": 500_000},
                {"task": pairs[0].0, "score": 250_000}],
            "round": 1, "best_score": 750_000, "best_task": pairs[1].0,
            "rounds_since_improvement": 0})
    );
    // The review starts from the best run.
    let base: Option<Uuid> =
        sqlx::query_scalar("SELECT base_task FROM research_tasks WHERE batch_id=$1")
            .bind(batches[2].0)
            .fetch_one(&r.f.pool)
            .await
            .unwrap();
    assert_eq!(base, Some(pairs[1].0));
    r.finish_one(batches[2].0, json!({"notes": "nothing to change"}))
        .await;

    r.until_stopped(id).await;
    let runs = r.until_runs_end(1).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].outcome.as_deref(), Some("stopped"), "{runs:?}");
    let stages: Vec<_> = r.batches().await.into_iter().map(|b| (b.1, b.2)).collect();
    assert_eq!(
        stages,
        [
            ("plan".into(), "finished".into()),
            ("run".into(), "finished".into()),
            ("review".into(), "finished".into())
        ]
    );
    // One handle per stage: one operation per batch.
    let operations: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM playbook_host_operations WHERE command_name='research.batch.start'",
    )
    .fetch_one(&r.f.pool)
    .await
    .unwrap();
    assert_eq!(operations, 3);
    driver_stop(&r).await;
}

#[tokio::test]
async fn a_run_stage_that_passes_its_deadline_follows_the_timed_out_outcome() {
    let deadline = 10 * 60_000;
    let r = Research::start(Policy {
        run_deadline_ms: deadline,
        ..Policy::default()
    })
    .await;
    let id = r.started().await;
    r.plan().await;
    let batches = r.until_batches("the run batch starts", 2).await;
    let run = batches[1].0;
    let pairs = r.pairs(run).await;
    r.score(pairs[0], 0.25).await;
    r.score(pairs[2], 0.5).await;
    // Item 1's run never finishes.
    r.quantum().await;
    assert_eq!(r.operation(run).await.0, "running");

    r.clock.fetch_add(deadline, Ordering::SeqCst);
    let batches = r.until_batches("the review batch starts", 3).await;
    let (status, output) = r.operation(run).await;
    assert_eq!(status, "timed_out");
    let output = output.unwrap();
    assert_eq!(
        output["top"],
        json!([{"task": pairs[2].0, "score": 500_000}, {"task": pairs[0].0, "score": 250_000}])
    );
    assert_eq!(
        (&output["finished"], &output["cancelled"]),
        (&json!(2), &json!(1))
    );
    // The straggler and its score task were cancelled through the owner's cancel.
    assert_eq!(r.f.task_state(pairs[1].0), "canceled");
    assert_eq!(r.f.task_state(pairs[1].1), "canceled");
    r.finish_one(batches[2].0, json!({})).await;
    r.until_stopped(id).await;
    let runs = r.until_runs_end(1).await;
    assert_eq!(runs[0].outcome.as_deref(), Some("stopped"));
    driver_stop(&r).await;
}

#[tokio::test]
async fn the_policy_starts_a_second_round() {
    let r = Research::start(Policy {
        rounds: 2,
        ..Policy::default()
    })
    .await;
    let id = r.one_round(json!({})).await;
    let runs = r.until_runs_end(1).await;
    assert_eq!(runs[0].outcome.as_deref(), Some("continued"), "{runs:?}");
    // `research.round.start` queued round 2, sent once; it starts a second
    // run, which starts its own plan batch.
    r.until("the second round starts", || async {
        r.runs().await.len() == 2 && r.batches().await.len() == 4
    })
    .await;
    let rounds: Vec<(i64, bool)> = sqlx::query_as(
        "SELECT round,announced_at IS NOT NULL FROM research_rounds WHERE loop_id=$1 ORDER BY round",
    )
    .bind(id)
    .fetch_all(&r.f.pool)
    .await
    .unwrap();
    assert_eq!(rounds, [(1, true), (2, true)]);
    assert_eq!(r.batches().await[3].1, "plan");
    assert_eq!(r.loop_state(id).await, "running");
    driver_stop(&r).await;
}

/// Binds a second project, like the fixture's, and starts its loop.
async fn other_project_loop(r: &Research, other: Uuid) -> Uuid {
    sqlx::query(
        "INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
         SELECT $1,revision,jsonb_set(binding,'{project_id}',to_jsonb($1::text)),validated_at_ms,binding_observation
         FROM project_execution_bindings WHERE project_id=$2",
    )
    .bind(other)
    .bind(r.f.project)
    .execute(&r.f.pool)
    .await
    .unwrap();
    aq_server::research::start_loop_and_round(
        &r.state,
        other,
        SOURCE.into(),
        aq_research::summary::Direction::LowerIsBetter,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn another_projects_event_starts_nothing() {
    let r = Research::start(Policy::default()).await;
    let project = Uuid::new_v4();
    let other = other_project_loop(&r, project).await;
    #[cfg(feature = "scoped_playbooks")]
    r.until("the other project's event is delivered", || async {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM playbook_outbox
             WHERE fanout_complete AND engine_receipt->>'project_id'=$1)",
        )
        .bind(project.to_string())
        .fetch_one(&r.f.pool)
        .await
        .unwrap()
    })
    .await;
    #[cfg(not(feature = "scoped_playbooks"))]
    {
        let runs = r.until_runs_end(1).await;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].outcome.as_deref(), Some("elsewhere"), "{runs:?}");
    }
    for _ in 0..3 {
        r.quantum().await;
    }
    assert!(r.batches().await.is_empty(), "no batch was started");
    assert_eq!(
        r.runs().await.len(),
        usize::from(!cfg!(feature = "scoped_playbooks"))
    );
    assert_eq!(r.loop_state(other).await, "running");
    driver_stop(&r).await;
}

/// A command naming a loop of another project than the playbook's is
/// refused `loop_not_found`. The policy's own round triggers it, and it
/// names a loop from a different project in its commands.
#[tokio::test]
async fn a_loop_of_another_project_is_refused_loop_not_found() {
    let other = Uuid::new_v4();
    let r = Research::start(Policy {
        named_loop: Some(other),
        ..Policy::default()
    })
    .await;
    sqlx::query(
        "INSERT INTO research_loops(id,project_id,source_id,state,direction,created_at)
         VALUES($1,$2,$3,'running','lower_is_better',$4)",
    )
    .bind(other)
    .bind(Uuid::new_v4())
    .bind(SOURCE)
    .bind((r.state.clock)())
    .execute(&r.f.pool)
    .await
    .unwrap();
    r.started().await;
    let runs = r.until_runs_end(1).await;
    assert_eq!(runs[0].outcome.as_deref(), Some("failed"), "{runs:?}");
    let detail = r
        .driver
        .inspect_run_timeline(r.owner, runs[0].id.clone(), Default::default())
        .await
        .unwrap();
    let refusals: BTreeSet<_> = detail
        .effects
        .items
        .iter()
        .map(|effect| (effect.command.clone(), effect.status.clone()))
        .collect();
    assert_eq!(
        refusals,
        BTreeSet::from([
            ("research.batch.start".to_string(), "rejected".to_string()),
            ("research.loop.stop".to_string(), "rejected".to_string())
        ]),
        "{detail:?}"
    );
    // The host's refusal is the reason the engine records for each.
    assert_eq!(
        aq_server::playbooks::domain::Error::Refused("loop_not_found").to_string(),
        "loop_not_found"
    );
    assert!(r.batches().await.is_empty());
    assert_eq!(r.loop_state(other).await, "running");
    driver_stop(&r).await;
}

#[tokio::test]
async fn a_stopped_loop_refuses_a_new_round() {
    let r = Research::start(Policy {
        rounds: 2,
        ..Policy::default()
    })
    .await;
    let id = r.started().await;
    r.plan().await;
    let batches = r.until_batches("the run batch starts", 2).await;
    for pair in r.pairs(batches[1].0).await {
        r.score(pair, 0.5).await;
    }
    let batches = r.until_batches("the review batch starts", 3).await;
    // The owner stops the loop while its review runs; the policy then asks
    // for round 2.
    aq_server::research::stop_loop(&r.state, id, "the owner stopped it")
        .await
        .unwrap();
    r.finish_one(batches[2].0, json!({})).await;
    let runs = r.until_runs_end(1).await;
    assert_eq!(runs[0].outcome.as_deref(), Some("ended"), "{runs:?}");
    let receipt: Value = sqlx::query_scalar(
        "SELECT receipt FROM playbook_effects WHERE command_name='research.round.start'",
    )
    .fetch_one(&r.f.pool)
    .await
    .unwrap();
    assert_eq!(receipt, json!({"reason": "loop_stopped"}));
    let rounds: i64 = sqlx::query_scalar("SELECT count(*) FROM research_rounds WHERE loop_id=$1")
        .bind(id)
        .fetch_one(&r.f.pool)
        .await
        .unwrap();
    assert_eq!(rounds, 1, "only the owner's round 1");
    for _ in 0..3 {
        r.quantum().await;
    }
    assert_eq!(r.runs().await.len(), 1, "no second run");
    // The project may start a new loop; one runs at a time.
    let (status, body) = r.start_loop(r.f.project).await;
    assert_eq!(status, 200, "{body}");
    let (status, _) = r.start_loop(r.f.project).await;
    assert_eq!(status, 409, "one running loop per project");
    driver_stop(&r).await;
}

#[tokio::test]
async fn a_plan_longer_than_max_items_is_cut_and_the_drop_is_reported() {
    let r = Research::start(Policy {
        max_items: 2,
        ..Policy::default()
    })
    .await;
    r.started().await;
    r.plan().await;
    let batches = r.until_batches("the run batch starts", 2).await;
    let run = batches[1].0;
    let pairs = r.pairs(run).await;
    assert_eq!(pairs.len(), 2, "two of the three planned items");
    let bodies: Vec<String> = {
        let graph = r.f.graph.lock().unwrap();
        pairs
            .iter()
            .map(|(task, _)| graph.nodes[task]["title"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(bodies, [r#"Run "a""#, r#"Run "b""#]);
    for pair in &pairs {
        r.score(*pair, 1.0).await;
    }
    r.until("the run batch is answered", || async {
        r.operation(run).await.0 != "running"
    })
    .await;
    let output = r.operation(run).await.1.unwrap();
    assert_eq!(
        (&output["dropped"], &output["tasks"]),
        (&json!(1), &json!(4))
    );
    driver_stop(&r).await;
}

#[tokio::test]
async fn a_refused_batch_reaches_the_policy_as_a_command_error() {
    let r = Research::start(Policy::default()).await;
    let id = r.started().await;
    // A batch of the loop is already open when the policy starts its plan.
    let open = aq_server::research::StartBatch {
        loop_id: id,
        batch_id: Uuid::new_v4(),
        spec: aq_research::plan::BatchSpec {
            stage: "elsewhere".into(),
            run: aq_research::plan::Template {
                title: "Open".into(),
                body: "Open.".into(),
                acceptance_criteria: "None.".into(),
                role: None,
                labels: vec![],
            },
            score: None,
            items: vec![],
            base_task: None,
        },
        deadline_at: (r.state.clock)() + chrono::TimeDelta::days(1),
    };
    aq_server::research::start_batch(&r.state, open)
        .await
        .unwrap();
    r.until_stopped(id).await;
    let runs = r.until_runs_end(1).await;
    assert_eq!(runs[0].outcome.as_deref(), Some("abandoned"), "{runs:?}");
    let refused: Vec<Value> = sqlx::query_scalar(
        "SELECT receipt FROM playbook_effects WHERE command_name='research.batch.start'",
    )
    .fetch_all(&r.f.pool)
    .await
    .unwrap();
    assert_eq!(refused, [json!({"reason": "batch_open"})]);
    assert_eq!(r.batches().await.len(), 1, "the policy created no batch");
    driver_stop(&r).await;
}

#[tokio::test]
async fn a_review_with_a_policy_submits_a_source_edit() {
    let r = Research::start(Policy::default()).await;
    let (_, before) = r.document().await;
    let revised = format!("{MARKDOWN}Score only runs that finished in time.\n");
    r.one_round(json!({ "policy": revised })).await;
    let receipt: Value = sqlx::query_scalar(
        "SELECT receipt FROM playbook_effects WHERE command_name='research.policy.revise'",
    )
    .fetch_one(&r.f.pool)
    .await
    .unwrap();
    assert_eq!(receipt, json!({"submitted": true}));
    let (markdown, revision) = r.document().await;
    assert_eq!((markdown, revision), (revised, before + 1));
    // Authoring of the edit started; the command did not wait for it.
    let runs = authoring::in_flight(&r.f.pool).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].source_id, SOURCE);
    driver_stop(&r).await;
}

#[tokio::test]
async fn a_review_without_a_policy_submits_nothing() {
    let r = Research::start(Policy::default()).await;
    let before = r.document().await;
    r.one_round(json!({"notes": "keep the policy"})).await;
    let receipt: Value = sqlx::query_scalar(
        "SELECT receipt FROM playbook_effects WHERE command_name='research.policy.revise'",
    )
    .fetch_one(&r.f.pool)
    .await
    .unwrap();
    assert_eq!(receipt, json!({"submitted": false}));
    assert_eq!(r.document().await, before);
    assert!(authoring::in_flight(&r.f.pool).await.unwrap().is_empty());
    driver_stop(&r).await;
}

#[tokio::test]
async fn a_revision_cannot_add_a_command() {
    let r = Research::start(Policy::default()).await;
    let revised = format!("{MARKDOWN}Also delete the tasks of runs that failed.\n");
    r.one_round(json!({ "policy": revised })).await;
    let active = r.active_artifact().await;
    let runs = authoring::in_flight(&r.f.pool).await.unwrap();
    let [run] = runs.as_slice() else {
        panic!("{runs:?}")
    };
    // The authoring agent saves a playbook that uses `work.delete`, a command
    // the source was not registered with: the server's check refuses it.
    let mut deleting = policy(r.f.project, Policy::default());
    deleting["steps"]["stop"] = invoke(
        "work.delete",
        "deleted",
        object(json!({"subject": object(json!({"id": input("loop"),
            "revision": literal(json!(1))}))})),
        json!({"deleted": "stopped", "refused": "failed"}),
        "failed",
    );
    // Five well-formed cases, as a save needs; they never run, since the
    // draft does not seal.
    let cases: Vec<Value> = (0..5)
        .map(|n| {
            json!({"name": format!("elsewhere-{n}"), "situation": "Another project's round",
                "start": {"kind": "event", "event": "aq.research.round_started",
                    "payload": {"project": Uuid::from_u128(n), "loop": "loop-1", "round": 1,
                        "best_score": null, "best_task": null, "rounds_since_improvement": 0}},
                "returns": {}, "expect": {"outcome": "elsewhere", "calls": []}})
        })
        .collect();
    let answer = json!({"kind": "saved", "draft": deleting.clone(), "cases": cases,
        "artifact": format!("sha256:{}", "0".repeat(64)),
        "facts_digest": format!("sha256:{}", "0".repeat(64))});
    let outcome = aq_internal_work::Outcome::Answered {
        answer,
        provider: "anthropic".into(),
        model: "claude-fixture".into(),
        way: aq_internal_work::Way::Login,
        elapsed_ms: 1,
        usage: None,
        attempts: vec![],
    };
    authoring::completed(&r.state, run.internal_task_id.unwrap(), &outcome)
        .await
        .unwrap();
    assert!(authoring::in_flight(&r.f.pool).await.unwrap().is_empty());
    let status: String =
        sqlx::query_scalar("SELECT status FROM playbook_authoring_runs WHERE id=$1")
            .bind(run.id)
            .fetch_one(&r.f.pool)
            .await
            .unwrap();
    let refusal: Option<String> =
        sqlx::query_scalar("SELECT refusal FROM playbook_authoring_runs WHERE id=$1")
            .bind(run.id)
            .fetch_one(&r.f.pool)
            .await
            .unwrap();
    assert_eq!(status, "refused", "{refusal:?}");
    // What refused it: the source's catalog has no `work.delete`.
    let record = source();
    let catalog = request::pinned_catalog(&record).unwrap();
    let faults = draft::seal(&draft::Workspace {
        markdown: MARKDOWN.into(),
        record: request::engine_record(&record, "research-loop"),
        catalog: request::catalog_for(&record, &catalog).unwrap(),
        facts: BTreeMap::new(),
        draft: serde_json::from_value(deleting).unwrap(),
    })
    .unwrap_err();
    assert!(format!("{faults:?}").contains("work.delete"), "{faults:?}");
    assert_eq!(r.active_artifact().await, active);
    let record = authoring::get(&r.f.pool, SOURCE).await.unwrap().unwrap();
    assert!(!record.commands.contains("work.delete"));
    driver_stop(&r).await;
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn a_project_supervisor_cannot_start_another_projects_loop() {
    use crate::common::supervisor::{supervised, supervisor_token};
    use axum::http::StatusCode;
    let r = Research::start(Policy::default()).await;
    let owner = aq_server::build_admin_router(r.state.clone());
    let machine = aq_server::build_worker_router_with_owner_app(r.state.clone(), owner);
    let params = |project: Uuid| json!({"project_id": project, "source_id": SOURCE, "direction": "higher_is_better"});
    let project = supervisor_token(&r.state, &r.f.pool, Some(r.f.project)).await;
    let other = Uuid::new_v4();
    let (status, out) = supervised(&machine, &project, "research.loop.start", params(other)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(
        out["message"],
        "Project supervisor can act only on its own project"
    );
    let loops: i64 = sqlx::query_scalar("SELECT count(*) FROM research_loops")
        .fetch_one(&r.f.pool)
        .await
        .unwrap();
    assert_eq!(loops, 0);
    // The global supervisor starts the project's loop through the owner bridge.
    let global = supervisor_token(&r.state, &r.f.pool, None).await;
    let (status, out) = supervised(
        &machine,
        &global,
        "research.loop.start",
        params(r.f.project),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let id: Uuid = out["result"]["loop"]
        .as_str()
        .or(out["loop"].as_str())
        .unwrap_or_else(|| panic!("{out}"))
        .parse()
        .unwrap();
    assert_eq!(r.loop_state(id).await, "running");
    driver_stop(&r).await;
}

async fn driver_stop(r: &Research) {
    r.driver.stop().await.unwrap();
}
