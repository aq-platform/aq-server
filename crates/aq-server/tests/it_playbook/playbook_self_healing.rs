//! Host catalog 2.15.0 (task 3924b7cf): a sealed playbook runs the
//! self-healing commands only when the owner turned on each command's
//! Setting, and the recovery events start its runs once each.
use crate::common;
use aq_playbook_host::model::*;
use aq_server::playbooks::{
    domain::{GrantScope, Namespace, Result as HostResult},
    driver::Driver,
    host_adapters::WorkGraph,
    review_domain::{CatalogProfile, SELF_HEALING_CAPABILITIES},
    service::{PrepareRequest, Service},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, atomic::Ordering},
};
use uuid::Uuid;

const BINDING: &str = "aq.self-healing";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
/// Each entry of the test playbook and the command it invokes.
const ENTRIES: [(&str, &str); 5] = [
    ("deploy", "server.deploy"),
    ("rollout", "worker.rollout.start"),
    ("release", "worker.slot.release"),
    ("recover", "worker.slot.recover"),
    ("escalate", "owner.escalate"),
];

struct NoGraph;
#[async_trait::async_trait]
impl WorkGraph for NoGraph {
    async fn node(&self, _: Uuid, _: Uuid) -> HostResult<Option<Value>> {
        Ok(None)
    }
    async fn mutate(&self, _: Uuid, _: Value) -> HostResult<(u16, Value)> {
        panic!("no graph writes")
    }
}

struct Env {
    f: common::profiled::Fixture,
    service: Service,
    driver: Driver,
    grant: Uuid,
    activation: u64,
}

fn protected_factory(
    f: &common::profiled::Fixture,
) -> impl FnOnce() -> std::result::Result<
    aq_playbook_host::postgres_storage::PostgresStorage,
    aq_playbook_host::Error,
> + Send
+ 'static {
    let mut url = reqwest::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    url.set_path(f.db.options().get_database().unwrap());
    move || {
        let client = url
            .as_str()
            .parse::<aq_playbook_host::postgres_client::Config>()
            .unwrap()
            .connect(aq_playbook_host::postgres_client::NoTls)
            .map_err(|_| aq_playbook_host::Error::Unknown)?;
        let keys = aq_playbook_host::postgres_storage::ProtectionKeyring::new(
            "heal",
            BTreeMap::from([("heal".into(), [15; 32])]),
        )
        .unwrap();
        aq_playbook_host::protected::storage(
            client,
            keys,
            std::time::Duration::from_secs(2),
            std::time::Duration::from_millis(100),
        )
    }
}

fn reference(contract: &str, fingerprint: String) -> ContractRef {
    ContractRef {
        name: contract.into(),
        fingerprint,
    }
}

fn step(op: Operation, edges: BTreeMap<String, String>, on_error: Option<&str>) -> Step {
    Step {
        op,
        edges,
        on_error: on_error.map(str::to_owned),
    }
}

fn returns(outcome: &str, output: Expr) -> Step {
    step(
        Operation::Return {
            outcome: outcome.into(),
            output,
        },
        BTreeMap::new(),
        None,
    )
}

