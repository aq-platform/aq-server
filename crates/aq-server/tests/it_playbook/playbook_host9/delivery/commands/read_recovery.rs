//! Automatic recovery from a rejected first `work.read` (task 6e732601, the
//! end-to-end criterion of c7a1e3f0). In production, results 9890fdee and
//! fabef320 had four and six distinct runs whose first command, `work.read`,
//! was rejected; none got past it.
//!
//! Real here: the playbook driver (`Driver::quantum`, the ordinary
//! result-ready timer, event fan-out and run ticks), the engine on protected
//! PostgreSQL, the host's `work.read` and `branch.publish`, the delivery
//! operation runner and the retained-publication fence. Synthetic: the Graph
//! and routing peers ([`FakeRouting::unavailable`] is the outage), the
//! server's record of results (the fake port) and central Git/the forge
//! ([`super::Fake`]). The retained result identity is seeded before any run
//! (`publication_fixture`); after the failure nothing but quanta and the clock
//! move anything: no manual retry, forced publication or owner decision.
use super::*;
use aq_playbook_authoring::{builtin, request};
use aq_playbook_host::{
    Error as HostError, postgres_client as pg, postgres_storage as store, protected,
};
use aq_playbooks_compiler::draft;
use aq_server::playbooks::{
    domain::Error,
    driver::Driver,
    inspection::{EffectView, RunView},
};

/// Reads the task its trigger names, publishes the result's branch and waits
/// for the publication; a rejected read ends the run as `failed`.
const DRAFT: &str = include_str!("../../../fixtures/delivery_publishes_the_result.draft.json");

mod calls;
mod dispatch;
#[cfg(feature = "scoped_playbooks")]
mod new_artifact;
mod published;
mod read_closures;
mod refusal;
mod scheduling;

/// The retained identity `branch.publish` is fenced on, for result `p` at `head`.
fn identity(task: Uuid, p: &Pending, head: &str) -> Value {
    json!({"task": task, "project": p.project_id, "result_head": head,
        "result_ready": {"attempt_id": p.attempt_id, "result_id": p.result_id},
        // `harness()`'s delivery target.
        "publication_target": {"git": {"repository_id": Uuid::from_u128(1), "binding_generation": 1}}})
}

struct Recovery {
    h: D,
    fake: Arc<Fake>,
    driver: Driver,
    task: Uuid,
    original: Pending,
}

/// A Host10 delivery namespace with one stopped result (head `a…`), its
/// retained identity, and a driver whose active artifact is [`DRAFT`].
async fn recovery() -> Recovery {
    let (h, fake) = harness().await;
    let (task, original) = h.stopped(h.scope.project_id, "success");
    h.seed_publication_result(&identity(task, &original, &oid('a')))
        .await;
    let driver = start(&h).await;
    Recovery {
        h,
        fake,
        driver,
        task,
        original,
    }
}

async fn start(h: &D) -> Driver {
    let source = builtin::delivery(false);
    let driver = open_driver(h).await;
    let draft = scheduling::with_scope_branch(serde_json::from_str(DRAFT).unwrap());
    install_draft(h, &driver, source, draft).await;
    driver
}

async fn install_draft(
    h: &D,
    driver: &Driver,
    source: aq_playbook_authoring::SourceRecord,
    draft: Value,
) -> String {
    let catalog = request::pinned_catalog(&source).unwrap();
    let artifact = draft::seal(&draft::Workspace {
        markdown: source.purpose.clone(),
        record: request::engine_record(&source, "delivery-read-recovery"),
        catalog: request::catalog_for(&source, &catalog).unwrap(),
        facts: BTreeMap::new(),
        draft: serde_json::from_value(draft).unwrap(),
    })
    .unwrap();
    let digest = artifact.digest.clone();
    if cfg!(feature = "scoped_playbooks") {
        save(h, source, &artifact).await;
        return digest;
    }
    driver.install(artifact).await.unwrap();
    driver
        .activate(source.binding, digest.clone(), h.grant, 1)
        .await
        .unwrap();
    digest
}

