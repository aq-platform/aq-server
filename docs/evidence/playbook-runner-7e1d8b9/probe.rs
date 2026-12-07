// Upgrade/rollback probe for aq-playbook-host. One source, compiled against
// two aq-playbooks revisions. Phase: seed | advance | rollback | reupgrade.
use aq_playbook_host::{
    model::*,
    protected,
    runner::{Authority, DispatchResult, Host, Intent, KeyedAdmissionRequest, Storage},
    postgres_storage::{PostgresStorage, ProtectionKeyring},
    DomainHost, HostMode, Limits, Owner, Registration, Request,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

const T: Duration = Duration::from_secs(30);
const NS: &str = "upgrade-probe";

fn url() -> String {
    let u = std::env::var("AQ_PLAYBOOK_TEST_DATABASE_URL").unwrap();
    let c: postgres::Config = u.parse().unwrap();
    assert_eq!(c.get_ports(), [55432], "disposable loopback database only");
    u
}
fn key(byte: u8) -> ProtectionKeyring {
    // Synthetic key material built at runtime; never a credential.
    ProtectionKeyring::new("probe", BTreeMap::from([("probe".into(), [byte; 32])])).unwrap()
}
fn backend() -> PostgresStorage {
    let mut c: postgres::Config = url().parse().unwrap();
    c.connect_timeout(Duration::from_secs(2));
    protected::storage(
        c.connect(postgres::NoTls).unwrap(),
        key(7),
        Duration::from_secs(5),
        Duration::from_millis(500),
    )
    .unwrap()
}
fn authority() -> Authority {
    Authority { actor: "owner".into(), scope: "project".into(), capabilities: BTreeSet::new() }
}
fn command() -> CommandContract {
    CommandContract {
        name: "message.send".into(),
        version: "probe".into(),
        input: Schema::Null,
        outcomes: BTreeMap::from([("queued".into(), Schema::Null)]),
        capabilities: BTreeSet::new(),
        scopes: BTreeSet::from(["project".into()]),
        effect: Effect::Mutation,
        recovery: Recovery::Reconcilable,
        asynchronous: None,
        cancellation: true,
        public_result_fields: BTreeSet::new(),
        sensitive_input_fields: BTreeSet::new(),
        sensitive_output_fields: BTreeSet::new(),
        max_payload_bytes: 1024,
        deadline_ms: 3_600_000,
    }
}
fn event(name: &str) -> EventContract {
    EventContract {
        sensitive_payload_fields: BTreeSet::new(),
        name: name.into(),
        version: "probe".into(),
        payload: Schema::Object { properties: BTreeMap::from([("probe".into(), Schema::String { max_length: 64, values: BTreeSet::new() })]), required: BTreeSet::from(["probe".into()]) },
        trusted_producers: BTreeSet::from(["probe-producer".into()]),
        scopes: BTreeSet::from(["project".into()]),
        correlation_fields: BTreeSet::from(["wait".into()]),
        subject_field: None,
        revision_field: None,
        max_payload_bytes: 1024,
        retention_ms: 86_400_000,
    }
}
fn registry() -> Registry {
    Registry {
        commands: BTreeMap::from([("message.send".into(), command())]),
        events: BTreeMap::from([
            ("probe.signal".into(), event("probe.signal")),
            ("probe.start".into(), event("probe.start")),
        ]),
    }
}
fn cref(c: &EventContract) -> ContractRef {
    ContractRef { name: c.name.clone(), fingerprint: c.fingerprint().unwrap() }
}
fn ret() -> Step {
    Step {
        op: Operation::Return { outcome: "ok".into(), output: Expr::literal(Value::Null) },
        edges: BTreeMap::new(),
        on_error: None,
    }
}
/// Version `v` of source "probe". Entries: `wait` (waits for probe.signal
/// correlated by `wait`=`w<v>`), `send` (invokes message.send) and `main`
/// (returns). Trigger: probe.start admits `main`.
fn artifact(v: u32) -> Artifact {
    let sig = event("probe.signal");
    let steps = BTreeMap::from([
        (
            "wait".to_string(),
            Step {
                op: Operation::Wait {
                    event: Some(cref(&sig)),
                    correlation: BTreeMap::from([("wait".into(), Expr::literal(format!("w{v}")))]),
                    minimum_revision: None,
                    deadline_ms: 86_400_000,
                    bind: "signal".into(),
                },
                edges: BTreeMap::from([
                    ("received".into(), "done".into()),
                    ("timeout".into(), "done".into()),
                ]),
                on_error: Some("done".into()),
            },
        ),
        (
            "send".to_string(),
            Step {
                op: Operation::Invoke {
                    command: ContractRef { name: "message.send".into(), fingerprint: command().fingerprint().unwrap() },
                    input: Expr::literal(Value::Null),
                    bind: "sent".into(),
                    retry: None,
                },
                edges: BTreeMap::from([("queued".into(), "done".into())]),
                on_error: Some("done".into()),
            },
        ),
        ("done".to_string(), ret()),
    ]);
    let entry = |start: &str| EntryPoint {
        input: Schema::Null,
        outcomes: BTreeMap::from([("ok".into(), Schema::Null)]),
        start: start.into(),
    };
    Artifact::seal(ArtifactContent {
        format_version: 1,
        compiler: "upgrade probe synthetic fixture".into(),
        source: SourceBinding {
            digest: hash_bytes(format!("probe source v{v}").as_bytes()),
            header: SourceHeader {
                format_version: 1,
                id: "probe".into(),
                scope: "project".into(),
                interfaces: BTreeSet::from(["main".into(), "wait".into(), "send".into()]),
                definitions: BTreeSet::new(),
            },
        },
        playbook: Playbook {
            id: "probe".into(),
            purpose: format!("upgrade probe v{v}"),
            scope: "project".into(),
            entries: BTreeMap::from([
                ("main".into(), entry("done")),
                ("wait".into(), entry("wait")),
                ("send".into(), entry("send")),
            ]),
            steps,
            triggers: vec![Trigger {
                id: "start".into(),
                event: cref(&event("probe.start")),
                entry: "main".into(),
                input: Expr::literal(Value::Null),
            }],
            limits: aq_playbook_host::model::Limits::default(),
            required_capabilities: BTreeSet::new(),
        },
        registry: registry(),
        dependencies: BTreeMap::new(),
        definitions: BTreeMap::new(),
        source_map: BTreeMap::new(),
    })
    .unwrap()
}

/// The domain peer: `message.send` is lost on dispatch (Unknown, so the
/// operation stays pending) and confirmed by reconcile.
struct Peer(HostMode);
impl Host for Peer {
    fn authorize(&self, _: &Authority, c: &CommandContract) -> bool {
        c == &command()
    }
    fn dispatch(&mut self, _: &Intent) -> DispatchResult {
        DispatchResult::Unknown { reason: "probe: response lost".into() }
    }
    fn reconcile(&mut self, _: &Intent) -> DispatchResult {
        DispatchResult::Completed { outcome: "queued".into(), output: Value::Null }
    }
}
impl DomainHost for Peer {
    fn set_mode(&mut self, m: HostMode) {
        self.0 = m
    }
}

async fn open() -> Owner {
    Owner::start_registered(
        Registration::new(NS.into(), Limits::default(), registry()),
        || Ok(backend()),
        |_| Ok(Peer(HostMode::Dispatch)),
    )
    .await
    .unwrap()
}
async fn call(o: &Owner, r: Request) -> Value {
    o.call(r, T).await.unwrap()
}
async fn try_call(o: &Owner, r: Request) -> Result<Value, String> {
    o.call(r, T).await.map_err(|e| format!("{e:?}"))
}
async fn install_activate(o: &Owner, v: u32, now: i64) -> String {
    let a = artifact(v);
    let d = a.digest.clone();
    call(o, Request::Install { artifact: Box::new(a) }).await;
    call(o, Request::ActivateAt { binding: "probe".into(), artifact: d.clone(), authority: authority(), now_ms: now }).await;
    d
}
async fn admit(o: &Owner, entry: &str, now: i64) -> String {
    call(o, Request::Admit { binding: "probe".into(), entry: entry.into(), input: Value::Null, authority: authority(), now_ms: now })
        .await
        .as_str()
        .unwrap()
        .into()
}
async fn admit_once(o: &Owner, key: &str, entry: &str, now: i64) -> Value {
    let b = call(o, Request::Binding { binding: "probe".into() }).await;
    call(
        o,
        Request::AdmitOnce {
            request: Box::new(KeyedAdmissionRequest {
                key: key.into(),
                binding: "probe".into(),
                expected_activation_revision: b["revision"].as_u64().unwrap(),
                entry: entry.into(),
                input: Value::Null,
                authority: authority(),
            }),
            requested_at_ms: None,
            now_ms: now,
        },
    )
    .await
}
async fn emit(o: &Owner, contract: &str, id: &str, wait: &str, now: i64) -> Value {
    call(
        o,
        Request::Event {
            authenticated_producer: "probe-producer".into(),
            epoch: 0,
            event: Box::new(EventEnvelope {
                producer: "probe-producer".into(),
                event_id: id.into(),
                contract: cref(&event(contract)),
                scope: "project".into(),
                correlation: BTreeMap::from([("wait".into(), wait.into())]),
                subject: None,
                revision: None,
                causation: None,
                occurred_at_ms: Some(now),
                observed_at_ms: Some(now),
                payload: json!({"probe": id}),
            }),
            requested_at_ms: None,
            now_ms: now,
        },
    )
    .await
}
async fn drive(o: &Owner, now: i64) {
    for _ in 0..8 {
        call(o, Request::Tick { now_ms: now }).await;
    }
}
async fn stop(o: Owner) {
    call(&o, Request::Stop).await;
}

/// The stored facts, read directly from the protected row after the owner
/// stopped: what every phase must keep.
fn facts() -> Value {
    let s = backend().load(NS).unwrap();
    let st = serde_json::to_value(&s.state).unwrap();
    let runs: BTreeMap<String, Value> = st["runs"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, r)| (k.clone(), json!({"status": r["status"], "artifact": r["artifact"]})))
        .collect();
    let events: BTreeMap<String, Value> = st["events"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, e)| {
            let d = e["destinations"].as_array().unwrap();
            (k.clone(), json!({"destinations": d.len(), "unfanned": d.iter().filter(|x| x["run"].is_null()).count()}))
        })
        .collect();
    let mut c = postgres::Client::connect(&url(), postgres::NoTls).unwrap();
    let row = c
        .query_one("SELECT snapshot IS NULL, protection_key_id, length(encrypted_snapshot) FROM aq_playbooks.namespaces WHERE namespace=$1", &[&NS])
        .unwrap();
    let wrong = PostgresStorage::from_client_protected(postgres::Client::connect(&url(), postgres::NoTls).unwrap(), key(8)).unwrap();
    json!({
        "revision": s.revision,
        "runs": runs,
        "events": events,
        "artifacts": st["artifacts"].as_object().unwrap().keys().collect::<Vec<_>>(),
        "bindings": st["bindings"].as_object().unwrap().iter().map(|(k, a)| (k.clone(), a["artifact"].clone())).collect::<BTreeMap<_, _>>(),
        "retention_policy": st["retention"]["policy"],
        "artifact_installs": st["retention"].get("artifact_installs"),
        "artifact_activations": st["retention"].get("artifact_activations"),
        "artifact_disposals": st["retention"]["artifact_disposals"],
        "protected": {"plaintext_snapshot_null": row.get::<_, bool>(0), "key_id": row.get::<_, Option<String>>(1), "ciphertext_bytes": row.get::<_, Option<i32>>(2), "wrong_key_refused": wrong.load(NS).is_err()},
    })
}
async fn blocking_facts() -> Value {
    tokio::task::spawn_blocking(facts).await.unwrap()
}
fn protected_ok(f: &Value) {
    let p = &f["protected"];
    assert_eq!((p["plaintext_snapshot_null"].as_bool(), p["key_id"].as_str(), p["wrong_key_refused"].as_bool()), (Some(true), Some("probe"), Some(true)), "protection");
}
fn statuses(f: &Value) -> Vec<String> {
    f["runs"].as_object().unwrap().values().map(|r| r["status"].as_str().unwrap().to_string()).collect()
}
fn digests() -> Vec<String> {
    (1..=8).map(|v| artifact(v).digest).collect()
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let phase = std::env::args().nth(1).unwrap();
    let mut out = serde_json::Map::new();
    let d = digests();
    match phase.as_str() {
        "seed" => {
            let o = open().await;
            // Six activations of one source: a rollback history deeper than
            // the new engine's default window (artifact_keep 4).
            let mut wait_v2 = String::new();
            for v in 1..=5 {
                install_activate(&o, v, 1_000 + v as i64).await;
                if v == 2 {
                    // A live run on v2, outside the new window after v6.
                    wait_v2 = admit(&o, "wait", 1_050).await;
                }
            }
            // A live run pinned to v5 that waits; then v6 becomes active.
            let wait_v5 = admit(&o, "wait", 2_000).await;
            install_activate(&o, 6, 2_100).await;
            let wait_v6 = admit(&o, "wait", 2_200).await;
            let keyed = admit_once(&o, "probe-key-1", "wait", 2_300).await;
            let send = admit(&o, "send", 2_400).await;
            drive(&o, 2_500).await;
            // An accepted trigger event left unfanned, and a signal for the
            // v6 wait accepted but not yet delivered.
            let pending_start = emit(&o, "probe.start", "start-1", "none", 2_600).await;
            let pending_signal = emit(&o, "probe.signal", "sig-w6", "w6", 2_700).await;
            out.insert("runs".into(), json!({"wait_v2": wait_v2, "wait_v5": wait_v5, "wait_v6": wait_v6, "keyed": keyed, "send": send}));
            out.insert("events".into(), json!({"start": pending_start, "signal": pending_signal}));
            stop(o).await;
        }
        "advance" => {
            let before = blocking_facts().await;
            out.insert("before_open".into(), before.clone());
            let o = open().await;
            // The keyed admission answers a duplicate with the old receipt.
            out.insert("keyed_replay".into(), admit_once(&o, "probe-key-1", "wait", 3_000).await);
            out.insert("fanout_start".into(), call(&o, Request::Fanout { event_key: before["events"].as_object().unwrap().keys().next().unwrap().clone(), limit: 8, now_ms: 3_100 }).await);
            for k in before["events"].as_object().unwrap().keys() {
                out.insert(format!("fanout:{k}"), json!(try_call(&o, Request::Fanout { event_key: k.clone(), limit: 8, now_ms: 3_100 }).await));
            }
            out.insert("recover".into(), call(&o, Request::Recover { now_ms: 3_200 }).await);
            drive(&o, 3_300).await;
            // New activation: the first commit that can dispose of artifacts.
            install_activate(&o, 7, 3_400).await;
            // A live wait on v7 (w7 is never signalled before rollback).
            out.insert("wait_v7_for_rollback".into(), json!(admit(&o, "wait", 3_450).await));
            // Rollback by activating the previous digest (catalog rollback)
            // and the deepest one (v1, outside the window).
            out.insert("activate_previous_v6".into(), json!(try_call(&o, Request::ActivateAt { binding: "probe".into(), artifact: d[5].clone(), authority: authority(), now_ms: 3_500 }).await));
            out.insert("activate_deep_v1".into(), json!(try_call(&o, Request::ActivateAt { binding: "probe".into(), artifact: d[0].clone(), authority: authority(), now_ms: 3_600 }).await));
            // Leave live work for the rollback phase.
            out.insert("signal_v5".into(), emit(&o, "probe.signal", "sig-w5", "w5", 3_800).await);
            drive(&o, 3_900).await;
            out.insert("pending_start_2".into(), emit(&o, "probe.start", "start-2", "none", 4_000).await);
            stop(o).await;
            let after = blocking_facts().await;
            // Stored work from the old engine was all there before open.
            assert_eq!(statuses(&before).iter().filter(|s| *s == "waiting").count(), 4);
            assert_eq!(statuses(&before).iter().filter(|s| *s == "blocked").count(), 1);
            assert_eq!(before["events"].as_object().unwrap().values().filter(|e| e["unfanned"] == 1).count(), 1);
            protected_ok(&before);
            // Keyed receipt, fan-out, reconcile and wait delivery advanced.
            assert_eq!(out["keyed_replay"]["duplicate"], true);
            assert_eq!(out["fanout_start"]["admitted"], 1);
            assert_eq!(out["recover"]["reconciled"], 1);
            // A live run keeps v2 (outside the window); the rollback window
            // keeps v4..v6 and the previous artifact re-activates.
            let arts: BTreeSet<String> = after["artifacts"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().into()).collect();
            assert!(after["runs"].as_object().unwrap().values().any(|r| r["artifact"] == d[1].as_str()));
            for v in [1usize, 3, 4, 5, 6] { assert!(arts.contains(&d[v]), "v{} kept", v + 1); }
            assert!(out["activate_previous_v6"].get("Ok").is_some());
            // Documented change: a digest outside the window is disposed of.
            assert!(!arts.contains(&d[0]) && !arts.contains(&d[2]));
            assert!(out["activate_deep_v1"]["Err"].as_str().unwrap().starts_with("NotFound"));
            assert_eq!(after["retention_policy"]["artifact_keep"], 4);
            protected_ok(&after);
        }
        "rollback" | "reupgrade" => {
            let base: i64 = if phase == "rollback" { 5_000 } else { 7_000 };
            out.insert("before_open".into(), blocking_facts().await);
            let o = open().await;
            for k in blocking_facts().await["events"].as_object().unwrap().keys() {
                out.insert(format!("fanout:{k}"), json!(try_call(&o, Request::Fanout { event_key: k.clone(), limit: 8, now_ms: base }).await));
            }
            let v = if phase == "rollback" { 8 } else { 6 };
            out.insert("install_activate".into(), json!(if phase == "rollback" { install_activate(&o, v, base + 100).await } else { call(&o, Request::ActivateAt { binding: "probe".into(), artifact: d[5].clone(), authority: authority(), now_ms: base + 100 }).await.to_string() }));
            let run = admit(&o, "wait", base + 200).await;
            out.insert("new_run".into(), json!(run));
            out.insert("signal".into(), emit(&o, "probe.signal", &format!("sig-{phase}"), &format!("w{v}"), base + 300).await);
            if phase == "rollback" {
                out.insert("signal_w7".into(), emit(&o, "probe.signal", "sig-w7", "w7", base + 310).await);
                out.insert("signal_w2".into(), emit(&o, "probe.signal", "sig-w2", "w2", base + 320).await);
            }
            drive(&o, base + 400).await;
            out.insert("recover".into(), call(&o, Request::Recover { now_ms: base + 500 }).await);
            stop(o).await;
            let after = blocking_facts().await;
            // Every run, including those carried over, finished; every
            // accepted event fanned out; protection unchanged.
            assert!(after["runs"].as_object().unwrap().is_empty(), "live runs left: {}", after["runs"]);
            assert!(after["events"].as_object().unwrap().values().all(|e| e["unfanned"] == 0));
            protected_ok(&out["before_open"]);
            protected_ok(&after);
        }
        other => panic!("unknown phase {other}"),
    }
    out.insert("after".into(), blocking_facts().await);
    out.insert("digests".into(), json!(d));
    println!("{}", serde_json::to_string(&Value::Object(out)).unwrap());
}