/// One entry per self-healing command: it invokes the command with the
/// entry's input and returns the command's answer as its own outcome. Two
/// more entries are started by the recovery events and return their payload.
fn artifact() -> Artifact {
    let catalog = aq_playbook_host::catalog_2_15();
    let mut entries = BTreeMap::new();
    let mut steps = BTreeMap::new();
    let mut registry = Registry::default();
    for (entry, name) in ENTRIES {
        let contract = catalog.commands[name].clone();
        let mut outcomes = contract.outcomes.clone();
        outcomes.insert("error".into(), Schema::Null);
        let invoke = format!("{entry}-invoke");
        entries.insert(
            entry.to_owned(),
            EntryPoint {
                input: contract.input.clone(),
                outcomes,
                start: invoke.clone(),
            },
        );
        // Each step binds its own root.
        let answer = format!("{entry}_answer");
        let mut edges: BTreeMap<String, String> = BTreeMap::new();
        for outcome in contract.outcomes.keys() {
            let to = format!("{entry}-{outcome}");
            steps.insert(
                to.clone(),
                returns(outcome, Expr::reference(answer.clone())),
            );
            edges.insert(outcome.to_string(), to);
        }
        let error = format!("{entry}-error");
        steps.insert(error.clone(), returns("error", Expr::literal(Value::Null)));
        steps.insert(
            invoke,
            step(
                Operation::Invoke {
                    command: reference(name, contract.fingerprint().unwrap()),
                    input: Expr::reference("input"),
                    bind: answer,
                    retry: None,
                },
                edges,
                Some(&error),
            ),
        );
        registry.commands.insert(name.into(), contract);
    }
    let mut triggers = vec![];
    for (entry, name) in [
        ("signature", aq_playbook_host::FAILURE_SIGNATURE),
        ("stalled", aq_playbook_host::NO_PROGRESS),
    ] {
        let event = catalog.events[name].clone();
        let done = format!("{entry}-seen");
        entries.insert(
            entry.to_owned(),
            EntryPoint {
                input: event.payload.clone(),
                outcomes: BTreeMap::from([("seen".into(), event.payload.clone())]),
                start: done.clone(),
            },
        );
        steps.insert(done, returns("seen", Expr::reference("input")));
        triggers.push(Trigger {
            id: entry.into(),
            event: reference(name, event.fingerprint().unwrap()),
            entry: entry.into(),
            input: Expr::reference("event"),
        });
        registry.events.insert(name.into(), event);
    }
    Artifact::seal(ArtifactContent {
        format_version: 1,
        compiler: "self-healing test".into(),
        source: SourceBinding {
            digest: hash_bytes(b"self-healing test source"),
            header: SourceHeader {
                format_version: 1,
                id: "self-healing".into(),
                scope: "project".into(),
                interfaces: entries.keys().cloned().collect(),
                definitions: BTreeSet::new(),
            },
        },
        playbook: Playbook {
            id: "self-healing".into(),
            purpose: "Ship, roll and recover AQ's own fixes".into(),
            scope: "project".into(),
            entries,
            steps,
            triggers,
            limits: Limits::default(),
            required_capabilities: SELF_HEALING_CAPABILITIES
                .iter()
                .map(|c| c.to_string())
                .collect(),
        },
        registry,
        dependencies: BTreeMap::new(),
        definitions: BTreeMap::new(),
        source_map: BTreeMap::new(),
    })
    .unwrap()
}