// Reconcile the actual saved catalog on the first quantum. Installing a
// literal namespace binding would leave scoped events without a listener.
async fn save(
    h: &D,
    source: aq_playbook_authoring::SourceRecord,
    artifact: &aq_playbook_host::model::Artifact,
) {
    let pool = h.pool().await;
    aq_playbook_authoring::ensure_builtin(&pool, &source)
        .await
        .unwrap();
    sqlx::query("UPDATE playbook_authoring_runs SET active=false WHERE source_id=$1 AND active")
        .bind(&source.id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO playbook_authoring_runs(source_id,source_revision,source_digest,facts_digest,record_digest,status,active,artifact_digest,artifact,created_at_ms,finished_at_ms)
                 VALUES($1,1,$2,$2,$2,'saved',true,$3,$4,1,2)")
        .bind(&source.id).bind(&artifact.content.source.digest).bind(&artifact.digest)
        .bind(sqlx::types::Json(artifact)).execute(&pool).await.unwrap();
}

async fn open_driver(h: &D) -> Driver {
    h.service.retire_runtime(&h.runtime).await.unwrap();
    reopen_driver(h).await
}

async fn reopen_driver(h: &D) -> Driver {
    let url = engine_database(h);
    Driver::start(h.service.clone(), Default::default(), move || {
        engine_storage(&url)
    })
    .await
    .unwrap()
}

fn engine_database(h: &D) -> reqwest::Url {
    let mut url = reqwest::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    url.set_path(h.f.db.options().get_database().unwrap());
    url
}

fn engine_storage(url: &reqwest::Url) -> std::result::Result<store::PostgresStorage, HostError> {
    use std::time::Duration;
    let config: pg::Config = url.as_str().parse().unwrap();
    let client = config.connect(pg::NoTls).map_err(|_| HostError::Unknown)?;
    let keys =
        store::ProtectionKeyring::new("test", BTreeMap::from([("test".into(), [9; 32])])).unwrap();
    protected::storage(
        client,
        keys,
        Duration::from_secs(5),
        Duration::from_millis(500),
    )
}

/// One `branch.publish` operation: its run, status, frozen request and output.
#[derive(Debug)]
struct Publication {
    operation: Uuid,
    run: String,
    status: String,
    request: Value,
    output: Option<Value>,
}

impl Recovery {
    async fn runs(&self) -> Vec<RunView> {
        let page = self.driver.inspect_runs(self.h.f.actor, Default::default());
        page.await.unwrap().items
    }
    async fn effects(&self, run: &str) -> Vec<EffectView> {
        let detail =
            (self.driver).inspect_run_timeline(self.h.f.actor, run.into(), Default::default());
        detail.await.unwrap().effects.items
    }
    async fn effect(&self, run: &str, command: &str) -> Option<String> {
        let effects = self.effects(run).await;
        let effect = effects.into_iter().find(|e| e.command == command);
        effect.map(|e| e.status)
    }
    /// Quanta at the current time, until `done` holds of the runs.
    async fn until(&self, what: &str, done: impl Fn(&[RunView]) -> bool) -> Vec<RunView> {
        for _ in 0..40 {
            self.driver.quantum().await.unwrap();
            let runs = self.runs().await;
            if done(&runs) {
                return runs;
            }
        }
        panic!("{what}: {:?}", self.runs().await);
    }
    /// Each `aq.work.result_ready` the engine accepted, in order: the result
    /// it names and the runs it started.
    async fn announced(&self) -> Vec<(Value, Value)> {
        let sql = "SELECT engine_receipt->'result_ready',engine_receipt->'runs' FROM playbook_outbox WHERE namespace_id=$1 AND generation=$2 AND engine_receipt ? 'result_ready' ORDER BY sequence";
        let namespace = &self.h.service.namespace;
        let query = sqlx::query_as(sql).bind(namespace.namespace_id);
        let query = query.bind(namespace.generation);
        query.fetch_all(&self.h.pool().await).await.unwrap()
    }
    /// Every outbox row of the namespace, whatever its event.
    async fn outbox_rows(&self) -> i64 {
        let sql = "SELECT count(*) FROM playbook_outbox WHERE namespace_id=$1";
        let query = sqlx::query_scalar(sql).bind(self.h.service.namespace.namespace_id);
        query.fetch_one(&self.h.pool().await).await.unwrap()
    }
    async fn publications(&self) -> Vec<Publication> {
        let sql = "SELECT o.operation_id,e.run_id,o.status,o.request,o.output FROM playbook_host_operations o JOIN playbook_effects e USING(namespace_id,generation,intent_id) WHERE o.namespace_id=$1 AND o.command_name='branch.publish' ORDER BY o.created_at_ms,o.operation_id";
        let query = sqlx::query_as(sql).bind(self.h.service.namespace.namespace_id);
        let rows: Vec<(Uuid, String, String, Value, Option<Value>)> =
            query.fetch_all(&self.h.pool().await).await.unwrap();
        (rows.into_iter())
            .map(|(operation, run, status, request, output)| Publication {
                operation,
                run,
                status,
                request,
                output,
            })
            .collect()
    }
    /// The host's effect rows (its ledger) of one intent: their statuses.
    async fn effect_rows(&self, intent: &str) -> Vec<String> {
        let sql = "SELECT status FROM playbook_effects WHERE namespace_id=$1 AND generation=$2 AND intent_id=$3";
        let namespace = &self.h.service.namespace;
        let query = sqlx::query_scalar(sql).bind(namespace.namespace_id);
        let query = query.bind(namespace.generation).bind(intent);
        query.fetch_all(&self.h.pool().await).await.unwrap()
    }
    async fn refused_read(&self, run: &str, intent: &str) -> (Uuid, Value) {
        let namespace = &self.h.service.namespace;
        sqlx::query_as(
            "SELECT operation_id,receipt FROM playbook_effects WHERE namespace_id=$1 AND generation=$2
             AND run_id=$3 AND intent_id=$4 AND command_name='work.read' AND status='refused'",
        )
        .bind(namespace.namespace_id)
        .bind(namespace.generation)
        .bind(run)
        .bind(intent)
        .fetch_one(&self.h.pool().await)
        .await
        .unwrap()
    }
    /// The protected publication fence: dispatches retained for `result`.
    async fn dispatched(&self, result: Uuid) -> Vec<Uuid> {
        let sql = "SELECT operation_id FROM retained_publication_dispatches WHERE report_id=$1";
        let query = sqlx::query_scalar(sql).bind(result);
        query.fetch_all(&self.h.pool().await).await.unwrap()
    }
    /// The pushes central Git received.
    fn pushes(&self) -> Vec<String> {
        let log = self.fake.log.lock().unwrap();
        log.iter()
            .filter(|l| l.starts_with("publish "))
            .cloned()
            .collect()
    }
    /// The ids an announcement or a frozen request carries for result `p`.
    fn names(&self, p: &Pending) -> Value {
        json!({"task_id": self.task.to_string(), "project_id": p.project_id.to_string(),
            "attempt_id": p.attempt_id.to_string(), "result_id": p.result_id.to_string()})
    }
    /// The first quantum announces the result while `work.read` cannot be
    /// served: its run is rejected at that first command and closes.
    async fn rejected_first_read(&self) -> RunView {
        *self.h.routing.unavailable.lock().unwrap() = true;
        let runs = self
            .until("the first run closes", |runs| {
                runs.len() == 1 && runs[0].status == "completed"
            })
            .await;
        let first = runs[0].clone();
        assert_eq!(first.outcome.as_deref(), Some("failed"), "{first:?}");
        let read = self.effect(&first.id, "work.read").await;
        assert_eq!(read.as_deref(), Some("rejected"));
        assert_eq!(self.effect(&first.id, "branch.publish").await, None);
        let announced = self.announced().await;
        assert_eq!(announced.len(), 1);
        assert_eq!(announced[0].1, json!([first.id]));
        assert!(self.publications().await.is_empty());
        assert!(self.pushes().is_empty());
        first
    }
}

/// The server's log output, as an operator reads it on stderr.
#[derive(Clone, Default)]
struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl LogWriter {
    /// Captures this thread's log, and the playbook owner thread's once a
    /// driver is started under the returned guard.
    ///
    /// The guard also keeps a second, silent dispatcher registered. With only
    /// one registered dispatcher, tracing-core computes a new callsite's
    /// cached interest from the registering thread's default alone, so
    /// another test thread of the same `cargo test` process that reaches the
    /// refusal warning first would disable it for this capture too.
    fn capture() -> (Self, (tracing::subscriber::DefaultGuard, tracing::Dispatch)) {
        let log = Self::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish();
        let silent = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        (log, (tracing::subscriber::set_default(subscriber), silent))
    }
    fn lines(&self, containing: &str) -> Vec<String> {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        let lines = text.lines().filter(|line| line.contains(containing));
        lines.map(str::to_owned).collect()
    }
}

/// Fields of `value` named in `names`, so that extra fields (the version) do not matter.
fn named(value: &Value, names: &Value) -> Value {
    let keys = names.as_object().unwrap().keys();
    keys.map(|k| (k.clone(), value[k].clone()))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// Two wakes at once: one quantum runs, an overlapping one is refused.
fn overlapping(wakes: [aq_server::playbooks::domain::Result<Value>; 2]) {
    assert!(wakes.iter().any(|wake| wake.is_ok()), "{wakes:?}");
    let ran_or_refused = |wake: &_| matches!(wake, Ok(_) | Err(Error::Overloaded));
    assert!(wakes.iter().all(ran_or_refused), "{wakes:?}");
}

/// The criterion of c7a1e3f0: after a transient rejection of the first read,
/// restoring the service is enough. The ordinary timer announces the original
/// result again after the decision repeat (Settings, its default here), and a
/// fresh run reads it and publishes its head exactly once, however many
/// times the driver wakes.
#[tokio::test]
async fn a_rejected_first_read_recovers_on_the_timer_to_one_protected_publication() {
    let r = recovery().await;
    let repeat = aq_role_settings::delivery::DeliveryLimits::default().decision_repeat_ms as i64;
    let first = r.rejected_first_read().await;
    let original = r.names(&r.original);
    let rejected_at = r.h.clock();

    // The service is back. Before the repeat nothing is announced or run.
    *r.h.routing.unavailable.lock().unwrap() = false;
    r.h.later(repeat - 1);
    for _ in 0..3 {
        r.driver.quantum().await.unwrap();
    }
    assert_eq!(r.announced().await.len(), 1);
    assert_eq!(r.runs().await.len(), 1);
    // At the repeat, a runtime the driver replaced cannot announce.
    r.h.later(1);
    let fenced = r.h.service.collect_result_ready(&r.h.runtime, 8).await;
    assert_eq!(fenced, Err(Error::Fenced));
    // Two wakes at once: the second is refused while the first runs.
    let (one, two) = tokio::join!(r.driver.quantum(), r.driver.quantum());
    overlapping([one, two]);
    let runs = r
        .until("the recovery run delivers", |runs| {
            runs.iter()
                .any(|run| run.outcome.as_deref() == Some("delivered"))
        })
        .await;
    // Duplicate wakes after the publication change nothing.
    for _ in 0..3 {
        r.driver.quantum().await.unwrap();
    }
    let (one, two) = tokio::join!(r.driver.quantum(), r.driver.quantum());
    overlapping([one, two]);
    assert_eq!(r.runs().await.len(), 2, "{:?}", r.runs().await);

    // Two announcements, each of the original result, each with its own run.
    let second = runs.iter().find(|run| run.id != first.id).unwrap();
    assert_eq!(second.status, "completed");
    let announced = r.announced().await;
    assert_eq!(announced.len(), 2, "{announced:?}");
    for (ready, _) in &announced {
        assert_eq!(named(ready, &original), original);
    }
    assert_eq!(announced[0].1, json!([first.id]));
    assert_eq!(announced[1].1, json!([second.id]));
    // The two announcements and the publication's completion, nothing else.
    assert_eq!(r.outbox_rows().await, 3);
    assert_eq!(
        r.effect(&second.id, "work.read").await.as_deref(),
        Some("completed")
    );
    let publish_effect = r.effect(&second.id, "branch.publish").await.unwrap();
    assert_ne!(publish_effect, "rejected");

    // Exactly one publication: the recovery run's, of the original result
    // and head, through the protected dispatch fence, with one push.
    let publications = r.publications().await;
    assert_eq!(publications.len(), 1, "{publications:?}");
    let publication = &publications[0];
    assert_eq!(publication.run, second.id);
    assert_eq!(publication.status, "published");
    assert_eq!(publication.request["task"], r.task.to_string());
    assert_eq!(publication.request["result_head"], oid('a'));
    let frozen = named(&publication.request["result_ready"], &original);
    assert_eq!(frozen, original);
    assert_eq!(publication.output, Some(json!({"head": oid('a')})));
    let dispatched = r.dispatched(r.original.result_id).await;
    assert_eq!(dispatched, [publication.operation]);
    let branch = format!("refs/heads/aq/{}", r.task);
    assert_eq!(r.pushes(), [format!("publish {branch} lease absent")]);

    // The evidence the task asks to record (shown with --nocapture).
    println!(
        "evidence: {}",
        json!({
            "task": r.task, "result": r.original.result_id, "attempt": r.original.attempt_id,
            "head": oid('a'), "decision_repeat_ms": repeat,
            "announcements": announced.len(), "recovered_after_ms": r.h.clock() - rejected_at,
            "before": {"run": first.id, "outcome": first.outcome, "work.read": "rejected"},
            "after": {"run": second.id, "outcome": second.outcome, "work.read": "completed",
                "branch.publish": publish_effect, "operation": publication.operation,
                "operation_status": publication.status},
            "protected_publications": dispatched.len(), "pushes": r.pushes().len(),
        })
    );
    r.driver.stop().await.unwrap();
}

/// A result superseded while its recovery is under way never publishes: the
/// original's admitted publication is refused when it runs, and only the
/// replacement's own announcement publishes, under the replacement's identity.
#[tokio::test]
async fn a_result_superseded_during_recovery_never_publishes_on_its_replacements_authority() {
    let r = recovery().await;
    let repeat = aq_role_settings::delivery::DeliveryLimits::default().decision_repeat_ms as i64;
    // The report that supersedes the original, recorded later by the same
    // attempt with another head (c…).
    let replacement = Pending {
        result_id: Uuid::new_v4(),
        ..r.original
    };
    let retained = identity(r.task, &replacement, &oid('c'));
    r.h.seed_publication_result(&retained).await;
    let first = r.rejected_first_read().await;

    // The service is back and the timer announces the original again; its
    // run admits a publication of the original result.
    *r.h.routing.unavailable.lock().unwrap() = false;
    r.h.later(repeat);
    for _ in 0..40 {
        r.driver.quantum().await.unwrap();
        if !r.publications().await.is_empty() {
            break;
        }
    }
    let admitted = r.publications().await;
    assert_eq!(admitted.len(), 1);
    assert_eq!(admitted[0].status, "running");
    let original = r.names(&r.original);
    assert_eq!(
        named(&admitted[0].request["result_ready"], &original),
        original
    );
    assert!(r.pushes().is_empty());

    // Before the publication runs, the superseding report is recorded.
    {
        let mut latest = r.h.port.latest.lock().unwrap();
        let latest = latest.get_mut(&r.task).unwrap();
        latest.result_id = replacement.result_id;
        latest.head = oid('c');
    }
    (r.h.port.known.lock().unwrap()).insert((r.task, replacement.result_id));
    *r.h.port.pending.lock().unwrap() = vec![replacement];
    let runs = r
        .until("the replacement is delivered", |runs| {
            runs.iter()
                .any(|run| run.outcome.as_deref() == Some("delivered"))
        })
        .await;
    for _ in 0..3 {
        r.driver.quantum().await.unwrap();
    }
    assert_eq!(r.runs().await.len(), 3, "{runs:?}");

    let publications = r.publications().await;
    assert_eq!(publications.len(), 2, "{publications:?}");
    // Both were admitted at the same clock: tell them apart by operation.
    let (stale, own): (Vec<_>, Vec<_>) =
        (publications.iter()).partition(|p| p.operation == admitted[0].operation);
    let (stale, own) = (stale[0], own[0]);
    // The original's publication is refused as stale; nothing was pushed for it.
    assert_eq!(stale.status, "refused");
    assert_eq!(stale.output, Some(json!({"reason": "no_branch"})));
    assert!(r.dispatched(r.original.result_id).await.is_empty());
    // The replacement publishes its own head, on its own announcement's run.
    let ids = r.names(&replacement);
    assert_eq!(own.status, "published");
    assert_eq!(named(&own.request["result_ready"], &ids), ids);
    assert_eq!(own.request["result_head"], oid('c'));
    assert_eq!(r.dispatched(replacement.result_id).await, [own.operation]);
    assert_eq!(r.pushes().len(), 1);
    // Each publication's request names the result of the event that started its run.
    let announced = r.announced().await;
    for publication in &publications {
        let (ready, _) = announced
            .iter()
            .find(|(_, runs)| runs == &json!([publication.run]))
            .unwrap();
        let names = &publication.request["result_ready"];
        assert_eq!(named(ready, names), *names);
    }
    // The original was announced twice (once rejected), the replacement once.
    let of = |ids: &Value| {
        let of = announced
            .iter()
            .filter(|(ready, _)| named(ready, ids) == *ids);
        of.count()
    };
    assert_eq!((of(&original), of(&ids)), (2, 1), "{announced:?}");
    let delivered = runs
        .iter()
        .filter(|run| run.outcome.as_deref() == Some("delivered"));
    assert_eq!(delivered.map(|run| &run.id).collect::<Vec<_>>(), [&own.run]);
    assert_ne!(own.run, first.id);
    r.driver.stop().await.unwrap();
}

/// Before this fix, a transient refusal could finish the run with only the
/// engine's redacted receipt. Keep the host's reason through that terminal
/// transition, in addition to the warning.
#[tokio::test]
async fn a_rejected_delivery_read_keeps_a_classified_host_receipt() {
    const REFUSED: &str = "playbook host refused a dispatched command";
    let (log, _trace) = LogWriter::capture();
    let r = recovery().await;
    let repeat = aq_role_settings::delivery::DeliveryLimits::default().decision_repeat_ms as i64;
    let first = r.rejected_first_read().await;
    let detail = r
        .driver
        .inspect_run_timeline(r.h.f.actor, first.id.clone(), Default::default())
        .await
        .unwrap();
    let read = detail
        .effects
        .items
        .iter()
        .find(|e| e.command == "work.read")
        .unwrap();
    assert_eq!(read.status, "rejected");
    assert_eq!(read.rejection.as_ref().unwrap().code, "capacity_exhausted");
    let receipt = |kind| {
        detail
            .receipts
            .items
            .iter()
            .find(|item| item.kind == kind && item.operation.as_deref() == Some(read.id.as_str()))
            .unwrap()
    };
    let dispatched = receipt("dispatch");
    let rejected = receipt("operation_rejected");
    assert_eq!(dispatched.at_ms, rejected.at_ms);
    let (operation, host) = r.refused_read(&first.id, &read.id).await;
    assert_eq!(host["cause"]["code"], "capacity_exhausted");
    // What an agent's playbook.run.show of this run carries (task 8b2822d4).
    let cause = r.driver.run_cause(&first.id).await.unwrap().unwrap();
    assert_eq!(
        (&*cause.step, &*cause.command, &*cause.status),
        (read.step.as_str(), "work.read", "rejected")
    );
    assert_eq!(
        (&*cause.class, &*cause.code),
        ("unavailable", "capacity_exhausted")
    );
    assert!(host["received_ms"].as_i64().unwrap() < read.deadline_at_ms.unwrap());
    println!(
        "refusal run={} intent={} effect={operation}",
        first.id, read.id
    );

    let refused = log.lines(REFUSED);
    assert_eq!(refused.len(), 1, "{refused:?}");
    let line = &refused[0];
    assert!(
        line.starts_with(" WARN") || line.starts_with("WARN"),
        "{line}"
    );
    for expected in [
        "command=work.read".to_string(),
        format!("intent={}", read.id),
        format!("run={}", first.id),
        "rejected".into(),
        "host_adapter".into(),
        "unavailable".into(),
        "capacity_exhausted".into(),
        "received_ms=".into(),
        "remaining_at_receipt_ms=".into(),
        "answered_ms=".into(),
    ] {
        assert!(line.contains(&expected), "{expected} not in {line}");
    }
    // Nothing of the task, its result or the host's reason text.
    let p = &r.original;
    for private in [
        r.task.to_string(),
        p.result_id.to_string(),
        p.attempt_id.to_string(),
        p.project_id.to_string(),
        oid('a'),
        "playbook_capacity_exhausted".into(),
    ] {
        assert!(!line.contains(&private), "{private} in {line}");
    }

    // The ordinary path: once the service is back, the timer's next run
    // reads through the same adapter, which records its usual receipt.
    *r.h.routing.unavailable.lock().unwrap() = false;
    r.h.later(repeat);
    let runs = r
        .until("the recovery run delivers", |runs| {
            runs.iter()
                .any(|run| run.outcome.as_deref() == Some("delivered"))
        })
        .await;
    let second = runs.iter().find(|run| run.id != first.id).unwrap();
    let effects = r.effects(&second.id).await;
    let read = effects.iter().find(|e| e.command == "work.read").unwrap();
    assert_eq!(read.status, "completed");
    assert_eq!(r.effect_rows(&read.id).await, ["observed"]);
    // Still exactly the one line: success, admission and publication log no refusal.
    assert_eq!(log.lines(REFUSED).len(), 1);
    assert!(log.lines("playbook host could not settle").is_empty());
    assert!(log.lines(&second.id).iter().all(|l| !l.contains(REFUSED)));
    r.driver.stop().await.unwrap();
}

/// Task 8b2822d4. In production the engine checked a `work.read`'s deadline,
/// then committed its dispatch, and the host received the read up to 5.9 s
/// after its 10 s deadline. The host refused it (`deadline_expired_at_host`)
/// although it answered in 125-230 ms, and two such runs held the result as
/// `delivery_read_failed`. Here the engine's dispatch commit is held at a
/// fence while the clock passes the deadline, as the slow commit did. The
/// host still reads, its time counted from the handoff, and the run delivers.
/// Nothing counts as a closed read, and no hold or refusal is recorded.
#[tokio::test]
async fn a_read_handed_over_after_its_deadline_still_answers_its_run() {
    const LATE: &str =
        "playbook host read an observation the engine handed over after its deadline";
    let (log, _trace) = LogWriter::capture();
    let r = recovery().await;
    let pool = r.h.pool().await;
    sqlx::raw_sql(
        "CREATE FUNCTION pause_read_dispatch() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.kind='receipts' AND NEW.public_value->>'kind'='dispatch'
              AND NEW.public_value->>'step'='read' THEN
              PERFORM pg_advisory_xact_lock(734, 1);
           END IF;
           RETURN NEW;
         END $$;
         CREATE TRIGGER pause_read_dispatch BEFORE INSERT ON aq_playbooks.inspection_rows
         FOR EACH ROW EXECUTE FUNCTION pause_read_dispatch();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut fence = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(734, 1)")
        .execute(&mut *fence)
        .await
        .unwrap();
    let wait_for_dispatch_commit = async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory'
             AND classid=734 AND objid=1 AND objsubid=2 AND NOT granted)",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        {}
    };
    let drive = r.until("the late read's run delivers", |runs| {
        runs.iter()
            .any(|run| run.status == "completed" && run.outcome.is_some())
    });
    tokio::pin!(drive);
    tokio::select! {
        runs = &mut drive => panic!("the read did not reach the dispatch commit fence: {runs:?}"),
        () = wait_for_dispatch_commit => r.h.later(10_001),
    }
    fence.commit().await.unwrap();
    let runs = drive.await;
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].outcome.as_deref(), Some("delivered"), "{runs:?}");
    let run = &runs[0].id;
    let detail = r
        .driver
        .inspect_run_timeline(r.h.f.actor, run.clone(), Default::default())
        .await
        .unwrap();
    let read = (detail.effects.items.iter())
        .find(|e| e.command == "work.read")
        .unwrap();
    assert_eq!(read.status, "completed");
    assert!(read.rejection.is_none(), "{read:?}");
    assert_eq!(r.effect_rows(&read.id).await, ["observed"]);
    let deadline = read.deadline_at_ms.unwrap();
    let of_read = |kind: &str| {
        let items = detail.receipts.items.iter();
        items
            .filter(|item| item.kind == kind && item.operation.as_deref() == Some(read.id.as_str()))
            .map(|item| item.at_ms)
            .collect::<Vec<_>>()
    };
    // The engine dispatched in time; the host received the read after its deadline.
    let dispatched = of_read("dispatch");
    assert_eq!(dispatched.len(), 1);
    assert!(dispatched[0] < deadline, "{dispatched:?} {deadline}");
    assert!(of_read("operation_rejected").is_empty());
    assert!(of_read("command_deadline_expired").is_empty());
    let late = log.lines(LATE);
    assert_eq!(late.len(), 1, "{late:?}");
    let line = &late[0];
    for expected in [
        "command=work.read".to_string(),
        format!("intent={}", read.id),
        format!("run={run}"),
        format!("deadline_at_ms={deadline}"),
    ] {
        assert!(line.contains(&expected), "{expected} not in {line}");
    }
    let field = |name: &str| -> i64 {
        let at = line.find(&format!("{name}=")).unwrap() + name.len() + 1;
        let digits: String = line[at..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().unwrap()
    };
    assert!(field("received_ms") >= deadline, "{line}");
    assert_eq!(field("late_ms"), field("received_ms") - deadline);
    // Not a host timeout: no refusal, no closed read, no hold.
    assert!(
        log.lines("playbook host refused a dispatched command")
            .is_empty()
    );
    assert!(log.lines("without an answer").is_empty());
    let closed: i32 = sqlx::query_scalar(
        "SELECT COALESCE((SELECT read_closed_runs FROM delivery_tasks WHERE task_id=$1),0)",
    )
    .bind(r.task)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(closed, 0);
    let held: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM delivery_decisions WHERE task_id=$1 AND decision='held'",
    )
    .bind(r.task)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(held, 0);
    let publications = r.publications().await;
    assert_eq!(publications.len(), 1, "{publications:?}");
    assert_eq!(&publications[0].run, run);
    assert_eq!(r.driver.run_cause(run).await.unwrap(), None);
    println!("late handoff run={run} intent={} answered", read.id);
    r.driver.stop().await.unwrap();
}

