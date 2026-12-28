//! Host9: AQ host catalog 2.2.0 (spec 0013 §6; plan tasks B2 to B5).
use aq_playbook_host::{
    DomainHost, HostMode, MemoryStorage, Owner, Request,
    model::{CommandContract, Registry, digest},
    runner::{Authority, DispatchResult, Host, Intent},
};
use aq_server::playbooks::{
    coding::{CodingPolicy, ROOT},
    domain::GrantScope,
    review_domain::{
        CatalogProfile, HOST7_CAPABILITIES, HOST8_FINGERPRINT, HOST9_CAPABILITIES, HOST9_COMMANDS,
        HOST9_FINGERPRINT, HOST9_VERSION,
    },
};
use serde_json::Value;
use std::{collections::BTreeSet, time::Duration};
use uuid::Uuid;

mod fixture;

const DEADLINE: Duration = Duration::from_secs(5);
const ADDED: [&str; 4] = [
    "work.read",
    "work.route",
    "work.unroutable",
    "judgment.assess",
];

#[test]
fn host9_registry_matches_the_pinned_manifest() {
    let registry = CatalogProfile::Host9.registry();
    let manifest: Value = serde_json::from_str(include_str!(
        "../../../../vendor/aq-host-catalog-2.2.0/manifest.json"
    ))
    .unwrap();
    assert_eq!(manifest["version"], HOST9_VERSION);
    assert_eq!(manifest["fingerprint"], HOST9_FINGERPRINT);
    assert_eq!(manifest["supersedes"]["fingerprint"], HOST8_FINGERPRINT);
    assert_eq!(
        digest(&(HOST9_VERSION, &registry)).unwrap(),
        HOST9_FINGERPRINT
    );
    assert_eq!(CatalogProfile::Host9.number(), 9);
    assert!(CatalogProfile::Host9.is_host2());
    let commands: BTreeSet<&str> = registry.commands.keys().map(String::as_str).collect();
    assert_eq!(commands, BTreeSet::from(HOST9_COMMANDS));
    for name in manifest["commands_added"].as_array().unwrap() {
        assert!(ADDED.contains(&name.as_str().unwrap()));
    }
    for event in ["aq.judgment.assessed", "aq.work.route_needed"] {
        assert!(registry.events.contains_key(event), "{event}");
    }
    // 2.2.0 only adds: every 2.1.0 contract is unchanged.
    let host8 = CatalogProfile::Host8.registry();
    for (name, contract) in &host8.commands {
        assert_eq!(registry.commands.get(name), Some(contract), "{name}");
    }
    for (name, contract) in &host8.events {
        assert_eq!(registry.events.get(name), Some(contract), "{name}");
    }
    // The pin lists the vendored files byte for byte.
    let pin: Value = serde_json::from_str(include_str!(
        "../../../../vendor/aq-host-catalog-2.2.0-source.json"
    ))
    .unwrap();
    fixture::assert_pinned_files(&pin, HOST9_FINGERPRINT, "aq-host-catalog-2.2.0");
}

struct Idle;
impl Host for Idle {
    fn authorize(&self, _: &Authority, _: &CommandContract) -> bool {
        true
    }
    fn dispatch(&mut self, _: &Intent) -> DispatchResult {
        DispatchResult::Unknown {
            reason: "no adapter in this test".into(),
        }
    }
    fn reconcile(&mut self, intent: &Intent) -> DispatchResult {
        self.dispatch(intent)
    }
}
impl DomainHost for Idle {
    fn set_mode(&mut self, _: HostMode) {}
}

#[tokio::test]
async fn a_host8_coding_artifact_installs_in_a_host9_namespace() {
    let registry: Registry = CatalogProfile::Host9.registry();
    let owner = Owner::start_registered(
        aq_playbook_host::Registration::new(
            "host9-coding".into(),
            aq_playbook_host::Limits::default(),
            registry,
        ),
        || Ok(MemoryStorage::default()),
        |_| Ok(Idle),
    )
    .await
    .unwrap();
    // Sealed against the Host8 registry (catalog 2.1.0).
    let artifacts = CodingPolicy::project_default(vec![]).build().unwrap();
    for artifact in artifacts.install_order() {
        let artifact = Box::new(artifact.clone());
        (owner.call(Request::Install { artifact }, DEADLINE).await).unwrap();
    }
    let authority = Authority {
        actor: "owner".into(),
        scope: "project".into(),
        capabilities: HOST7_CAPABILITIES.iter().map(|c| c.to_string()).collect(),
    };
    let activate = Request::Activate {
        binding: ROOT.into(),
        artifact: artifacts.root.digest.clone(),
        authority,
    };
    owner.call(activate, DEADLINE).await.unwrap();
    owner.call(Request::Stop, DEADLINE).await.unwrap();
}

#[test]
fn host9_scope_admits_the_new_capabilities_and_nothing_else() {
    let scope = |capabilities: &[&str]| GrantScope {
        workspace_id: Uuid::new_v4(),
        project_id: Uuid::new_v4(),
        recipients: vec![],
        capabilities: capabilities.iter().map(|c| c.to_string()).collect(),
    };
    assert_eq!(HOST9_CAPABILITIES.len(), 16);
    assert_eq!(HOST9_CAPABILITIES[..12], HOST7_CAPABILITIES);
    assert_eq!(HOST9_CAPABILITIES[12..], ADDED);
    let host9 = CatalogProfile::Host9;
    assert!(host9.validate_scope(&scope(&HOST9_CAPABILITIES)).is_ok());
    for one in ADDED {
        assert!(host9.validate_scope(&scope(&[one])).is_ok(), "{one}");
        // Host8 keeps its twelve.
        assert!(
            CatalogProfile::Host8
                .validate_scope(&scope(&[one]))
                .is_err()
        );
    }
    for other in ["work.delete", "judgment.request", ""] {
        assert!(host9.validate_scope(&scope(&[other])).is_err(), "{other}");
    }
    assert!(host9.validate_scope(&scope(&[])).is_err());
    // Every catalog capability is one the profile admits, and no more.
    let declared: BTreeSet<String> = (host9.registry().commands.values())
        .flat_map(|c| c.capabilities.iter().cloned())
        .collect();
    let admitted: BTreeSet<String> = HOST9_CAPABILITIES.iter().map(|c| c.to_string()).collect();
    assert_eq!(declared, admitted);
}

#[test]
fn a_namespace_of_another_profile_is_refused_with_what_to_do() {
    let host9 = CatalogProfile::Host9;
    assert_eq!(host9.namespace_refusal(1, None), None);
    assert_eq!(host9.namespace_refusal(1, Some((9, 1))), None);
    for (number, name) in [
        (2, "human_review_v2"),
        (6, "monitoring_v6"),
        (8, "host_v8"),
        (11, "host_v11"),
    ] {
        assert_eq!(
            CatalogProfile::from_number(number).unwrap().config_name(),
            name
        );
        let why = host9.namespace_refusal(1, Some((number, 1))).unwrap();
        assert!(
            why.contains(&format!("exists with profile \"{name}\"")),
            "{why}"
        );
        assert!(why.contains("profile=\"host_v9\"") && why.contains("new namespace_id"));
    }
    // A generation change alone is refused the same way.
    assert!(host9.namespace_refusal(2, Some((9, 1))).is_some());
    // The first number after the last profile (Host13) is none; Host12 is
    // compiled in only with the environments feature.
    assert_eq!(CatalogProfile::from_number(14), None);
    assert_eq!(
        CatalogProfile::from_number(12).is_some(),
        cfg!(feature = "project_environments")
    );
}

// ------------------------------------------------------------------------
// B3 to B5: the Host9 adapters on disposable PostgreSQL through the
// production bridge service. The graph, the routing port and the judgment
// provider are in-memory fakes of the injected ports.
mod adapters {
    use crate::common;
    use aq_playbook_host::runner::{Intent, IntentStatus};
    use aq_routing::{
        CompactRoute, ProviderIntent, Route, Source, Written,
        classify::{Offer, Options},
    };
    use aq_server::{
        playbooks::{
            domain::*,
            host_adapters::{HostResult, JudgmentProvider, RoutingPort, WorkGraph},
            review_domain::{CatalogProfile, HOST9_CAPABILITIES},
            service::*,
        },
        protected_storage::{KeyFile, Keyring, ProtectionConfig},
    };
    use serde_json::{Value, json};
    use std::{
        collections::{BTreeMap, BTreeSet},
        os::unix::fs::PermissionsExt,
        sync::{
            Arc, Mutex,
            atomic::{AtomicI64, Ordering},
        },
    };
    use uuid::Uuid;

    #[derive(Default)]
    pub(super) struct FakeGraph {
        pub nodes: Mutex<BTreeMap<Uuid, Value>>,
        pub repairs: Mutex<Vec<Value>>,
        /// The graph gateway does not answer (as `GatewayGraph` after its
        /// 3 s call timeout): every read is an unknown outcome.
        pub unavailable: std::sync::atomic::AtomicBool,
    }
    #[async_trait::async_trait]
    impl WorkGraph for FakeGraph {
        async fn node(&self, _: Uuid, id: Uuid) -> Result<Option<Value>> {
            if self.unavailable.load(Ordering::SeqCst) {
                return Err(Error::Unknown);
            }
            Ok(self.nodes.lock().unwrap().get(&id).cloned())
        }
        async fn mutation_recorded(&self, _: Uuid, body: &Value) -> Result<bool> {
            Ok(self.repairs.lock().unwrap().contains(body))
        }
        async fn mutate(&self, _: Uuid, body: Value) -> Result<(u16, Value)> {
            if !body["idempotency_key"]
                .as_str()
                .is_some_and(|key| key.starts_with("aq-delivery-repair-"))
            {
                return Err(Error::Invalid);
            }
            let mut repairs = self.repairs.lock().unwrap();
            if !repairs.contains(&body) {
                let repair = &body["operations"][0];
                let id = serde_json::from_value(repair["id"].clone()).unwrap();
                let target: Uuid =
                    serde_json::from_value(body["operations"][1]["target"].clone()).unwrap();
                let mut nodes = self.nodes.lock().unwrap();
                let original = nodes.get_mut(&target).unwrap();
                // Graph checkpoints both endpoints when adding a blocks edge.
                for key in ["version", "content_revision"] {
                    original[key] = json!(original[key].as_u64().unwrap() + 1);
                }
                nodes.insert(id, repair.clone());
                repairs.push(body);
            }
            Ok((200, json!({})))
        }
    }
    impl FakeGraph {
        pub fn task(&self, title: &str, metadata: Value) -> Uuid {
            let id = Uuid::new_v4();
            let node = json!({"id": id, "kind": "task", "version": 3, "title": title,
                "body": format!("{title} body"), "metadata": metadata});
            self.nodes.lock().unwrap().insert(id, node);
            id
        }
        pub fn node_of(&self, id: Uuid) -> Value {
            self.nodes.lock().unwrap()[&id].clone()
        }
        pub fn stored(&self, id: Uuid) -> Option<CompactRoute> {
            CompactRoute::from_metadata(&self.node_of(id)["metadata"]).unwrap()
        }
    }

    /// The server side of routing: where tasks live, which projects are on
    /// the router, attempt counts, Settings offers, and the route writes
    /// (applied to the fake graph with the version check and owner rule of
    /// `routing::write`).
    pub(super) struct FakeRouting {
        pub graph: Arc<FakeGraph>,
        pub located: Mutex<BTreeMap<Uuid, (Uuid, Uuid)>>,
        pub on_router: Mutex<BTreeSet<Uuid>>,
        pub attempts: Mutex<(u32, u32)>,
        pub options: Mutex<Options>,
        pub writes: Mutex<Vec<(Uuid, Option<Route>)>>,
        #[cfg(feature = "project_environments")]
        pub environments: Mutex<aq_server::playbooks::domain::host10::Environments>,
        /// Storage latency inside a command: each attempt-count read moves
        /// this clock by that many ms.
        pub read_cost: Mutex<Option<(Arc<AtomicI64>, i64)>>,
        /// While set, the attempt-count read inside a command does not answer
        /// (the transient `playbook_capacity_exhausted` of a busy store).
        pub unavailable: Mutex<bool>,
        /// While set, the attempt-count read inside a command has no known
        /// outcome (a store that does not answer in time, task 171e1ace).
        pub unknown: std::sync::atomic::AtomicBool,
    }
    impl FakeRouting {
        /// The host's reads take `ms` of its clock from now on.
        pub fn slow_reads(&self, clock: &Arc<AtomicI64>, ms: i64) {
            *self.read_cost.lock().unwrap() = Some((clock.clone(), ms));
        }
    }
    #[async_trait::async_trait]
    impl RoutingPort for FakeRouting {
        async fn located(&self, task: Uuid) -> Result<Option<(Uuid, Uuid)>> {
            Ok(self.located.lock().unwrap().get(&task).copied())
        }
        async fn on_router(&self, project: Uuid) -> Result<bool> {
            Ok(self.on_router.lock().unwrap().contains(&project))
        }
        async fn attempts(&self, _: Uuid) -> Result<(u32, u32)> {
            if let Some((clock, ms)) = self.read_cost.lock().unwrap().as_ref() {
                clock.fetch_add(*ms, Ordering::SeqCst);
            }
            if *self.unavailable.lock().unwrap() {
                return Err(Error::Overloaded);
            }
            if self.unknown.load(Ordering::SeqCst) {
                return Err(Error::Unknown);
            }
            Ok(*self.attempts.lock().unwrap())
        }
        async fn options(&self) -> Result<Options> {
            Ok(self.options.lock().unwrap().clone())
        }
        #[cfg(feature = "project_environments")]
        async fn environments(
            &self,
            _: Uuid,
        ) -> Result<aq_server::playbooks::domain::host10::Environments> {
            Ok(self.environments.lock().unwrap().clone())
        }
        async fn write(&self, at: (Uuid, Uuid, u64), route: Option<&Route>) -> Result<Written> {
            let (_, task, version) = at;
            let mut nodes = self.graph.nodes.lock().unwrap();
            let node = nodes.get_mut(&task).ok_or(Error::Unknown)?;
            let stored = CompactRoute::from_metadata(&node["metadata"]).unwrap_or(None);
            if node["version"] != json!(version)
                || !aq_routing::may_replace(stored.as_ref(), Source::Router)
            {
                return Ok(Written::Stale);
            }
            let mut writes = self.writes.lock().unwrap();
            let sequence = writes.len() as u64 + 1;
            let compact = route.map(|r| r.compact(sequence).unwrap());
            node["metadata"] = aq_routing::with_route(&node["metadata"], compact.as_ref()).unwrap();
            node["version"] = json!(version + 1);
            writes.push((task, route.cloned()));
            Ok(Written::Routed { sequence })
        }
    }

    pub(super) struct Host {
        pub f: common::profiled::Fixture,
        pub service: Service,
        pub runtime: RuntimeOwner,
        pub grant: Uuid,
        pub scope: GrantScope,
        pub graph: Arc<FakeGraph>,
        pub routing: Arc<FakeRouting>,
        pub other_project: Uuid,
        pub profile: CatalogProfile,
    }
    fn offer(provider: &str, harness: &str) -> Offer {
        Offer {
            provider: provider.into(),
            harness: harness.into(),
        }
    }
    pub(super) async fn host(
        installation_routing: bool,
        judgments: Option<Arc<dyn JudgmentProvider>>,
    ) -> Host {
        let f = common::profiled::fixture().await;
        common::profiled::insert(&f).await;
        host_on(f, installation_routing, judgments).await
    }
    pub(super) async fn host_on(
        f: common::profiled::Fixture,
        installation_routing: bool,
        judgments: Option<Arc<dyn JudgmentProvider>>,
    ) -> Host {
        host_as(
            f,
            installation_routing,
            judgments,
            CatalogProfile::Host9,
            |s| s,
        )
        .await
    }
    /// A host of `profile`; `with` adds the ports that profile needs.
    pub(super) async fn host_as(
        f: common::profiled::Fixture,
        installation_routing: bool,
        judgments: Option<Arc<dyn JudgmentProvider>>,
        profile: CatalogProfile,
        with: impl FnOnce(Service) -> Service,
    ) -> Host {
        let l = f.selection.lineage.clone();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("key");
        std::fs::write(&path, [9_u8; 32]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let keys = Keyring::load(&ProtectionConfig {
            active_key_id: "test".into(),
            keys: vec![KeyFile {
                id: "test".into(),
                file: path,
            }],
        })
        .unwrap();
        let graph = Arc::new(FakeGraph::default());
        let other_project = Uuid::new_v4();
        let routing = Arc::new(FakeRouting {
            graph: graph.clone(),
            located: Mutex::default(),
            on_router: Mutex::new(BTreeSet::from([l.project_id, other_project])),
            attempts: Mutex::new((0, 0)),
            options: Mutex::new(Options {
                classes: BTreeMap::from([
                    (
                        "standard-high".parse().unwrap(),
                        vec![offer("anthropic", "claude"), offer("openai", "codex")],
                    ),
                    (
                        "complex-high".parse().unwrap(),
                        vec![offer("anthropic", "claude")],
                    ),
                ]),
                described: BTreeMap::new(),
            }),
            writes: Mutex::default(),
            #[cfg(feature = "project_environments")]
            environments: Mutex::default(),
            read_cost: Mutex::default(),
            unavailable: Mutex::default(),
            unknown: Default::default(),
        });
        let service = Service::new_host2(
            &f.state,
            Namespace {
                namespace_id: Uuid::new_v4(),
                generation: 1,
                name: format!("host9-{}", Uuid::new_v4()),
                workspace_id: l.workspace_id,
                project_id: l.project_id,
                owner_user_id: f.actor,
            },
            Arc::new(keys),
            profile,
            graph.clone(),
            None,
            judgments,
            None,
        )
        .await
        .unwrap()
        .with_routing(routing.clone());
        let mut service = with(service);
        service.installation_routing = installation_routing;
        service.initialize(f.actor).await.unwrap();
        let now = (f.state.clock)().timestamp_millis();
        let scope = GrantScope {
            workspace_id: l.workspace_id,
            project_id: l.project_id,
            recipients: vec![],
            capabilities: BTreeSet::from(HOST9_CAPABILITIES.map(String::from)),
        };
        let grant = Uuid::new_v4();
        service
            .grant(f.actor, grant, scope.clone(), now + 10_000_000)
            .await
            .unwrap();
        let runtime = service.adopt_runtime(Uuid::new_v4(), 0).await.unwrap();
        Host {
            f,
            service,
            runtime,
            grant,
            scope,
            graph,
            routing,
            other_project,
            profile,
        }
    }
    impl Host {
        pub fn intent(&self, id: &str, name: &str, input: Value) -> Intent {
            Intent {
                id: id.into(),
                run: "synthetic-run".into(),
                step: name.replace('.', "-"),
                invocation: 1,
                deadline_at_ms: (self.f.state.clock)().timestamp_millis() + 5000,
                command: self.profile.registry().commands[name].clone(),
                input_digest: digest(&input).unwrap(),
                input,
                authority: (self.profile)
                    .authority(self.grant, 1, &self.scope)
                    .unwrap(),
                status: IntentStatus::Dispatched,
                cancel_requested: false,
                cancel_dispatched: false,
                handle: None,
                result: None,
                reason: None,
                late_results: vec![],
                completion_event: None,
                dispatch_sequence: None,
            }
        }
        pub async fn run(&self, id: &str, name: &str, input: Value) -> HostResult {
            let intent = self.intent(id, name, input);
            let result = (self.service).host_dispatch(&self.runtime, self.grant, 1, &intent);
            let result = result.await.unwrap();
            // Every answer is one the catalog declares.
            (intent.command.outcomes[&result.outcome].validate(&result.output)).unwrap();
            result
        }
        pub(super) async fn read(&self, task: Uuid, revision: i64) -> HostResult {
            let input = json!({"subject": {"id": task.to_string(), "revision": revision}});
            self.run(&format!("read-{}", Uuid::new_v4()), "work.read", input)
                .await
        }
        pub(super) async fn route(&self, task: Uuid, revision: i64, change: Value) -> HostResult {
            let mut input = json!({"subject": {"id": task.to_string(), "revision": revision},
                "level": "standard-high", "harnesses": [], "providers": [], "prefer": [],
                "hold": false, "reasons": [{"code": "level_from_kind", "detail": "Bug fixes are Standard, high."}],
                "classification": null});
            for (key, value) in change.as_object().unwrap() {
                input[key] = value.clone();
            }
            self.run(&format!("route-{}", Uuid::new_v4()), "work.route", input)
                .await
        }
        pub(super) async fn emission(
            &self,
            task: Uuid,
        ) -> Option<(i64, Option<String>, Option<Value>)> {
            sqlx::query_as(
                "SELECT task_version,outcome,reasons FROM route_needed_emissions WHERE task_id=$1",
            )
            .bind(task)
            .fetch_optional(&self.f.db.pool().await)
            .await
            .unwrap()
        }
    }

    #[tokio::test]
    async fn work_read_returns_the_facts_of_a_task_in_another_project_on_the_router() {
        let h = host(true, None).await;
        let task = h.graph.task(
            "Fix the parser",
            json!({"aq:task_type": "bugfix", "aq:intelligence_hint": "complex-high", "aq:priority": 9}),
        );
        // The server asked a route for it in another project (R1).
        (h.routing.located.lock().unwrap()).insert(task, (Uuid::new_v4(), h.other_project));
        *h.routing.attempts.lock().unwrap() = (1, 2);
        // The revision asked for does not matter: the task is read as it is.
        let read = h.read(task, 1).await;
        assert_eq!(read.outcome, "observed");
        assert_eq!(
            read.output["subject"],
            json!({"id": task.to_string(), "revision": 3})
        );
        assert_eq!(read.output["reference"], format!("{task}@3"));
        assert_eq!(
            read.output["facts"],
            json!({"kind": "bugfix", "title": "Fix the parser", "description": "Fix the parser body",
                "origin": "unknown", "level_hint": "complex-high", "charged_failures": 1,
                "ended_attempts": 2, "route": "none"})
        );
        // Without installation routing only the namespace's project is served.
        let own = host(false, None).await;
        let task = own.graph.task("Elsewhere", json!({}));
        (own.routing.located.lock().unwrap()).insert(task, (Uuid::new_v4(), own.other_project));
        let refused = own.read(task, 3).await;
        assert_eq!(
            (refused.outcome.as_str(), &refused.output["reason"]),
            ("refused", &json!("not_on_router"))
        );
        let mine = own.graph.task("Mine", json!({}));
        assert_eq!(own.read(mine, 3).await.outcome, "observed");
    }

    #[tokio::test]
    async fn work_read_refuses_a_task_whose_binding_is_pinned_to_a_profile() {
        let h = host(true, None).await;
        let task = h.graph.task("Pinned", json!({}));
        // The namespace's own project is not on the automatic router.
        h.routing.on_router.lock().unwrap().clear();
        let refused = h.read(task, 3).await;
        assert_eq!(refused.outcome, "refused");
        assert_eq!(refused.output["reason"], "not_on_router");
        let routed = h.route(task, 3, json!({})).await;
        assert_eq!(routed.output["reason"], "not_on_router");
        assert!(h.routing.writes.lock().unwrap().is_empty());
        // A task that does not exist, or an id that is no task id.
        (h.routing.on_router.lock().unwrap()).insert(h.scope.project_id);
        let missing = h.read(Uuid::new_v4(), 1).await;
        assert_eq!(missing.output["reason"], "unknown_task");
        let input = json!({"subject": {"id": "not-a-task", "revision": 1}});
        let odd = h.run("odd", "work.read", input).await;
        assert_eq!(
            (odd.outcome.as_str(), &odd.output["reason"]),
            ("refused", &json!("unknown_task"))
        );
    }

    /// The effect rows the namespace retained for `intent`.
    pub(super) async fn effect_rows(
        pool: &sqlx::PgPool,
        namespace: &Namespace,
        intent: &str,
    ) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM playbook_effects WHERE namespace_id=$1 AND generation=$2 AND intent_id=$3",
        )
        .bind(namespace.namespace_id)
        .bind(namespace.generation)
        .bind(intent)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// The host took a `work.read` in time, but its storage
    /// reads outlast the command's 5 s deadline. The host used to refuse it
    /// at commit as `playbook_scope_refused` (the stale-authority class)
    /// and the run that asked failed. A read changes nothing: it settles
    /// once and a retry or restart gets its row back. A mutation is still
    /// held to its deadline at commit, refused as a timeout.
    #[tokio::test]
    async fn a_read_outlasting_its_deadline_settles_once_and_a_slow_route_is_a_timeout() {
        let h = host(true, None).await;
        let pool = h.f.db.pool().await;
        let clock = || (h.f.state.clock)().timestamp_millis();
        let task = h.graph.task("Slow storage", json!({}));
        h.routing.slow_reads(&h.f.time, 6_000);
        let input = json!({"subject": {"id": task.to_string(), "revision": 3}});
        let intent = h.intent("slow-read", "work.read", input);
        let read = (h.service).host_dispatch(&h.runtime, h.grant, 1, &intent);
        let read = read.await.unwrap();
        assert_eq!(read.outcome, "observed");
        assert!(clock() > intent.deadline_at_ms);
        let before = clock();
        let replay = (h.service).host_dispatch(&h.runtime, h.grant, 1, &intent);
        assert_eq!(replay.await.unwrap(), read);
        assert_eq!(clock(), before, "the replay read nothing again");
        let namespace = &h.service.namespace;
        assert_eq!(effect_rows(&pool, namespace, "slow-read").await, 1);
        // A route whose host work outlasts its deadline: a timeout, never
        // stale authority. Its row is not recorded; the route write it made
        // before the commit stays (a mutation's reason retires nothing).
        let route = json!({"subject": {"id": task.to_string(), "revision": 3},
            "level": "standard-high", "harnesses": [], "providers": [], "prefer": [],
            "hold": false, "reasons": [{"code": "level_from_kind", "detail": "Bug fixes are Standard, high."}],
            "classification": null});
        let intent = h.intent("slow-route", "work.route", route);
        let refused = (h.service).host_dispatch(&h.runtime, h.grant, 1, &intent);
        let refused = refused.await.unwrap_err();
        assert_eq!(refused, Error::DeadlineElapsed);
        assert_eq!(refused.class(), FailureClass::Timeout);
        assert_eq!(refused.to_string(), aq_playbook_host::HOST_DEADLINE_ELAPSED);
        assert_eq!(effect_rows(&pool, namespace, "slow-route").await, 0);
    }