async fn setup() -> Env {
    let f = common::profiled::fixture().await;
    common::profiled::insert(&f).await;
    let l = f.selection.lineage.clone();
    let service = Service::new_host2(
        &f.state,
        Namespace {
            namespace_id: Uuid::new_v4(),
            generation: 1,
            name: format!("self-healing-{}", Uuid::new_v4()),
            workspace_id: l.workspace_id,
            project_id: l.project_id,
            owner_user_id: f.actor,
        },
        Arc::new(super::playbook_fixtures::keyring()),
        CatalogProfile::Host11,
        Arc::new(NoGraph),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    service.initialize(f.actor).await.unwrap();
    let grant = Uuid::new_v4();
    let scope = GrantScope {
        workspace_id: l.workspace_id,
        project_id: l.project_id,
        recipients: vec![],
        capabilities: SELF_HEALING_CAPABILITIES
            .iter()
            .map(|c| c.to_string())
            .collect(),
    };
    let now = (f.state.clock)().timestamp_millis();
    service
        .grant(f.actor, grant, scope, now + 86_400_000)
        .await
        .unwrap();
    let driver = Driver::start(
        service.clone(),
        aq_playbook_host::Limits::default(),
        protected_factory(&f),
    )
    .await
    .unwrap();
    let artifact = artifact();
    driver.install(artifact.clone()).await.unwrap();
    let activation = driver
        .activate(BINDING.into(), artifact.digest.clone(), grant, 1)
        .await
        .unwrap()["revision"]
        .as_u64()
        .unwrap();
    Env {
        f,
        service,
        driver,
        grant,
        activation,
    }
}

impl Env {
    fn now(&self) -> i64 {
        (self.f.state.clock)().timestamp_millis()
    }

    async fn pool(&self) -> sqlx::PgPool {
        self.f.db.pool().await
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&self.pool().await)
            .await
            .unwrap()
    }

    /// Turns the owner Settings `fields` on.
    async fn enable(&self, fields: &[&str]) {
        let on: serde_json::Map<String, Value> =
            fields.iter().map(|f| (f.to_string(), json!(1))).collect();
        sqlx::query(
            "UPDATE role_settings SET supervisor=COALESCE(supervisor,'{}'::jsonb)||$1 WHERE singleton",
        )
        .bind(Value::Object(on))
        .execute(&self.pool().await)
        .await
        .unwrap();
    }

    fn input(&self, entry: &str) -> Value {
        let node = Uuid::new_v4().to_string();
        match entry {
            "deploy" => json!({"commit": COMMIT, "reason": "roll the fix"}),
            "rollout" => json!({"canary_node": node, "revision": COMMIT, "reason": "roll the fix"}),
            "release" => json!({"node": node, "slot": 2}),
            "recover" => json!({"node": node, "slot": 2, "archive_id": Uuid::new_v4().to_string()}),
            "escalate" => json!({
                "project": self.service.namespace.project_id.to_string(), "task": null,
                "decision_id": Uuid::new_v4().to_string(), "revision": 1,
                "decision": "Roll the worker back?", "choices": ["yes", "no"],
                "recommended_choice": "yes", "rationale": null,
            }),
            _ => unreachable!(),
        }
    }

    /// Runs `entry` to its end and answers its outcome and the command's
    /// receipt, the effect row the host recorded.
    async fn run(&self, entry: &str) -> (String, Value) {
        let request = PrepareRequest {
            request_id: Uuid::new_v4(),
            grant_id: self.grant,
            grant_revision: 1,
            binding: BINDING.into(),
            expected_activation_revision: self.activation,
            entry: entry.into(),
            input: self.input(entry),
        };
        self.service
            .prepare(self.f.actor, request.clone())
            .await
            .unwrap();
        let run = self
            .driver
            .admission(self.f.actor, request.request_id, false)
            .await
            .unwrap()
            .receipt
            .unwrap()
            .run_id;
        for _ in 0..32 {
            self.driver.quantum().await.unwrap();
            let view = self.driver.inspect_run(run.clone()).await.unwrap()["items"][0].clone();
            if view["status"] == "completed" {
                let receipt: Value = sqlx::query_scalar(
                    "SELECT jsonb_build_object('status',status,'receipt',receipt)
                     FROM playbook_effects WHERE run_id=$1",
                )
                .bind(&run)
                .fetch_one(&self.pool().await)
                .await
                .unwrap();
                return (view["outcome"].as_str().unwrap().to_owned(), receipt);
            }
            assert_ne!(view["status"], "failed", "{view}");
            self.f.time.fetch_add(1_000, Ordering::SeqCst);
        }
        panic!("{entry} did not finish");
    }

    async fn runs_of(&self, entry: &str) -> Vec<String> {
        self.driver
            .inspect_runs(self.f.actor, Default::default())
            .await
            .unwrap()
            .items
            .into_iter()
            .filter(|run| run.entry == entry)
            .map(|run| format!("{}:{}", run.status, run.outcome.unwrap_or_default()))
            .collect()
    }
}

fn refusal(receipt: &Value) -> (&str, &str) {
    (
        receipt["receipt"]["reason"].as_str().unwrap_or_default(),
        receipt["receipt"]["detail"].as_str().unwrap_or_default(),
    )
}