#[tokio::test]
async fn delivery_recovery_retires_a_read_whose_retained_refusal_reply_was_lost() {
    let r = recovery().await;
    *r.h.routing.unavailable.lock().unwrap() = true;
    r.driver.test_lose_next_host_reply("work.read");
    let runs = r
        .until("the refused read is retired by recovery", |runs| {
            runs.len() == 1 && runs[0].status == "cancelled"
        })
        .await;
    let run = &runs[0].id;
    let effects = r.effects(run).await;
    assert_eq!(effects.len(), 1);
    let read = &effects[0];
    assert_eq!(read.command, "work.read");
    assert_eq!(read.status, "rejected");
    assert_eq!(read.rejection.as_ref().unwrap().code, "capacity_exhausted");
    assert_eq!(r.effect_rows(&read.id).await, ["refused"]);
    assert!(r.h.clock() < read.deadline_at_ms.unwrap());
    assert!(r.publications().await.is_empty());
    r.driver.stop().await.unwrap();
}

#[tokio::test]
async fn delivery_recovery_keeps_the_refusal_cause_when_the_bridge_cannot_write_it() {
    let r = recovery().await;
    *r.h.routing.unavailable.lock().unwrap() = true;
    sqlx::query(
        "ALTER TABLE playbook_effects ADD CONSTRAINT refuse_read_receipt
         CHECK (command_name <> 'work.read' OR status <> 'refused') NOT VALID",
    )
    .execute(&r.h.pool().await)
    .await
    .unwrap();
    let blocked = r
        .until("the unrecorded refusal awaits recovery", |runs| {
            runs.len() == 1 && runs[0].status == "blocked"
        })
        .await;
    let run = &blocked[0].id;
    let read = &r.effects(run).await[0];
    assert_eq!(read.status, "unknown");
    assert!(r.effect_rows(&read.id).await.is_empty());

    r.h.later(10_001);
    r.until("recovery closes the expired read", |runs| {
        runs.len() == 1 && runs[0].status == "cancelled"
    })
    .await;
    let effects = r.effects(run).await;
    assert_eq!(effects[0].id, read.id);
    assert_eq!(effects[0].status, "rejected");
    assert_eq!(
        effects[0].rejection.as_ref().unwrap().code,
        "capacity_exhausted"
    );
    assert_eq!(r.effect_rows(&read.id).await, ["expired"]);
    assert!(r.publications().await.is_empty());
    r.driver.stop().await.unwrap();
}