    #[tokio::test]
    async fn a_route_for_an_older_task_revision_is_stale_and_writes_nothing() {
        let h = host(true, None).await;
        let task = h
            .graph
            .task("Changed since the read", json!({"aq:priority": 4}));
        let stale = h.route(task, 2, json!({})).await;
        assert_eq!(stale.outcome, "stale");
        assert_eq!(
            stale.output["subject"],
            json!({"id": task.to_string(), "revision": 3})
        );
        assert!(h.routing.writes.lock().unwrap().is_empty());
        assert_eq!(h.graph.stored(task), None);
        assert_eq!(h.emission(task).await, None);
        // At the version read, it is written.
        let routed = h.route(task, 3, json!({})).await;
        assert_eq!(routed.outcome, "routed");
        assert_eq!(h.graph.node_of(task)["metadata"]["aq:priority"], 4);
        assert_eq!(h.routing.writes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_route_naming_an_unoffered_level_is_refused_but_preferences_are_optional() {
        let h = host(true, None).await;
        let task = h.graph.task("Nothing can take it", json!({}));
        let refused = h.route(task, 3, json!({"level": "deep-high"})).await;
        assert_eq!(refused.outcome, "refused");
        assert_eq!(refused.output["reason"], "not_offered");
        assert!(h.routing.writes.lock().unwrap().is_empty());
        // Recorded, so the server does not ask again until something changes.
        let (version, outcome, reasons) = h.emission(task).await.unwrap();
        assert_eq!((version, outcome.as_deref()), (3, Some("not_offered")));
        assert_eq!(reasons.unwrap()[0]["code"], "level_from_kind");
        // The host keeps what the level offers and reports it.
        let kept = h
            .route(
                task,
                3,
                json!({"harnesses": ["cursor", "codex"], "prefer": ["codex", "claude"]}),
            )
            .await;
        assert_eq!(kept.outcome, "routed");
        assert_eq!(kept.output["harnesses"], json!(["codex"]));
        assert_eq!(kept.output["prefer"], json!(["codex", "claude"]));
        assert_eq!(h.graph.stored(task).unwrap().h, ["codex"]);
    }

    #[tokio::test]
    async fn an_owner_route_is_never_replaced() {
        let h = host(true, None).await;
        let owner = json!({"aq:route": {"c": "complex-high", "l": null, "i": "any", "d": null, "s": "owner", "n": 1}});
        let task = h.graph.task("The owner chose", owner.clone());
        assert_eq!(h.read(task, 3).await.output["facts"]["route"], "owner");
        let refused = h.route(task, 3, json!({})).await;
        assert_eq!(
            (refused.outcome.as_str(), &refused.output["reason"]),
            ("refused", &json!("owner_route"))
        );
        let input = json!({"subject": {"id": task.to_string(), "revision": 3},
            "reasons": [{"code": "policy", "detail": "Nobody may take it."}]});
        let unroutable = h.run("unroutable", "work.unroutable", input).await;
        assert_eq!(unroutable.output["reason"], "owner_route");
        assert_eq!(h.graph.node_of(task)["metadata"], owner);
        assert!(h.routing.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_route_records_the_artifact_digest_and_uses_only_preferences() {
        let h = host(true, None).await;
        let digest = format!("sha256:{}", "ab".repeat(32));
        h.activated(&digest).await;
        *h.routing.attempts.lock().unwrap() = (1, 2);
        let task = h.graph.task("Held for one agent", json!({}));
        let classification = json!({"reference": "judgment:7", "fields": ["risk"], "labels": ["high"],
            "flags": ["hard"], "rationale": "Touches billing."});
        let change = json!({"harnesses": ["claude"], "hold": true, "classification": classification,
            "reasons": [{"code": "raised_for_risk", "detail": "High risk is at least Standard, high."}, {"code": "held_for_harness"}]});
        let routed = h.route(task, 3, change).await;
        assert_eq!(routed.outcome, "routed");
        let stored = h.graph.stored(task).unwrap();
        assert_eq!(stored.d.as_deref(), Some(&digest[..16]));
        assert_eq!(
            (stored.s, stored.i, stored.a),
            (Source::Router, ProviderIntent::Any, 2)
        );
        let (_, route) = h.routing.writes.lock().unwrap()[0].clone();
        let route = route.unwrap();
        assert_eq!(route.policy_digest.as_deref(), Some(digest.as_str()));
        assert_eq!(route.judgment.as_ref().unwrap(), &classification);
        assert_eq!(route.reasons.len(), 2);
        assert_eq!(
            (
                route.reasons[1].code.as_str(),
                route.reasons[1].detail.as_str()
            ),
            ("held_for_harness", "")
        );
        assert_eq!(h.read(task, 4).await.output["facts"]["route"], "router");
    }

    #[tokio::test]
    async fn work_unroutable_leaves_the_task_unrouted_with_its_reasons() {
        let h = host(true, None).await;
        let task = h.graph.task("The document allows nobody", json!({}));
        assert_eq!(h.route(task, 3, json!({})).await.outcome, "routed");
        let unroutable = |revision: i64, reasons: Value| json!({"subject": {"id": task.to_string(), "revision": revision}, "reasons": reasons});
        let none = h
            .run("none", "work.unroutable", unroutable(4, json!([])))
            .await;
        assert_eq!(
            (none.outcome.as_str(), &none.output["reason"]),
            ("refused", &json!("no_reasons"))
        );
        let reasons = json!([{"code": "policy", "detail": "Never route payroll work."}]);
        let stale = h
            .run("stale", "work.unroutable", unroutable(3, reasons.clone()))
            .await;
        assert_eq!(stale.outcome, "stale");
        assert!(h.graph.stored(task).is_some());
        let recorded = h
            .run(
                "recorded",
                "work.unroutable",
                unroutable(4, reasons.clone()),
            )
            .await;
        assert_eq!(recorded.outcome, "recorded");
        // The router's route is gone, and the row is for the task as left.
        assert_eq!(h.graph.stored(task), None);
        assert_eq!(recorded.output["subject"]["revision"], 5);
        assert_eq!(
            h.emission(task).await.unwrap(),
            (5, Some("unroutable".into()), Some(reasons.clone()))
        );
        // The same intent again: the record, no second write.
        let again = h
            .run("recorded", "work.unroutable", unroutable(4, reasons))
            .await;
        assert_eq!(again, recorded);
        assert_eq!(h.routing.writes.lock().unwrap().len(), 2);
    }
    // -------------------------------------------------------- judgment.assess

    use aq_server::playbooks::host_adapters::{
        AssessReply, AssessRequest, JudgmentReply, JudgmentRequest, ProviderFailure,
    };

    /// Provider fake: one scripted answer; `held` makes it wait for `release`.
    #[derive(Default)]
    pub(super) struct FakeAssessor {
        answer: Mutex<Option<std::result::Result<Value, &'static str>>>,
        pub(super) requests: Mutex<Vec<AssessRequest>>,
        held: std::sync::atomic::AtomicBool,
        release: tokio::sync::Notify,
    }
    impl FakeAssessor {
        pub(super) fn answering(answer: std::result::Result<Value, &'static str>) -> Arc<Self> {
            let fake = Self::default();
            *fake.answer.lock().unwrap() = Some(answer);
            Arc::new(fake)
        }
    }
    #[async_trait::async_trait]
    impl JudgmentProvider for FakeAssessor {
        fn credential_profile(&self, _: Uuid, _: Uuid) -> Option<String> {
            Some("profile/judgment-default".into())
        }
        async fn complete(
            &self,
            _: &JudgmentRequest,
        ) -> std::result::Result<JudgmentReply, ProviderFailure> {
            Err(ProviderFailure::Unavailable)
        }
        async fn assess(
            &self,
            request: &AssessRequest,
        ) -> std::result::Result<AssessReply, &'static str> {
            self.requests.lock().unwrap().push(request.clone());
            if self.held.load(std::sync::atomic::Ordering::SeqCst) {
                self.release.notified().await;
            }
            let answer = self.answer.lock().unwrap().clone().unwrap()?;
            Ok(AssessReply {
                answer,
                provider: "fixture".into(),
                model: "model-a".into(),
                input_tokens: 40,
                output_tokens: 9,
            })
        }
    }

    pub(super) fn assess_input(task: Uuid) -> Value {
        json!({"subject": {"id": task.to_string(), "revision": 3},
            "question": "Classify this task for routing.",
            "context": {"items": [{"label": "Title", "text": "Fix billing rounding"}]},
            "fields": [
                {"id": "risk", "description": "Risk of the change.", "choices": ["low", "medium", "high", "unknown"]},
                {"id": "kind", "description": "What the task is.", "choices": ["bugfix", "feature"]}],
            "flags": [{"id": "narrow", "description": "Touches one module."},
                {"id": "hard", "description": "Unusually hard reasoning."}],
            "rationale_max_bytes": 200,
            "budget": {"deadline_ms": 120000, "max_output_tokens": 2048}})
    }
    /// (status, output) of the operation behind a handle.
    async fn operation(pool: &sqlx::PgPool, handle: &str) -> (String, Option<Value>) {
        sqlx::query_as("SELECT status,output FROM playbook_host_operations WHERE operation_id=$1")
            .bind(Uuid::parse_str(handle).unwrap())
            .fetch_one(pool)
            .await
            .unwrap()
    }
    pub(super) async fn completed(pool: &sqlx::PgPool, handle: &str) -> (String, Value) {
        for _ in 0..400 {
            let (status, output) = operation(pool, handle).await;
            if status != "running" {
                return (status, output.unwrap());
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("judgment {handle} did not complete");
    }
    impl Host {
        async fn operation(&self, handle: &str) -> (String, Option<Value>) {
            operation(&self.f.db.pool().await, handle).await
        }
        async fn completed(&self, handle: &str) -> (String, Value) {
            completed(&self.f.db.pool().await, handle).await
        }
        /// The sealed `aq.judgment.assessed` events queued for the engine.
        async fn events(&self) -> i64 {
            sqlx::query_scalar("SELECT count(*) FROM playbook_outbox WHERE namespace_id=$1")
                .bind(self.service.namespace.namespace_id)
                .fetch_one(&self.f.db.pool().await)
                .await
                .unwrap()
        }
        async fn assess(&self, id: &str, input: Value) -> String {
            let accepted = self.run(id, "judgment.assess", input).await;
            assert_eq!(accepted.outcome, "accepted", "{accepted:?}");
            accepted.output["handle"].as_str().unwrap().to_owned()
        }
    }
    /// What the catalog says the completion event carries for an outcome.
    fn completion_valid(outcome: &str, output: &Value) {
        let registry = CatalogProfile::Host9.registry();
        let contract = registry.commands["judgment.assess"]
            .asynchronous
            .clone()
            .unwrap();
        (contract
            .completion
            .validate(&json!({"outcome": outcome, "output": output})))
        .unwrap();
        registry.commands["judgment.assess"].outcomes[outcome]
            .validate(output)
            .unwrap();
    }

    #[tokio::test]
    async fn an_assessment_answers_by_name_and_reaches_the_playbook_as_labels_and_flags() {
        let answer = json!({"labels": {"kind": "bugfix", "risk": "high"},
            "flags": {"hard": true, "narrow": false}, "rationale": "Billing code, money at stake."});
        let judge = FakeAssessor::answering(Ok(answer));
        let h = host(true, Some(judge.clone())).await;
        let task = h.graph.task("Fix billing rounding", json!({}));
        let handle = h.assess("assess-1", assess_input(task)).await;
        let (outcome, output) = h.completed(&handle).await;
        assert_eq!(outcome, "assessed", "{output}");
        completion_valid(&outcome, &output);
        // One label per field, in field order; the flags that hold.
        assert_eq!(output["labels"], json!(["high", "bugfix"]));
        assert_eq!(output["flags"], json!(["hard"]));
        assert_eq!(output["rationale"], "Billing code, money at stake.");
        assert_eq!(output["reference"], format!("judgment:{handle}"));
        assert_eq!(
            output["subject"],
            json!({"id": task.to_string(), "revision": 3})
        );
        let p = &output["provenance"];
        assert_eq!(
            (&p["provider"], &p["model"]),
            (&json!("fixture"), &json!("model-a"))
        );
        assert_eq!(
            p["usage"],
            json!({"input_tokens": 40, "output_tokens": 9, "cost_microunits": 0})
        );
        // The model was asked by name, with the choices as the schema.
        let request = judge.requests.lock().unwrap()[0].clone();
        assert_eq!(request.purpose, aq_internal_work::Purpose::PlaybookCall);
        assert_eq!(
            request.schema["properties"]["labels"]["properties"]["risk"]["enum"],
            json!(["low", "medium", "high", "unknown"])
        );
        assert!(
            request
                .instructions
                .contains("Classify this task for routing.")
        );
        assert!(request.input.contains("Fix billing rounding"));
        assert_eq!(
            (request.deadline_ms, request.max_output_bytes),
            (120_000, 8192)
        );
        // Exactly one final answer: one event, and neither a second dispatch
        // of the intent nor the deadline sweep adds another.
        assert_eq!(h.events().await, 1);
        let again = h
            .run("assess-1", "judgment.assess", assess_input(task))
            .await;
        assert_eq!(again.output["handle"], handle.as_str());
        h.f.time
            .fetch_add(600_000, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            h.service.expire_assessments(&h.runtime, 2).await.unwrap(),
            0
        );
        assert_eq!(
            (h.events().await, judge.requests.lock().unwrap().len()),
            (1, 1)
        );
    }

    #[tokio::test]
    async fn an_answer_outside_the_choices_fails_as_invalid_output() {
        for (answer, reason) in [
            (
                Ok(json!({"labels": {"kind": "bugfix", "risk": "severe"},
                "flags": {"hard": true, "narrow": false}, "rationale": "r"})),
                "indeterminate",
            ),
            (
                Ok(
                    json!({"labels": {"risk": "low"}, "flags": {"hard": true, "narrow": false}, "rationale": "r"}),
                ),
                "indeterminate",
            ),
            (Err("provider_error"), "provider_error"),
            (Err("provider_unavailable"), "provider_unavailable"),
        ] {
            let h = host(true, Some(FakeAssessor::answering(answer))).await;
            let task = h.graph.task("Unclear", json!({}));
            let handle = h.assess("assess", assess_input(task)).await;
            let (outcome, output) = h.completed(&handle).await;
            assert_eq!(
                (outcome.as_str(), &output["reason"]),
                ("failed", &json!(reason)),
                "{output}"
            );
            completion_valid(&outcome, &output);
            assert_eq!(h.events().await, 1);
        }
        // No provider at all: accepted, then failed, never left unanswered.
        let h = host(true, None).await;
        let task = h.graph.task("Nobody to ask", json!({}));
        let handle = h.assess("assess", assess_input(task)).await;
        let (outcome, output) = h.completed(&handle).await;
        assert_eq!(
            (outcome.as_str(), &output["reason"]),
            ("failed", &json!("provider_unavailable"))
        );
    }

    #[tokio::test]
    async fn a_request_over_sixteen_fields_is_refused() {
        let judge = FakeAssessor::answering(Err("provider_error"));
        let h = host(true, Some(judge.clone())).await;
        let task = h.graph.task("Too many questions", json!({}));
        // Seventeen fields, or more than 65536 bytes, are outside the
        // contract: the bridge refuses the intent itself, as the engine does
        // before it dispatches one.
        let mut many = assess_input(task);
        many["fields"] = (0..17)
            .map(|i| json!({"id": format!("f{i}"), "description": "d", "choices": ["a"]}))
            .collect();
        let mut large = assess_input(task);
        large["context"]["items"] = (0..9)
            .map(|n| json!({"label": format!("part {n}"), "text": "x".repeat(8000)}))
            .collect();
        for (id, input) in [("many", many), ("large", large)] {
            let intent = h.intent(id, "judgment.assess", input);
            let refused = (h.service).host_dispatch(&h.runtime, h.grant, 1, &intent);
            assert_eq!(refused.await, Err(Error::Invalid), "{id}");
        }
        // Requests the contract admits and the host does not run.
        type Change = fn(&mut Value);
        let changes: [(&str, Change); 4] = [
            ("duplicate", |i| i["fields"][1]["id"] = json!("risk")),
            ("no-choices", |i| i["fields"][0]["choices"] = json!([])),
            ("no-fields", |i| i["fields"] = json!([])),
            ("duplicate-flag", |i| i["flags"][1]["id"] = json!("narrow")),
        ];
        for (id, change) in changes {
            let mut input = assess_input(task);
            change(&mut input);
            let refused = h.run(id, "judgment.assess", input).await;
            assert_eq!(refused.outcome, "refused", "{id}");
            assert_eq!(refused.output["reason"], "invalid_request", "{id}");
        }
        // Nothing was asked, queued or left running.
        assert!(judge.requests.lock().unwrap().is_empty());
        assert_eq!(h.events().await, 0);
        let running: i64 = sqlx::query_scalar("SELECT count(*) FROM playbook_host_operations")
            .fetch_one(&h.f.db.pool().await)
            .await
            .unwrap();
        assert_eq!(running, 0);
    }

    #[tokio::test]
    async fn an_accepted_judgment_without_an_answer_fails_at_its_deadline_exactly_once() {
        let answer = json!({"labels": {"kind": "bugfix", "risk": "low"},
            "flags": {"hard": false, "narrow": true}, "rationale": "late"});
        let judge = FakeAssessor::answering(Ok(answer));
        judge.held.store(true, std::sync::atomic::Ordering::SeqCst);
        let h = host(true, Some(judge.clone())).await;
        let task = h.graph.task("The provider hangs", json!({}));
        let handle = h.assess("assess", assess_input(task)).await;
        // Before the deadline (and its grace) the judgment stays open.
        h.f.time
            .fetch_add(120_000, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            h.service.expire_assessments(&h.runtime, 2).await.unwrap(),
            0
        );
        assert_eq!(h.operation(&handle).await.0, "running");
        h.f.time
            .fetch_add(5_000, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            h.service.expire_assessments(&h.runtime, 2).await.unwrap(),
            1
        );
        let (outcome, output) = h.completed(&handle).await;
        assert_eq!(
            (outcome.as_str(), &output["reason"]),
            ("failed", &json!("deadline_exceeded"))
        );
        completion_valid(&outcome, &output);
        assert_eq!(
            output["subject"],
            json!({"id": task.to_string(), "revision": 3})
        );
        // The provider's late answer changes nothing: still one final answer.
        judge.release.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(h.operation(&handle).await.0, "failed");
        assert_eq!(h.events().await, 1);
        assert_eq!(
            h.service.expire_assessments(&h.runtime, 2).await.unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn a_routing_playbook_judgment_runs_with_the_routing_classification_purpose() {
        use crate::common::fake_api;
        use aq_server::playbooks::internal_judgments::InternalJudgments;
        // The production provider (internal work) against a local endpoint.
        let answer = r#"{"labels": {"risk": "medium", "kind": "feature"}, "flags": {"narrow": true, "hard": false}, "rationale": "A contained feature."}"#;
        let (endpoint, seen) = fake_api::serve(200, fake_api::completed(answer)).await;
        let f = common::profiled::fixture().await;
        common::profiled::insert(&f).await;
        let (work, _dir) =
            crate::playbook_host_requests::internal_work(&f, endpoint, Some("engineering")).await;
        let (_stop, rx) = tokio::sync::watch::channel(false);
        tokio::spawn(work.clone().serve(rx));
        let judgments = InternalJudgments::new(work, aq_internal_work::Purpose::PlaybookCall);
        let h = host_on(f, true, Some(Arc::new(judgments))).await;
        let pool = h.f.db.pool().await;
        // The grant the server holds for the routing source (R2).
        sqlx::query("INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,commands,events,capabilities,facts,revision,updated_at_ms) VALUES('routing','builtin','aq.routing','installation','Route every task','routing_classification','[]','[]','[]','[]',1,1)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO playbook_source_grants(source_id,grant_id,revision,capabilities,created_at_ms) VALUES('routing',$1,1,'[]',1)")
            .bind(h.grant)
            .execute(&pool)
            .await
            .unwrap();
        let task = h.graph.task("Add an export button", json!({}));
        let handle = h.assess("assess", assess_input(task)).await;
        let (outcome, output) = h.completed(&handle).await;
        assert_eq!(outcome, "assessed", "{output}");
        completion_valid(&outcome, &output);
        assert_eq!(output["labels"], json!(["medium", "feature"]));
        assert_eq!(output["flags"], json!(["narrow"]));
        let p = &output["provenance"];
        assert_eq!(
            (&p["provider"], &p["model"]),
            (&json!("fixture-a"), &json!("model-a"))
        );
        assert_eq!(p["credential_profile"], "internal-work");
        assert_eq!(seen.lock().unwrap().bodies.len(), 1, "one provider request");
        let rows: Vec<(String, String, String)> =
            sqlx::query_as("SELECT purpose,affected_kind,affected_id FROM internal_tasks")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            rows,
            [(
                "routing_classification".to_string(),
                "playbook_operation".to_string(),
                handle
            )]
        );
    }
    // --------------------------------------------------- aq.work.route_needed

    impl Host {
        /// A routing artifact is active: what the owner last activated on `aq.routing`.
        pub(super) async fn activated(&self, digest: &str) {
            // Production looks up the project-scoped binding when the feature is enabled.
            #[cfg(feature = "scoped_playbooks")]
            sqlx::query("INSERT INTO playbook_engine_bindings(namespace_id,generation,binding,artifact,at_ms) VALUES($1,1,$2,$3,1) ON CONFLICT(namespace_id,generation,binding) DO UPDATE SET artifact=$3")
                .bind(self.service.namespace.namespace_id)
                .bind(aq_playbook_authoring::scoped_activations::binding(self.scope.project_id,"aq.routing"))
                .bind(digest)
                .execute(&self.f.db.pool().await)
                .await
                .unwrap();
            sqlx::query("INSERT INTO playbook_engine_bindings(namespace_id,generation,binding,artifact,at_ms) VALUES($1,1,'aq.routing',$2,1) ON CONFLICT(namespace_id,generation,binding) DO UPDATE SET artifact=$2")
                .bind(self.service.namespace.namespace_id)
                .bind(digest)
                .execute(&self.f.db.pool().await)
                .await
                .unwrap();
        }
        fn clock(&self) -> i64 {
            (self.f.state.clock)().timestamp_millis()
        }
        /// What placement records for a ready task that waits for a route.
        pub(super) async fn wanted(&self, task: Uuid, version: i64, project: Uuid) {
            sqlx::query("INSERT INTO route_needed_emissions(task_id,task_version,emitted_at_ms,wanted_version,wanted_at_ms,workspace_id,project_id,wanted_since_ms) VALUES($1,0,0,$2,$3,$4,$5,$3) ON CONFLICT(task_id) DO UPDATE SET wanted_since_ms=CASE WHEN route_needed_emissions.wanted_version=$2 THEN route_needed_emissions.wanted_since_ms ELSE $3 END,wanted_version=$2,wanted_at_ms=$3")
                .bind(task)
                .bind(version)
                .bind(self.clock())
                .bind(self.scope.workspace_id)
                .bind(project)
                .execute(&self.f.db.pool().await)
                .await
                .unwrap();
        }
        pub(super) async fn asked(&self) -> usize {
            (self.service.collect_route_needed(&self.runtime, 8).await).unwrap()
        }
        /// Time passes; placement keeps seeing the task wait.
        pub(super) async fn later(&self, ms: i64, task: Uuid, version: i64) {
            self.f
                .time
                .fetch_add(ms, std::sync::atomic::Ordering::SeqCst);
            self.wanted(task, version, self.scope.project_id).await;
        }
    }

    #[tokio::test]
    async fn an_unrouted_ready_task_emits_one_event_and_not_again_within_two_minutes() {
        let h = host(true, None).await;
        h.activated("sha256:routing-1").await;
        let task = h.graph.task("Waiting for a route", json!({}));
        h.wanted(task, 3, h.scope.project_id).await;
        assert_eq!(h.asked().await, 1);
        assert_eq!(h.events().await, 1);
        // The sealed event is the catalog's, for the task version.
        let page = h.service.outbox(&h.runtime, 0, 8).await.unwrap();
        let event = &page[0].2;
        assert_eq!(event.contract.name, "aq.work.route_needed");
        assert_eq!(
            event.payload,
            json!({"subject": {"id": task.to_string(), "revision": 3}})
        );
        assert_eq!(h.emission(task).await.unwrap().0, 3);
        // Not again while placement keeps seeing it wait, until two minutes passed.
        assert_eq!(h.asked().await, 0);
        h.later(119_000, task, 3).await;
        assert_eq!(h.asked().await, 0);
        h.later(1_000, task, 3).await;
        assert_eq!(h.asked().await, 1);
        assert_eq!(h.events().await, 2);
        // A task placement no longer sees waiting (routed, or not ready) is left alone.
        h.f.time
            .fetch_add(600_000, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(h.asked().await, 0);
    }

    #[tokio::test]
    async fn a_new_task_version_emits_at_once() {
        let h = host(true, None).await;
        h.activated("sha256:routing-1").await;
        let task = h.graph.task("Edited while waiting", json!({}));
        h.wanted(task, 3, h.scope.project_id).await;
        assert_eq!(h.asked().await, 1);
        h.later(1_000, task, 4).await;
        assert_eq!(h.asked().await, 1);
        assert_eq!(
            (h.events().await, h.emission(task).await.unwrap().0),
            (2, 4)
        );
        assert_eq!(h.asked().await, 0);
    }

    #[tokio::test]
    async fn a_task_nothing_can_take_is_not_asked_about_again_until_something_changes() {
        let h = host(true, None).await;
        h.activated("sha256:routing-1").await;
        let task = h.graph.task("No level for it", json!({}));
        h.wanted(task, 3, h.scope.project_id).await;
        assert_eq!(h.asked().await, 1);
        // The playbook's route is refused: Settings offer nothing at the level.
        let refused = h.route(task, 3, json!({"level": "deep-high"})).await;
        assert_eq!(refused.output["reason"], "not_offered");
        h.later(600_000, task, 3).await;
        assert_eq!(h.asked().await, 0);
        // Settings change: asked again, once.
        (h.routing.options.lock().unwrap().classes).insert(
            "deep-high".parse().unwrap(),
            vec![offer("anthropic", "claude")],
        );
        h.later(120_000, task, 3).await;
        assert_eq!(h.asked().await, 1);
        assert_eq!(h.emission(task).await.unwrap().1, None);
        // The document allows nobody: not again for Settings, only for a new artifact.
        let input = json!({"subject": {"id": task.to_string(), "revision": 3},
            "reasons": [{"code": "policy", "detail": "Never."}]});
        assert_eq!(
            h.run("never", "work.unroutable", input).await.outcome,
            "recorded"
        );
        h.routing.options.lock().unwrap().classes.clear();
        h.later(600_000, task, 3).await;
        assert_eq!(h.asked().await, 0);
        h.activated("sha256:routing-2").await;
        h.later(120_000, task, 3).await;
        assert_eq!(h.asked().await, 1);
        assert_eq!(h.events().await, 3);
    }

    #[tokio::test]
    async fn nothing_is_emitted_without_an_active_routing_playbook_or_for_another_project() {
        // No routing artifact is active: there is nothing to route with.
        let h = host(true, None).await;
        let task = h.graph.task("Nobody to ask", json!({}));
        h.wanted(task, 3, h.scope.project_id).await;
        assert_eq!((h.asked().await, h.events().await), (0, 0));
        h.activated("sha256:routing-1").await;
        assert_eq!(h.asked().await, 1);
        // Without installation routing, only the namespace's project is asked about.
        let own = host(false, None).await;
        own.activated("sha256:routing-1").await;
        let elsewhere = own.graph.task("Another project", json!({}));
        own.wanted(elsewhere, 3, own.other_project).await;
        assert_eq!((own.asked().await, own.events().await), (0, 0));
        let wide = host(true, None).await;
        wide.activated("sha256:routing-1").await;
        wide.wanted(elsewhere, 3, wide.other_project).await;
        assert_eq!(wide.asked().await, 1);
    }

    /// Answers the first field `low` (or its first choice) and no flag.
    struct LowRisk;
    #[async_trait::async_trait]
    impl JudgmentProvider for LowRisk {
        fn credential_profile(&self, _: Uuid, _: Uuid) -> Option<String> {
            Some("profile/judge".into())
        }
        async fn complete(
            &self,
            _: &JudgmentRequest,
        ) -> std::result::Result<JudgmentReply, ProviderFailure> {
            Err(ProviderFailure::Unavailable)
        }
        async fn assess(
            &self,
            r: &AssessRequest,
        ) -> std::result::Result<AssessReply, &'static str> {
            let properties = |part: &str| {
                r.schema["properties"][part]["properties"]
                    .as_object()
                    .unwrap()
                    .clone()
            };
            let labels: serde_json::Map<String, Value> = (properties("labels").into_iter())
                .map(|(id, field)| {
                    let choices = field["enum"].as_array().unwrap();
                    let low = choices.iter().find(|c| *c == "low").unwrap_or(&choices[0]);
                    (id, low.clone())
                })
                .collect();
            let flags: serde_json::Map<String, Value> = (properties("flags").into_iter())
                .map(|(id, _)| (id, json!(false)))
                .collect();
            Ok(AssessReply {
                answer: json!({"labels": labels, "flags": flags, "rationale": "Only documentation changes."}),
                provider: "fixture".into(),
                model: "model-a".into(),
                input_tokens: 1,
                output_tokens: 1,
            })
        }
    }

    async fn protected_driver(h: &Host) -> aq_server::playbooks::driver::Driver {
        h.service.retire_runtime(&h.runtime).await.unwrap();
        // The engine on protected PostgreSQL, in the fixture's database.
        let mut url = reqwest::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
        url.set_path(h.f.db.options().get_database().unwrap());
        let factory = move || {
            let config = url
                .as_str()
                .parse::<aq_playbook_host::postgres_client::Config>();
            let client = (config.unwrap()).connect(aq_playbook_host::postgres_client::NoTls);
            let keys = aq_playbook_host::postgres_storage::ProtectionKeyring::new(
                "host9",
                BTreeMap::from([("host9".into(), [9; 32])]),
            );
            aq_playbook_host::protected::storage(
                client.map_err(|_| aq_playbook_host::Error::Unknown)?,
                keys.unwrap(),
                std::time::Duration::from_secs(5),
                std::time::Duration::from_millis(500),
            )
        };
        let limits = aq_playbook_host::Limits::default();
        aq_server::playbooks::driver::Driver::start(h.service.clone(), limits, factory)
            .await
            .unwrap()
    }

    #[cfg(feature = "scoped_playbooks")]
    #[tokio::test]
    async fn scoped_authority_follows_the_event_outside_the_namespace_project() {
        // Match startup order. Install playbooks before the profile fixture
        // gives the store role documents, which mark an existing installation.
        let f = aq_server::test_support::with_store_profile(
            aq_server::STATE_FORMAT_VERSION,
            common::profiled::fixture(),
        )
        .await;
        let pool = f.db.pool().await;
        assert!(
            aq_playbook_authoring::complete::defaults::install(&pool)
                .await
                .unwrap()
        );
        aq_role_settings::startup(&pool, 0).await.unwrap();
        common::profiled::insert(&f).await;
        let h = host_as(
            f,
            true,
            Some(Arc::new(LowRisk)),
            CatalogProfile::Host10,
            |s| s,
        )
        .await;
        let other = h.other_project;
        let workspace = Uuid::new_v4();
        sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
            SELECT $2,revision,jsonb_set(jsonb_set(binding,'{project_id}',to_jsonb($2::uuid)),'{graph_workspace_id}',to_jsonb($3::uuid)),validated_at_ms,binding_observation
            FROM project_execution_bindings WHERE project_id=$1")
            .bind(h.scope.project_id).bind(other).bind(workspace).execute(&pool).await.unwrap();
        let driver = protected_driver(&h).await;
        // The second event must not be authorized as the previous one.
        for (project, workspace) in [
            (other, workspace),
            (h.scope.project_id, h.scope.workspace_id),
        ] {
            let task = h.graph.task("Fix a documentation typo", json!({}));
            h.routing
                .located
                .lock()
                .unwrap()
                .insert(task, (workspace, project));
            h.wanted(task, 3, project).await;
            sqlx::query("UPDATE route_needed_emissions SET workspace_id=$1 WHERE task_id=$2")
                .bind(workspace)
                .bind(task)
                .execute(&pool)
                .await
                .unwrap();
            for _ in 0..12 {
                driver.quantum().await.unwrap();
                if h.graph.stored(task).is_some() {
                    break;
                }
            }
            let run: String = sqlx::query_scalar(
                "SELECT engine_receipt->'runs'->>0 FROM playbook_outbox
                 WHERE engine_receipt->>'project_id'=$1 AND jsonb_array_length(engine_receipt->'runs')>0",
            ).bind(project.to_string()).fetch_one(&pool).await.unwrap();
            let history = driver
                .inspect_run_timeline(h.f.actor, run.clone(), Default::default())
                .await
                .unwrap();
            assert!(
                !history
                    .receipts
                    .items
                    .iter()
                    .any(|r| r.kind == "authority_blocked"),
                "{:?}",
                history.receipts.items
            );
            let reads: Vec<(String, String)> = sqlx::query_as(
                "SELECT g.scope->>'project_id',e.status FROM playbook_effects e
                 JOIN playbook_grants g USING(grant_id) WHERE command_name='work.read' AND e.run_id=$1",
            ).bind(run).fetch_all(&pool).await.unwrap();
            assert_eq!(reads, [(project.to_string(), "observed".to_string())]);
            assert!(
                h.graph.stored(task).is_some(),
                "{:?}",
                history.receipts.items
            );
        }
        driver.stop().await.unwrap();
    }

    // The whole path: placement records a waiting task, the server sends
    // aq.work.route_needed, the event starts a run of the installed artifact
    // that triggers on it (the engine's worked example, sealed here), and
    // the run reads the task, asks the judgment and writes the route.
    #[tokio::test]
    async fn the_event_starts_a_run_of_an_installed_artifact_that_triggers_on_it() {
        use aq_playbooks_compiler::draft;
        let example = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../vendor/aq-playbooks-e8b8241f/crates/aq-playbooks-compiler/authoring-examples/escalate-on-judgment");
        let workspace = draft::Workspace::read(&example).unwrap();
        let artifact = draft::seal(&workspace).unwrap();
        let h = host(true, Some(Arc::new(LowRisk))).await;
        (h.routing.options.lock().unwrap().classes).insert(
            "simple-high".parse().unwrap(),
            vec![offer("anthropic", "claude")],
        );
        let driver = protected_driver(&h).await;
        driver.install(artifact.clone()).await.unwrap();
        // Codex review 4: activated through the driver alone (as a configured
        // deployment or the authoring path does), with no ledger row: the
        // server's record of the engine binding is what the event source reads.
        let active = driver.activate("aq.routing".into(), artifact.digest.clone(), h.grant, 1);
        assert_eq!(active.await.unwrap()["artifact"], artifact.digest.as_str());
        let task = h
            .graph
            .task("Fix a typo in the install guide", json!({"aq:priority": 2}));
        h.wanted(task, 3, h.scope.project_id).await;
        for _ in 0..200 {
            driver.quantum().await.unwrap();
            if h.graph.stored(task).is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let stored = h.graph.stored(task).expect("the run routed the task");
        assert_eq!(
            (stored.c.to_string().as_str(), stored.s),
            ("simple-high", Source::Router)
        );
        assert_eq!(stored.d.as_deref(), Some(&artifact.digest[..16]));
        let (_, route) = h.routing.writes.lock().unwrap()[0].clone();
        let route = route.unwrap();
        assert_eq!(route.judgment.as_ref().unwrap()["labels"], json!(["low"]));
        assert!(!route.reasons.is_empty());
        // One cause, one run: more quanta start nothing and write nothing.
        for _ in 0..10 {
            driver.quantum().await.unwrap();
        }
        let runs = driver
            .inspect_runs(h.f.actor, Default::default())
            .await
            .unwrap();
        assert_eq!(runs.items.len(), 1);
        assert_eq!(h.routing.writes.lock().unwrap().len(), 1);
        driver.stop().await.unwrap();
    }
    // --------------------------------------------- routing failures (0011 W6)

    impl Host {
        /// What was raised about a task: (reason, cause, escalation, detail, project).
        pub(super) async fn raised(
            &self,
            task: Uuid,
        ) -> Vec<(String, String, String, String, Option<Uuid>)> {
            sqlx::query_as("SELECT reason,request->>'input',escalation,detail,project_id FROM internal_tasks WHERE purpose='routing_classification' AND affected_kind='task' AND affected_id=$1 AND escalate ORDER BY created_at_ms,request->>'input'")
                .bind(task.to_string())
                .fetch_all(&self.f.db.pool().await)
                .await
                .unwrap()
        }
        async fn causes(&self, task: Uuid) -> Vec<String> {
            (self.raised(task).await.into_iter()).map(|r| r.1).collect()
        }
    }

    #[tokio::test]
    async fn a_task_routing_cannot_route_is_raised_once_per_cause_and_again_for_a_new_version() {
        let h = host(true, None).await;
        let task = h.graph.task("Needs a level nobody offers", json!({}));
        let unoffered = json!({"level": "deep-high", "harnesses": ["claude"],
            "reasons": [{"code": "deep_reserved", "detail": "Hard analysis needs Deep."}]});
        assert_eq!(
            h.route(task, 3, unoffered.clone()).await.output["reason"],
            "not_offered"
        );
        let raised = h.raised(task).await;
        assert_eq!(raised.len(), 1);
        let (reason, cause, escalation, detail, project) = raised[0].clone();
        assert_eq!(
            (reason.as_str(), cause.as_str(), escalation.as_str()),
            ("no_candidate", "not_offered@3", "none")
        );
        assert_eq!(project, Some(h.scope.project_id));
        // In words the owner can act on, with the playbook's own reasons.
        assert!(
            detail.contains("chose level deep-high, harnesses claude"),
            "{detail}"
        );
        assert!(
            detail.contains("Settings > Intelligence")
                && detail.ends_with("Hard analysis needs Deep.")
        );
        // The same refusal again (another run, the same task version): not raised twice.
        assert_eq!(
            h.route(task, 3, unoffered.clone()).await.output["reason"],
            "not_offered"
        );
        h.f.time
            .fetch_add(600_000, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            h.route(task, 3, unoffered.clone()).await.output["reason"],
            "not_offered"
        );
        assert_eq!(h.causes(task).await, ["not_offered@3"]);
        // It follows the internal work failure path: a supervisor first.
        let pool = h.f.db.pool().await;
        let moved = aq_internal_work::store::escalate_due(&pool, h.clock())
            .await
            .unwrap();
        assert_eq!(moved.len(), 1);
        assert_eq!(
            (
                moved[0].affected_kind.as_str(),
                moved[0].affected_id.clone()
            ),
            ("task", task.to_string())
        );
        assert_eq!(h.raised(task).await[0].2, "supervisor");
        // Even resolved, the same cause at the same version is never raised again.
        aq_internal_work::store::resolve(&pool, moved[0].id)
            .await
            .unwrap();
        assert_eq!(
            h.route(task, 3, unoffered.clone()).await.output["reason"],
            "not_offered"
        );
        assert_eq!(h.causes(task).await, ["not_offered@3"]);
        // A different cause for the same version is raised.
        let nobody = json!({"subject": {"id": task.to_string(), "revision": 3},
            "reasons": [{"code": "policy", "detail": "Never route payroll work."}]});
        assert_eq!(
            h.run("nobody", "work.unroutable", nobody).await.outcome,
            "recorded"
        );
        assert_eq!(h.causes(task).await, ["not_offered@3", "unroutable@3"]);
        let words = h.raised(task).await[1].3.clone();
        assert!(
            words.contains("allows no agent") && words.ends_with("Never route payroll work."),
            "{words}"
        );
        // A new task version: the same refusal is raised again, once.
        h.graph.nodes.lock().unwrap().get_mut(&task).unwrap()["version"] = json!(4);
        for _ in 0..2 {
            assert_eq!(
                h.route(task, 4, unoffered.clone()).await.output["reason"],
                "not_offered"
            );
        }
        let mut causes = h.causes(task).await;
        causes.sort();
        assert_eq!(causes, ["not_offered@3", "not_offered@4", "unroutable@3"]);
        // A route that is written raises nothing.
        let fine = h.graph.task("Routable", json!({}));
        assert_eq!(h.route(fine, 3, json!({})).await.outcome, "routed");
        assert!(h.raised(fine).await.is_empty());
    }

    #[tokio::test]
    async fn a_task_unrouted_for_ten_minutes_is_raised_once_and_again_for_a_new_version() {
        let h = host(true, None).await;
        h.activated("sha256:routing-1").await;
        let task = h.graph.task("Its routing run never routes it", json!({}));
        h.wanted(task, 3, h.scope.project_id).await;
        assert_eq!(h.asked().await, 1);
        // Asked again every two minutes; nothing is raised before ten.
        for _ in 0..4 {
            h.later(120_000, task, 3).await;
            assert_eq!(h.asked().await, 1);
        }
        assert!(h.raised(task).await.is_empty());
        h.later(120_000, task, 3).await;
        h.asked().await;
        let raised = h.raised(task).await;
        assert_eq!(raised.len(), 1);
        assert_eq!(
            (raised[0].0.as_str(), raised[0].1.as_str()),
            ("deadline_exceeded", "unrouted@3")
        );
        assert!(
            raised[0].3.contains("more than 10 minutes"),
            "{}",
            raised[0].3
        );
        assert_eq!(raised[0].4, Some(h.scope.project_id));
        // Still waiting later: not raised twice for this version.
        for _ in 0..6 {
            h.later(120_000, task, 3).await;
            h.asked().await;
        }
        assert_eq!(h.causes(task).await, ["unrouted@3"]);
        // A new version waits its own ten minutes, then is raised once.
        h.later(1_000, task, 4).await;
        h.asked().await;
        assert_eq!(h.causes(task).await, ["unrouted@3"]);
        for _ in 0..6 {
            h.later(120_000, task, 4).await;
            h.asked().await;
        }
        assert_eq!(h.causes(task).await, ["unrouted@3", "unrouted@4"]);
        // A task already raised as not_offered is not also raised as waiting.
        let other = h.graph.task("Refused, then waiting", json!({}));
        h.wanted(other, 3, h.scope.project_id).await;
        h.asked().await;
        assert_eq!(
            h.route(other, 3, json!({"level": "deep-high"}))
                .await
                .output["reason"],
            "not_offered"
        );
        for _ in 0..7 {
            h.later(120_000, other, 3).await;
            h.asked().await;
        }
        assert_eq!(h.causes(other).await, ["not_offered@3"]);
    }
    // ------------------------------------------------ fix round (Codex review)

    impl Host {
        async fn waiting(&self, task: Uuid) -> Option<i64> {
            sqlx::query_scalar("SELECT wanted_at_ms FROM route_needed_emissions WHERE task_id=$1")
                .bind(task)
                .fetch_one(&self.f.db.pool().await)
                .await
                .unwrap()
        }
    }

    // Finding 6: a written route ends the waiting episode. Placement's last
    // sighting of the task waiting stays fresh for minutes; it must not bring
    // another event due once the task has its route.
    #[tokio::test]
    async fn a_routed_task_is_not_asked_about_again() {
        let h = host(true, None).await;
        h.activated("sha256:routing-1").await;
        let task = h.graph.task("Routed by its first run", json!({}));
        h.wanted(task, 3, h.scope.project_id).await;
        assert_eq!(h.asked().await, 1);
        assert_eq!(h.route(task, 3, json!({})).await.outcome, "routed");
        assert_eq!(h.waiting(task).await, None);
        for _ in 0..3 {
            h.f.time
                .fetch_add(120_000, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(h.asked().await, 0);
        }
        assert_eq!(h.events().await, 1);
        assert!(h.raised(task).await.is_empty());
    }

    // Finding 3: a run that read the task holds back a new ask only while it
    // can still be running. Its end may never be readable (run history is a
    // rolling record), so after the bound it no longer counts.
    #[tokio::test]
    async fn a_run_whose_end_is_not_on_record_stops_holding_back_the_ask() {
        let h = host(true, None).await;
        h.activated("sha256:routing-1").await;
        let task = h.graph.task("Its run left no history", json!({}));
        h.wanted(task, 3, h.scope.project_id).await;
        assert_eq!(h.asked().await, 1);
        // A run (not in any history) read the task and never routed it.
        assert_eq!(h.read(task, 3).await.outcome, "observed");
        for _ in 0..7 {
            h.later(120_000, task, 3).await;
            assert_eq!(h.asked().await, 0, "the run may still be running");
        }
        h.later(120_000, task, 3).await;
        assert_eq!(
            h.asked().await,
            1,
            "fifteen minutes on, it no longer holds the ask back"
        );
    }

    // Finding 5: a refusal is settled under the artifact that was asked. A
    // run that began under an earlier artifact does not speak for the one
    // activated since: that one is asked.
    #[tokio::test]
    async fn an_old_run_does_not_settle_the_task_for_a_newly_activated_artifact() {
        let h = host(true, None).await;
        h.activated("sha256:routing-1").await;
        let task = h.graph.task("Judged under the old document", json!({}));
        h.wanted(task, 3, h.scope.project_id).await;
        assert_eq!(h.asked().await, 1);
        // The owner's new document is activated while the old run is waiting.
        h.activated("sha256:routing-2").await;
        let input = json!({"subject": {"id": task.to_string(), "revision": 3},
            "reasons": [{"code": "policy", "detail": "The old document allowed nobody."}]});
        assert_eq!(
            h.run("old", "work.unroutable", input.clone()).await.outcome,
            "recorded"
        );
        let stamped: Option<String> = sqlx::query_scalar(
            "SELECT artifact_digest FROM route_needed_emissions WHERE task_id=$1",
        )
        .bind(task)
        .fetch_one(&h.f.db.pool().await)
        .await
        .unwrap();
        assert_eq!(stamped.as_deref(), Some("sha256:routing-1"));
        h.later(120_000, task, 3).await;
        assert_eq!(
            h.asked().await,
            1,
            "the new artifact is asked about the unchanged task"
        );
        // Its own refusal settles the task for it.
        assert_eq!(
            h.run("new", "work.unroutable", input).await.outcome,
            "recorded"
        );
        h.later(600_000, task, 3).await;
        assert_eq!(h.asked().await, 0);
        // And a route records the artifact that was asked, not a later one.
        let other = h
            .graph
            .task("Routed by a run of the old document", json!({}));
        h.wanted(other, 3, h.scope.project_id).await;
        assert_eq!(h.asked().await, 1);
        h.activated("sha256:routing-3").await;
        assert_eq!(h.route(other, 3, json!({})).await.outcome, "routed");
        let (_, route) = h.routing.writes.lock().unwrap().last().unwrap().clone();
        assert_eq!(
            route.unwrap().policy_digest.as_deref(),
            Some("sha256:routing-2")
        );
    }

    // Finding 2: the route is written before the intent's result is recorded.
    // If the server stops between the two, the intent is dispatched again:
    // the task has moved to its next version, so the repeat is `stale` and
    // writes nothing more. The route is written once.
    #[tokio::test]
    async fn a_route_write_repeated_after_a_crash_is_stale_and_writes_nothing_more() {
        let h = host(true, None).await;
        let task = h.graph.task("Written, then the server stopped", json!({}));
        // The write of the lost dispatch, as the adapter makes it.
        let lost = aq_server::playbooks::domain::host9::route_from_input(
            &json!({"level": "standard-high", "reasons": []}),
            &h.routing.options.lock().unwrap().clone(),
            Default::default(),
        );
        let at = (h.scope.workspace_id, task, 3);
        assert!(matches!(
            h.routing.write(at, lost.as_ref()).await.unwrap(),
            Written::Routed { .. }
        ));
        let repeat = h.route(task, 3, json!({})).await;
        assert_eq!(repeat.outcome, "stale");
        assert_eq!(h.routing.writes.lock().unwrap().len(), 1);
        assert_eq!(h.graph.stored(task).unwrap().n, 1);
        assert!(h.raised(task).await.is_empty());
    }
}

// ------------------------------------------------------------------------
// Epic 0 (spec 0016 section 6): host catalog 2.3.0 (profile 10), the event
// `aq.work.result_ready` and the result facts of `work.read`.
mod delivery {
    use super::adapters::{FakeGraph, FakeRouting};
    use crate::common;
    use aq_playbook_host::{
        model::digest,
        runner::{Intent, IntentStatus},
    };
    use aq_role_settings::delivery::DeliveryLimits;
    use aq_routing::classify::Options;
    use aq_server::{
        playbooks::{
            domain::{
                GrantScope, Result,
                delivery_decisions::Settled,
                delivery_store::{DeliveryPort, Latest, Pending},
            },
            host_adapters::DeliverySettlement,
            host_adapters::HostResult,
            review_domain::{
                CatalogProfile, DELIVERY_COMMANDS, HOST9_CAPABILITIES, HOST10_CAPABILITIES,
                HOST10_DELIVERY_CAPABILITIES, HOST10_DELIVERY_COMMANDS, HOST10_FINGERPRINT,
                HOST10_VERSION,
            },
            service::*,
        },
        protected_storage::{KeyFile, Keyring, ProtectionConfig},
    };
    use serde_json::{Value, json};
    use std::{
        collections::{BTreeMap, BTreeSet},
        os::unix::fs::PermissionsExt,
        sync::{Arc, Mutex, atomic::Ordering},
    };
    use uuid::Uuid;

    /// Everything a Host10 grant may name.
    fn host10_capabilities() -> BTreeSet<String> {
        HOST10_CAPABILITIES
            .iter()
            .chain(&HOST10_DELIVERY_CAPABILITIES)
            .map(|c| c.to_string())
            .collect()
    }

    #[test]
    fn host10_is_the_pinned_catalog_and_adds_the_event_and_the_result_facts() {
        let registry = CatalogProfile::Host10.registry();
        let manifest: Value = serde_json::from_str(include_str!(
            "../../../../vendor/aq-host-catalog-2.3.0/manifest.json"
        ))
        .unwrap();
        assert_eq!(manifest["version"], HOST10_VERSION);
        assert_eq!(manifest["fingerprint"], HOST10_FINGERPRINT);
        assert_eq!(
            manifest["supersedes"]["fingerprint"],
            super::HOST9_FINGERPRINT
        );
        assert_eq!(
            digest(&(HOST10_VERSION, &registry)).unwrap(),
            HOST10_FINGERPRINT
        );
        let host10 = CatalogProfile::Host10;
        assert_eq!((host10.number(), host10.config_name()), (10, "host_v10"));
        assert_eq!(CatalogProfile::from_number(10), Some(host10));
        assert!(host10.is_host2() && host10.has_routing() && host10.is_delivery());
        assert!(!CatalogProfile::Host9.is_delivery());
        assert!(registry.events.contains_key("aq.work.result_ready"));
        assert_eq!(registry.commands["work.read"].version, "2.3.0");
        // Only work.read changed from 2.2.0; the routing contracts are Host9's.
        let host9 = CatalogProfile::Host9.registry();
        for (name, contract) in &host9.commands {
            if name != "work.read" {
                assert_eq!(registry.commands.get(name), Some(contract), "{name}");
            }
        }
        for (name, contract) in &host9.events {
            assert_eq!(registry.events.get(name), Some(contract), "{name}");
        }
        // The Host9 grant scope is admitted, and the served commands are Host9's
        // names and the six asynchronous delivery commands.
        let scope = GrantScope {
            workspace_id: Uuid::new_v4(),
            project_id: Uuid::new_v4(),
            recipients: vec![],
            capabilities: HOST9_CAPABILITIES.iter().map(|c| c.to_string()).collect(),
        };
        assert!(host10.validate_scope(&scope).is_ok());
        // Host10 serves Host9's commands and the delivery commands implemented so far.
        let served: BTreeSet<&str> = host10.commands().iter().copied().collect();
        let mut expected: BTreeSet<&str> =
            CatalogProfile::Host9.commands().iter().copied().collect();
        expected.extend(HOST10_DELIVERY_COMMANDS);
        expected.extend(DELIVERY_COMMANDS);
        // Catalog 2.14.0's synchronous rerun of failed checks.
        expected.insert(aq_playbook_host::RERUN_CHECKS);
        assert_eq!(served, expected);
        for name in HOST10_DELIVERY_COMMANDS {
            let contract = &registry.commands[name];
            assert_eq!(contract.capabilities, BTreeSet::from([name.to_string()]));
        }
        // Catalog 2.10.0 adds branch.renumber_migrations, the one command
        // served that 2.3.0 does not have.
        let v2_10: aq_playbook_host::model::Registry = serde_json::from_str(include_str!(
            "../../../../vendor/aq-host-catalog-2.10.0/registry.json"
        ))
        .unwrap();
        for name in DELIVERY_COMMANDS {
            let contract = match registry.commands.get(name) {
                Some(contract) => contract,
                None if name == "branch.renumber_migrations" => &v2_10.commands[name],
                None => panic!("{name}"),
            };
            assert!(contract.asynchronous.is_some(), "{name}");
            assert!(contract.capabilities.contains(name), "{name}");
        }
        // Their capabilities are admitted in a Host10 grant and not in a Host9 one.
        let delivery = GrantScope {
            capabilities: host10_capabilities(),
            ..scope.clone()
        };
        assert!(host10.validate_scope(&delivery).is_ok());
        assert!(CatalogProfile::Host9.validate_scope(&delivery).is_err());
        // A Host9 namespace is not reused.
        assert!(host10.namespace_refusal(1, Some((9, 1))).is_some());
        // The pin lists the vendored files byte for byte.
        let pin: Value = serde_json::from_str(include_str!(
            "../../../../vendor/aq-host-catalog-2.3.0-source.json"
        ))
        .unwrap();
        assert_eq!(pin["catalog_fingerprint"], HOST10_FINGERPRINT);
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../vendor/aq-host-catalog-2.3.0");
        let files = pin["files"].as_array().unwrap();
        assert_eq!(files.len(), std::fs::read_dir(&root).unwrap().count());
        for file in files {
            let bytes = std::fs::read(root.join(file["path"].as_str().unwrap())).unwrap();
            assert_eq!(file["bytes"], bytes.len());
            assert_eq!(
                file["sha256"].as_str().unwrap(),
                hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes))
            );
        }
    }

    /// An answer the table refuses blocks its run for good: the effect happened,
    /// but no receipt of it can be kept (`pull_request.rerun_checks` before 0353).
    #[tokio::test]
    async fn every_answer_of_a_served_command_can_be_recorded() {
        let f = common::profiled::fixture().await;
        let mut db = f.db.pool().await.acquire().await.unwrap();
        sqlx::query("CREATE TEMP TABLE recorded (LIKE playbook_effects INCLUDING CONSTRAINTS)")
            .execute(&mut *db)
            .await
            .unwrap();
        let (_, mut catalog) = vendored_delivery_catalog("2.14.0");
        // A lookup records nothing.
        catalog.commands.remove("operation.get").unwrap();
        for (name, contract) in &catalog.commands {
            // An asynchronous command records its admission here and its
            // completion in playbook_host_operations.
            let answers = contract.outcomes.keys().filter(|answer| {
                contract.asynchronous.is_none()
                    || ["accepted", "refused"].contains(&answer.as_str())
            });
            for answer in answers {
                let digest = "0".repeat(64);
                sqlx::query(
                    "INSERT INTO recorded(namespace_id,generation,intent_id,run_id,command_name,
                     request_digest,command_fingerprint,input_digest,grant_id,grant_revision,
                     operation_id,status,receipt,created_at_ms)
                     VALUES($1,1,'i','r',$2,$3,$3,$3,$1,1,$1,$4,'{}',1)",
                )
                .bind(Uuid::new_v4())
                .bind(name)
                .bind(digest)
                .bind(answer)
                .execute(&mut *db)
                .await
                .unwrap_or_else(|error| panic!("{name} answered {answer}: {error}"));
            }
        }
    }

    /// Catalogs 2.6.0 to 2.10.0, vendored and pinned byte for byte.
    fn vendored_delivery_catalog(version: &str) -> (Value, aq_playbook_host::model::Registry) {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../vendor/aq-host-catalog-{version}"));
        let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
        let manifest: Value = serde_json::from_str(&read("manifest.json")).unwrap();
        let registry: aq_playbook_host::model::Registry =
            serde_json::from_str(&read("registry.json")).unwrap();
        assert_eq!(manifest["version"], version);
        assert_eq!(
            digest(&(version, &registry)).unwrap(),
            manifest["fingerprint"].as_str().unwrap()
        );
        let pin: Value = serde_json::from_str(
            &std::fs::read_to_string(
                root.with_file_name(format!("aq-host-catalog-{version}-source.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(pin["catalog_fingerprint"], manifest["fingerprint"]);
        let files = pin["files"].as_array().unwrap();
        assert_eq!(files.len(), std::fs::read_dir(&root).unwrap().count());
        for file in files {
            let bytes = std::fs::read(root.join(file["path"].as_str().unwrap())).unwrap();
            assert_eq!(file["bytes"], bytes.len());
            assert_eq!(
                file["sha256"].as_str().unwrap(),
                hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes))
            );
        }
        (manifest, registry)
    }

    /// The delivery record is authored against catalog 2.10.0 (2.9.0, which
    /// is 2.8.0 with the head whose checks failed as a plain fact, with
    /// `branch.renumber_migrations` added): a Host10 namespace accepts its
    /// contracts, its work.read and 2.8.0's, 2.7.0's and 2.6.0's (artifacts
    /// sealed before 2.9.0 keep theirs) included, beside routing's 2.2.0 one.
    #[test]
    fn host10_accepts_the_delivery_records_catalogs_2_6_0_to_2_10_0() {
        let registry = CatalogProfile::Host10.registry();
        let (v2_6_manifest, v2_6) = vendored_delivery_catalog("2.6.0");
        assert_eq!(
            v2_6_manifest["supersedes"]["fingerprint"],
            HOST10_FINGERPRINT
        );
        let (v2_7_manifest, v2_7) = vendored_delivery_catalog("2.7.0");
        assert_eq!(
            v2_7_manifest["supersedes"]["fingerprint"],
            v2_6_manifest["fingerprint"]
        );
        let (v2_8_manifest, v2_8) = vendored_delivery_catalog("2.8.0");
        assert_eq!(
            v2_8_manifest["supersedes"]["fingerprint"],
            v2_7_manifest["fingerprint"]
        );
        let (v2_9_manifest, v2_9) = vendored_delivery_catalog("2.9.0");
        assert_eq!(
            v2_9_manifest["supersedes"]["fingerprint"],
            v2_8_manifest["fingerprint"]
        );
        // 2.8.0 and 2.9.0 each change work.read and nothing else.
        for (older, newer) in [(&v2_7, &v2_8), (&v2_8, &v2_9)] {
            for (name, contract) in &older.commands {
                assert_eq!(
                    name == "work.read",
                    &newer.commands[name] != contract,
                    "{name}"
                );
            }
            assert_eq!(older.events, newer.events);
        }
        // 2.10.0 adds branch.renumber_migrations and changes nothing else.
        let (v2_10_manifest, v2_10) = vendored_delivery_catalog("2.10.0");
        assert_eq!(
            v2_10_manifest["supersedes"]["fingerprint"],
            v2_9_manifest["fingerprint"]
        );
        for (name, contract) in &v2_10.commands {
            assert_eq!(
                name == "branch.renumber_migrations",
                v2_9.commands.get(name) != Some(contract),
                "{name}"
            );
        }
        assert_eq!(v2_10.commands.len(), v2_9.commands.len() + 1);
        assert_eq!(v2_9.events, v2_10.events);
        // Without environments (spec 0017, see playbook_environments) the
        // record keeps 2.10.0 with work.read (2.14.0), work.return and
        // work.hold (2.13.0) and catalog 2.14.0's pull_request.rerun_checks.
        let milestone_catalog = {
            let record = aq_playbook_authoring::builtin::delivery(false);
            let pinned = aq_playbook_authoring::request::pinned_catalog(&record).unwrap();
            assert_eq!(pinned.commands["work.read"].version, "2.14.0");
            let mut historical = pinned.clone();
            for name in ["work.read", "work.return", "work.hold"] {
                historical
                    .commands
                    .insert(name.into(), v2_10.commands[name].clone());
            }
            historical.commands.remove("pull_request.rerun_checks");
            assert_eq!(historical, v2_10);
            let kept = aq_playbook_authoring::request::catalog_for(&record, &pinned).unwrap();
            assert!(kept.commands.contains_key("judgment.assess"));
            pinned
        };
        let host9 = CatalogProfile::Host9.registry();
        for catalog in [&v2_6, &v2_7, &v2_8, &v2_9, &v2_10, &milestone_catalog] {
            for contract in catalog.commands.values() {
                assert!(
                    aq_playbook_host::accepts_command(&registry, contract),
                    "{}",
                    contract.name
                );
            }
            // A namespace of another catalog does not take it.
            assert!(!aq_playbook_host::accepts_command(
                &host9,
                &catalog.commands["work.read"]
            ));
        }
        // A version string alone grants no authority to alter the contract.
        let mut altered = milestone_catalog.commands["work.read"].clone();
        altered.capabilities.clear();
        assert!(!aq_playbook_host::accepts_command(&registry, &altered));
        altered = milestone_catalog.commands["work.read"].clone();
        altered.version = "2.12.1".into();
        assert!(!aq_playbook_host::accepts_command(&registry, &altered));
        assert!(aq_playbook_host::accepts_command(
            &registry,
            &host9.commands["work.read"]
        ));
    }

    /// What the server records of results: pending results, the latest result
    /// of a task and which projects it runs.
    #[derive(Default)]
    struct Port {
        pending: Mutex<Vec<Pending>>,
        latest: Mutex<BTreeMap<Uuid, Latest>>,
        bound: Mutex<BTreeSet<Uuid>>,
        /// Every (task, result) recorded, the latest and earlier ones.
        known: Mutex<BTreeSet<(Uuid, Uuid)>>,
    }
    #[async_trait::async_trait]
    impl DeliveryPort for Port {
        async fn pending(&self, projects: Option<&[Uuid]>, limit: u32) -> Result<Vec<Pending>> {
            let all = self.pending.lock().unwrap();
            let of = |p: &&Pending| projects.is_none_or(|ids| ids.contains(&p.project_id));
            Ok(all
                .iter()
                .filter(of)
                .take(limit as usize)
                .copied()
                .collect())
        }
        async fn latest(&self, task: Uuid) -> Result<Option<Latest>> {
            Ok(self.latest.lock().unwrap().get(&task).cloned())
        }
        async fn bound(&self, project: Uuid) -> Result<bool> {
            Ok(self.bound.lock().unwrap().contains(&project))
        }
        async fn has_result(&self, task: Uuid, result: Uuid) -> Result<bool> {
            Ok(self.known.lock().unwrap().contains(&(task, result)))
        }
    }

    /// The server's settlement as `work.complete` and `work.return` call it:
    /// answers what the test sets, and counts the calls.
    pub(super) struct Settle {
        pub answer: Mutex<Settled>,
        /// (`complete` or the return reason, result) per call.
        pub calls: Mutex<Vec<(String, Uuid)>>,
    }
    impl Default for Settle {
        fn default() -> Self {
            Self {
                answer: Mutex::new(Settled::Completed),
                calls: Mutex::default(),
            }
        }
    }
    #[async_trait::async_trait]
    impl DeliverySettlement for Settle {
        async fn complete(&self, result: Uuid) -> Result<Settled> {
            self.calls.lock().unwrap().push(("complete".into(), result));
            Ok(*self.answer.lock().unwrap())
        }
        async fn send_back(&self, result: Uuid, reason: &str) -> Result<Settled> {
            self.calls.lock().unwrap().push((reason.into(), result));
            Ok(*self.answer.lock().unwrap())
        }
    }

    struct D {
        f: common::profiled::Fixture,
        service: Service,
        runtime: RuntimeOwner,
        grant: Uuid,
        scope: GrantScope,
        graph: Arc<FakeGraph>,
        routing: Arc<FakeRouting>,
        port: Arc<Port>,
        settle: Arc<Settle>,
        other_project: Uuid,
    }
    async fn delivery(installation_routing: bool) -> D {
        delivery_with_judge(installation_routing, None).await
    }
    async fn delivery_with_judge(
        installation_routing: bool,
        judge: Option<Arc<dyn aq_server::playbooks::host_adapters::JudgmentProvider>>,
    ) -> D {
        let f = common::profiled::fixture().await;
        common::profiled::insert(&f).await;
        let l = f.selection.lineage.clone();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("key");
        std::fs::write(&path, [9_u8; 32]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let keys = Keyring::load(&ProtectionConfig {
            active_key_id: "test".into(),
            keys: vec![KeyFile {
                id: "test".into(),
                file: path,
            }],
        })
        .unwrap();
        let graph = Arc::new(FakeGraph::default());
        let other_project = Uuid::new_v4();
        let routing = Arc::new(FakeRouting {
            graph: graph.clone(),
            located: Mutex::default(),
            // Nothing is on the automatic router: delivery does not depend on it.
            on_router: Mutex::default(),
            attempts: Mutex::new((1, 2)),
            options: Mutex::new(Options::default()),
            writes: Mutex::default(),
            #[cfg(feature = "project_environments")]
            environments: Mutex::default(),
            read_cost: Mutex::default(),
            unavailable: Mutex::default(),
            unknown: Default::default(),
        });
        let port = Arc::new(Port::default());
        let settle = Arc::new(Settle::default());
        port.bound
            .lock()
            .unwrap()
            .extend([l.project_id, other_project]);
        let mut service = Service::new_host2(
            &f.state,
            Namespace {
                namespace_id: Uuid::new_v4(),
                generation: 1,
                name: format!("host10-{}", Uuid::new_v4()),
                workspace_id: l.workspace_id,
                project_id: l.project_id,
                owner_user_id: f.actor,
            },
            Arc::new(keys),
            CatalogProfile::Host10,
            graph.clone(),
            None,
            judge,
            None,
        )
        .await
        .unwrap()
        .with_routing(routing.clone())
        .with_delivery(port.clone())
        .with_settlement(settle.clone());
        service.installation_routing = installation_routing;
        service.initialize(f.actor).await.unwrap();
        let now = (f.state.clock)().timestamp_millis();
        let scope = GrantScope {
            workspace_id: l.workspace_id,
            project_id: l.project_id,
            recipients: vec![],
            capabilities: host10_capabilities(),
        };
        let grant = Uuid::new_v4();
        // The longest grant `Service::grant` admits (24 h): the tests move the clock by hours.
        service
            .grant(f.actor, grant, scope.clone(), now + 86_400_000)
            .await
            .unwrap();
        let runtime = service.adopt_runtime(Uuid::new_v4(), 0).await.unwrap();
        D {
            f,
            service,
            runtime,
            grant,
            scope,
            graph,
            routing,
            port,
            settle,
            other_project,
        }
    }

    impl D {
        async fn pool(&self) -> sqlx::PgPool {
            self.f.db.pool().await
        }
        fn clock(&self) -> i64 {
            (self.f.state.clock)().timestamp_millis()
        }
        fn later(&self, ms: i64) {
            self.f.time.fetch_add(ms, Ordering::SeqCst);
        }
        async fn read(&self, task: Uuid) -> HostResult {
            let input = json!({"subject": {"id": task.to_string(), "revision": 1}});
            self.run(&format!("read-{}", Uuid::new_v4()), "work.read", input)
                .await
        }
        async fn run(&self, id: &str, name: &str, input: Value) -> HostResult {
            let task = input["task"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok());
            let mut intent = self.intent(id, name, input);
            if DELIVERY_COMMANDS.contains(&name)
                && let Some(task) =
                    task.filter(|task| self.port.latest.lock().unwrap().contains_key(task))
            {
                intent.run = self.event_run(task).await;
            }
            let result = self.try_run(&intent).await.unwrap();
            // Every answer is one the catalog declares.
            (intent.command.outcomes[&result.outcome].validate(&result.output)).unwrap();
            result
        }
        async fn event_run(&self, task: Uuid) -> String {
            self.activated().await;
            self.asked().await;
            let (_, id, event) = self
                .service
                .outbox(&self.runtime, 0, 16)
                .await
                .unwrap()
                .into_iter()
                .find(|(_, _, event)| {
                    event.contract.name == "aq.work.result_ready"
                        && event.payload["task_id"] == task.to_string()
                })
                .unwrap();
            let key = digest(&(&event.producer, 0_u64, &event.event_id)).unwrap();
            let run = format!("event-{key}");
            self.service
                .acknowledge_event(
                    &self.runtime,
                    id,
                    aq_playbook_host::runner::EventDisposition {
                        key,
                        duplicate: false,
                        destinations: 1,
                    },
                    false,
                )
                .await
                .unwrap();
            self.service
                .record_delivery_runs(&self.runtime, id, &event, &json!([run]))
                .await
                .unwrap();
            run
        }

        /// Dispatches `intent` (a replay when it was dispatched before).
        async fn try_run(&self, intent: &Intent) -> Result<HostResult> {
            (self.service)
                .host_dispatch(&self.runtime, self.grant, 1, intent)
                .await
        }
        fn intent(&self, id: &str, name: &str, input: Value) -> Intent {
            let registry = CatalogProfile::Host10.registry();
            Intent {
                id: id.into(),
                run: "synthetic-run".into(),
                step: name.replace('.', "-"),
                invocation: 1,
                deadline_at_ms: self.clock() + 5000,
                command: registry.commands[name].clone(),
                input_digest: digest(&input).unwrap(),
                input,
                authority: CatalogProfile::Host10
                    .authority(self.grant, 1, &self.scope)
                    .unwrap(),
                status: IntentStatus::Dispatched,
                cancel_requested: false,
                cancel_dispatched: false,
                handle: None,
                result: None,
                reason: None,
                late_results: vec![],
                completion_event: None,
                dispatch_sequence: None,
            }
        }
        /// An artifact is active on the delivery binding.
        async fn activated(&self) {
            sqlx::query("INSERT INTO playbook_engine_bindings(namespace_id,generation,binding,artifact,at_ms) VALUES($1,1,'aq.delivery','sha256:delivery-1',1) ON CONFLICT DO NOTHING")
                .bind(self.service.namespace.namespace_id)
                .execute(&self.pool().await)
                .await
                .unwrap();
        }
        async fn limits(&self, limits: DeliveryLimits) {
            let now = self.clock();
            let saved = aq_role_settings::save_delivery_limits(
                aq_role_settings::Writer::new(&self.pool().await, self.f.actor, now)
                    .edit(0, Uuid::new_v4()),
                &limits,
            )
            .await;
            saved.unwrap();
        }
        /// A task whose current attempt stopped with a recorded result of `project`.
        fn stopped(&self, project: Uuid, outcome: &str) -> (Uuid, Pending) {
            let task = self.graph.task("Stopped with a result", json!({}));
            let pending = Pending {
                task_id: task,
                workspace_id: self.scope.workspace_id,
                project_id: project,
                attempt_id: Uuid::new_v4(),
                result_id: Uuid::new_v4(),
            };
            let latest = Latest {
                workspace_id: pending.workspace_id,
                project_id: project,
                attempt_id: pending.attempt_id,
                result_id: pending.result_id,
                outcome: outcome.into(),
                changed: true,
                head: "a".repeat(40),
                base: "b".repeat(40),
                conclusion: String::new(),
            };
            self.port.pending.lock().unwrap().push(pending);
            self.port.latest.lock().unwrap().insert(task, latest);
            (self.port.known.lock().unwrap()).insert((task, pending.result_id));
            (task, pending)
        }
        async fn asked(&self) -> usize {
            (self.service.collect_result_ready(&self.runtime, 8).await).unwrap()
        }
        async fn events(&self) -> Vec<Value> {
            let page = self.service.outbox(&self.runtime, 0, 16).await.unwrap();
            page.into_iter()
                .filter(|e| e.2.contract.name == "aq.work.result_ready")
                .map(|e| e.2.payload)
                .collect()
        }
        async fn acknowledge_ready(&self, runs: Option<&[String]>, complete: bool) {
            let (_, id, event) = self
                .service
                .outbox(&self.runtime, 0, 16)
                .await
                .unwrap()
                .into_iter()
                .rfind(|(_, _, e)| e.contract.name == "aq.work.result_ready")
                .unwrap();
            let key = digest(&(&event.producer, 0_u64, &event.event_id)).unwrap();
            self.service
                .acknowledge_event(
                    &self.runtime,
                    id,
                    aq_playbook_host::runner::EventDisposition {
                        key,
                        duplicate: false,
                        destinations: runs.map_or(1, <[String]>::len),
                    },
                    complete,
                )
                .await
                .unwrap();
            if let Some(runs) = runs {
                self.service
                    .record_delivery_runs(&self.runtime, id, &event, &json!(runs))
                    .await
                    .unwrap();
            }
        }
        /// main moved to `head` in `project`.
        async fn main_moved(&self, project: Uuid, head: &str) {
            let sql = "INSERT INTO delivery_main_heads(project_id,head,observed_at_ms) VALUES($1,$2,$3) ON CONFLICT(project_id) DO UPDATE SET head=$2,observed_at_ms=$3";
            let query = sqlx::query(sql).bind(project).bind(head).bind(self.clock());
            query.execute(&self.pool().await).await.unwrap();
        }
        /// The task's pull request, as the pull_request commands record it.
        async fn pull_request(&self, task: Uuid, checks: &str, failed: Value) {
            let sql = "INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,checks_failed,updated_at_ms) VALUES($1,7,'https://example.test/pr/7','open','mergeable',$2,$3,$4) ON CONFLICT(task_id) DO UPDATE SET checks_state=$2,checks_failed=$3,updated_at_ms=$4";
            let query = sqlx::query(sql).bind(task).bind(checks).bind(failed);
            query
                .bind(self.clock())
                .execute(&self.pool().await)
                .await
                .unwrap();
        }
        /// A run requested the publication of `pending`'s result (`branch.publish`).
        async fn publication_requested(&self, task: Uuid, pending: Pending) {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO playbook_host_operations
                 (operation_id,namespace_id,generation,intent_id,command_name,subject_id,
                  subject_revision,request,status,output,created_at_ms,completed_at_ms)
                 VALUES($1,$2,1,$3,'branch.publish',$4,0,$5,'refused',
                        jsonb_build_object('reason','no_branch'),$6,$6)",
            )
            .bind(id)
            .bind(self.service.namespace.namespace_id)
            .bind(id.to_string())
            .bind(task.to_string())
            .bind(json!({"result_ready": {
                "project_id": pending.project_id,
                "attempt_id": pending.attempt_id,
                "result_id": pending.result_id,
            }}))
            .bind(self.clock())
            .execute(&self.pool().await)
            .await
            .unwrap();
        }
        async fn decided(&self, task: Uuid, result: Uuid, decision: &str) {
            let sql = "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,$3,NULL,$4)";
            let query = sqlx::query(sql).bind(result).bind(task).bind(decision);
            query
                .bind(self.clock())
                .execute(&self.pool().await)
                .await
                .unwrap();
        }
    }

    // `work.complete`, `work.return`, `work.hold` and `supervisor.notify`.
    /// A delivery read whose storage reads outlast its deadline settles once
    /// and replays. A read the engine handed over after its deadline (its
    /// dispatch commit was slow) is still read, its time counted from the
    /// handoff (task 8b2822d4), while a mutation taken that late is refused
    /// as a timeout before it starts. Authority is unchanged: a grant that
    /// expires while it reads refuses it as stale authority. Neither refusal
    /// retains a row.
    #[tokio::test]
    async fn a_slow_result_read_settles_once_and_gains_no_authority() {
        use aq_server::playbooks::domain::{Error, FailureClass};
        let h = delivery(false).await;
        let pool = h.pool().await;
        let namespace = &h.service.namespace;
        let (task, pending) = h.stopped(h.scope.project_id, "success");
        let input = json!({"subject": {"id": task.to_string(), "revision": 1}});
        h.routing.slow_reads(&h.f.time, 6_000);
        let slow = h.intent("slow-result-read", "work.read", input.clone());
        let read = h.try_run(&slow).await.unwrap();
        assert_eq!(read.outcome, "observed");
        assert!(h.clock() > slow.deadline_at_ms);
        // The pinned result as it is: its head and outcome, no pull request.
        let facts = &read.output["facts"];
        assert_eq!(
            (&facts["head"], &facts["outcome"]),
            (&json!("a".repeat(40)), &json!("success"))
        );
        assert_eq!(facts["pull_request"], Value::Null);
        let before = h.clock();
        assert_eq!(h.try_run(&slow).await.unwrap(), read);
        assert_eq!(h.clock(), before, "the replay read nothing again");
        let rows = super::adapters::effect_rows(&pool, namespace, "slow-result-read");
        assert_eq!(rows.await, 1);
        // Handed over after its deadline: a read still answers and replays.
        h.routing.slow_reads(&h.f.time, 0);
        let late = h.intent("late-result-read", "work.read", input.clone());
        let hold = json!({"task": task, "result_id": pending.result_id, "reason": "policy"});
        let late_hold = h.intent("late-hold", "work.hold", hold);
        h.later(5_000);
        assert!(h.clock() >= late.deadline_at_ms);
        let answered = h.try_run(&late).await.unwrap();
        assert_eq!(answered.outcome, "observed");
        assert_eq!(answered.output["facts"]["head"], facts["head"]);
        assert_eq!(h.try_run(&late).await.unwrap(), answered);
        let rows = super::adapters::effect_rows(&pool, namespace, "late-result-read");
        assert_eq!(rows.await, 1);
        // A mutation taken after its deadline is refused before it starts.
        let refused = h.try_run(&late_hold).await.unwrap_err();
        assert_eq!(refused, Error::DeadlineExpired);
        assert_eq!(refused.class(), FailureClass::Timeout);
        let rows = super::adapters::effect_rows(&pool, namespace, "late-hold");
        assert_eq!(rows.await, 0);
        // The 24 h grant expires while the read runs.
        h.routing.slow_reads(&h.f.time, 86_400_000);
        let expiring = h.intent("expiring-result-read", "work.read", input);
        let refused = h.try_run(&expiring).await.unwrap_err();
        assert_eq!(refused, Error::Forbidden);
        assert_eq!(refused.class(), FailureClass::StaleAuthority);
        let rows = super::adapters::effect_rows(&pool, namespace, "expiring-result-read");
        assert_eq!(rows.await, 0);
    }

    /// The supervisor notices raised for `task` by refused playbook commands.
    async fn refusal_notices(pool: &sqlx::PgPool, task: Uuid) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM internal_tasks WHERE purpose='playbook_call' AND affected_kind='task' AND affected_id=$1 AND escalate")
            .bind(task.to_string())
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Task c7a1e3f0, the 5e147a28 rollout: a delivery `work.read`
    /// dispatched after a server restart, with seconds left, ends `rejected`
    /// with no host warning. Reproduced: authority minted by the previous
    /// boot is honoured, so stale authority is not the cause. The graph did
    /// not answer, so the host's answer was `unknown`, which nothing logged.
    /// At the deadline, delivery recovery closed the unsettled read as
    /// `delivery_request_expired_before_admission`, and the engine records
    /// that as a rejection with no reason of its own. The closure now keeps
    /// the cause and the required action. An unavailable service is
    /// recoverable (the result is announced again), so no supervisor is told.
    #[tokio::test]
    async fn a_read_left_unsettled_across_a_restart_is_closed_with_its_cause() {
        use aq_playbook_host::runner::DispatchResult;
        use aq_server::playbooks::domain::{Error, host_rejection, host_values};
        let h = delivery(false).await;
        let pool = h.pool().await;
        let namespace = &h.service.namespace;
        let (task, _) = h.stopped(h.scope.project_id, "success");
        let input = json!({"subject": {"id": task.to_string(), "revision": 1}});
        // The server restarts: a new runtime owner adopts the namespace.
        let revision = h.service.runtime_revision().await.unwrap();
        let runtime = (h.service.adopt_runtime(Uuid::new_v4(), revision).await).unwrap();
        // The grant minted before the restart still authorizes a read.
        let fresh = h.intent("fresh-read", "work.read", input.clone());
        let read = h.service.host_dispatch(&runtime, h.grant, 1, &fresh).await;
        assert_eq!(read.unwrap().outcome, "observed");
        // The graph does not answer: the outcome is unknown, no row is kept.
        h.graph.unavailable.store(true, Ordering::SeqCst);
        let mut lost = h.intent("lost-read", "work.read", input);
        let unknown = h.service.host_dispatch(&runtime, h.grant, 1, &lost).await;
        assert_eq!(unknown.unwrap_err(), Error::Unknown);
        let rows = super::adapters::effect_rows(&pool, namespace, "lost-read");
        assert_eq!(rows.await, 0);
        // The engine holds the read as unknown, with the host's reason.
        lost.status = IntentStatus::Unknown;
        lost.reason = Some(host_rejection::HOST_OUTCOME_UNKNOWN.into());
        // Before its deadline recovery leaves it alone.
        let early = h.service.host_retained(h.grant, 1, &lost).await;
        assert_eq!(early.unwrap(), None);
        // The graph answers again, but the deadline has passed: recovery
        // closes the read, and the engine records a rejection.
        h.graph.unavailable.store(false, Ordering::SeqCst);
        h.later(5_000);
        let closed = h.service.host_retained(h.grant, 1, &lost).await.unwrap();
        let closed = closed.expect("an unsettled read is closed at its deadline");
        assert!(matches!(
            host_values::dispatch_result(closed.clone(), &lost),
            DispatchResult::Rejected { reason }
                if reason == aq_playbook_host::DELIVERY_ADMISSION_EXPIRED
        ));
        // The closure keeps the cause in operator-safe words.
        let cause = host_rejection::view(&closed.output).expect("the closure keeps its cause");
        assert_eq!(
            (cause.class.as_str(), cause.code.as_str()),
            ("unavailable", "outcome_unknown")
        );
        assert!(cause.required_action.starts_with("none:"), "{cause:?}");
        assert!(!closed.output.to_string().contains(&task.to_string()));
        // Inspection reads it back for the rejected effect.
        let mut db = pool.acquire().await.unwrap();
        let ids = ["lost-read".to_string()];
        let causes = host_rejection::closed_causes(&mut db, namespace, &ids);
        assert_eq!(causes.await.unwrap().get("lost-read"), Some(&cause));
        // A repeated recovery returns the same closure; nothing more is kept.
        let again = h.service.host_retained(h.grant, 1, &lost).await.unwrap();
        assert_eq!(again, Some(closed));
        let rows = super::adapters::effect_rows(&pool, namespace, "lost-read");
        assert_eq!(rows.await, 1);
        // Waiting helps (the result is announced again): no supervisor.
        assert_eq!(refusal_notices(&pool, task).await, 0);
    }

    /// Task c7a1e3f0: a read the host cannot authorize (here the grant was
    /// revoked, so the engine blocked it) gains nothing when recovery closes
    /// it: no observed facts, only the closure with its cause. Waiting cannot
    /// help, so a supervisor is told, once per cause for the task: a second
    /// read refused for the same reason does not notify again (no spinning).
    /// An expired grant is closed the same way.
    #[tokio::test]
    async fn an_unauthorized_read_is_closed_and_notifies_a_supervisor_once() {
        use aq_server::playbooks::domain::{Error, host_rejection};
        let h = delivery(false).await;
        let pool = h.pool().await;
        let (task, _) = h.stopped(h.scope.project_id, "success");
        let input = json!({"subject": {"id": task.to_string(), "revision": 1}});
        h.service.revoke(h.f.actor, h.grant).await.unwrap();
        let mut refused = h.intent("revoked-read", "work.read", input.clone());
        assert_eq!(h.try_run(&refused).await.unwrap_err(), Error::Forbidden);
        refused.status = IntentStatus::Unknown;
        refused.reason = Some("authority revoked".into());
        let mut second = h.intent("revoked-read-2", "work.read", input.clone());
        second.status = IntentStatus::Unknown;
        second.reason = Some("authority revoked".into());
        h.later(5_000);
        // A failed supervisor write must leave the closure retryable.
        sqlx::query("ALTER TABLE internal_tasks ADD CONSTRAINT simulate_notice_failure CHECK (FALSE) NOT VALID")
            .execute(&pool).await.unwrap();
        assert!(h.service.host_retained(h.grant, 1, &refused).await.is_err());
        assert_eq!(
            super::adapters::effect_rows(&pool, &h.service.namespace, "revoked-read").await,
            0
        );
        sqlx::query("ALTER TABLE internal_tasks DROP CONSTRAINT simulate_notice_failure")
            .execute(&pool)
            .await
            .unwrap();
        for intent in [&refused, &second] {
            let closed = h.service.host_retained(h.grant, 1, intent).await.unwrap();
            let closed = closed.expect("an unsettled read is closed at its deadline");
            assert_eq!(closed.outcome, "expired");
            assert!(closed.output.get("facts").is_none(), "{}", closed.output);
            let cause = host_rejection::view(&closed.output).unwrap();
            assert_eq!(
                (cause.class.as_str(), cause.code.as_str()),
                ("stale_authority", "authority_blocked")
            );
            assert!(cause.required_action.contains("grant"), "{cause:?}");
            assert_eq!(refusal_notices(&pool, task).await, 1);
        }
        // A read refused at the host as out of scope is another cause.
        let mut scope = h.intent("scope-read", "work.read", input);
        scope.status = IntentStatus::Rejected;
        scope.reason = Some(Error::Forbidden.to_string());
        h.later(86_400_000);
        let closed = h.service.host_retained(h.grant, 1, &scope).await.unwrap();
        let cause = host_rejection::view(&closed.unwrap().output).unwrap();
        assert_eq!(cause.code, "scope_refused");
        assert_eq!(refusal_notices(&pool, task).await, 2);
    }

    mod decisions;
    mod judgment;
    mod publication_fixture;
    mod read_failures;
    mod retention_stall;

    #[tokio::test]
    async fn a_stopped_result_is_announced_once_and_again_after_the_decision_repeat_setting() {
        let h = delivery(false).await;
        // The repeat is Settings' (`decision_repeat_ms`), not a constant.
        h.limits(DeliveryLimits {
            decision_repeat_ms: 30_000,
            ..Default::default()
        })
        .await;
        let (task, pending) = h.stopped(h.scope.project_id, "success");
        // No artifact is active on the delivery binding: nothing is sent.
        assert_eq!((h.asked().await, h.events().await.len()), (0, 0));
        h.activated().await;
        assert_eq!(h.asked().await, 1);
        let events = h.events().await;
        assert_eq!(
            events,
            [
                json!({"task_id": task.to_string(), "project_id": pending.project_id.to_string(),
                "attempt_id": pending.attempt_id.to_string(), "result_id": pending.result_id.to_string(),
                "version": 3})
            ]
        );
        h.acknowledge_ready(Some(&[]), true).await;
        // A completed fanout with no invocation is eligible after the repeat.
        assert_eq!(h.asked().await, 0);
        h.later(29_999);
        assert_eq!(h.asked().await, 0);
        h.later(1);
        assert_eq!(h.asked().await, 1);
        assert_eq!(h.events().await, events);
    }

    #[tokio::test]
    async fn definitive_publication_rejection_waits_one_decision_repeat() {
        let h = delivery(false).await;
        h.limits(DeliveryLimits {
            decision_repeat_ms: 600_000,
            ..Default::default()
        })
        .await;
        h.activated().await;
        let (task, pending) = h.stopped(h.scope.project_id, "success");
        let refused = |at, diagnostic: Option<&str>| {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO playbook_host_operations
                 (operation_id,namespace_id,generation,intent_id,command_name,subject_id,
                  subject_revision,request,status,output,created_at_ms,completed_at_ms)
                 VALUES($1,$2,1,$3,'branch.publish',$4,0,$5,'refused',
                        jsonb_build_object('reason','unreachable'),$6,$6)",
            )
            .bind(id)
            .bind(h.service.namespace.namespace_id)
            .bind(id.to_string())
            .bind(task.to_string())
            .bind(json!({
                "result_ready": {
                    "project_id":pending.project_id,
                    "attempt_id":pending.attempt_id,
                    "result_id":pending.result_id,
                },
                "result_head":"a".repeat(40),
                "expected_old":null,
                "answer_note":diagnostic,
            }))
            .bind(at)
        };
        assert_eq!(h.asked().await, 1);
        h.acknowledge_ready(Some(&[]), true).await;
        refused(h.clock(), Some("remote_rejected"))
            .execute(&h.pool().await)
            .await
            .unwrap();
        h.later(120_000);
        assert_eq!(
            h.asked().await,
            0,
            "a timer is not new publication evidence"
        );
        h.later(120_000);
        assert_eq!(
            h.asked().await,
            0,
            "the exact rejection survives more ticks"
        );

        h.main_moved(pending.project_id, &"c".repeat(40)).await;
        assert_eq!(h.asked().await, 1, "changed facts still start delivery");
        h.acknowledge_ready(Some(&[]), true).await;
        refused(h.clock(), Some("remote_rejected"))
            .execute(&h.pool().await)
            .await
            .unwrap();
        h.later(120_000);
        assert_eq!(h.asked().await, 0, "a second exact rejection is durable");
        h.later(479_999);
        assert_eq!(h.asked().await, 0, "wait for the configured follow-up");
        h.later(1);
        assert_eq!(
            h.asked().await,
            1,
            "allow recovery from unseen authority changes"
        );
        assert_eq!(h.asked().await, 0, "the emitted event suppresses any burst");
        h.acknowledge_ready(Some(&[]), true).await;

        h.later(1);
        refused(h.clock(), None)
            .execute(&h.pool().await)
            .await
            .unwrap();
        h.later(599_999);
        assert_eq!(
            h.asked().await,
            1,
            "an unresolved transport refusal retries normally"
        );
    }

    #[tokio::test]
    async fn queued_and_admitted_delivery_block_a_second_event_before_work_read() {
        let h = delivery(false).await;
        h.activated().await;
        let (task, pending) = h.stopped(h.scope.project_id, "success");
        assert_eq!(h.asked().await, 1);
        h.later(120_000);
        h.main_moved(h.scope.project_id, &"c".repeat(40)).await;
        assert_eq!(h.asked().await, 0, "the queued event owns the result");

        h.acknowledge_ready(None, false).await;
        h.pull_request(task, "pending", json!([])).await;
        assert_eq!(h.asked().await, 0, "accepted fanout is still in progress");

        let run = format!("event-sha256:{}", "a".repeat(64));
        h.acknowledge_ready(Some(&[run]), true).await;
        h.publication_requested(task, pending).await;
        h.later(3_820_000);
        h.pull_request(task, "failed", json!(["unit"])).await;
        assert_eq!(h.asked().await, 0, "the exact run has no terminal receipt");
    }

    #[tokio::test]
    async fn a_run_lost_before_publishing_stops_holding_back_the_result_after_the_bound() {
        let h = delivery(false).await;
        h.activated().await;
        let (task, pending) = h.stopped(h.scope.project_id, "success");
        assert_eq!(h.asked().await, 1);
        let run = format!("event-sha256:{}", "b".repeat(64));
        h.acknowledge_ready(Some(&[run]), true).await;
        // Default limits: a 3_600_000 ms check wait and a 120_000 ms repeat.
        h.later(3_719_999);
        assert_eq!(h.asked().await, 0, "the run may still be on its way");
        h.later(1);
        assert_eq!(h.asked().await, 1, "announced again, so it is published");
        let events = h.events().await;
        assert_eq!(events.len(), 1, "the new announcement is queued");
        assert_eq!(events[0]["result_id"], pending.result_id.to_string());
        // The new announcement is held back again while its own run may run.
        let run = format!("event-sha256:{}", "c".repeat(64));
        h.acknowledge_ready(Some(&[run]), true).await;
        assert_eq!(h.asked().await, 0);
        // Once a run requested the publication, the result waits for that run.
        h.publication_requested(task, pending).await;
        h.later(10_000_000);
        assert_eq!(h.asked().await, 0);
    }

    #[tokio::test]
    async fn a_held_announcement_blocks_another_until_it_ends() {
        let h = delivery(false).await;
        h.activated().await;
        h.stopped(h.scope.project_id, "success");
        assert_eq!(h.asked().await, 1);
        // The engine refused the event (2026-12-21: its storage was lost). It
        // is held, and a retry delivers it, so it still owns the result.
        let pool = h.pool().await;
        let set = |from: &str, to: &str, reason: Option<&str>| {
            sqlx::query("UPDATE playbook_outbox SET status=$3,held_reason=$4 WHERE namespace_id=$1 AND status=$2")
                .bind(h.service.namespace.namespace_id)
                .bind(from.to_owned())
                .bind(to.to_owned())
                .bind(reason.map(str::to_owned))
                .execute(&pool)
        };
        set("pending", "unknown", Some("refused")).await.unwrap();
        h.later(10_000_000);
        assert_eq!(h.asked().await, 0, "the held event still owns the result");
        // Retried, it fans out to no run: it ended without a decision.
        set("unknown", "pending", None).await.unwrap();
        h.acknowledge_ready(Some(&[]), true).await;
        assert_eq!(h.asked().await, 1, "announced again once it ended");
    }

    #[tokio::test]
    async fn a_result_with_a_decision_is_not_announced_and_a_new_result_is_at_once() {
        let h = delivery(false).await;
        h.activated().await;
        let (task, pending) = h.stopped(h.scope.project_id, "success");
        assert_eq!(h.asked().await, 1);
        // A playbook decided on the result (complete, return or hold): never again.
        h.decided(task, pending.result_id, "held").await;
        h.later(10_000_000);
        assert_eq!(h.asked().await, 0);
        // The task is sent back and its next attempt stops with another result.
        let next = Pending {
            result_id: Uuid::new_v4(),
            attempt_id: Uuid::new_v4(),
            ..pending
        };
        *h.port.pending.lock().unwrap() = vec![pending, next];
        assert_eq!(h.asked().await, 1);
        let events = h.events().await;
        assert_eq!(events[1]["result_id"], next.result_id.to_string());
        assert_eq!(h.asked().await, 0);
    }

    #[tokio::test]
    async fn legacy_fanout_falls_back_to_the_bounded_work_read_guard() {
        let h = delivery(false).await;
        h.activated().await;
        let (task, _) = h.stopped(h.scope.project_id, "success");
        assert_eq!(h.asked().await, 1);
        // Older completed fanouts may lack their run list.
        h.acknowledge_ready(None, true).await;
        assert_eq!(h.read(task).await.outcome, "observed");
        // Neither the repeat interval nor main moving announces it again...
        h.later(120_000);
        h.main_moved(h.scope.project_id, &"c".repeat(40)).await;
        assert_eq!(h.asked().await, 0);
        // ...until the run is old enough (the longest check wait and the repeat, Settings) to be given up.
        h.later(3_700_000);
        assert_eq!(h.asked().await, 1);
    }

    #[tokio::test]
    async fn a_change_of_main_or_of_the_pull_request_announces_again_at_once() {
        let h = delivery(false).await;
        h.activated().await;
        let (task, _) = h.stopped(h.scope.project_id, "success");
        assert_eq!(h.asked().await, 1);
        h.acknowledge_ready(Some(&[]), true).await;
        assert_eq!(h.asked().await, 0);
        // Main moves.
        h.main_moved(h.scope.project_id, &"c".repeat(40)).await;
        assert_eq!(h.asked().await, 1);
        h.acknowledge_ready(Some(&[]), true).await;
        assert_eq!(h.asked().await, 0);
        // A pull request appears, and its checks finish.
        h.pull_request(task, "pending", json!([])).await;
        assert_eq!(h.asked().await, 1);
        h.acknowledge_ready(Some(&[]), true).await;
        assert_eq!(h.asked().await, 0);
        h.pull_request(task, "failed", json!(["unit"])).await;
        assert_eq!(h.asked().await, 1);
        assert_eq!(h.events().await.len(), 1);
    }

    #[tokio::test]
    async fn only_the_namespaces_project_is_announced_unless_installation_routing_is_on() {
        for installation in [false, true] {
            let h = delivery(installation).await;
            h.activated().await;
            h.stopped(h.scope.project_id, "success");
            h.stopped(h.other_project, "success");
            let announced = h.asked().await;
            assert_eq!(announced, if installation { 2 } else { 1 });
        }
    }

    #[cfg(feature = "scoped_playbooks")]
    #[tokio::test]
    async fn scoped_authority_cannot_follow_a_foreign_command_subject() {
        use aq_server::playbooks::domain::Error;
        let h = delivery(true).await;
        let (task, latest) = h.stopped(h.other_project, "success");
        let own = h.scope.project_id;
        let foreign = h.other_project;
        let input = json!({"subject":{"id":task,"revision":1}});
        // Even a matching grant and caller project cannot authorize commands
        // against a different project visible to this installation.
        for (command, input) in [
            ("work.read", input.clone()),
            (
                "work.hold",
                json!({"task":task,"result_id":latest.result_id,"reason":"policy"}),
            ),
            ("branch.publish", json!({"task":task})),
        ] {
            let mut intent = h.intent(command, command, input);
            intent.authority.scope = format!("project:{own}");
            assert!(
                matches!(h.try_run(&intent).await, Err(Error::Forbidden)),
                "{command}"
            );
        }
        let mut mismatch = h.intent("mismatch", "work.read", input);
        mismatch.authority.scope = format!("project:{foreign}");
        assert!(matches!(h.try_run(&mismatch).await, Err(Error::Forbidden)));
        // Legacy installation authority retains its explicit reach.
        assert_eq!(h.read(task).await.outcome, "observed");
    }

    #[cfg(feature = "scoped_playbooks")]
    #[tokio::test]
    async fn scoped_work_read_uses_each_results_project() {
        let h = delivery(true).await;
        let pool = h.pool().await;
        let settings = aq_settings::Service::new(&pool)
            .with(aq_playbook_authoring::scoped_settings::Settings(&pool));
        let actor = aq_settings::Actor {
            caller: aq_settings::Caller::Owner,
            id: h.f.actor,
            on_behalf_of: None,
        };
        let catalog = aq_playbook_host::project_facts::extend(CatalogProfile::Host10.registry());
        // No project configuration yet. The delivery policy can distinguish
        // this from [] and retain its explanation without returning the task.
        let (task, pending) = h.stopped(h.other_project, "success");
        let mut read = h.intent(
            "scoped-unconfigured",
            "work.read",
            json!({"subject":{"id":task,"revision":1}}),
        );
        read.command = catalog.commands["work.read"].clone();
        let observation = h.try_run(&read).await.unwrap();
        assert_eq!(observation.outcome, "observed");
        let facts = &observation.output["project_facts"];
        assert_eq!(facts["project_id"], json!(h.other_project));
        assert!(facts.get("required_checks").is_none());
        let detail = "delivery is not configured for this project";
        let mut hold = h.intent(
            "scoped-hold",
            "work.hold",
            json!({"task":task,"result_id":pending.result_id,"reason":"policy","detail":detail}),
        );
        hold.command = catalog.commands["work.hold"].clone();
        assert_eq!(h.try_run(&hold).await.unwrap().outcome, "held");
        let decision: (String, String, String) = sqlx::query_as(
            "SELECT decision, reason, detail FROM delivery_decisions WHERE result_id=$1",
        )
        .bind(pending.result_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(decision, ("held".into(), "policy".into(), detail.into()));
        for (project, names) in [
            (h.scope.project_id, json!(["correctness"])),
            (h.other_project, json!(["check", "deployment"])),
        ] {
            let key = format!("project.{project}.delivery.required_checks");
            let current = settings.get(actor.caller, &key, None).await.unwrap();
            settings
                .set(
                    actor,
                    &aq_settings::Set {
                        key,
                        value: names.clone(),
                        expected_revision: current["revision"].as_str().unwrap().into(),
                        operation_id: Uuid::new_v4(),
                        reason: None,
                    },
                    h.clock(),
                )
                .await
                .unwrap();
            let (task, _) = h.stopped(project, "success");
            let mut intent = h.intent(
                &format!("scoped-{project}"),
                "work.read",
                json!({"subject":{"id":task,"revision":1}}),
            );
            intent.command = catalog.commands["work.read"].clone();
            let result = h.try_run(&intent).await.unwrap();
            assert_eq!(result.outcome, "observed");
            intent.command.outcomes["observed"]
                .validate(&result.output)
                .unwrap();
            assert_eq!(result.output["project_facts"]["project_id"], json!(project));
            assert_eq!(result.output["project_facts"]["required_checks"], names);
            assert_eq!(
                result.output["project_facts"]["renumber_migrations"],
                json!(false)
            );
            assert_eq!(result.output["project_facts"]["max_returns"], json!(3));
            assert_eq!(result.output["project_facts"]["max_check_runs"], json!(5));
            assert_eq!(
                result.output["project_facts"]["longest_check_wait_ms"],
                json!(3_600_000)
            );
            // The same namespace/grant serves both projects; a historical
            // read still returns exactly its original output shape.
            assert!(h.read(task).await.output.get("project_facts").is_none());
        }
    }

    #[tokio::test]
    async fn work_read_gives_the_result_facts_for_a_routed_and_a_non_routed_project() {
        let h = delivery(false).await;
        let own = h.scope.project_id;
        // The router serves the namespace's project only; the other is not on it.
        h.routing.on_router.lock().unwrap().insert(own);
        let (task, _) = h.stopped(own, "success");
        let (elsewhere, _) = h.stopped(h.other_project, "failed");
        h.main_moved(own, &"c".repeat(40)).await;
        h.main_moved(h.other_project, &"d".repeat(40)).await;
        let sql = "INSERT INTO delivery_tasks(task_id,returns) VALUES($1,2)";
        sqlx::query(sql)
            .bind(task)
            .execute(&h.pool().await)
            .await
            .unwrap();
        for (task, outcome, base_main) in [(task, "success", 'c'), (elsewhere, "failed", 'd')] {
            let read = h.read(task).await;
            assert_eq!(read.outcome, "observed", "{}", read.output);
            let facts = &read.output["facts"];
            assert_eq!(facts["outcome"], outcome);
            assert_eq!(facts["changed"], true);
            assert_eq!(facts["branch"], format!("aq/{task}"));
            assert_eq!(facts["head"], "a".repeat(40));
            assert_eq!(facts["base"], "b".repeat(40));
            assert_eq!(facts["main_head"], base_main.to_string().repeat(40));
            assert_eq!(facts["pull_request"], Value::Null);
            // The facts of 2.2.0 are still there.
            assert_eq!(facts["title"], "Stopped with a result");
            assert_eq!(
                (&facts["charged_failures"], &facts["ended_attempts"]),
                (&json!(1), &json!(2))
            );
        }
        assert_eq!(h.read(task).await.output["facts"]["returns"], 2);
        assert_eq!(h.read(elsewhere).await.output["facts"]["returns"], 0);
        // A pull request, once one is known.
        h.pull_request(task, "failed", json!(["unit", "lint"]))
            .await;
        let read = h.read(task).await;
        assert_eq!(
            read.output["facts"]["pull_request"],
            json!({"number": 7, "url": "https://example.test/pr/7", "state": "open",
                "mergeable": "mergeable", "checks": {"state": "failed", "failed": ["unit", "lint"]}})
        );
    }

    /// Catalog 2.6.0's work.read adds the task's acceptance criteria and the
    /// latest result's conclusion; 2.7.0's, which the delivery source is
    /// authored against, keeps up to 4096 bytes of the conclusion instead of
    /// 512; the 2.3.0 one on the same namespace keeps its shape.
    #[tokio::test]
    async fn work_read_2_6_0_and_2_7_0_give_the_acceptance_criteria_and_the_conclusion() {
        let h = delivery(false).await;
        let own = h.scope.project_id;
        h.routing.on_router.lock().unwrap().insert(own);
        let (task, _) = h.stopped(own, "success");
        let criteria = "Every command in the guide runs.";
        h.graph.nodes.lock().unwrap().get_mut(&task).unwrap()["acceptance_criteria"] =
            json!(criteria);
        let conclusion = "Outcome: done; Changes: none; the check block ran with exit code 0.";
        h.port
            .latest
            .lock()
            .unwrap()
            .get_mut(&task)
            .unwrap()
            .conclusion = conclusion.into();
        let v2_6: aq_playbook_host::model::Registry = serde_json::from_str(include_str!(
            "../../../../vendor/aq-host-catalog-2.6.0/registry.json"
        ))
        .unwrap();
        let input = json!({"subject": {"id": task.to_string(), "revision": 1}});
        let mut intent = h.intent("read-2-6", "work.read", input);
        intent.command = v2_6.commands["work.read"].clone();
        let read = h.try_run(&intent).await.unwrap();
        intent.command.outcomes["observed"]
            .validate(&read.output)
            .unwrap();
        let facts = &read.output["facts"];
        assert_eq!(facts["acceptance_criteria"], criteria);
        assert_eq!(facts["conclusion"], conclusion);
        assert_eq!(facts["outcome"], "success");
        // A task without a result: both present, the conclusion empty.
        let fresh = h.graph.task("Not run yet", json!({}));
        let input = json!({"subject": {"id": fresh.to_string(), "revision": 1}});
        let mut intent = h.intent("read-2-6-fresh", "work.read", input);
        intent.command = v2_6.commands["work.read"].clone();
        let read = h.try_run(&intent).await.unwrap();
        assert_eq!(read.output["facts"]["conclusion"], "");
        assert_eq!(read.output["facts"]["acceptance_criteria"], "");
        // 2.3.0's answer (h.read validates it against 2.3.0) has neither.
        let old = h.read(task).await.output["facts"].clone();
        assert!(old.get("conclusion").is_none() && old.get("acceptance_criteria").is_none());
        // A long conclusion: 2.7.0 gives it whole, 2.6.0 cuts it to 512 bytes.
        let long = format!("Outcome: done; Changes: none; {}", "evidence ".repeat(300));
        h.port
            .latest
            .lock()
            .unwrap()
            .get_mut(&task)
            .unwrap()
            .conclusion = long.clone();
        let v2_7: aq_playbook_host::model::Registry = serde_json::from_str(include_str!(
            "../../../../vendor/aq-host-catalog-2.7.0/registry.json"
        ))
        .unwrap();
        for (name, contract, expected) in [
            ("read-2-7-long", &v2_7, long.len().min(4096)),
            ("read-2-6-long", &v2_6, 512),
        ] {
            let input = json!({"subject": {"id": task.to_string(), "revision": 1}});
            let mut intent = h.intent(name, "work.read", input);
            intent.command = contract.commands["work.read"].clone();
            let read = h.try_run(&intent).await.unwrap();
            intent.command.outcomes["observed"]
                .validate(&read.output)
                .unwrap();
            let conclusion = read.output["facts"]["conclusion"].as_str().unwrap();
            assert_eq!(conclusion.len(), expected, "{name}");
            assert!(long.starts_with(conclusion));
        }
        // The worker's final-message comment of the result's attempt replaces
        // the report's clipped conclusion; another attempt's does not count.
        let attempt = h.port.latest.lock().unwrap()[&task].attempt_id;
        let message = format!("Outcome: done; Changes: none. {}", "proof ".repeat(1000));
        let thread = aq_task_comments::Thread {
            project_id: own,
            task_id: task,
        };
        for (by, text) in [
            (attempt, message.as_str()),
            (Uuid::new_v4(), "Not this one."),
        ] {
            let author = aq_task_comments::Author::Agent {
                session_id: Uuid::new_v4(),
                attempt_id: by,
            };
            let body = format!("Final message of attempt {attempt}:\n\n```text\n{text}\n```\n");
            let at = chrono::Utc::now();
            aq_task_comments::add(&h.pool().await, Uuid::new_v4(), thread, &author, &body, at)
                .await
                .unwrap();
        }
        for (name, contract, expected) in [
            ("read-2-7-final", &v2_7, 4096),
            ("read-2-6-final", &v2_6, 512),
        ] {
            let input = json!({"subject": {"id": task.to_string(), "revision": 1}});
            let mut intent = h.intent(name, "work.read", input);
            intent.command = contract.commands["work.read"].clone();
            let read = h.try_run(&intent).await.unwrap();
            let conclusion = read.output["facts"]["conclusion"].as_str().unwrap();
            assert_eq!(conclusion, &message[..expected], "{name}");
        }
    }

    /// Catalog 2.8.0's work.read adds the head the pull request's checks were
    /// evaluated on, as the host last recorded it (`null` when it recorded
    /// none); the 2.7.0 answer on the same namespace keeps its shape.
    #[tokio::test]
    async fn work_read_2_8_0_gives_the_head_the_pull_requests_checks_were_evaluated_on() {
        let h = delivery(false).await;
        let own = h.scope.project_id;
        h.routing.on_router.lock().unwrap().insert(own);
        let (task, _) = h.stopped(own, "success");
        h.pull_request(task, "failed", json!(["tests"])).await;
        let v2_7: aq_playbook_host::model::Registry = serde_json::from_str(include_str!(
            "../../../../vendor/aq-host-catalog-2.7.0/registry.json"
        ))
        .unwrap();
        let v2_8: aq_playbook_host::model::Registry = serde_json::from_str(include_str!(
            "../../../../vendor/aq-host-catalog-2.8.0/registry.json"
        ))
        .unwrap();
        let head = "4".repeat(40);
        let read = |name: &str, catalog: &aq_playbook_host::model::Registry| {
            let input = json!({"subject": {"id": task.to_string(), "revision": 1}});
            let mut intent = h.intent(name, "work.read", input);
            intent.command = catalog.commands["work.read"].clone();
            let h = &h;
            async move {
                let read = h.try_run(&intent).await.unwrap();
                intent.command.outcomes["observed"]
                    .validate(&read.output)
                    .unwrap();
                read.output["facts"]["pull_request"].clone()
            }
        };
        // Recorded without a head (as before the column): null.
        let seen = read("read-2-8-null", &v2_8).await;
        assert_eq!(seen["checks"]["state"], "failed");
        assert!(seen["checks_head"].is_null());
        // The head the checks were evaluated on.
        let sql = "UPDATE delivery_pull_requests SET checks_head=$2 WHERE task_id=$1";
        let update = sqlx::query(sql).bind(task).bind(&head);
        update.execute(&h.pool().await).await.unwrap();
        let seen = read("read-2-8-head", &v2_8).await;
        assert_eq!(seen["checks_head"], head);
        assert_eq!(seen["checks"]["failed"], json!(["tests"]));
        // 2.7.0 does not carry it.
        let seen = read("read-2-7-head", &v2_7).await;
        assert!(seen.get("checks_head").is_none());
        assert_eq!(seen["checks"]["state"], "failed");
    }

    /// Catalog 2.9.0's work.read gives the head whose checks were last
    /// evaluated and failed as the plain fact `failed_checks_head`, `""` when
    /// there is none; the 2.8.0 answer on the same namespace keeps its shape.
    #[tokio::test]
    async fn work_read_2_9_0_gives_the_failed_checks_head_or_an_empty_string() {
        let h = delivery(false).await;
        let own = h.scope.project_id;
        h.routing.on_router.lock().unwrap().insert(own);
        let (task, _) = h.stopped(own, "success");
        let fresh = h.graph.task("Not run yet", json!({}));
        let v2_8: aq_playbook_host::model::Registry = serde_json::from_str(include_str!(
            "../../../../vendor/aq-host-catalog-2.8.0/registry.json"
        ))
        .unwrap();
        let v2_9: aq_playbook_host::model::Registry = serde_json::from_str(include_str!(
            "../../../../vendor/aq-host-catalog-2.9.0/registry.json"
        ))
        .unwrap();
        let read = |name: &str, task: Uuid, catalog: &aq_playbook_host::model::Registry| {
            let input = json!({"subject": {"id": task.to_string(), "revision": 1}});
            let mut intent = h.intent(name, "work.read", input);
            intent.command = catalog.commands["work.read"].clone();
            let h = &h;
            async move {
                let read = h.try_run(&intent).await.unwrap();
                intent.command.outcomes["observed"]
                    .validate(&read.output)
                    .unwrap();
                read.output["facts"].clone()
            }
        };
        // A task without a result, and one without a pull request: "".
        assert_eq!(
            read("read-2-9-fresh", fresh, &v2_9).await["failed_checks_head"],
            ""
        );
        assert_eq!(
            read("read-2-9-no-pr", task, &v2_9).await["failed_checks_head"],
            ""
        );
        // Checks failed on a head the host did not record (as before the column): "".
        h.pull_request(task, "failed", json!(["tests"])).await;
        let seen = read("read-2-9-null", task, &v2_9).await;
        assert_eq!(seen["failed_checks_head"], "");
        assert!(seen["pull_request"]["checks_head"].is_null());
        // Checks failed on a recorded head: that head.
        let head = "4".repeat(40);
        let sql = "UPDATE delivery_pull_requests SET checks_head=$2 WHERE task_id=$1";
        let update = sqlx::query(sql).bind(task).bind(&head);
        update.execute(&h.pool().await).await.unwrap();
        let seen = read("read-2-9-head", task, &v2_9).await;
        assert_eq!(seen["failed_checks_head"], head);
        assert_eq!(seen["pull_request"]["checks_head"], head);
        // 2.8.0 does not carry it, and keeps its checks_head.
        let seen = read("read-2-8-head", task, &v2_8).await;
        assert!(seen.get("failed_checks_head").is_none());
        assert_eq!(seen["pull_request"]["checks_head"], head);
        // The same head's checks pass: "" again.
        h.pull_request(task, "passed", json!([])).await;
        let seen = read("read-2-9-passed", task, &v2_9).await;
        assert_eq!(seen["failed_checks_head"], "");
        assert_eq!(seen["pull_request"]["checks_head"], head);
    }

    #[tokio::test]
    async fn work_read_of_a_task_without_a_result_has_empty_result_facts_and_refuses_what_it_cannot_serve()
     {
        let h = delivery(false).await;
        let task = h.graph.task("Not run yet", json!({}));
        let facts = h.read(task).await.output["facts"].clone();
        assert_eq!(
            (
                &facts["outcome"],
                &facts["changed"],
                &facts["branch"],
                &facts["head"],
                &facts["base"]
            ),
            (
                &json!(""),
                &json!(false),
                &json!(""),
                &json!(""),
                &json!("")
            )
        );
        assert_eq!(
            (&facts["returns"], &facts["pull_request"]),
            (&json!(0), &Value::Null)
        );
        // A task of a project the server does not run, one that does not exist, an id that is no id.
        let stranger = h.graph.task("Elsewhere", json!({}));
        h.routing
            .located
            .lock()
            .unwrap()
            .insert(stranger, (Uuid::new_v4(), Uuid::new_v4()));
        let refused = h.read(stranger).await;
        assert_eq!(
            (refused.outcome.as_str(), &refused.output["reason"]),
            ("refused", &json!("not_on_router"))
        );
        let missing = h.read(Uuid::new_v4()).await;
        assert_eq!(missing.output["reason"], "unknown_task");
        let odd = h
            .run(
                "odd",
                "work.read",
                json!({"subject": {"id": "not-a-task", "revision": 1}}),
            )
            .await;
        assert_eq!(
            (odd.outcome.as_str(), &odd.output["reason"]),
            ("refused", &json!("unknown_task"))
        );
    }

    // ------------------------------------------------------------------
    // The asynchronous delivery commands: main.sync, branch.publish and
    // pull_request.*. A fake forge and central git stand behind the port; the
    // adapters over GitHub and aq-git are tested in `aq-delivery`.
    pub(super) mod commands {
        use super::*;
        use aq_delivery::{
            Checks, ChecksState, GitHubAdapter, GitHubRepository, MergeMethod, MergeOutcome,
            Mergeability, PullRequest, PullRequestState,
            commands::{
                Delivery, DeliveryTarget, GitFailure, GitPort, GitTarget, RefDeletion,
                RefPublication, RetainedRef,
            },
            github::GitHubResult,
        };
        use aq_server::playbooks::host_adapters::DeliveryOps;
        mod enqueue_guard;
        mod lfs_publication;
        // Task 6e732601: a rejected first read recovers on the timer to one publication.
        mod queue_recovery;
        mod read_recovery;
        // Task 384d1ac2: a conflicted publication re-leased onto the forge head.
        mod re_lease;
        mod retired_pr;
        // Task d5ee42e1: a retry merges current main under stale failed checks.
        mod stale_check_retry;

        fn oid(c: char) -> String {
            c.to_string().repeat(40)
        }

        /// Both the central git and the forge, scripted.
        struct Fake {
            disabled: Mutex<bool>,
            /// The task input the server reads.
            input: Mutex<Option<String>>,
            log: Mutex<Vec<String>>,
            checks: Mutex<(ChecksState, Vec<String>)>,
            pr_state: Mutex<PullRequestState>,
            owner_draft: Mutex<bool>,
            previous_pr: Mutex<Option<PullRequest>>,
            comparisons: Mutex<usize>,
            mergeability: Mutex<Mergeability>,
            delete_unavailable: Mutex<bool>,
            merge_sha: Mutex<String>,
            branch_head: Mutex<String>,
            refresh_refused: Mutex<bool>,
            /// The head GitHub's branch update makes (`None`: it leaves the
            /// head as it is). The updated head is clean with pending checks.
            refresh_to: Mutex<Option<String>>,
            pr_head: Mutex<String>,
            pr_base: Mutex<String>,
            parents: Mutex<Vec<String>>,
            /// The git remote `branch.renumber_migrations` fetches and pushes.
            remote: Mutex<Option<aq_delivery::migration_renumber::ForgeRemote>>,
            /// A real repository that answers comparisons, parents and branch
            /// updates instead of the scripted answers (task d5ee42e1).
            real: Mutex<Option<Arc<stale_check_retry::Forge>>>,
            /// How many times the checks were read.
            check_reads: Mutex<u32>,
            /// The operation runner cannot step a running operation (its
            /// step fails and is retried next pass), as when the driver stalls.
            stalled: Mutex<bool>,
            publication_transport_lost: Mutex<bool>,
            publisher_receipt: Mutex<Option<Uuid>>,
            open_validation_failed: Mutex<bool>,
            dependencies_unmet: Mutex<bool>,
            repair_branch: Mutex<Option<String>>,
            queue: Mutex<Option<queue_recovery::Queue>>,
            /// Central aq-git's `contains` answer (`None`: the ancestor is not there).
            descends: Mutex<Option<bool>>,
            /// Task 36719f1d: the pull request is in the merge queue at its head.
            queued: Mutex<bool>,
            /// Queue reads that still answer "not queued" (a race with an enqueue).
            queue_hidden: Mutex<u32>,
            /// The remote refuses every push (`remote_rejected`).
            push_rejected: Mutex<bool>,
            /// A push moves the pull request head to the published head.
            pr_follows_push: Mutex<bool>,
        }
        #[async_trait::async_trait]
        impl GitPort for Fake {
            async fn inspect_publication(
                &self,
                operation: Uuid,
                _: &GitTarget,
                _: &str,
                _: Option<&str>,
                _: &str,
            ) -> std::result::Result<Value, GitFailure> {
                Ok(
                    if *self.publisher_receipt.lock().unwrap() == Some(operation) {
                        json!({"status":"complete","outcome":"applied","published":true})
                    } else {
                        json!({"state":"unavailable"})
                    },
                )
            }

            async fn contains(
                &self,
                _: &GitTarget,
                ancestor: &str,
                descendant: &str,
            ) -> std::result::Result<bool, GitFailure> {
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("contains {ancestor} {descendant}"));
                (*self.descends.lock().unwrap()).ok_or_else(|| GitFailure {
                    code: "object_unavailable".into(),
                    message: "no such commit".into(),
                    transient: false,
                    details: Value::Null,
                })
            }
            async fn publish_fast_forward(
                &self,
                _: Uuid,
                _: &GitTarget,
                reference: &str,
                expected_old: &str,
                expected_source: &str,
                _: Option<aq_delivery::commands::CheckpointCandidate<'_>>,
            ) -> std::result::Result<RefPublication, GitFailure> {
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("fast-forward {reference} lease {expected_old}"));
                Ok(RefPublication::Published {
                    head: expected_source.into(),
                })
            }
            async fn retain_ref(
                &self,
                _: Uuid,
                _: &GitTarget,
                reference: &str,
            ) -> std::result::Result<RetainedRef, GitFailure> {
                self.log.lock().unwrap().push(format!("retain {reference}"));
                Ok(RetainedRef {
                    head: oid('9'),
                    retention_handle: Uuid::new_v4(),
                })
            }
            async fn publish_ref(
                &self,
                _: Uuid,
                _: &GitTarget,
                reference: &str,
                expected_old: Option<&str>,
                expected_source: Option<&str>,
            ) -> std::result::Result<RefPublication, GitFailure> {
                let lease = expected_old.unwrap_or("absent");
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("publish {reference} lease {lease}"));
                if *self.publication_transport_lost.lock().unwrap() {
                    return Err(GitFailure {
                        code: "transport".into(),
                        message: "publication response lost".into(),
                        transient: true,
                        details: Value::Null,
                    });
                }
                if *self.push_rejected.lock().unwrap() {
                    return Err(GitFailure {
                        code: "rejected".into(),
                        message: "remote_rejected".into(),
                        transient: false,
                        details: Value::Null,
                    });
                }
                let head = expected_source.map_or_else(|| oid('a'), str::to_owned);
                if *self.pr_follows_push.lock().unwrap() {
                    *self.pr_head.lock().unwrap() = head.clone();
                }
                Ok(RefPublication::Published { head })
            }
            async fn delete_ref(
                &self,
                _: Uuid,
                _: &GitTarget,
                reference: &str,
                expected_head: Option<&str>,
            ) -> std::result::Result<RefDeletion, GitFailure> {
                assert_eq!(expected_head, Some(self.pr_head.lock().unwrap().as_str()));
                self.log.lock().unwrap().push(format!("delete {reference}"));
                if *self.delete_unavailable.lock().unwrap() {
                    return Err(GitFailure {
                        code: "transport".into(),
                        message: "cleanup unavailable".into(),
                        transient: true,
                        details: serde_json::Value::Null,
                    });
                }
                Ok(RefDeletion::Deleted)
            }
            async fn delete_central_ref(
                &self,
                _: Uuid,
                _: &GitTarget,
                reference: &str,
                _: Option<&str>,
            ) -> std::result::Result<RefDeletion, GitFailure> {
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("delete central {reference}"));
                Ok(RefDeletion::Deleted)
            }
        }
        fn pull(state: PullRequestState) -> PullRequest {
            PullRequest {
                number: 7,
                url: "https://example.test/pr/7".into(),
                head_sha: oid('a'),
                base_branch: "main".into(),
                base_sha: oid('b'),
                state,
                mergeability: Mergeability::Clean,
            }
        }
        #[async_trait::async_trait]
        impl GitHubAdapter for Fake {
            async fn delivery_pull_request(
                &self,
                repo: &GitHubRepository,
                pr: u64,
            ) -> GitHubResult<Option<aq_delivery::TaskPullRequest>> {
                let branch = self.repair_branch.lock().unwrap().clone();
                let Some(branch) = branch else {
                    return Ok(None);
                };
                Ok(Some(aq_delivery::TaskPullRequest {
                    head_branch: branch.trim_start_matches("refs/heads/").into(),
                    pull_request: self.pull_request(repo, pr).await?,
                    merge_sha: None,
                }))
            }
            async fn branch_has_draft(&self, _: &GitHubRepository, _: &str) -> GitHubResult<bool> {
                Ok(*self.owner_draft.lock().unwrap())
            }
            async fn describe(&self, _: &GitHubRepository, pr: u64, _: &str) -> GitHubResult<()> {
                self.log.lock().unwrap().push(format!("describe {pr}"));
                Ok(())
            }
            async fn queue_membership(
                &self,
                _: &GitHubRepository,
                _: &PullRequest,
            ) -> GitHubResult<Option<aq_delivery::QueueEntry>> {
                let mut hidden = self.queue_hidden.lock().unwrap();
                if *hidden > 0 {
                    *hidden -= 1;
                    return Ok(None);
                }
                Ok(self
                    .queued
                    .lock()
                    .unwrap()
                    .then_some(aq_delivery::QueueEntry { position: Some(1) }))
            }
            async fn dequeue(&self, _: &GitHubRepository, pr: u64) -> GitHubResult<bool> {
                self.log.lock().unwrap().push(format!("dequeue {pr}"));
                Ok(std::mem::take(&mut *self.queued.lock().unwrap()))
            }
            async fn ready_for_review(&self, _: &GitHubRepository, pr: u64) -> GitHubResult<()> {
                *self.owner_draft.lock().unwrap() = false;
                self.log.lock().unwrap().push(format!("ready {pr}"));
                Ok(())
            }

            async fn open_or_find(
                &self,
                _: &GitHubRepository,
                _: &str,
                _: &str,
                title: &str,
                _: &str,
            ) -> GitHubResult<PullRequest> {
                if *self.open_validation_failed.lock().unwrap() {
                    return Err(aq_delivery::github::GitHubApiError::Invalid {
                        message: "Validation Failed".into(),
                    });
                }
                self.log.lock().unwrap().push(format!("open {title}"));
                Ok(pull(*self.pr_state.lock().unwrap()))
            }
            async fn open_or_find_after(
                &self,
                repo: &GitHubRepository,
                (head, base): (&str, &str),
                (title, body): (&str, &str),
                retired: &[u64],
            ) -> GitHubResult<PullRequest> {
                let previous = self.previous_pr.lock().unwrap().clone();
                if let Some(previous) = previous {
                    if !retired.contains(&previous.number) {
                        return Ok(previous);
                    }
                    self.log.lock().unwrap().push(format!("open {title}"));
                    return self.pull_request(repo, previous.number + 1).await;
                }
                self.open_or_find(repo, head, base, title, body).await
            }
            async fn pull_request(
                &self,
                _: &GitHubRepository,
                number: u64,
            ) -> GitHubResult<PullRequest> {
                let mut current = pull(*self.pr_state.lock().unwrap());
                if let Some(previous) = self.previous_pr.lock().unwrap().as_ref() {
                    if previous.number == number {
                        return Ok(previous.clone());
                    }
                    current.number = previous.number + 1;
                    current.url = format!("https://example.test/pr/{}", current.number);
                }
                Ok(PullRequest {
                    mergeability: *self.mergeability.lock().unwrap(),
                    head_sha: self.pr_head.lock().unwrap().clone(),
                    base_sha: self.pr_base.lock().unwrap().clone(),
                    ..current
                })
            }
            async fn checks(
                &self,
                repo: &GitHubRepository,
                pr: u64,
                _: Option<&[String]>,
            ) -> GitHubResult<Checks> {
                *self.check_reads.lock().unwrap() += 1;
                let (state, failed) = self.checks.lock().unwrap().clone();
                Ok(Checks {
                    state,
                    failed,
                    required: vec![],
                    pull_request: self.pull_request(repo, pr).await?,
                    merge_queue: self.queue.lock().unwrap().is_some(),
                    required_progress: None,
                })
            }
            async fn merge(
                &self,
                _: &GitHubRepository,
                _: u64,
                method: MergeMethod,
                expected_head_sha: &str,
                _: &str,
                wait: aq_delivery::QueueWait<'_>,
            ) -> GitHubResult<MergeOutcome> {
                if let Some(queue) = self.queue.lock().unwrap().as_mut() {
                    return Ok(queue.merge(
                        wait.action,
                        expected_head_sha,
                        &self.pr_head.lock().unwrap(),
                        *self.pr_state.lock().unwrap(),
                        &self.merge_sha.lock().unwrap(),
                    ));
                }
                if expected_head_sha != self.pr_head.lock().unwrap().as_str() {
                    return Ok(MergeOutcome::Refused {
                        reason: aq_delivery::MergeRefusal::HeadMoved,
                        message: "the PR head changed".into(),
                    });
                }
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("merge {} {expected_head_sha}", method.as_str()));
                Ok(MergeOutcome::Merged {
                    sha: self.merge_sha.lock().unwrap().clone(),
                })
            }
            async fn close(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
                self.log.lock().unwrap().push("close".into());
                Ok(pull(PullRequestState::Closed))
            }
            async fn branch_head(
                &self,
                _: &GitHubRepository,
                branch: &str,
            ) -> GitHubResult<Option<String>> {
                self.log.lock().unwrap().push(format!("observe {branch}"));
                let head = self.branch_head.lock().unwrap();
                Ok((!head.is_empty()).then(|| head.clone()))
            }
            async fn base_protection(
                &self,
                _: &GitHubRepository,
                _: &str,
            ) -> GitHubResult<aq_delivery::BaseProtection> {
                Ok(aq_delivery::BaseProtection {
                    protected: true,
                    required_checks: vec!["lint".into()],
                })
            }
            async fn compare_commits(
                &self,
                _: &GitHubRepository,
                base: &str,
                head: &str,
                _: bool,
            ) -> GitHubResult<aq_delivery::CommitComparison> {
                use aq_delivery::{
                    CommitAuthor, CommitComparison, CommitOid, CommitVerification, ComparedCommit,
                    ComparedCommitMetadata,
                };
                *self.comparisons.lock().unwrap() += 1;
                let real = self.real.lock().unwrap().clone();
                if let Some(real) = real {
                    return Ok(real.compare(base, head));
                }
                if self.previous_pr.lock().unwrap().is_some()
                    && base == oid('e')
                    && head == oid('a')
                {
                    return Ok(CommitComparison {
                        ahead_by: 0,
                        behind_by: 2,
                        merge_base_commit: CommitOid { sha: head.into() },
                        commits: vec![],
                    });
                }
                let owner_commit = head == oid('f');
                if (!owner_commit && head != oid('e'))
                    || ![oid('a'), oid('b')].iter().any(|sha| sha == base)
                {
                    return Err(aq_delivery::github::GitHubApiError::Unconfigured);
                }
                Ok(CommitComparison {
                    ahead_by: 1,
                    behind_by: 0,
                    merge_base_commit: CommitOid { sha: base.into() },
                    commits: vec![ComparedCommit {
                        sha: head.into(),
                        parents: if owner_commit {
                            vec![CommitOid { sha: oid('a') }]
                        } else {
                            vec![CommitOid { sha: oid('a') }, CommitOid { sha: oid('b') }]
                        },
                        author: Some(CommitAuthor { id: 42 }),
                        committer: Some(CommitAuthor { id: 42 }),
                        commit: ComparedCommitMetadata {
                            verification: owner_commit.then(|| CommitVerification {
                                verified: true,
                                reason: "valid".into(),
                            }),
                        },
                    }],
                })
            }
            async fn delete_branch(
                &self,
                _: &GitHubRepository,
                _: &str,
            ) -> GitHubResult<aq_delivery::BranchDeletion> {
                Ok(aq_delivery::BranchDeletion::Deleted)
            }
            async fn update_branch(
                &self,
                _: &GitHubRepository,
                pr: u64,
                head: &str,
            ) -> GitHubResult<()> {
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("update-branch {pr} {head}"));
                if *self.refresh_refused.lock().unwrap() {
                    return Err(aq_delivery::github::GitHubApiError::Invalid {
                        message: "merge conflict between base and head".into(),
                    });
                }
                let real = self.real.lock().unwrap().clone();
                if let Some(real) = real {
                    // GitHub merges the base into the branch as a new commit, or refuses.
                    let updated = real.update_branch(head).map_err(|message| {
                        aq_delivery::github::GitHubApiError::Invalid { message }
                    })?;
                    *self.pr_head.lock().unwrap() = updated;
                    *self.mergeability.lock().unwrap() = Mergeability::Clean;
                    *self.checks.lock().unwrap() = (ChecksState::Pending, vec![]);
                    return Ok(());
                }
                if let Some(updated) = self.refresh_to.lock().unwrap().clone() {
                    *self.pr_head.lock().unwrap() = updated;
                    *self.mergeability.lock().unwrap() = Mergeability::Clean;
                    *self.checks.lock().unwrap() = (ChecksState::Pending, vec![]);
                }
                Ok(())
            }
            async fn refresh_queue_branch(
                &self,
                _: &GitHubRepository,
                pr: &PullRequest,
                branch: &str,
                removal: &aq_delivery::InvalidQueueRemoval,
            ) -> GitHubResult<()> {
                let mut queue = self.queue.lock().unwrap();
                queue.as_mut().unwrap().refresh(pr, branch, removal)
            }
            async fn default_branch_checks(
                &self,
                _: &GitHubRepository,
                _: &str,
            ) -> GitHubResult<aq_delivery::commands::default_branch_checks::HeadChecks>
            {
                let queue = self.queue.lock().unwrap();
                queue
                    .as_ref()
                    .and_then(|queue| queue.default_checks.clone())
                    .ok_or(aq_delivery::github::GitHubApiError::Unconfigured)
            }
            async fn commit_parents(
                &self,
                _: &GitHubRepository,
                sha: &str,
            ) -> GitHubResult<Vec<String>> {
                let real = self.real.lock().unwrap().clone();
                if let Some(real) = real {
                    return Ok(real.parents(sha));
                }
                Ok(self.parents.lock().unwrap().clone())
            }
            async fn git_remote(
                &self,
                _: &GitHubRepository,
            ) -> GitHubResult<aq_delivery::migration_renumber::ForgeRemote> {
                (self.remote.lock().unwrap().clone())
                    .ok_or(aq_delivery::github::GitHubApiError::Unconfigured)
            }
        }
        struct Ops(Arc<Fake>, DeliveryTarget);
        #[async_trait::async_trait]
        impl DeliveryOps for Ops {
            async fn target(&self, _: Uuid) -> Result<Option<DeliveryTarget>> {
                Ok((!*self.0.disabled.lock().unwrap()).then(|| self.1.clone()))
            }
            async fn commands(&self) -> Option<Delivery> {
                Some(Delivery::new(self.0.clone(), self.0.clone()))
            }
            async fn pull_request_text(
                &self,
                _: Uuid,
                _: Uuid,
                _: Option<Uuid>,
            ) -> Result<(String, String)> {
                Ok(("Task title".into(), "The report".into()))
            }
            async fn task_input(
                &self,
                _: &mut sqlx::PgConnection,
                _: Uuid,
                _: Uuid,
            ) -> Result<Option<String>> {
                Ok(self.0.input.lock().unwrap().clone())
            }
            async fn merge_readiness(
                &self,
                _: &mut sqlx::Transaction<'_, sqlx::Postgres>,
                _: &aq_playbook_domain::host10::ResultReady,
            ) -> Result<aq_playbook_domain::delivery_runs::MergeReadiness> {
                use aq_playbook_domain::delivery_runs::MergeReadiness;
                Ok(if *self.0.dependencies_unmet.lock().unwrap() {
                    MergeReadiness::Held("task_dependencies_unmet")
                } else {
                    MergeReadiness::Proceed
                })
            }
            async fn replay_publication(
                &self,
                _: &mut sqlx::Transaction<'_, sqlx::Postgres>,
                _: &aq_server::playbooks::domain::host10::ResultReady,
                _: &str,
            ) -> Result<Option<aq_delivery::commands::Completion>> {
                match *self.0.stalled.lock().unwrap() {
                    true => Err(aq_server::playbooks::domain::Error::Unknown),
                    false => Ok(None),
                }
            }
        }

        fn default_target() -> DeliveryTarget {
            DeliveryTarget {
                git: GitTarget {
                    repository_id: Uuid::from_u128(1),
                    binding_generation: 1,
                },
                github: GitHubRepository {
                    owner: "Acme".into(),
                    name: "widgets".into(),
                },
                default_branch: "main".into(),
            }
        }

        async fn harness() -> (D, Arc<Fake>) {
            harness_for(default_target()).await
        }

        async fn harness_for(target: DeliveryTarget) -> (D, Arc<Fake>) {
            let mut h = delivery(false).await;
            let fake = Arc::new(Fake {
                disabled: Mutex::default(),
                input: Mutex::new(Some("input".into())),
                log: Mutex::default(),
                checks: Mutex::new((ChecksState::Pending, vec![])),
                pr_state: Mutex::new(PullRequestState::Open),
                owner_draft: Mutex::default(),
                previous_pr: Mutex::default(),
                comparisons: Mutex::default(),
                mergeability: Mutex::new(Mergeability::Clean),
                delete_unavailable: Mutex::new(false),
                merge_sha: Mutex::new(oid('d')),
                branch_head: Mutex::new(oid('b')),
                refresh_refused: Mutex::new(false),
                refresh_to: Mutex::default(),
                pr_head: Mutex::new(oid('a')),
                pr_base: Mutex::new(oid('b')),
                // Every head is the merge of result head a and main b.
                parents: Mutex::new(vec![oid('a'), oid('b')]),
                remote: Mutex::new(None),
                real: Mutex::default(),
                check_reads: Mutex::default(),
                stalled: Mutex::default(),
                publication_transport_lost: Mutex::default(),
                publisher_receipt: Mutex::default(),
                open_validation_failed: Mutex::default(),
                dependencies_unmet: Mutex::default(),
                repair_branch: Mutex::default(),
                queue: Mutex::default(),
                descends: Mutex::default(),
                queued: Mutex::default(),
                queue_hidden: Mutex::default(),
                push_rejected: Mutex::default(),
                pr_follows_push: Mutex::default(),
            });
            // By value: the port of a shared (cloned) service is not replaced.
            h.service = h
                .service
                .with_delivery_ops(Arc::new(Ops(fake.clone(), target)));
            (h, fake)
        }

        async fn seed_recoverable_hold(h: &D, reason: &str) -> (Uuid, Uuid, Uuid, String) {
            h.activated().await;
            let pool = h.pool().await;
            let attempt = h.f.profiled.offer.binding.attempt_id;
            let task = h.f.selection.lineage.task_id;
            let result = Uuid::new_v4();
            h.graph.nodes.lock().unwrap().insert(
                task,
                json!({"id": task, "kind": "task", "version": 3, "task_state": "active"}),
            );
            let spec = json!({"lifecycle":{"project_id":h.scope.project_id},
                "source":{"repository_binding_generation":1}, "task":{"workspace_id":h.scope.workspace_id}});
            let mut tx = pool.begin().await.unwrap();
            // Only the delivery evidence is needed here. Result submission is tested separately.
            sqlx::query("SET LOCAL session_replication_role=replica")
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query("UPDATE profiled_launches SET execution_spec=$2 WHERE attempt_id=$1")
                .bind(attempt)
                .bind(spec)
                .execute(&mut *tx)
                .await
                .unwrap();
            let hot = json!({"schema_version":1,"status":"finished","revoked":false,"stop":{"kind":"stopped"}});
            sqlx::query("INSERT INTO profiled_authority_hot(attempt_id,state,record_revision,authority_revision,grant_revision) VALUES($1,$2,1,1,0)")
                .bind(attempt).bind(hot).execute(&mut *tx).await.unwrap();
            sqlx::query("INSERT INTO profiled_result_heads(attempt_id,report_id) VALUES($1,$2)")
                .bind(attempt)
                .bind(result)
                .execute(&mut *tx)
                .await
                .unwrap();
            let branch = aq_delivery::commands::task_branch(task);
            sqlx::query("INSERT INTO delivery_git_grants(attempt_id,repository_id,base,task_ref) VALUES($1,$2,$3,$4)")
                .bind(attempt).bind(Uuid::from_u128(1)).bind(oid('c')).bind(&branch).execute(&mut *tx).await.unwrap();
            sqlx::query("INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head) VALUES($1,$2,$3,$4)")
                .bind(result).bind(attempt).bind(&branch).bind(oid('a')).execute(&mut *tx).await.unwrap();
            sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held',$3,$4)")
                .bind(result).bind(task).bind(reason).bind(h.clock()).execute(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
            (attempt, task, result, branch)
        }

        /// The successful result's recorded PR 7, its published head a and a passed check wait.
        async fn seed_held_pull_request(h: &D, (attempt, task, result): (Uuid, Uuid, Uuid)) {
            let pool = h.pool().await;
            let head = oid('a');
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SET LOCAL session_replication_role=replica")
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query("INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,report_bytes,report_digest,receipt_bytes,outcome_artifact_id)
                         SELECT $1,$2,node_id,$3,$4,encode(sha256($4),'hex'),$4,$3 FROM execution_attempts WHERE attempt_id=$2")
                .bind(result).bind(attempt).bind(Uuid::new_v4()).bind(br#"{"outcome":"success"}"#.as_slice())
                .execute(&mut *tx).await.unwrap();
            sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,checks_failed,updated_at_ms) VALUES($1,7,'https://example.test/pr/7','open','unknown','failed','[]',$2)")
                .bind(task).bind(h.clock()).execute(&mut *tx).await.unwrap();
            let request = json!({
                "result_ready":{"task_id":task,"project_id":h.scope.project_id,"attempt_id":attempt,"result_id":result},
                "result_head":head,
                "check_target":{
                    "git":{"repository_id":Uuid::from_u128(1),"binding_generation":1},
                    "github":{"owner":"Acme","name":"widgets"},
                    "default_branch":"main"
                },
                "pull_request":7,"required":["lint"]
            });
            for (command, status, request, output) in [
                (
                    "branch.publish",
                    "published",
                    json!({}),
                    json!({"head":head}),
                ),
                ("pull_request.await_checks", "passed", request, json!({})),
            ] {
                let op = Uuid::new_v4();
                sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms)
                             VALUES($1,$2,1,$3,$4,$5,3,$6,$7,$8,$9,$9)")
                    .bind(op).bind(h.service.namespace.namespace_id).bind(op.to_string())
                    .bind(command).bind(task.to_string()).bind(request).bind(status).bind(output)
                    .bind(h.clock()).execute(&mut *tx).await.unwrap();
            }
            tx.commit().await.unwrap();
        }

        #[tokio::test]
        async fn fix_forward_links_one_repair_after_pause_and_resumes_the_original_after_green() {
            let (h, forge) = harness().await;
            let (attempt, task, result, branch) = seed_recoverable_hold(&h, "checks_failed").await;
            seed_held_pull_request(&h, (attempt, task, result)).await;
            let pool = h.pool().await;
            let project = h.scope.project_id;
            *forge.repair_branch.lock().unwrap() = Some(branch.clone());
            *forge.checks.lock().unwrap() = (ChecksState::Failed, vec!["lint".into()]);
            h.graph.nodes.lock().unwrap().get_mut(&task).unwrap()["content_revision"] = json!(2);
            h.graph.nodes.lock().unwrap().get_mut(&task).unwrap()["acceptance_criteria"] =
                json!("Preserve the original behavior.");
            let pause = |state: Option<Value>| {
                sqlx::query(
                    "UPDATE project_execution_bindings
                   SET paused=$2, binding=jsonb_set(binding,'{repository_id}',to_jsonb($3::uuid))
                   WHERE project_id=$1",
                )
                .bind(project)
                .bind(state)
                .bind(Uuid::from_u128(1))
            };
            pause(Some(json!({"reason":"owner pause"})))
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE delivery_pull_requests
                    SET checks_head=$2,checks_log_head=$2,checks_log_tail=$3,checks_failed='[\"lint\"]'
                    WHERE task_id=$1")
                .bind(task).bind(oid('a')).bind("FAIL [0.005s] tests::policy")
                .execute(&pool).await.unwrap();
            sqlx::query("UPDATE playbook_host_operations SET status='failed' WHERE command_name='pull_request.await_checks'")
                .execute(&pool).await.unwrap();
            let repair_count =
                || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM delivery_repairs");
            h.later(120_000);
            assert_eq!(h.asked().await, 0);
            assert_eq!(repair_count().fetch_one(&pool).await.unwrap(), 0);

            pause(None).execute(&pool).await.unwrap();
            assert_eq!(h.asked().await, 0);
            assert_eq!(repair_count().fetch_one(&pool).await.unwrap(), 1);
            assert_eq!(h.asked().await, 0);
            let repair: Uuid =
                sqlx::query_scalar("SELECT repair_task FROM delivery_repairs WHERE linked")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            {
                let calls = h.graph.repairs.lock().unwrap();
                assert_eq!(calls.len(), 1);
                let node = &calls[0]["operations"][0];
                let edge = &calls[0]["operations"][1];
                assert_eq!(
                    node["acceptance_criteria"],
                    "Preserve the original behavior."
                );
                let body = node["body"].as_str().unwrap();
                for evidence in [branch.as_str(), &oid('a'), "tests::policy", "PR #7"] {
                    assert!(body.contains(evidence));
                }
                assert_eq!(
                    (
                        edge["source"].clone(),
                        edge["target"].clone(),
                        edge["edge_type"].clone()
                    ),
                    (json!(repair), json!(task), json!("blocks"))
                );
            }
            h.later(120_000);
            assert_eq!(h.asked().await, 0);
            assert_eq!(repair_count().fetch_one(&pool).await.unwrap(), 1);

            assert_eq!(h.graph.node_of(task)["content_revision"], 3);
            // Graph committed the link, but the server lost the response.
            sqlx::query("UPDATE delivery_repairs SET linked=FALSE WHERE repair_task=$1")
                .bind(repair)
                .execute(&pool)
                .await
                .unwrap();
            let linked = || {
                sqlx::query_scalar::<_, bool>(
                    "SELECT linked FROM delivery_repairs WHERE repair_task=$1",
                )
                .bind(repair)
            };
            // A different edit at the same revision has no matching receipt.
            let receipt = h.graph.repairs.lock().unwrap().pop().unwrap();
            h.later(120_000);
            assert_eq!(h.asked().await, 0);
            assert!(!linked().fetch_one(&pool).await.unwrap());
            assert!(h.graph.repairs.lock().unwrap().is_empty());
            h.graph.repairs.lock().unwrap().push(receipt);
            // A receipt for the link cannot also justify a later content edit.
            let revision = |n: u64| {
                h.graph.nodes.lock().unwrap().get_mut(&task).unwrap()["content_revision"] =
                    json!(n);
            };
            revision(4);
            h.later(120_000);
            assert_eq!(h.asked().await, 0);
            assert!(!linked().fetch_one(&pool).await.unwrap());
            revision(3);
            h.later(120_000);
            assert_eq!(h.asked().await, 0);
            assert!(
                linked().fetch_one(&pool).await.unwrap(),
                "recover the committed link"
            );
            assert_eq!(h.graph.repairs.lock().unwrap().len(), 1);
            assert_eq!(h.graph.node_of(task)["content_revision"], 3);

            // Model the repair's successful publication receipt and Graph
            // completion. The original result and claim are still in place.
            sqlx::query(
                "UPDATE delivery_repairs SET finished=TRUE,published_head=$2 WHERE repair_task=$1",
            )
            .bind(repair)
            .bind(oid('e'))
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO delivery_branch_refreshes(task_id,project_id,repository_id,result_head,from_head,
                        base_head,merged_head,repair_head,refreshes,queued_at_ms,seen_at_ms,requested_at_ms)
                        VALUES($1,$2,$3,$4,$4,$5,$6,$6,1,$7,$7,$7)")
                .bind(task).bind(project).bind(Uuid::from_u128(1))
                .bind(oid('a')).bind(oid('b')).bind(oid('e')).bind(h.clock())
                .execute(&pool).await.unwrap();
            *forge.pr_head.lock().unwrap() = oid('e');
            *forge.checks.lock().unwrap() = (ChecksState::Pending, vec![]);
            h.later(120_000);
            assert_eq!(h.asked().await, 0);
            *forge.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
            h.later(120_000);
            assert_eq!(h.asked().await, 1);
            assert_eq!(
                h.events().await,
                [json!({"task_id":task,"attempt_id":attempt,
                "project_id":project,"result_id":result,"version":4})]
            );
            let (holds, retained): (bool,String) = sqlx::query_as(
                "SELECT a.holds_task,p.head FROM execution_attempts a JOIN delivery_pushed_results p USING(attempt_id)
                 WHERE a.attempt_id=$1 AND p.report_id=$2",
            ).bind(attempt).bind(result).fetch_one(&pool).await.unwrap();
            assert!(holds);
            assert_eq!(retained, oid('a'));
        }

        #[tokio::test]
        async fn fix_forward_exhaustion_raises_one_owner_decision_for_merge_group_failure() {
            let (h, forge) = harness().await;
            let (attempt, task, result, branch) =
                seed_recoverable_hold(&h, "returns_exhausted").await;
            seed_held_pull_request(&h, (attempt, task, result)).await;
            let pool = h.pool().await;
            let repo = Uuid::from_u128(1);
            let project = h.scope.project_id;
            *forge.repair_branch.lock().unwrap() = Some(branch);
            sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{repository_id}',to_jsonb($2::uuid)) WHERE project_id=$1")
                .bind(project).bind(repo).execute(&pool).await.unwrap();
            sqlx::query("UPDATE delivery_pull_requests SET checks_head=$2,checks_log_head=$2,
                    checks_log_tail='FAIL [0.01s] tests::combined',checks_failed='[\"lint\"]' WHERE task_id=$1")
                .bind(task).bind(oid('a')).execute(&pool).await.unwrap();
            let op = Uuid::new_v4();
            sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,
                command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms)
                SELECT $1,namespace_id,generation,$1::uuid::text,'pull_request.merge',subject_id,
                subject_revision,request || jsonb_build_object('answer_note','merge_group_failed'),
                'conflict','{}',created_at_ms+1,completed_at_ms+1
                FROM playbook_host_operations WHERE command_name='pull_request.await_checks'")
                .bind(op).execute(&pool).await.unwrap();
            let attempts = [Uuid::new_v4(), Uuid::new_v4()];
            for (i, repair) in attempts.iter().enumerate() {
                sqlx::query("INSERT INTO delivery_repairs(repair_task,original_task,original_result,project_id,
                    repository_id,repository_generation,pull_request,failing_head,failure,graph_request,created_at_ms,linked,finished)
                    VALUES($1,$2,$3,$4,$5,1,7,$6,$7,'{}',$8,TRUE,TRUE)")
                    .bind(repair).bind(task).bind(result).bind(project).bind(repo)
                    .bind(oid(if i == 0 { 'c' } else { 'd' }))
                    .bind(json!({"source":"merge_group","names":["lint"],"log":"FAIL [0.01s] tests::combined","required":["lint"]}))
                    .bind(h.clock()-100+i as i64).execute(&pool).await.unwrap();
            }
            h.later(120_000);
            assert_eq!(h.asked().await, 0);
            let decision = Uuid::new_v5(&attempts[1], b"owner-decision");
            let pending = || {
                sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM question_decisions WHERE decision_id=$1 AND task_id=$2 AND state='pending')",
            ).bind(decision).bind(task)
            };
            assert!(pending().fetch_one(&pool).await.unwrap());
            h.later(120_000);
            assert_eq!(h.asked().await, 0);
            assert!(pending().fetch_one(&pool).await.unwrap());
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_repairs")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(count, 2);
            assert!(h.graph.repairs.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_recorded_external_merge_recovers_a_conflicted_publication_lease() {
            use aq_delivery::{external_merge as merge, retained_publication::Identity};
            let (h, forge) = harness().await;
            let (attempt, task, result, _) = seed_recoverable_hold(&h, "publish_conflict").await;
            seed_held_pull_request(&h, (attempt, task, result)).await;
            let pool = h.pool().await;
            sqlx::query("UPDATE playbook_host_operations SET status='conflict',output='{}' WHERE command_name='branch.publish'")
                .execute(&pool).await.unwrap();
            let identity = Identity {
                project_id: h.scope.project_id,
                repository_id: Uuid::from_u128(1),
                binding_generation: 1,
                task_id: task,
                attempt_id: attempt,
                report_id: result,
                revision: oid('f'),
                head: oid('a'),
                checkpoint: None,
                pin_candidate: None,
            };
            let merged = merge::Merged {
                pull_request: 7,
                url: "https://example.test/pr/7".into(),
                pull_request_head: oid('e'),
                merge_sha: oid('d'),
                base_branch: "main".into(),
                required_checks: vec!["lint".into()],
                fit: merge::Fit::Updated,
                patches: None,
            };
            let mut tx = pool.begin().await.unwrap();
            merge::record(
                &mut tx,
                (&default_target(), &identity),
                (Uuid::new_v4(), h.f.actor),
                &merged,
                h.clock(),
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();

            // The branch still differs from the result, and the old lease is
            // still conflicted. Only the recorded merge can wake delivery.
            h.later(120_000);
            assert_eq!(h.asked().await, 1);
            assert_eq!(
                h.events().await,
                [json!({"task_id":task,"attempt_id":attempt,
                "project_id":h.scope.project_id,"result_id":result,"version":3})]
            );
            assert!(forge.log.lock().unwrap().is_empty());
            let status: String = sqlx::query_scalar(
                "SELECT status FROM playbook_host_operations WHERE command_name='branch.publish'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(status, "conflict");
        }

        #[tokio::test]
        async fn a_publication_hold_rejoins_delivery_when_the_forge_contains_the_result() {
            let (h, forge) = harness().await;
            let (attempt, task, result, branch) =
                seed_recoverable_hold(&h, "publish_conflict").await;
            let pool = h.pool().await;

            h.later(120_000);
            assert_eq!(h.asked().await, 0, "a divergent forge branch remains held");
            let first_probe = forge.log.lock().unwrap().clone();
            let observation = format!("observe {branch}");
            assert_eq!(first_probe.as_slice(), std::slice::from_ref(&observation));
            *forge.branch_head.lock().unwrap() = oid('e');
            assert_eq!(
                h.asked().await,
                0,
                "forge probes are spaced by the delivery interval"
            );
            assert_eq!(*forge.log.lock().unwrap(), first_probe);
            h.later(120_000);
            assert_eq!(h.asked().await, 1);
            assert_eq!(
                h.events().await,
                [json!({"task_id":task,"attempt_id":attempt,
                "project_id":h.scope.project_id,"result_id":result,"version":3})]
            );
            h.later(120_000);
            assert_eq!(
                h.asked().await,
                0,
                "the queued event owns the resumed result"
            );
            {
                let calls = forge.log.lock().unwrap();
                assert!(
                    calls.len() > first_probe.len(),
                    "the sweep rechecked the branch"
                );
                assert!(
                    calls.iter().all(|call| call == &observation),
                    "unexpected forge calls: {calls:?}"
                );
            }
            let hold: String =
                sqlx::query_scalar("SELECT decision FROM delivery_decisions WHERE result_id=$1")
                    .bind(result)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(
                hold, "held",
                "the playbook still owns the delivery decision"
            );
        }

        #[tokio::test]
        async fn a_paused_project_preserves_a_frozen_wait_and_its_deadline() {
            let (h, forge) = harness().await;
            h.limits(DeliveryLimits {
                github_poll_interval_ms: 1_000,
                ..Default::default()
            })
            .await;
            let mut waits = Vec::new();
            for deadline in [2_000, 5_000] {
                let (task, _) = h.stopped(h.scope.project_id, "success");
                h.pull_request(task, "pending", json!([])).await;
                waits.push(
                    h.accepted(
                        "pull_request.await_checks",
                        json!({"task":task,"deadline_ms":deadline}),
                    )
                    .await,
                );
            }
            assert_eq!(h.pass().await, 0);
            assert_eq!(*forge.check_reads.lock().unwrap(), 2);
            *forge.disabled.lock().unwrap() = true;
            *forge.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
            h.later(1_000);
            assert_eq!(h.pass().await, 0);
            h.later(1_000);
            assert_eq!(h.pass().await, 1);
            assert_eq!(*forge.check_reads.lock().unwrap(), 2);
            *forge.disabled.lock().unwrap() = false;
            h.later(1_000);
            assert_eq!(h.pass().await, 1);
            assert_eq!(
                h.completions().await,
                [
                    (waits[0].clone(), json!({"outcome":"timeout","output":{}})),
                    (waits[1].clone(), json!({"outcome":"passed","output":{}})),
                ]
            );
        }

        #[tokio::test]
        async fn a_paused_project_false_closure_requires_the_original_open_green_pr() {
            let (h, forge) = harness().await;
            let (attempt, task, result, _) = seed_recoverable_hold(&h, "pull_request_closed").await;
            seed_held_pull_request(&h, (attempt, task, result)).await;
            let pool = h.pool().await;
            let poll = h.clock();
            sqlx::query("UPDATE playbook_host_operations SET status='closed',created_at_ms=$1-3000,observed_at_ms=$1,
                         request=request||jsonb_build_object('deadline_at_ms',$1::bigint+1000)
                         WHERE command_name='pull_request.await_checks'")
                .bind(poll).execute(&pool).await.unwrap();
            sqlx::query("UPDATE delivery_pull_requests SET checks_head=$1,checks_state='pending',updated_at_ms=$2 WHERE task_id=$3")
                .bind(oid('a')).bind(poll-2_000).bind(task).execute(&pool).await.unwrap();
            h.later(120_000);
            assert_eq!(h.asked().await, 0, "no evidence of a project stop");
            assert_eq!(*forge.check_reads.lock().unwrap(), 0);

            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SET LOCAL session_replication_role=replica")
                .execute(&mut *tx)
                .await
                .unwrap();
            let binding = json!({"binding":{"enabled":false,"repository_id":Uuid::from_u128(1),"repository_binding_generation":1}});
            sqlx::query("INSERT INTO project_execution_binding_history(project_id,revision,record,actor_id,created_at_ms)
                         SELECT $1,COALESCE(MAX(revision),0)+1,$2,$3,$4 FROM project_execution_binding_history WHERE project_id=$1")
                .bind(h.scope.project_id).bind(binding).bind(Uuid::new_v4()).bind(poll-1_000)
                .execute(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
            *forge.disabled.lock().unwrap() = true;
            h.later(120_000);
            assert_eq!(h.asked().await, 0, "project still stopped");
            assert_eq!(*forge.check_reads.lock().unwrap(), 0);
            *forge.disabled.lock().unwrap() = false;
            h.later(120_000);
            assert_eq!(h.asked().await, 0, "checks still pending");
            assert_eq!(*forge.check_reads.lock().unwrap(), 1);
            *forge.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
            for state in [PullRequestState::Closed, PullRequestState::Merged] {
                *forge.pr_state.lock().unwrap() = state;
                h.later(120_000);
                assert_eq!(h.asked().await, 0, "PR is no longer open");
            }
            *forge.pr_state.lock().unwrap() = PullRequestState::Open;
            *forge.pr_head.lock().unwrap() = oid('e');
            h.later(120_000);
            assert_eq!(h.asked().await, 0, "even a descendant head must stay held");
            *forge.pr_head.lock().unwrap() = oid('a');
            h.later(120_000);
            assert_eq!(h.asked().await, 1);
            assert_eq!(h.asked().await, 0);
            assert_eq!(
                h.events().await,
                [json!({"task_id":task,"attempt_id":attempt,
                "project_id":h.scope.project_id,"result_id":result,"version":3})]
            );
            assert!(forge.log.lock().unwrap().is_empty(), "no forge mutation");
        }

        #[tokio::test]
        async fn a_train_bot_base_merge_rejoins_delivery_without_a_replacement_attempt() {
            let (h, forge) = harness().await;
            let (attempt, task, result, _) = seed_recoverable_hold(&h, "checks_timed_out").await;
            seed_held_pull_request(&h, (attempt, task, result)).await;
            let pool = h.pool().await;
            sqlx::query("UPDATE playbook_host_operations SET status='timeout' WHERE command_name='pull_request.await_checks'")
                .execute(&pool).await.unwrap();
            *forge.pr_head.lock().unwrap() = oid('e');
            *forge.branch_head.lock().unwrap() = oid('e');
            h.later(120_000);
            assert_eq!(
                h.asked().await,
                0,
                "the bot merge is still waiting for checks"
            );
            *forge.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
            h.later(120_000);
            assert_eq!(h.asked().await, 1);
            assert_eq!(
                h.events().await,
                [json!({"task_id":task,"attempt_id":attempt,
                "project_id":h.scope.project_id,"result_id":result,"version":3})]
            );

            h.port.latest.lock().unwrap().insert(
                task,
                Latest {
                    workspace_id: h.scope.workspace_id,
                    project_id: h.scope.project_id,
                    attempt_id: attempt,
                    result_id: result,
                    outcome: "success".into(),
                    changed: true,
                    head: oid('a'),
                    base: oid('c'),
                    conclusion: String::new(),
                },
            );
            h.port.known.lock().unwrap().insert((task, result));
            let wait = h
                .accepted(
                    "pull_request.await_checks",
                    json!({"task":task,"deadline_ms":1000}),
                )
                .await;
            assert_eq!(h.pass().await, 1);
            assert!(
                h.completions()
                    .await
                    .contains(&(wait, json!({"outcome":"passed","output":{}})))
            );
            let proof: Value = sqlx::query_scalar("SELECT request->'head_evidence' FROM playbook_host_operations WHERE subject_id=$1 AND command_name='pull_request.await_checks' AND status='passed'")
                .bind(task.to_string()).fetch_one(&pool).await.unwrap();
            assert_eq!(proof["published_head"], oid('a'));
            assert_eq!(proof["head"], oid('e'));
            assert_eq!(proof["base_merges"], 1);
            assert_eq!(proof["owner_commits"], 0);
            let merge = h
                .accepted(
                    "pull_request.merge",
                    json!({"task":task,"method":"merge","expected_head_sha":oid('a')}),
                )
                .await;
            assert_eq!(h.pass().await, 1);
            assert!(
                h.completions()
                    .await
                    .contains(&(merge, json!({"outcome":"merged","output":{}})))
            );
            assert_eq!(
                h.run(
                    "complete",
                    "work.complete",
                    json!({"task":task,"result_id":result})
                )
                .await
                .outcome,
                "completed"
            );
            let (attempts, replacements): (i64, i64) = sqlx::query_as(
                "SELECT count(*),count(*) FILTER (WHERE s.disposition='rework_required')
                 FROM execution_attempts a LEFT JOIN profiled_auto_settlements s USING(attempt_id)
                 WHERE a.task_id=$1",
            )
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!((attempts, replacements), (1, 0));
            assert_eq!(
                *h.settle.calls.lock().unwrap(),
                [("complete".to_owned(), result)]
            );
            assert!(
                forge
                    .log
                    .lock()
                    .unwrap()
                    .contains(&format!("merge merge {}", oid('e')))
            );
        }

        #[tokio::test]
        async fn a_repair_limit_rejoins_delivery_only_for_the_current_clean_green_result() {
            let (h, forge) = harness().await;
            let (attempt, task, result, _) = seed_recoverable_hold(&h, "returns_exhausted").await;
            let pool = h.pool().await;
            seed_held_pull_request(&h, (attempt, task, result)).await;

            *forge.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
            *forge.mergeability.lock().unwrap() = Mergeability::Clean;
            h.later(120_000);
            assert_eq!(
                h.asked().await,
                0,
                "a prior pass does not identify a failed check barrier"
            );
            sqlx::query(r#"UPDATE playbook_host_operations SET status='failed',output='{"names":["lint"]}' WHERE command_name='pull_request.await_checks'"#)
                .execute(&pool).await.unwrap();
            *forge.checks.lock().unwrap() = (ChecksState::Pending, vec![]);
            h.later(120_000);
            assert_eq!(h.asked().await, 0, "pending checks leave the ticket held");
            *forge.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
            *forge.mergeability.lock().unwrap() = Mergeability::Behind;
            h.later(120_000);
            assert_eq!(h.asked().await, 0, "a behind PR still requires repair");
            *forge.mergeability.lock().unwrap() = Mergeability::Clean;
            h.later(120_000);
            assert_eq!(h.asked().await, 1);
            assert_eq!(
                h.events().await,
                [json!({
                    "task_id":task,"attempt_id":attempt,"project_id":h.scope.project_id,
                    "result_id":result,"version":3
                })]
            );
            h.later(120_000);
            assert_eq!(
                h.asked().await,
                0,
                "the existing event owns the delivery check"
            );
        }
        /// Live 2026-11-29 (#347, #341): a merge refused during a GitHub rate limit held the
        /// result `not_mergeable`, then the merge queue merged the PR, and the task stayed held
        /// until the owner settled it by hand. Now the hold rejoins delivery once the forge shows
        /// the merge at the result head. The playbook's replayed steps then record that merge's
        /// evidence, which dependents' ancestry needs, and complete the task without the owner.
        #[tokio::test]
        async fn a_not_mergeable_hold_completes_once_its_pull_request_merged_elsewhere() {
            let (h, forge) = harness().await;
            let (attempt, task, result, _) = seed_recoverable_hold(&h, "not_mergeable").await;
            let pool = h.pool().await;
            seed_held_pull_request(&h, (attempt, task, result)).await;
            let decided: i64 = sqlx::query_scalar(
                "SELECT decided_at_ms FROM delivery_decisions WHERE result_id=$1",
            )
            .bind(result)
            .fetch_one(&pool)
            .await
            .unwrap();
            *forge.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
            *forge.mergeability.lock().unwrap() = Mergeability::Blocked;
            h.later(120_000);
            assert_eq!(h.asked().await, 0, "an open, blocked PR stays held");
            let seen: i64 = sqlx::query_scalar(
                "SELECT updated_at_ms FROM delivery_pull_requests WHERE task_id=$1",
            )
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(
                seen > decided,
                "the probe records the PR as seen open since the hold"
            );
            assert_eq!(
                aq_delivery::git_grant::held_report(&pool, task)
                    .await
                    .unwrap(),
                Some(result),
                "an owner retry of an unmerged hold can reconcile it"
            );

            // The merge queue merges it at the result head.
            *forge.pr_state.lock().unwrap() = PullRequestState::Merged;
            *forge.merge_sha.lock().unwrap() = oid('e');
            h.later(120_000);
            assert_eq!(h.asked().await, 1);
            assert_eq!(
                h.events().await,
                [json!({"task_id":task,"attempt_id":attempt,
                    "project_id":h.scope.project_id,"result_id":result,"version":3})]
            );

            // The playbook's replay of the rejoined result, step by step. Its publication of a
            // merged PR's head is `a_tracked_closed_or_merged_pr_is_never_recreated`'s.
            h.port.latest.lock().unwrap().insert(
                task,
                Latest {
                    workspace_id: h.scope.workspace_id,
                    project_id: h.scope.project_id,
                    attempt_id: attempt,
                    result_id: result,
                    outcome: "success".into(),
                    changed: true,
                    head: oid('a'),
                    base: oid('c'),
                    conclusion: String::new(),
                },
            );
            h.port.known.lock().unwrap().insert((task, result));
            let checks = json!({"task": task, "deadline_ms": 1000});
            let merge = json!({"task": task, "method": "merge", "expected_head_sha": oid('a')});
            for (i, (command, input, outcome)) in [
                ("pull_request.await_checks", checks, "passed"),
                ("pull_request.merge", merge, "merged"),
            ]
            .into_iter()
            .enumerate()
            {
                h.accepted(command, input).await;
                assert_eq!(h.pass().await, 1, "{command}");
                assert_eq!(h.completions().await[i].1["outcome"], outcome, "{command}");
            }
            let evidence: (Uuid, Uuid, String, String, String) = sqlx::query_as(
                "SELECT attempt_id,result_id,expected_head_sha,merge_sha,target#>>'{git,repository_id}' FROM delivery_merge_evidence WHERE task_id=$1",
            )
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                evidence,
                (
                    attempt,
                    result,
                    oid('a'),
                    oid('e'),
                    Uuid::from_u128(1).to_string()
                )
            );
            let input = json!({"task": task.to_string(), "result_id": result.to_string()});
            assert_eq!(
                h.run("complete", "work.complete", input).await.outcome,
                "completed"
            );
            let decision: String =
                sqlx::query_scalar("SELECT decision FROM delivery_decisions WHERE result_id=$1")
                    .bind(result)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(decision, "completed");
        }
        /// Live 2026-11-29 (#356): the merged result's completion was refused
        /// (`graph_version_conflict`), and each recheck of its hold saw the PR merged and brought
        /// it back, so the replay republished, rechecked and remerged it, and was refused again,
        /// until the owner stepped in. A held result comes back at most once per refusal reason.
        #[tokio::test]
        async fn a_held_result_whose_completion_keeps_being_refused_rejoins_once_per_reason() {
            let (h, forge) = harness().await;
            let (attempt, task, result, _) = seed_recoverable_hold(&h, "not_mergeable").await;
            let pool = h.pool().await;
            seed_held_pull_request(&h, (attempt, task, result)).await;
            let refused = |reason: &'static str| {
                let pool = pool.clone();
                async move {
                    let mut tx = pool.begin().await.unwrap();
                    sqlx::query("SET LOCAL session_replication_role=replica")
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                    sqlx::query("INSERT INTO profiled_auto_settlements(report_id,attempt_id,policy_actor,disposition,reason,evidence,created_at_ms,updated_at_ms) VALUES($1,$2,'aq.settlement.default-policy@1','held',$3,'{}',1,1) ON CONFLICT(report_id) DO UPDATE SET reason=$3")
                        .bind(result).bind(attempt).bind(reason).execute(&mut *tx).await.unwrap();
                    tx.commit().await.unwrap();
                }
            };
            let reannounced = || async {
                sqlx::query_scalar::<_, Option<String>>(
                    "SELECT reannounced_refusal FROM delivery_decisions WHERE result_id=$1",
                )
                .bind(result)
                .fetch_one(&pool)
                .await
                .unwrap()
            };
            refused("graph_version_conflict").await;
            *forge.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
            *forge.pr_state.lock().unwrap() = PullRequestState::Merged;
            *forge.merge_sha.lock().unwrap() = oid('e');
            h.later(120_000);
            assert_eq!(
                h.asked().await,
                1,
                "the merged PR brings the result back once"
            );
            assert_eq!(
                reannounced().await.as_deref(),
                Some("graph_version_conflict")
            );
            // Its replay ended (the run is done) in the same refusal: the hold stays.
            h.acknowledge_ready(None, true).await;
            for _ in 0..3 {
                h.later(120_000);
                assert_eq!(h.asked().await, 0, "the same refusal is not replayed again");
            }
            // A different refusal of the same result is worth one more replay.
            refused("graph_completion_receipt_conflict").await;
            h.later(120_000);
            assert_eq!(h.asked().await, 1);
            assert_eq!(
                reannounced().await.as_deref(),
                Some("graph_completion_receipt_conflict")
            );
            h.acknowledge_ready(None, true).await;
            h.later(120_000);
            assert_eq!(h.asked().await, 0);
            let decision: String =
                sqlx::query_scalar("SELECT decision FROM delivery_decisions WHERE result_id=$1")
                    .bind(result)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(decision, "held", "the owner still decides the held result");
        }

        /// A disposable Host10 producer with its real operation/evidence store.
        /// Only central Git and the forge response are scripted.
        pub(crate) struct GraphMergeHost {
            host: D,
            forge: Arc<Fake>,
            pub(crate) repository: Uuid,
        }

        impl GraphMergeHost {
            pub(crate) async fn new() -> Self {
                let repository = Uuid::new_v4();
                let (host, forge) = harness_for(DeliveryTarget {
                    git: GitTarget {
                        repository_id: repository,
                        binding_generation: 1,
                    },
                    github: GitHubRepository {
                        owner: "ElectricJack".into(),
                        name: "aq-graph".into(),
                    },
                    default_branch: "main".into(),
                })
                .await;
                Self {
                    host,
                    forge,
                    repository,
                }
            }

            pub(crate) fn fixture(&self) -> &common::profiled::Fixture {
                &self.host.f
            }

            pub(crate) async fn merge(&self, revision: &str) -> Uuid {
                let (task, _) = self.host.stopped(self.host.scope.project_id, "success");
                self.host.pull_request(task, "passed", json!([])).await;
                *self.forge.merge_sha.lock().unwrap() = revision.into();
                let handle = self
                    .host
                    .accepted(
                        "pull_request.merge",
                        json!({"task": task, "method": "merge", "expected_head_sha": oid('a')}),
                    )
                    .await;
                assert_eq!(self.host.pass().await, 1);
                Uuid::parse_str(&handle).unwrap()
            }
        }

        impl D {
            /// A command that answers `accepted {handle}`: its handle.
            async fn accepted(&self, name: &str, input: Value) -> String {
                let result = self
                    .run(&format!("{name}-{}", Uuid::new_v4()), name, input)
                    .await;
                assert_eq!(result.outcome, "accepted", "{name}: {}", result.output);
                result.output["handle"].as_str().unwrap().to_owned()
            }
            async fn pass(&self) -> usize {
                let requests: Vec<Value> = sqlx::query_scalar(
                    "SELECT request FROM playbook_host_operations WHERE command_name='branch.publish' AND status='running'",
                )
                .fetch_all(&self.pool().await)
                .await
                .unwrap();
                for request in requests {
                    self.seed_publication_result(&request).await;
                }
                (self
                    .service
                    .collect_delivery_operations(&self.runtime, 4)
                    .await)
                    .unwrap()
            }
            /// Every `aq.delivery.completed` sent so far: (operation, payload).
            async fn completions(&self) -> Vec<(String, Value)> {
                let page = self.service.outbox(&self.runtime, 0, 16).await.unwrap();
                page.into_iter()
                    .filter(|e| e.2.contract.name == "aq.delivery.completed")
                    .map(|e| {
                        // The event names no subject or revision.
                        assert_eq!((&e.2.subject, &e.2.revision), (&None, &None));
                        (e.2.correlation["operation"].clone(), e.2.payload)
                    })
                    .collect()
            }
        }

        #[tokio::test]
        async fn main_sync_completes_once_with_the_head_and_main_moves_in_the_facts() {
            let (h, fake) = harness().await;
            let (task, _) = h.stopped(h.scope.project_id, "success");
            let handle = h
                .accepted(
                    "main.sync",
                    json!({"project": h.scope.project_id.to_string()}),
                )
                .await;
            assert!(
                h.completions().await.is_empty(),
                "nothing is done at dispatch"
            );
            assert_eq!(h.pass().await, 1);
            assert_eq!(
                h.completions().await,
                [(
                    handle,
                    json!({"outcome": "synced", "output": {"head": oid('9')}})
                )]
            );
            assert_eq!(*fake.log.lock().unwrap(), ["retain refs/heads/main"]);
            assert_eq!(h.read(task).await.output["facts"]["main_head"], oid('9'));
            // A completed operation is not run or completed again.
            assert_eq!(h.pass().await, 0);
            assert_eq!(h.completions().await.len(), 1);
            // An unknown project is refused at once.
            let refused = h
                .run(
                    "sync-unknown",
                    "main.sync",
                    json!({"project": "not-a-project"}),
                )
                .await;
            assert_eq!(
                (refused.outcome.as_str(), &refused.output["reason"]),
                ("refused", &json!("unknown_project"))
            );
        }

        #[tokio::test]
        async fn paused_namespace_project_keeps_installation_delivery_available() {
            let (mut h, _) = harness().await;
            h.service.installation_routing = true;
            h.activated().await;
            let pool = h.pool().await;
            #[cfg(feature = "scoped_playbooks")]
            sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
                SELECT $2,revision,jsonb_set(binding,'{project_id}',to_jsonb($2::uuid)),validated_at_ms,binding_observation
                FROM project_execution_bindings WHERE project_id=$1")
                .bind(h.scope.project_id).bind(h.other_project).execute(&pool).await.unwrap();
            sqlx::query("UPDATE project_execution_bindings SET binding = binding || '{\"enabled\":false}' WHERE project_id=$1")
                .bind(h.scope.project_id)
                .execute(&pool)
                .await
                .unwrap();
            let (task, _) = h.stopped(h.other_project, "success");
            assert_eq!(h.asked().await, 1);
            h.service.initialize(h.f.actor).await.unwrap();
            assert_eq!(h.read(task).await.outcome, "observed");
            let publish = h.accepted("branch.publish", json!({"task":task})).await;
            assert_eq!(h.pass().await, 1);
            assert_eq!(
                h.completions().await,
                [(
                    publish,
                    json!({"outcome":"published","output":{"head":oid('a')}})
                )]
            );
            let binding: Value = sqlx::query_scalar(
                "SELECT binding FROM project_execution_bindings WHERE project_id=$1",
            )
            .bind(h.scope.project_id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(binding["enabled"], false);
            h.service.installation_routing = false;
            // Scoped namespaces serve the whole installation even when
            // automatic routing is off. The host workspace remains required.
            if cfg!(feature = "scoped_playbooks") {
                h.service.initialize(h.f.actor).await.unwrap();
            } else {
                assert!(h.service.initialize(h.f.actor).await.is_err());
            }
            h.service.installation_routing = true;
            sqlx::query("UPDATE project_execution_bindings SET binding = binding - 'graph_workspace_id' WHERE project_id=$1")
                .bind(h.scope.project_id).execute(&pool).await.unwrap();
            assert!(h.service.initialize(h.f.actor).await.is_err());
        }

        /// The pause lifts only the host project's `enabled` check: another
        /// owner, generation or catalog is still refused, and the paused
        /// project's own results get no delivery target.
        #[tokio::test]
        async fn paused_namespace_project_still_refuses_owner_generation_catalog_and_own_delivery()
        {
            let (mut h, _) = harness().await;
            h.service.installation_routing = true;
            let pool = h.pool().await;
            sqlx::query("UPDATE project_execution_bindings SET revision=revision+1,binding=binding||'{\"enabled\":false}' WHERE project_id=$1")
                .bind(h.scope.project_id)
                .execute(&pool)
                .await
                .unwrap();
            h.service.initialize(h.f.actor).await.unwrap();
            assert_eq!(h.service.initialize_refusal().await.unwrap(), None);
            assert!(h.service.initialize(Uuid::new_v4()).await.is_err());
            for (generation, profile) in [(2, CatalogProfile::Host10), (1, CatalogProfile::Host9)] {
                let mut namespace = h.service.namespace.clone();
                namespace.generation = generation;
                let keys = Arc::new(crate::playbook_fixtures::keyring());
                let graph = h.graph.clone();
                let other = Service::new_host2(
                    &h.f.state, namespace, keys, profile, graph, None, None, None,
                );
                let mut other = other.await.unwrap();
                other.installation_routing = true;
                let refused = other.initialize(h.f.actor).await;
                assert!(refused.is_err(), "generation {generation}, {profile:?}");
            }
            let demote = "UPDATE users SET role=$2 WHERE id=$1";
            let role = |role: &'static str| sqlx::query(demote).bind(h.f.actor).bind(role);
            role("viewer").execute(&pool).await.unwrap();
            assert!(h.service.initialize(h.f.actor).await.is_err());
            let why = h.service.initialize_refusal().await.unwrap().unwrap();
            assert!(why.contains("is not an owner"), "{why}");
            role("owner").execute(&pool).await.unwrap();
            let host = aq_server::playbooks::host_adapters::ServerDelivery::new(h.f.state.clone());
            assert!(host.target(h.scope.project_id).await.unwrap().is_none());
        }

        #[tokio::test]
        async fn a_result_is_published_opened_checked_merged_and_its_branch_deleted() {
            let (h, fake) = harness().await;
            let (task, _) = h.stopped(h.scope.project_id, "success");
            let task_id = json!({"task": task.to_string()});
            let branch = format!("refs/heads/aq/{task}");

            // One pass each: a pass's order among same-instant operations is their ids'.
            let publish = h.accepted("branch.publish", task_id.clone()).await;
            assert_eq!(h.pass().await, 1);
            let open = h.accepted("pull_request.open", task_id.clone()).await;
            assert_eq!(h.pass().await, 1);
            let done = h.completions().await;
            assert_eq!(
                done[0],
                (
                    publish,
                    json!({"outcome": "published", "output": {"head": oid('a')}})
                )
            );
            assert_eq!(
                done[1],
                (
                    open,
                    json!({"outcome": "opened", "output": {"number": 7, "url": "https://example.test/pr/7"}})
                )
            );
            // The first publication leases on an absent branch.
            assert_eq!(
                *fake.log.lock().unwrap(),
                [
                    format!("observe {branch}"),
                    format!("publish {branch} lease absent"),
                    "open Task title".to_string()
                ]
            );
            let facts = h.read(task).await.output["facts"].clone();
            assert_eq!(facts["pull_request"]["state"], "open");
            assert_eq!(facts["pull_request"]["number"], 7);

            // Checks are pending: the wait runs, and is not completed.
            let wait = h
                .accepted(
                    "pull_request.await_checks",
                    json!({"task": task.to_string(), "deadline_ms": 600_000}),
                )
                .await;
            assert_eq!(h.pass().await, 0);
            assert_eq!(h.completions().await.len(), 2);
            assert_eq!(
                h.read(task).await.output["facts"]["pull_request"]["checks"]["state"],
                "pending"
            );
            // They pass: exactly one completion, however many passes follow.
            *fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
            // The next look is one GitHub poll interval later.
            h.later(DeliveryLimits::default().github_poll_interval_ms as i64);
            assert_eq!(h.pass().await, 1);
            assert_eq!(h.pass().await, 0);
            let done = h.completions().await;
            assert_eq!(done.len(), 3);
            assert_eq!(done[2], (wait, json!({"outcome": "passed", "output": {}})));

            let merge = h
                .accepted(
                    "pull_request.merge",
                    json!({"task": task.to_string(), "method": "merge", "expected_head_sha": oid('a')}),
                )
                .await;
            assert_eq!(h.pass().await, 1);
            let done = h.completions().await;
            assert_eq!(done[3], (merge, json!({"outcome": "merged", "output": {}})));
            let log = fake.log.lock().unwrap().clone();
            assert_eq!(
                log[log.len() - 2..],
                [
                    format!("merge merge {}", oid('a')),
                    format!("delete {branch}")
                ]
            );
            assert_eq!(
                h.read(task).await.output["facts"]["pull_request"]["state"],
                "merged"
            );
        }

        #[tokio::test]
        async fn a_behind_check_returns_the_result_for_update_from_main_and_keeps_the_pr() {
            let (h, fake) = harness().await;
            let (task, pending) = h.stopped(h.scope.project_id, "success");
            h.pull_request(task, "passed", json!([])).await;
            // Behind with green checks, and GitHub cannot merge main in.
            *fake.mergeability.lock().unwrap() = Mergeability::Behind;
            *fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
            *fake.refresh_refused.lock().unwrap() = true;
            let wait = h
                .accepted(
                    "pull_request.await_checks",
                    json!({"task": task, "required": ["check", "deployment"], "deadline_ms": 600_000}),
                )
                .await;
            assert_eq!(h.pass().await, 1);
            assert_eq!(
                h.completions().await,
                [(wait, json!({"outcome": "conflict", "output": {}}))]
            );

            // The policy's existing conflict path returns the current result.
            *h.settle.answer.lock().unwrap() = Settled::Returned;
            let returned = h
                .run(
                    "behind-repair",
                    "work.return",
                    json!({
                        "task": task, "result_id": pending.result_id,
                        "reason": "merge_conflict", "update_from_main": true
                    }),
                )
                .await;
            assert_eq!(returned.outcome, "returned");
            let repair: bool = sqlx::query_scalar(
                "SELECT update_from_main FROM delivery_decisions WHERE result_id=$1",
            )
            .bind(pending.result_id)
            .fetch_one(&h.pool().await)
            .await
            .unwrap();
            assert!(repair);
            let facts = h.read(task).await.output["facts"].clone();
            assert_eq!(facts["pull_request"]["number"], 7);
            assert_eq!(facts["pull_request"]["state"], "open");
            assert_eq!(
                *fake.log.lock().unwrap(),
                [
                    format!("update-branch 7 {}", oid('a')),
                    format!("observe {}", aq_delivery::commands::task_branch(task)),
                ]
            );
        }

        /// Frozen delivery steps for any task, run against the host's store
        /// as the driver runs them, with the leases `frozen_request` adds.
        struct Steps<'a> {
            h: &'a D,
            pool: sqlx::PgPool,
            target: DeliveryTarget,
            delivery: Delivery,
        }
        impl<'a> Steps<'a> {
            async fn new(h: &'a D, fake: &Arc<Fake>) -> Self {
                *fake.mergeability.lock().unwrap() = Mergeability::Behind;
                *fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
                Self {
                    h,
                    pool: h.pool().await,
                    target: DeliveryTarget {
                        git: GitTarget {
                            repository_id: Uuid::from_u128(1),
                            binding_generation: 1,
                        },
                        github: GitHubRepository {
                            owner: "Acme".into(),
                            name: "widgets".into(),
                        },
                        default_branch: "main".into(),
                    },
                    delivery: Delivery::new(fake.clone(), fake.clone()),
                }
            }
            /// One step of `command` for `task`'s result head a; a wait ends at `deadline`.
            async fn run(&self, task: Uuid, command: &str, deadline: i64) -> Option<String> {
                let done = self.run_at(task, &oid('a'), command, deadline).await;
                done.map(|c| c.outcome.to_owned())
            }
            /// One step of `command` for `task`'s result head `head`.
            async fn run_at(
                &self,
                task: Uuid,
                head: &str,
                command: &str,
                deadline: i64,
            ) -> Option<aq_delivery::commands::Completion> {
                use aq_delivery::commands::{accepted_head, published_head};
                let pool = &self.pool;
                let mut request = json!({
                    "command": command, "project": self.h.scope.project_id, "task": task,
                    "pull_request": 7, "result_head": head, "check_target": self.target,
                    "merge_target": self.target, "renumber_target": self.target,
                    "method": "merge", "expected_head_sha": head,
                    "deadline_at_ms": deadline, "longest_check_wait_ms": 3_600_000,
                    "expected_old": published_head(pool, task).await.unwrap(),
                    "pull_request_head": accepted_head(pool, Some(task), head).await.unwrap(),
                });
                if command == "branch.publish" {
                    let latest = self.h.port.latest.lock().unwrap()[&task].clone();
                    request["publication_target"] = json!(self.target);
                    request["result_ready"] = json!({"task_id":task,"project_id":latest.project_id,
                        "attempt_id":latest.attempt_id,"result_id":latest.result_id});
                    self.h.seed_publication_result(&request).await;
                }
                let frozen =
                    aq_delivery::commands::FrozenCommand::new(Uuid::new_v4(), command, &request);
                let runtime = aq_delivery::commands::DeliveryRuntime {
                    service: Some(&self.delivery),
                    target: Some(&self.target),
                };
                let mut tx = pool.begin().await.unwrap();
                let done =
                    aq_delivery::commands::run_step(pool, &mut tx, runtime, frozen, self.h.clock())
                        .await
                        .unwrap();
                tx.commit().await.unwrap();
                done
            }
            async fn wait(&self, task: Uuid) -> Option<String> {
                self.run(
                    task,
                    "pull_request.await_checks",
                    self.h.clock() + 1_800_000,
                )
                .await
            }
            async fn requested(&self, task: Uuid) -> bool {
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM delivery_branch_refreshes WHERE task_id=$1 AND requested_at_ms IS NOT NULL)")
                    .bind(task).fetch_one(&self.pool).await.unwrap()
            }
        }
        fn updates(fake: &Fake) -> usize {
            let log = fake.log.lock().unwrap();
            log.iter()
                .filter(|l| l.starts_with("update-branch"))
                .count()
        }

        #[tokio::test]
        async fn behind_green_prs_of_one_repository_are_refreshed_and_merged_oldest_first() {
            let (h, fake) = harness().await;
            let steps = Steps::new(&h, &fake).await;
            let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let mut outcomes = vec![];
            // a takes the repository's refresh slot; b, then c queue behind it.
            assert_eq!(steps.wait(a).await, None);
            h.later(1);
            assert_eq!(steps.wait(b).await, None);
            h.later(1);
            assert_eq!(steps.wait(c).await, None);
            assert_eq!(steps.wait(a).await, None, "a's refresh is pending");
            assert_eq!(updates(&fake), 1);
            // b's wait reaches its deadline in the queue: the run ends, no repair spent.
            outcomes.push(steps.run(b, "pull_request.await_checks", h.clock()).await);
            outcomes.push(steps.run(a, "pull_request.merge", 0).await);
            // c looks first, but b queued earlier: c keeps waiting.
            h.later(120_000);
            assert_eq!(steps.wait(c).await, None);
            assert!(!steps.requested(c).await);
            // b's next run (the result-ready repeat after its timeout) refreshes it.
            assert_eq!(steps.wait(b).await, None);
            assert!(steps.requested(b).await);
            assert_eq!(steps.wait(c).await, None);
            assert_eq!(updates(&fake), 2);
            outcomes.push(steps.run(b, "pull_request.merge", 0).await);
            assert_eq!(steps.wait(c).await, None);
            assert!(steps.requested(c).await);
            outcomes.push(steps.run(c, "pull_request.merge", 0).await);
            assert_eq!(updates(&fake), 3);
            assert_eq!(
                outcomes,
                [
                    Some("timeout"),
                    Some("merged"),
                    Some("merged"),
                    Some("merged")
                ]
                .map(|o| o.map(String::from))
            );
            let returns: i64 =
                sqlx::query_scalar("SELECT count(*) FROM delivery_tasks WHERE returns>0")
                    .fetch_one(&steps.pool)
                    .await
                    .unwrap();
            assert_eq!(returns, 0, "a refresh is not a return");
            assert!(
                !fake
                    .log
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|l| l.starts_with("publish"))
            );
        }

        #[tokio::test]
        async fn a_queued_task_that_is_returned_gives_up_its_place() {
            let (h, fake) = harness().await;
            let steps = Steps::new(&h, &fake).await;
            let (b, pending) = h.stopped(h.scope.project_id, "success");
            let (a, c) = (Uuid::new_v4(), Uuid::new_v4());
            assert_eq!(steps.wait(a).await, None);
            h.later(1);
            assert_eq!(steps.wait(b).await, None);
            h.later(1);
            assert_eq!(steps.wait(c).await, None);
            assert_eq!(
                steps.run(a, "pull_request.merge", 0).await.as_deref(),
                Some("merged")
            );
            // b, queued ahead of c, goes back to an agent before it looks again.
            *h.settle.answer.lock().unwrap() = Settled::Returned;
            let input = json!({"task": b, "result_id": pending.result_id,
                "reason": "merge_conflict", "update_from_main": true});
            assert_eq!(
                h.run("return-b", "work.return", input).await.outcome,
                "returned"
            );
            // c is refreshed on its next look; b's queue row is gone.
            assert_eq!(steps.wait(c).await, None);
            assert!(steps.requested(c).await);
            assert_eq!(updates(&fake), 2);
            let rows: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM delivery_branch_refreshes WHERE task_id=$1",
            )
            .bind(b)
            .fetch_one(&steps.pool)
            .await
            .unwrap();
            assert_eq!(rows, 0);
        }

        /// A bare forge repository with this repository's migration scripts on
        /// `main` (migrations 1 and 2), and a clone to commit in.
        struct MigrationForge {
            dir: tempfile::TempDir,
        }
        impl MigrationForge {
            fn git(&self, args: &[&str]) -> String {
                let out = std::process::Command::new("git")
                    .arg("-C")
                    .arg(self.dir.path().join("work"))
                    .args(args)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_AUTHOR_NAME", "fixture")
                    .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
                    .env("GIT_COMMITTER_NAME", "fixture")
                    .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "git {args:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                String::from_utf8_lossy(&out.stdout).trim().to_owned()
            }
            fn new() -> Self {
                let forge = Self {
                    dir: tempfile::tempdir().unwrap(),
                };
                let work = forge.dir.path().join("work");
                std::fs::create_dir_all(&work).unwrap();
                forge.git(&["init", "--quiet", "--bare", "-b", "main", "../forge.git"]);
                forge.git(&["init", "--quiet", "-b", "main"]);
                let scripts =
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
                for name in ["renumber-migrations.py", "migration_catalog.py"] {
                    let text = std::fs::read_to_string(scripts.join(name)).unwrap();
                    forge.write(&format!("scripts/{name}"), &text);
                }
                forge.write(
                    "crates/aq-server/migrations/0001_one.sql",
                    &Self::migration(1),
                );
                forge.write(
                    "crates/aq-server/migrations/0002_two.sql",
                    &Self::migration(2),
                );
                forge.write("src/lib.rs", "// shared\n");
                forge.commit_to("base", "main");
                forge
            }
            fn migration(n: u32) -> String {
                format!("UPDATE meta SET value='{n}' WHERE key='state_format_version';\n")
            }
            fn write(&self, path: &str, text: &str) {
                let path = self.dir.path().join("work").join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
            fn commit_to(&self, message: &str, branch: &str) -> String {
                self.git(&["add", "--all"]);
                self.git(&["commit", "--quiet", "-m", message]);
                self.git(&[
                    "push",
                    "--quiet",
                    "--force",
                    "../forge.git",
                    &format!("HEAD:{branch}"),
                ]);
                self.git(&["rev-parse", "HEAD"])
            }
            /// The result of `task`: a branch off main that adds `file`.
            fn result(&self, task: Uuid, file: &str, text: &str) -> String {
                self.git(&["checkout", "--quiet", "--detach", "main"]);
                self.write(file, text);
                self.commit_to(file, &aq_delivery::commands::task_branch(task))
            }
            /// Main gains `task`'s branch as a merge commit: its pull request merged.
            fn merged(&self, task: Uuid) -> String {
                let branch = aq_delivery::commands::task_branch(task);
                self.git(&[
                    "fetch",
                    "--quiet",
                    "../forge.git",
                    &format!("+{branch}:refs/tmp/m"),
                ]);
                self.git(&["checkout", "--quiet", "main"]);
                self.git(&["merge", "--quiet", "--no-ff", "--no-edit", "refs/tmp/m"]);
                self.git(&["push", "--quiet", "../forge.git", "HEAD:main"]);
                self.git(&["rev-parse", "HEAD"])
            }
            fn head(&self, task: Uuid) -> String {
                self.git(&[
                    "ls-remote",
                    "../forge.git",
                    &aq_delivery::commands::task_branch(task),
                ])
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned()
            }
            fn remote(&self) -> aq_delivery::migration_renumber::ForgeRemote {
                aq_delivery::migration_renumber::ForgeRemote {
                    url: format!("file://{}", self.dir.path().join("forge.git").display()),
                    header: None,
                }
            }
        }

        #[tokio::test]
        async fn version_hook_requires_project_opt_in_even_for_a_direct_command() {
            let (h, fake) = harness().await;
            let steps = Steps::new(&h, &fake).await;
            let forge = MigrationForge::new();
            *fake.remote.lock().unwrap() = Some(forge.remote());
            forge.write(
                ".aq/prepare-versions.py",
                r#"import sys
from pathlib import Path
if '--check' in sys.argv:
    sys.exit(int(not Path('prepared').exists()))
Path('prepared').write_text('ready')
"#,
            );
            forge.commit_to("add version tool", "main");
            let task = Uuid::new_v4();
            let head = forge.result(task, "feature.txt", "work");
            const COMMAND: &str = "branch.renumber_migrations";
            let no_opt_in = steps.run_at(task, &head, COMMAND, 0).await.unwrap();
            assert_eq!(no_opt_in.outcome, "passed");
            assert_eq!(forge.head(task), head);
            sqlx::query("INSERT INTO scoped_playbook_settings(key,value,revision) VALUES ($1,'true'::jsonb,1) ON CONFLICT (key) DO UPDATE SET value=excluded.value")
                .bind(format!("project.{}.delivery.renumber_migrations",h.scope.project_id))
                .execute(&steps.pool).await.unwrap();
            let opted_in = steps.run_at(task, &head, COMMAND, 0).await.unwrap();
            assert_eq!(opted_in.outcome, "published");
            assert_eq!(opted_in.output["head"], forge.head(task));
        }

        /// Task e8fd200b: two results add migration 3. After the first merges,
        /// the second is renumbered on its forge branch by
        /// `branch.renumber_migrations`, its checks pass on the renumbered head
        /// (recorded as the result's refresh) and it merges at that head, with
        /// no return and no new publication; the renumbered branch passes
        /// `migration_catalog.py`. A real content conflict answers `conflict`
        /// and pushes nothing.
        #[tokio::test]
        async fn a_migration_clash_is_renumbered_and_merged_without_a_return() {
            let (h, fake) = harness().await;
            let steps = Steps::new(&h, &fake).await;
            let forge = MigrationForge::new();
            *fake.remote.lock().unwrap() = Some(forge.remote());
            let (first, second, third) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let sql = MigrationForge::migration(3);
            let a = forge.result(first, "crates/aq-server/migrations/0003_first.sql", &sql);
            let b = forge.result(second, "crates/aq-server/migrations/0003_second.sql", &sql);
            const RENUMBER: &str = "branch.renumber_migrations";
            // Before either merges there is nothing to renumber.
            let current = steps.run_at(first, &a, RENUMBER, 0).await.unwrap();
            assert_eq!((current.outcome, &current.output), ("passed", &json!({})));
            assert_eq!(forge.head(first), a);
            // The first merges; the second now clashes with main.
            let main = forge.merged(first);
            let renumbered = steps.run_at(second, &b, RENUMBER, 0).await.unwrap();
            assert_eq!(renumbered.outcome, "published");
            let head = renumbered.output["head"].as_str().unwrap().to_owned();
            assert_eq!(forge.head(second), head);
            assert_ne!(head, b);
            // It is the result's refresh: from b, onto main, at the new head.
            let (from, base, merged): (String, String, String) = sqlx::query_as(
                "SELECT from_head,base_head,merged_head FROM delivery_branch_refreshes WHERE task_id=$1 AND result_head=$2",
            )
            .bind(second)
            .bind(&b)
            .fetch_one(&steps.pool)
            .await
            .unwrap();
            assert_eq!(
                (from, base, merged),
                (b.clone(), main.clone(), head.clone())
            );
            // The renumbered branch passes the catalog: migration 4 follows main's 3.
            let tree = forge.dir.path().join("renumbered");
            forge.git(&["fetch", "--quiet", "../forge.git", &head]);
            forge.git(&[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                tree.to_str().unwrap(),
                &head,
            ]);
            assert!(
                tree.join("crates/aq-server/migrations/0004_second.sql")
                    .exists()
            );
            let catalog = std::process::Command::new("python3")
                .arg(tree.join("scripts/migration_catalog.py"))
                .arg("--root")
                .arg(&tree)
                .output()
                .unwrap();
            assert!(
                catalog.status.success(),
                "{}",
                String::from_utf8_lossy(&catalog.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&catalog.stdout).trim(), "4");

            // The first renumbered head passes its checks.
            *fake.pr_head.lock().unwrap() = head.clone();
            *fake.mergeability.lock().unwrap() = Mergeability::Clean;
            *fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
            let wait = steps
                .run_at(
                    second,
                    &b,
                    "pull_request.await_checks",
                    h.clock() + 1_800_000,
                )
                .await
                .unwrap();
            assert_eq!(wait.outcome, "passed");
            // #941: main took this number during checks. Delivery asks to
            // renumber again under the *original* result, then checks and
            // merges the new head without another publication or task.
            forge.write(
                "crates/aq-server/migrations/0004_parallel.sql",
                &MigrationForge::migration(4),
            );
            forge.commit_to("another migration lands", "main");
            let repaired = steps.run_at(second, &b, RENUMBER, 0).await.unwrap();
            assert_eq!(repaired.outcome, "published");
            let updated = forge.head(second);
            assert_ne!(updated, head);
            assert_eq!(repaired.output["head"], updated);
            forge.git(&["fetch", "--quiet", "../forge.git", &updated]);
            assert_eq!(
                forge.git(&[
                    "show",
                    &format!("{updated}:crates/aq-server/migrations/0005_second.sql")
                ]),
                MigrationForge::migration(5).trim()
            );
            *fake.pr_head.lock().unwrap() = updated.clone();
            let wait = steps
                .run_at(
                    second,
                    &b,
                    "pull_request.await_checks",
                    h.clock() + 1_800_000,
                )
                .await
                .unwrap();
            assert_eq!(wait.outcome, "passed");
            let merge = steps
                .run_at(second, &b, "pull_request.merge", 0)
                .await
                .unwrap();
            assert_eq!(merge.outcome, "merged");
            let log = fake.log.lock().unwrap().clone();
            assert!(log.contains(&format!("merge merge {updated}")), "{log:?}");
            assert!(!log.iter().any(|l| l.starts_with("publish")), "{log:?}");
            let returns: i64 =
                sqlx::query_scalar("SELECT count(*) FROM delivery_tasks WHERE returns>0")
                    .fetch_one(&steps.pool)
                    .await
                    .unwrap();
            assert_eq!(returns, 0, "a renumbering is not a return");

            // A real content conflict with main is not renumbered.
            forge.git(&["checkout", "--quiet", "--detach", "main"]);
            forge.write(
                "crates/aq-server/migrations/0005_third.sql",
                &MigrationForge::migration(5),
            );
            forge.write("src/lib.rs", "// the result's line\n");
            let c = forge.commit_to("third", &aq_delivery::commands::task_branch(third));
            forge.git(&["checkout", "--quiet", "main"]);
            forge.write(
                "crates/aq-server/migrations/0005_main.sql",
                &MigrationForge::migration(5),
            );
            forge.write("src/lib.rs", "// main's line\n");
            forge.commit_to("main moves", "main");
            let conflict = steps.run_at(third, &c, RENUMBER, 0).await.unwrap();
            assert_eq!(
                (conflict.outcome, &conflict.output),
                ("conflict", &json!({}))
            );
            assert_eq!(forge.head(third), c);
            // A forge branch that is not at a head of the result is not touched.
            let moved = steps.run_at(third, &oid('e'), RENUMBER, 0).await.unwrap();
            assert_eq!(
                (moved.outcome, &moved.output["reason"]),
                ("refused", &json!("head_changed"))
            );
        }

        #[tokio::test]
        async fn every_move_of_main_under_a_green_pr_is_refreshed_once() {
            let (h, fake) = harness().await;
            let steps = Steps::new(&h, &fake).await;
            let task = Uuid::new_v4();
            let (heads, bases) = (['a', '1', '2', '3', '4'], ['b', '5', '6', '7', '8']);
            for i in 0..4 {
                *fake.pr_head.lock().unwrap() = oid(heads[i]);
                *fake.pr_base.lock().unwrap() = oid(bases[i]);
                *fake.mergeability.lock().unwrap() = Mergeability::Behind;
                *fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
                assert_eq!(steps.wait(task).await, None);
                assert_eq!(steps.wait(task).await, None, "pending");
                if i == 0 {
                    // Long after, the same head and base are still not asked for again.
                    h.later(3_600_001);
                    assert_eq!(steps.wait(task).await, None);
                }
                assert_eq!(updates(&fake), i + 1);
                // GitHub merges main in; its checks run on the new head.
                *fake.pr_head.lock().unwrap() = oid(heads[i + 1]);
                *fake.parents.lock().unwrap() = vec![oid(heads[i]), oid(bases[i])];
                *fake.mergeability.lock().unwrap() = Mergeability::Clean;
                *fake.checks.lock().unwrap() = (ChecksState::Pending, vec![]);
                assert_eq!(steps.wait(task).await, None);
            }
            *fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
            assert_eq!(steps.wait(task).await.as_deref(), Some("passed"));
            let refreshes: i32 = sqlx::query_scalar(
                "SELECT refreshes FROM delivery_branch_refreshes WHERE task_id=$1",
            )
            .bind(task)
            .fetch_one(&steps.pool)
            .await
            .unwrap();
            assert_eq!((updates(&fake), refreshes), (4, 4));
        }

        /// `project.pause` stops the merge where it is decided: the step waits, no
        /// merge reaches the forge, and `project.resume` lets the same step through.
        #[tokio::test]
        async fn a_paused_project_runs_no_merge_until_it_is_resumed() {
            let (h, fake) = harness().await;
            h.activated().await;
            let steps = Steps::new(&h, &fake).await;
            let (task, _) = h.stopped(h.scope.project_id, "success");
            h.pull_request(task, "passed", json!([])).await;
            assert_eq!(steps.wait(task).await, None);
            *fake.pr_head.lock().unwrap() = oid('e');
            *fake.mergeability.lock().unwrap() = Mergeability::Clean;
            assert_eq!(steps.wait(task).await.as_deref(), Some("passed"));
            let merges = |fake: &Fake| {
                let log = fake.log.lock().unwrap();
                log.iter().filter(|l| l.starts_with("merge")).count()
            };
            // The harness has bound the project; pause that binding.
            let paused =
                sqlx::query("UPDATE project_execution_bindings SET paused=$2 WHERE project_id=$1")
                    .bind(h.scope.project_id)
                    .bind(json!({"by":"owner","reason":"main is red","at_ms":1}))
                    .execute(&steps.pool)
                    .await
                    .unwrap();
            assert_eq!(paused.rows_affected(), 1);
            assert_eq!(steps.run(task, "pull_request.merge", 0).await, None);
            assert_eq!(merges(&fake), 0);
            sqlx::query("UPDATE project_execution_bindings SET paused=NULL WHERE project_id=$1")
                .bind(h.scope.project_id)
                .execute(&steps.pool)
                .await
                .unwrap();
            assert_eq!(
                steps.run(task, "pull_request.merge", 0).await.as_deref(),
                Some("merged")
            );
            assert_eq!(merges(&fake), 1);
        }

        #[tokio::test]
        async fn a_replay_after_a_refreshed_merge_publishes_nothing_and_completes() {
            let (h, fake) = harness().await;
            h.activated().await;
            let steps = Steps::new(&h, &fake).await;
            let (task, pending) = h.stopped(h.scope.project_id, "success");
            h.pull_request(task, "passed", json!([])).await;
            const WAIT: &str = "pull_request.await_checks";
            assert_eq!(steps.wait(task).await, None);
            // GitHub's merge commit e of a and main b is the PR head; it passes and merges.
            *fake.pr_head.lock().unwrap() = oid('e');
            *fake.mergeability.lock().unwrap() = Mergeability::Clean;
            assert_eq!(steps.wait(task).await.as_deref(), Some("passed"));
            assert_eq!(
                steps.run(task, "pull_request.merge", 0).await.as_deref(),
                Some("merged")
            );
            // The run is replayed before it completed: the merged head counts as the result.
            *fake.pr_state.lock().unwrap() = PullRequestState::Merged;
            for (command, outcome) in [
                ("branch.publish", "published"),
                (WAIT, "passed"),
                ("pull_request.merge", "merged"),
            ] {
                let deadline = h.clock() + 1_800_000;
                assert_eq!(
                    steps.run(task, command, deadline).await.as_deref(),
                    Some(outcome),
                    "{command}"
                );
            }
            let input =
                json!({"task": task.to_string(), "result_id": pending.result_id.to_string()});
            assert_eq!(
                h.run("complete", "work.complete", input).await.outcome,
                "completed"
            );
            let log = fake.log.lock().unwrap().clone();
            assert!(!log.iter().any(|l| l.starts_with("publish")), "{log:?}");
            assert_eq!(
                log.iter()
                    .filter(|l| *l == &format!("merge merge {}", oid('e')))
                    .count(),
                2
            );
            let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_branch_refreshes")
                .fetch_one(&steps.pool)
                .await
                .unwrap();
            assert_eq!(rows, 0, "completion ends the refresh");
        }

        #[tokio::test]
        async fn merge_evidence_survives_cleanup_retry() {
            let (h, fake) = harness().await;
            let (task, result) = h.stopped(h.scope.project_id, "success");
            h.pull_request(task, "passed", json!([])).await;
            let handle = h
                .accepted(
                    "pull_request.merge",
                    json!({
                        "task": task, "method": "merge", "expected_head_sha": oid('a')
                    }),
                )
                .await;

            *fake.delete_unavailable.lock().unwrap() = true;
            assert_eq!(h.pass().await, 0);
            assert!(h.completions().await.is_empty());

            let pool = h.pool().await;
            let operation = Uuid::parse_str(&handle).unwrap();
            let evidence = || {
                sqlx::query_scalar::<_, Value>(
                    "SELECT to_jsonb(e) FROM delivery_merge_evidence e WHERE operation_id=$1",
                )
                .bind(operation)
                .fetch_one(&pool)
            };
            let saved = evidence().await.unwrap();
            assert_eq!(saved["task_id"], json!(task));
            assert_eq!(saved["project_id"], json!(h.scope.project_id));
            assert_eq!(saved["attempt_id"], json!(result.attempt_id));
            assert_eq!(saved["result_id"], json!(result.result_id));
            assert_eq!(
                saved["target"]["git"]["repository_id"],
                json!(Uuid::from_u128(1))
            );
            assert_eq!(
                saved["target"]["github"],
                json!({"owner": "Acme", "name": "widgets"})
            );
            assert_eq!(saved["target_ref"], "refs/heads/main");
            assert_eq!(saved["pull_request"], 7);
            assert_eq!(saved["expected_head_sha"], oid('a'));
            assert_eq!(saved["merge_sha"], oid('d'));

            *fake.delete_unavailable.lock().unwrap() = false;
            // A merge retries one GitHub poll interval later.
            h.later(DeliveryLimits::default().github_poll_interval_ms as i64);
            assert_eq!(h.pass().await, 1);
            assert_eq!(h.pass().await, 0);
            assert_eq!(
                h.completions().await,
                [(handle, json!({"outcome": "merged", "output": {}}))]
            );
            assert_eq!(evidence().await.unwrap(), saved);
            let delete = format!("delete refs/heads/aq/{task}");
            assert_eq!(
                *fake.log.lock().unwrap(),
                [format!("merge merge {}", oid('a')), delete.clone(), delete]
            );
        }

        /// Live 2026-11-29 (#356): each replay of a held, already merged result merged its pull
        /// request again under a new operation, and its merge evidence grew a row per replay.
        #[tokio::test]
        async fn a_replayed_merge_of_a_merged_result_records_its_evidence_once() {
            let (h, _fake) = harness().await;
            let (task, result) = h.stopped(h.scope.project_id, "success");
            h.pull_request(task, "passed", json!([])).await;
            let merge = json!({"task": task, "method": "merge", "expected_head_sha": oid('a')});
            let first = h.accepted("pull_request.merge", merge.clone()).await;
            assert_eq!(h.pass().await, 1);
            let second = h.accepted("pull_request.merge", merge).await;
            assert_ne!(first, second);
            assert_eq!(h.pass().await, 1);
            let outcomes: Vec<Value> = (h.completions().await.into_iter())
                .map(|(_, answer)| answer["outcome"].clone())
                .collect();
            assert_eq!(outcomes, [json!("merged"), json!("merged")]);
            let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
                "SELECT operation_id,result_id FROM delivery_merge_evidence WHERE task_id=$1",
            )
            .bind(task)
            .fetch_all(&h.pool().await)
            .await
            .unwrap();
            assert_eq!(rows, [(Uuid::parse_str(&first).unwrap(), result.result_id)]);
        }

        #[tokio::test]
        async fn stale_result_with_same_revision_and_head_never_publishes_or_merges() {
            let (h, fake) = harness().await;
            let (task, original) = h.stopped(h.scope.project_id, "success");
            let input = json!({"task": task});
            let run = h.event_run(task).await;
            h.pull_request(task, "passed", json!([])).await;
            let mut merge = h.intent(
                "fenced-merge",
                "pull_request.merge",
                json!({
                    "task": task, "method": "merge", "expected_head_sha": oid('a'),
                }),
            );
            merge.run.clone_from(&run);
            assert_eq!(h.try_run(&merge).await.unwrap().outcome, "accepted");
            let mut before = h.intent("fenced-before", "branch.publish", input.clone());
            before.run.clone_from(&run);
            assert_eq!(h.try_run(&before).await.unwrap().outcome, "accepted");
            assert_ne!(h.supersede_report(task), original.result_id);
            assert_eq!(h.read(task).await.output["facts"]["head"], oid('a'));

            // Both operations froze the earlier report. A fresh task-only
            // command from the same run resolves the replacement instead.
            assert_eq!(h.pass().await, 2);
            let completions = h.completions().await;
            assert_eq!(completions.len(), 2);
            assert!(
                completions
                    .iter()
                    .all(|(_, answer)| answer["outcome"] == "refused")
            );
            assert!(fake.log.lock().unwrap().is_empty());
            let mut after = h.intent("fenced-after", "branch.publish", input);
            after.run = run;
            assert_eq!(h.try_run(&after).await.unwrap().outcome, "accepted");
            let frozen: Uuid = sqlx::query_scalar(
                "SELECT (request#>>'{result_ready,result_id}')::uuid FROM playbook_host_operations WHERE intent_id='fenced-after'",
            ).fetch_one(&h.pool().await).await.unwrap();
            assert_eq!(frozen, h.port.latest.lock().unwrap()[&task].result_id);
        }

        #[tokio::test]
        async fn a_tracked_closed_or_merged_pr_is_never_recreated() {
            let (h, fake) = harness().await;
            let (task, original) = h.stopped(h.scope.project_id, "success");
            h.pull_request(task, "pending", json!([])).await;
            let task_input = json!({"task": task});
            *fake.pr_state.lock().unwrap() = PullRequestState::Closed;
            h.accepted("branch.publish", task_input.clone()).await;
            assert_eq!(h.pass().await, 1);
            assert_eq!(h.completions().await[0].1["outcome"], "refused");
            let pool = h.pool().await;
            let dispatches: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM retained_publication_dispatches WHERE report_id=$1",
            )
            .bind(original.result_id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(dispatches, 0, "closed PR preflight never reaches Git");
            let checks = json!({"task": task, "deadline_ms": 1000});
            h.accepted("pull_request.await_checks", checks.clone())
                .await;
            assert_eq!(h.pass().await, 1);
            assert_eq!(h.completions().await[1].1["outcome"], "closed");
            assert!(fake.log.lock().unwrap().is_empty());

            *fake.pr_state.lock().unwrap() = PullRequestState::Merged;
            *fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
            h.accepted("branch.publish", task_input).await;
            assert_eq!(h.pass().await, 1);
            assert_eq!(h.completions().await[2].1["outcome"], "published");
            h.accepted("pull_request.await_checks", checks).await;
            assert_eq!(h.pass().await, 1);
            assert_eq!(h.completions().await[3].1["outcome"], "passed");
            h.accepted(
                "pull_request.merge",
                json!({
                    "task": task, "method": "merge", "expected_head_sha": oid('a'),
                }),
            )
            .await;
            assert_eq!(h.pass().await, 1);
            assert_eq!(h.completions().await[4].1["outcome"], "merged");
            let receipt: (i64, Uuid, String) = sqlx::query_as(
                "SELECT pull_request,result_id,merge_sha FROM delivery_merge_evidence WHERE task_id=$1"
            ).bind(task).fetch_one(&h.pool().await).await.unwrap();
            assert_eq!(receipt, (7, original.result_id, oid('d')));
            assert_eq!(
                *fake.log.lock().unwrap(),
                [
                    format!("merge merge {}", oid('a')),
                    format!("delete refs/heads/aq/{task}"),
                ]
            );
        }

        /// Each look costs several GitHub requests. Looking every pass spent
        /// the GitHub App's hourly budget on 2026-11-28, and every read after
        /// that failed until the hour reset, so waits with green checks timed out.
        #[tokio::test]
        async fn a_check_wait_looks_at_github_once_per_poll_interval() {
            let (h, fake) = harness().await;
            h.limits(DeliveryLimits {
                github_poll_interval_ms: 30_000,
                ..Default::default()
            })
            .await;
            let (task, _) = h.stopped(h.scope.project_id, "success");
            h.pull_request(task, "pending", json!([])).await;
            let wait = json!({"task": task.to_string(), "deadline_ms": 3_600_000});
            let wait = h.accepted("pull_request.await_checks", wait).await;
            for _ in 0..5 {
                assert_eq!(h.pass().await, 0);
            }
            assert_eq!(
                *fake.check_reads.lock().unwrap(),
                1,
                "one look per interval"
            );
            *fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
            h.later(29_999);
            assert_eq!(h.pass().await, 0);
            h.later(1);
            assert_eq!(h.pass().await, 1);
            assert_eq!(*fake.check_reads.lock().unwrap(), 2);
            assert_eq!(
                h.completions().await,
                [(wait, json!({"outcome": "passed", "output": {}}))]
            );
        }

        #[tokio::test]
        async fn failed_checks_and_the_deadline_each_complete_the_wait_once() {
            let (h, fake) = harness().await;
            // The wait is bounded by Settings, not by what the playbook asked for.
            h.limits(DeliveryLimits {
                longest_check_wait_ms: 60_000,
                github_poll_interval_ms: 1_000,
                ..Default::default()
            })
            .await;
            let (failing, _) = h.stopped(h.scope.project_id, "success");
            let (slow, _) = h.stopped(h.scope.project_id, "success");
            for task in [failing, slow] {
                h.pull_request(task, "pending", json!([])).await;
            }
            let wait = |task: Uuid| json!({"task": task.to_string(), "deadline_ms": 604_800_000});
            let failed = h.accepted("pull_request.await_checks", wait(failing)).await;
            *fake.checks.lock().unwrap() = (ChecksState::Failed, vec!["unit".into()]);
            assert_eq!(h.pass().await, 1);
            assert_eq!(
                h.completions().await,
                [(
                    failed,
                    json!({"outcome": "failed", "output": {"names": ["unit"]}})
                )]
            );
            // The row behind work.read says which head those checks ran on.
            let sql =
                "SELECT checks_state,checks_head FROM delivery_pull_requests WHERE task_id=$1";
            let recorded: (String, Option<String>) = sqlx::query_as(sql)
                .bind(failing)
                .fetch_one(&h.pool().await)
                .await
                .unwrap();
            let head = fake.pr_head.lock().unwrap().clone();
            assert_eq!(recorded, ("failed".into(), Some(head)));
            let timed_out = h.accepted("pull_request.await_checks", wait(slow)).await;
            *fake.checks.lock().unwrap() = (ChecksState::Pending, vec![]);
            h.later(59_000);
            assert_eq!(h.pass().await, 0);
            h.later(1_000);
            assert_eq!(h.pass().await, 1);
            assert_eq!(h.pass().await, 0);
            let done = h.completions().await;
            assert_eq!(done.len(), 2);
            assert_eq!(
                done[1],
                (timed_out, json!({"outcome": "timeout", "output": {}}))
            );
        }

        #[tokio::test]
        async fn close_closes_and_deletes_the_branch_and_unknown_tasks_are_answered_by_the_catalog()
        {
            let (h, fake) = harness().await;
            let (task, _) = h.stopped(h.scope.project_id, "success");
            h.pull_request(task, "pending", json!([])).await;
            let close = h
                .accepted("pull_request.close", json!({"task": task.to_string()}))
                .await;
            assert_eq!(h.pass().await, 1);
            assert_eq!(
                h.completions().await,
                [(close, json!({"outcome": "closed", "output": {}}))]
            );
            assert_eq!(
                fake.log.lock().unwrap().clone(),
                ["close".to_string(), format!("delete refs/heads/aq/{task}")]
            );
            // A task the host does not know: refused where the catalog has a
            // refusal, `closed` where it has none.
            let unknown = json!({"task": Uuid::new_v4().to_string()});
            for (name, reason) in [
                ("branch.publish", "unknown_task"),
                ("pull_request.open", "unknown_task"),
            ] {
                let r = h
                    .run(&format!("{name}-unknown"), name, unknown.clone())
                    .await;
                assert_eq!(
                    (r.outcome.as_str(), &r.output["reason"]),
                    ("refused", &json!(reason))
                );
            }
            let merge = json!({"task": Uuid::new_v4().to_string(), "method": "merge", "expected_head_sha": oid('a')});
            let r = h.run("merge-unknown", "pull_request.merge", merge).await;
            assert_eq!(r.output["reason"], "unknown_task");
            let before = h.completions().await.len();
            h.accepted("pull_request.close", unknown.clone()).await;
            h.accepted(
                "pull_request.await_checks",
                json!({"task": Uuid::new_v4().to_string(), "deadline_ms": 5000}),
            )
            .await;
            assert_eq!(h.pass().await, 2);
            let done = h.completions().await;
            assert_eq!(done.len(), before + 2);
            assert!(done[before..].iter().all(|d| d.1["outcome"] == "closed"));
            // A merge with no open pull request, and a publication of a task
            // that has no result branch, are refused.
            let (unpublished, _) = h.stopped(h.scope.project_id, "success");
            let merge = json!({"task": unpublished.to_string(), "method": "squash", "expected_head_sha": oid('a')});
            let r = h.run("merge-none", "pull_request.merge", merge).await;
            assert_eq!(r.output["reason"], "no_pull_request");
            h.port
                .latest
                .lock()
                .unwrap()
                .get_mut(&unpublished)
                .unwrap()
                .head
                .clear();
            let r = h
                .run(
                    "publish-none",
                    "branch.publish",
                    json!({"task": unpublished.to_string()}),
                )
                .await;
            assert_eq!(
                (r.outcome.as_str(), &r.output["reason"]),
                ("refused", &json!("no_branch"))
            );
            // operation.get reports a running delivery operation, and only that.
            let (running, _) = h.stopped(h.scope.project_id, "success");
            let handle = h
                .accepted("branch.publish", json!({"task": running.to_string()}))
                .await;
            let get = h
                .run("get-delivery", "operation.get", json!({"handle": handle}))
                .await;
            assert_eq!(get.outcome, "running");
        }
    }
}

pub(crate) use delivery::commands::GraphMergeHost;

/// Catalog 2.5.0 routing on a Host12 namespace (spec 0017 §5.4): `work.read`
/// gives the facts a routing document chooses an environment from, and
/// `work.route` records the environment it chose.
#[cfg(feature = "project_environments")]
mod environments {
    use super::adapters::{Host, host_as};
    use crate::common;
    use aq_server::playbooks::{
        domain::{
            Result,
            delivery_store::{DeliveryPort, Latest, Pending},
            host10::Environments,
        },
        review_domain::CatalogProfile,
    };
    use serde_json::{Value, json};
    use std::sync::Arc;
    use uuid::Uuid;

    /// Every project is bound; no task has a result.
    struct Bound;
    #[async_trait::async_trait]
    impl DeliveryPort for Bound {
        async fn pending(&self, _: Option<&[Uuid]>, _: u32) -> Result<Vec<Pending>> {
            Ok(vec![])
        }
        async fn latest(&self, _: Uuid) -> Result<Option<Latest>> {
            Ok(None)
        }
        async fn bound(&self, _: Uuid) -> Result<bool> {
            Ok(true)
        }
        async fn has_result(&self, _: Uuid, _: Uuid) -> Result<bool> {
            Ok(false)
        }
    }
    fn labels(items: &[&str]) -> Vec<String> {
        items.iter().map(|l| l.to_string()).collect()
    }
    /// A Host12 host whose project allows `rust-base` (its default) and `rust-web`.
    async fn host12() -> Host {
        host12_routing(true).await
    }
    async fn host12_routing(installation_routing: bool) -> Host {
        let f = common::profiled::fixture().await;
        common::profiled::insert(&f).await;
        let with = |s: aq_server::playbooks::service::Service| s.with_delivery(Arc::new(Bound));
        let h = host_as(f, installation_routing, None, CatalogProfile::Host12, with).await;
        *h.routing.environments.lock().unwrap() = Environments {
            default: "rust-base".into(),
            allowed: vec![
                ("rust-base".into(), labels(&["git", "rust"])),
                ("rust-web".into(), labels(&["git", "node", "rust"])),
            ],
        };
        h
    }

    #[tokio::test]
    async fn work_read_gives_the_needs_and_the_projects_environments() {
        let h = host12().await;
        let task = (h.graph).task(
            "Add a CSV export",
            json!({"aq:needs": ["rust", "git", "rust"]}),
        );
        // `read` checks the answer against the 2.5.0 contract.
        let read = h.read(task, 3).await;
        assert_eq!(read.outcome, "observed");
        let facts = &read.output["facts"];
        assert_eq!(facts["needs"], json!(["git", "rust"]));
        assert_eq!(facts["default_environment"], "rust-base");
        assert_eq!(
            facts["environments"],
            json!([{"id": "rust-base", "provides": ["git", "rust"]},
                {"id": "rust-web", "provides": ["git", "node", "rust"]}])
        );
        // The 2.3.0 facts are all there.
        assert_eq!(facts["title"], "Add a CSV export");
        assert_eq!(facts["pull_request"], json!(null));
        // No default environment reads as "".
        h.routing.environments.lock().unwrap().default = String::new();
        let read = h.read(task, 3).await;
        assert_eq!(read.output["facts"]["default_environment"], "");
        let bare = h.graph.task("Needs nothing", json!({}));
        assert_eq!(h.read(bare, 3).await.output["facts"]["needs"], json!([]));
        // Needs past the contract's bounds are cut, not a failed read.
        let many: Vec<String> = (0..70)
            .map(|i| format!("need-{i:02}"))
            .chain(["x".repeat(129)])
            .collect();
        let task = h.graph.task("Needs a lot", json!({"aq:needs": many}));
        let needs = h.read(task, 3).await.output["facts"]["needs"].clone();
        assert_eq!(needs.as_array().unwrap().len(), 64);
        assert_eq!(needs[0], "need-00");
    }

    /// Catalog 2.5.0: the host answers `work.read` only for a task on the
    /// automatic router, and without installation routing only for one of the
    /// namespace's project.
    #[tokio::test]
    async fn work_read_answers_only_for_a_task_on_the_router() {
        let h = host12_routing(false).await;
        let task = h.graph.task("Elsewhere", json!({}));
        (h.routing.located.lock().unwrap()).insert(task, (Uuid::new_v4(), h.other_project));
        let refused = h.read(task, 3).await;
        assert_eq!(
            (refused.outcome.as_str(), &refused.output["reason"]),
            ("refused", &json!("not_on_router"))
        );
        let mine = h.graph.task("Mine", json!({}));
        assert_eq!(h.read(mine, 3).await.outcome, "observed");
        h.routing.on_router.lock().unwrap().clear();
        assert_eq!(h.read(mine, 3).await.output["reason"], "not_on_router");
    }

    /// An environment refusal is raised in its own words (the environment and
    /// what it lacks, not Settings), and the task is asked about again once
    /// the project's environments change.
    #[tokio::test]
    async fn an_environment_refusal_says_why_and_is_asked_again_when_the_binding_changes() {
        let h = host12().await;
        h.activated("sha256:routing-1").await;
        let task = h
            .graph
            .task("Train the model", json!({"aq:needs": ["gpu"]}));
        let project = h.scope.project_id;
        h.wanted(task, 3, project).await;
        assert_eq!(h.asked().await, 1);
        let gpu = json!({"environment": "gpu-box"});
        assert_eq!(
            h.route(task, 3, gpu.clone()).await.output["reason"],
            "not_offered"
        );
        let detail = |raised: Vec<(String, String, String, String, Option<Uuid>)>| {
            raised.last().map(|r| r.3.clone()).unwrap_or_default()
        };
        let words = detail(h.raised(task).await);
        assert!(words.contains("environment `gpu-box`"), "{words}");
        assert!(words.contains("does not allow it"), "{words}");
        assert!(!words.contains("Settings"), "{words}");
        h.later(600_000, task, 3).await;
        assert_eq!(h.asked().await, 0);
        // The binding allows it now, without `gpu`: asked again, once.
        (h.routing.environments.lock().unwrap().allowed).push(("gpu-box".into(), labels(&["git"])));
        h.later(120_000, task, 3).await;
        assert_eq!(h.asked().await, 1);
        assert_eq!(h.route(task, 3, gpu).await.output["reason"], "not_offered");
        let words = detail(h.raised(task).await);
        assert!(words.contains("does not provide gpu"), "{words}");
        h.later(600_000, task, 3).await;
        assert_eq!(h.asked().await, 0);
    }

    #[tokio::test]
    async fn implicit_environment_requires_one_compatible_definition_then_rechecks() {
        let h = host12().await;
        h.activated("sha256:routing-1").await;
        let task = h
            .graph
            .task("Run browser tests", json!({"aq:needs":["node","browser"]}));
        h.routing
            .environments
            .lock()
            .unwrap()
            .allowed
            .push(("browser-only".into(), labels(&["browser"])));
        h.wanted(task, 3, h.scope.project_id).await;
        assert_eq!(h.asked().await, 1);
        assert_eq!(
            h.route(task, 3, json!({})).await.output["reason"],
            "not_offered"
        );
        let words = h.raised(task).await.pop().unwrap().3;
        assert!(
            words.contains("browser") && words.contains("node"),
            "{words}"
        );
        h.later(600_000, task, 3).await;
        assert_eq!(h.asked().await, 0);
        h.routing
            .environments
            .lock()
            .unwrap()
            .allowed
            .push(("combined".into(), labels(&["node", "browser"])));
        h.later(120_000, task, 3).await;
        assert_eq!(h.asked().await, 1);
        assert_eq!(h.route(task, 3, json!({})).await.outcome, "routed");
    }

    /// The host side of the published `route-to-environment` example: for each
    /// case, a task and project as its `work.read` answer describes them, and
    /// the case's calls dispatched through the Host12 adapter get the answers
    /// the case expects of the host.
    #[tokio::test]
    async fn the_route_to_environment_example_cases_hold_against_this_host() {
        let root = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../vendor/aq-route-to-environment-613db7c/cases"
        );
        let h = host12().await;
        let mut paths: Vec<_> = std::fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        paths.sort();
        assert_eq!(paths.len(), 8);
        let sorted = |v: &Value| {
            let mut items: Vec<String> = serde_json::from_value(v.clone()).unwrap();
            items.sort();
            items
        };
        for path in paths {
            let case: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let name = case["name"].as_str().unwrap().to_owned();
            let read = &case["returns"]["work.read"][0];
            let facts = &read["output"]["facts"];
            let task = match read["outcome"] == "observed" {
                true => {
                    *h.routing.environments.lock().unwrap() = Environments {
                        default: facts["default_environment"].as_str().unwrap().into(),
                        allowed: (facts["environments"].as_array().unwrap().iter())
                            .map(|e| (e["id"].as_str().unwrap().into(), sorted(&e["provides"])))
                            .collect(),
                    };
                    *h.routing.attempts.lock().unwrap() = (
                        facts["charged_failures"].as_u64().unwrap() as u32,
                        facts["ended_attempts"].as_u64().unwrap() as u32,
                    );
                    let mut metadata = json!({"aq:needs": facts["needs"]});
                    if facts["route"] == "owner" {
                        metadata["aq:route"] = json!({"c": "complex-high", "l": null, "i": "any",
                            "d": null, "s": "owner", "n": 1});
                    }
                    h.graph.task(facts["title"].as_str().unwrap(), metadata)
                }
                false => Uuid::new_v4(),
            };
            let mut seen = std::collections::BTreeMap::<String, usize>::new();
            for call in case["expect"]["calls"].as_array().unwrap() {
                let command = call["command"].as_str().unwrap();
                let index = seen.entry(command.into()).or_default();
                let expected = &case["returns"][command][*index];
                *index += 1;
                let mut input = call["input"].clone();
                input["subject"]["id"] = json!(task.to_string());
                if command != "work.read" {
                    // A route the case answers `stale` names the version before.
                    let stale = expected["outcome"] == "stale";
                    input["subject"]["revision"] = json!(if stale { 2 } else { 3 });
                }
                let id = format!("{name}-{command}-{index}");
                let answer = h.run(&id, command, input).await;
                assert_eq!(answer.outcome, expected["outcome"], "{name} {command}");
                if let Some(reason) = expected["output"]["reason"].as_str() {
                    assert_eq!(answer.output["reason"], reason, "{name} {command}");
                }
                if command == "work.read" && answer.outcome == "observed" {
                    let got = &answer.output["facts"];
                    assert_eq!(sorted(&got["needs"]), sorted(&facts["needs"]), "{name}");
                    for fact in ["default_environment", "route", "ended_attempts"] {
                        assert_eq!(got[fact], facts[fact], "{name} {fact}");
                    }
                    let ids = |v: &Value| -> Vec<Value> {
                        v.as_array()
                            .unwrap()
                            .iter()
                            .map(|e| e["id"].clone())
                            .collect()
                    };
                    assert_eq!(
                        ids(&got["environments"]),
                        ids(&facts["environments"]),
                        "{name}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn a_routed_environment_outside_the_binding_is_refused() {
        let h = host12().await;
        let task = h.graph.task("Train the ranking model", json!({}));
        let refused = h.route(task, 3, json!({"environment": "gpu"})).await;
        assert_eq!(
            (refused.outcome.as_str(), &refused.output["reason"]),
            ("refused", &json!("not_offered"))
        );
        assert!(h.routing.writes.lock().unwrap().is_empty());
        // Recorded like any route that names what is not offered.
        let (_, outcome, _) = h.emission(task).await.unwrap();
        assert_eq!(outcome.as_deref(), Some("not_offered"));
        // An allowed one is stored with the route.
        let routed = h.route(task, 3, json!({"environment": "rust-web"})).await;
        assert_eq!(routed.outcome, "routed");
        assert_eq!(h.graph.stored(task).unwrap().e.as_deref(), Some("rust-web"));
        let (_, route) = h.routing.writes.lock().unwrap()[0].clone();
        assert_eq!(route.unwrap().environment.as_deref(), Some("rust-web"));
        // An allowed one that lacks a need is refused too (catalog 2.5.0).
        let web = h.graph.task("Add the page", json!({"aq:needs": ["node"]}));
        let lacking = h.route(web, 3, json!({"environment": "rust-base"})).await;
        assert_eq!(lacking.output["reason"], "not_offered");
        assert_eq!(
            h.route(web, 3, json!({"environment": "rust-web"}))
                .await
                .outcome,
            "routed"
        );
        // A route that names none (a continuation keeps its own) stores none.
        let kept = h.graph.task("Tried before", json!({}));
        assert_eq!(h.route(kept, 3, json!({})).await.outcome, "routed");
        assert_eq!(h.graph.stored(kept).unwrap().e, None);
    }
}