#[tokio::test]
async fn a_sealed_playbook_cannot_run_a_self_healing_command_while_its_owner_setting_is_off() {
    let e = setup().await;
    // Every Setting is off by default: each command is refused before any
    // effect, and the effect row records the refusal as its receipt.
    for (entry, name) in ENTRIES {
        let (outcome, receipt) = e.run(entry).await;
        assert_eq!(outcome, "refused", "{entry}: {receipt}");
        assert_eq!(receipt["status"], "refused", "{entry}");
        let (reason, detail) = refusal(&receipt);
        assert_eq!(reason, "disabled", "{entry}");
        let setting = match name {
            "server.deploy" => "playbook_server_deploy_enabled",
            "worker.rollout.start" => "playbook_worker_rollout_enabled",
            "worker.slot.release" => "playbook_slot_release_enabled",
            "worker.slot.recover" => "playbook_slot_recover_enabled",
            _ => "playbook_owner_escalate_enabled",
        };
        assert!(detail.contains(setting), "{entry}: {detail}");
    }
    for table in [
        "server_operations",
        "worker_rollouts",
        "worker_diagnostic_jobs",
    ] {
        let rows = e.count(&format!("SELECT count(*) FROM {table}")).await;
        assert_eq!(rows, 0, "{table}: nothing was requested");
    }
    // With its Setting on, a command reaches the same admission as the
    // owner's: this server has no host control and the nodes are not
    // enrolled workers, so each is refused by that admission instead. The
    // escalation's Setting stays off, and it stays refused.
    e.enable(&[
        "playbook_server_deploy_enabled",
        "playbook_worker_rollout_enabled",
        "playbook_slot_release_enabled",
        "playbook_slot_recover_enabled",
    ])
    .await;
    for (entry, expected) in [
        ("deploy", "not_configured"),
        ("rollout", "not_configured"),
        ("release", "unknown_node"),
        ("recover", "unknown_node"),
        ("escalate", "disabled"),
    ] {
        let (outcome, receipt) = e.run(entry).await;
        assert_eq!(
            (outcome.as_str(), refusal(&receipt).0),
            ("refused", expected),
            "{entry}: {receipt}"
        );
    }
    // The refused deploy is audited like the owner's, as the namespace
    // owner's request through a playbook.
    let audited: (String, String, Uuid) = sqlx::query_as(
        "SELECT state,requested_via,requested_by FROM server_operations WHERE kind='deploy'",
    )
    .fetch_one(&e.pool().await)
    .await
    .unwrap();
    assert_eq!(audited, ("refused".into(), "playbook".into(), e.f.actor));
    assert_eq!(
        e.count("SELECT count(*) FROM worker_diagnostic_jobs").await,
        0
    );
    e.driver.stop().await.unwrap();
}

#[tokio::test]
async fn recovery_signals_start_a_sealed_playbooks_runs_once() {
    let e = setup().await;
    let now = e.now();
    let (node, archive) = (Uuid::new_v4(), Uuid::new_v4());
    let evidence = "INSERT INTO recovery_failure_evidence
        (episode,signature,node_id,slot,archive_id,code,cause,first_seen_ms,last_seen_ms)
        VALUES($1,$2,$3,$4,$5,'recovery_exhausted',$6,$7,$8)";
    // Two episodes of one signature within the window (the default count is
    // two), and one older episode of another that is still seen.
    for (episode, slot, first_seen) in [("slot:a", 1, now - 600_000), ("slot:b", 2, now - 300_000)]
    {
        sqlx::query(evidence)
            .bind(episode)
            .bind("recovery_exhausted: invalid candidate Git tree")
            .bind(node)
            .bind(slot)
            .bind(None::<Uuid>)
            .bind("invalid candidate Git tree")
            .bind(first_seen)
            .bind(now)
            .execute(&e.pool().await)
            .await
            .unwrap();
    }
    sqlx::query(evidence)
        .bind("archive:held")
        .bind("recovery_exhausted: result source retention failed")
        .bind(node)
        .bind(3)
        .bind(Some(archive))
        .bind("result source retention failed")
        .bind(now - 2_400_000)
        .bind(now)
        .execute(&e.pool().await)
        .await
        .unwrap();
    for _ in 0..6 {
        e.driver.quantum().await.unwrap();
        e.f.time.fetch_add(1_000, Ordering::SeqCst);
    }
    assert_eq!(e.runs_of("signature").await, ["completed:seen"]);
    assert_eq!(e.runs_of("stalled").await, ["completed:seen"]);
    let sent: Vec<(String, String)> =
        sqlx::query_as("SELECT signal,key FROM playbook_recovery_signals ORDER BY signal,key")
            .fetch_all(&e.pool().await)
            .await
            .unwrap();
    assert_eq!(
        sent,
        [
            (
                "failure_signature".into(),
                "recovery_exhausted: invalid candidate Git tree".into()
            ),
            ("no_progress".into(), "archive:held".into()),
        ]
    );
    // Neither is sent again while it stays current.
    for _ in 0..3 {
        e.driver.quantum().await.unwrap();
    }
    assert_eq!(e.runs_of("signature").await.len(), 1);
    assert_eq!(e.runs_of("stalled").await.len(), 1);
    e.driver.stop().await.unwrap();
}
