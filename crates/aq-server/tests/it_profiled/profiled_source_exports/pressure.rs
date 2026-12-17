//! Pending source exports under project pressure (2026-12-07), against a
//! protocol-faithful private Git peer: `artifact.export` is idempotent per
//! operation ID (performed once, then its journaled result is returned),
//! `operation.show` reads the journal and `retention.inspect` the transfer.
use super::observation;
use crate::common::{
    self,
    source_exports::{setup, synthetic_fact},
};
use aq_admission::Digest;
use aq_history_caps::source_exports::pressure::{Source, in_flight};
use aq_server::{
    error::AppError,
    profiled_execution::source_exports::{self, Request, Reservation},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::Semaphore,
};
use tower::ServiceExt;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Script {
    /// The connection closes before Git journals anything (once).
    DropBeforeAccept,
    /// Git performs and journals the export, then the connection closes (once).
    DropAfterAccept,
    /// The export reply waits for `resume` (once): a slow export.
    Hold,
    /// The repository binding moved past the operation's generation.
    BindingChanged,
    /// Git journaled an intent whose outcome it cannot determine.
    Indeterminate,
}

#[derive(Default)]
struct Journal {
    /// Operation ID: its result and how many times Git performed it.
    exports: BTreeMap<String, (Value, u32)>,
    scripts: BTreeMap<String, Script>,
    requests: Vec<(String, String)>,
}

struct Peer {
    journal: Arc<Mutex<Journal>>,
    entered: Arc<Semaphore>,
    resume: Arc<Semaphore>,
}

impl Peer {
    fn start(dir: &Path, identity: &str) -> Self {
        let root = dir.join("git");
        std::fs::create_dir_all(root.join("artifacts")).unwrap();
        let producer = Uuid::new_v4();
        let format = json!({"format_version":1,"installation_id":producer});
        std::fs::write(root.join("format.json"), format.to_string()).unwrap();
        let listener = UnixListener::bind(dir.join("absent.sock")).unwrap();
        let peer = Self {
            journal: Default::default(),
            entered: Arc::new(Semaphore::new(0)),
            resume: Arc::new(Semaphore::new(0)),
        };
        let (journal, entered, resume) = (
            peer.journal.clone(),
            peer.entered.clone(),
            peer.resume.clone(),
        );
        let identity = identity.to_owned();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let connection = Connection {
                    journal: journal.clone(),
                    entered: entered.clone(),
                    resume: resume.clone(),
                    root: root.clone(),
                    identity: identity.clone(),
                    producer,
                };
                tokio::spawn(connection.serve(stream));
            }
        });
        peer
    }
    fn script(&self, operation: Uuid, script: Script) {
        let mut journal = self.journal.lock().unwrap();
        journal.scripts.insert(operation.to_string(), script);
    }
    fn performed(&self, operation: Uuid) -> u32 {
        let journal = self.journal.lock().unwrap();
        journal
            .exports
            .get(&operation.to_string())
            .map_or(0, |e| e.1)
    }
    fn exports_requested(&self, operation: Uuid) -> usize {
        let journal = self.journal.lock().unwrap();
        let id = operation.to_string();
        let requested = journal.requests.iter();
        requested
            .filter(|(op, target)| op == "artifact.export" && *target == id)
            .count()
    }
}

struct Connection {
    journal: Arc<Mutex<Journal>>,
    entered: Arc<Semaphore>,
    resume: Arc<Semaphore>,
    root: std::path::PathBuf,
    identity: String,
    producer: Uuid,
}

impl Connection {
    fn script(&self, id: &str, once: bool) -> Option<Script> {
        let mut journal = self.journal.lock().unwrap();
        let script = journal.scripts.get(id).copied();
        let one_shot = matches!(
            script,
            Some(Script::DropBeforeAccept | Script::DropAfterAccept | Script::Hold)
        );
        if once && one_shot {
            journal.scripts.remove(id);
        }
        script
    }
    /// Performs the export once per operation ID; a replay returns the journal.
    fn export(&self, r: &Value, id: &str) -> Value {
        let mut journal = self.journal.lock().unwrap();
        if let Some((result, _)) = journal.exports.get(id) {
            return result.clone();
        }
        let dir = self.root.join("artifacts").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let bundle = format!("synthetic bundle of {}", r["params"]["base"]["hex"]);
        let p = &r["params"];
        let manifest = json!({"format_version":1,"repository_id":r["repository_id"],"repository_identity":self.identity,"binding_generation":r["expected_binding_generation"],"transfer_id":id,"object_format":"sha1","base":p["base"],"source":p["source"],"prerequisites":[],"bundle_size":bundle.len(),"bundle_sha256":Digest::of(bundle.as_bytes()),"producer_installation_id":self.producer,"reference_only":false,"caller_correlation":p["caller_correlation"]});
        std::fs::write(dir.join("objects.bundle"), &bundle).unwrap();
        let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        std::fs::write(dir.join("manifest.json"), bytes).unwrap();
        let result = json!({"artifact_handle":id,"retention_handle":id,"manifest":manifest});
        journal.exports.insert(id.to_owned(), (result.clone(), 1));
        result
    }
    fn retention(&self, r: &Value) -> Value {
        let id = r["params"]["handle_id"].as_str().unwrap();
        let journal = self.journal.lock().unwrap();
        let hex = journal.exports[id].0["manifest"]["base"]["hex"].clone();
        json!({"version":1,"id":id,"repository_id":r["repository_id"],"binding_generation":r["expected_binding_generation"],"generation":1,"resource":"transfer","refs":[{"name":format!("refs/aq-git/transfers/{id}"),"oid":hex}],"state":"active","dependencies":[],"release_operation":null,"release_reason":null})
    }
    fn show(&self, id: &str) -> Result<Value, &'static str> {
        let record = |status: &str, phase: &str| json!({"version":1,"id":id,"status":status,"phase":phase,"error":null,"generation":1,"payload":{"operation":"artifact.export"}});
        match self.script(id, false) {
            Some(Script::BindingChanged) => return Err("binding_conflict"),
            Some(Script::Indeterminate) => return Ok(record("pending", "indeterminate")),
            _ => {}
        }
        let journal = self.journal.lock().unwrap();
        match journal.exports.get(id) {
            Some(_) => Ok(record("complete", "complete")),
            None => Err("operation_not_found"),
        }
    }
    async fn serve(self, stream: UnixStream) {
        let mut reader = BufReader::new(stream);
        let mut line = vec![];
        reader.read_until(b'\n', &mut line).await.unwrap();
        let r: Value = serde_json::from_slice(&line).unwrap();
        let operation = r["operation"].as_str().unwrap().to_owned();
        let target = match operation.as_str() {
            "artifact.export" => r["operation_id"].as_str(),
            "operation.show" => r["params"]["target_operation_id"].as_str(),
            _ => r["params"]["handle_id"].as_str(),
        };
        let id = target.unwrap().to_owned();
        let request = (operation.clone(), id.clone());
        self.journal.lock().unwrap().requests.push(request);
        let reply = match operation.as_str() {
            "artifact.export" => {
                let script = self.script(&id, true);
                if script == Some(Script::DropBeforeAccept) {
                    return;
                }
                let result = self.export(&r, &id);
                if script == Some(Script::DropAfterAccept) {
                    return;
                }
                if script == Some(Script::Hold) {
                    self.entered.add_permits(1);
                    self.resume.acquire().await.unwrap().forget();
                }
                Ok(result)
            }
            "retention.inspect" => Ok(self.retention(&r)),
            "operation.show" => self.show(&id),
            other => panic!("unexpected private Git operation {other}"),
        };
        let mut reply = match reply {
            Ok(result) => {
                json!({"protocol_version":1,"request_id":r["request_id"],"ok":true,"result":result})
            }
            Err(code) => {
                json!({"protocol_version":1,"request_id":r["request_id"],"ok":false,"error":{"code":code}})
            }
        };
        if let Some(op) = r.get("operation_id") {
            reply["operation_id"] = op.clone();
        }
        let mut bytes = serde_json::to_vec(&reply).unwrap();
        bytes.push(b'\n');
        // A cancelled caller has closed its end; the journal stands.
        let _ = reader.into_inner().write_all(&bytes).await;
    }
}

async fn owner(state: &aq_server::AppState, method: &str, path: &str) -> (u16, Value) {
    let response = aq_server::build_admin_router(state.clone())
        .oneshot(
            axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
fn reconcile_path(request: &Request) -> String {
    format!(
        "/api/projects/{}/source-exports/{}/reconcile",
        request.project_id, request.operation_id
    )
}
async fn reconcile(state: &aq_server::AppState, request: &Request) -> Value {
    let (status, body) = owner(state, "POST", &reconcile_path(request)).await;
    assert_eq!(status, 200, "{body}");
    body
}
async fn show(state: &aq_server::AppState, request: &Request) -> Value {
    let path = format!("/api/projects/{}/source-exports", request.project_id);
    let (status, body) = owner(state, "GET", &path).await;
    assert_eq!(status, 200, "{body}");
    body
}
fn listed<'a>(view: &'a Value, request: &Request) -> &'a Value {
    let operations = view["operations"].as_array().unwrap();
    let id = json!(request.operation_id);
    operations
        .iter()
        .find(|o| o["operation_id"] == id)
        .unwrap_or_else(|| panic!("{view}"))
}
async fn stored(pool: &sqlx::PgPool, request: &Request) -> (String, i64) {
    sqlx::query_as("SELECT state,charged_bytes FROM profiled_source_exports WHERE operation_id=$1")
        .bind(request.operation_id)
        .fetch_one(pool)
        .await
        .unwrap()
}
fn another(request: &Request) -> Request {
    let mut next = request.clone();
    next.operation_id = Uuid::new_v4();
    next
}
async fn roomy(pool: &sqlx::PgPool) {
    let mut conn = pool.acquire().await.unwrap();
    let (limits, _) = aq_role_settings::source_retention_limits(&mut conn)
        .await
        .unwrap();
    common::set_source_limits(pool, 67_108_864, limits.max_bundle_bytes).await;
}

#[tokio::test]
async fn a_live_owner_of_the_same_source_and_a_busy_bulk_slot_prevent_another_reservation() {
    let (f, request, _dir) = setup().await;
    let pool = f.db.pool().await;
    roomy(&pool).await;
    let owner = source_exports::orphans::own_operation(&f.state, request.operation_id)
        .await
        .unwrap();
    source_exports::reserve(&f.state, request.clone())
        .await
        .unwrap();
    let same = another(&request);
    let refused = source_exports::reserve(&f.state, same.clone()).await.err();
    assert!(
        matches!(&refused, Some(AppError::Conflict(m))
            if m.contains("same source is in flight") && m.contains(&request.operation_id.to_string())),
        "{refused:?}"
    );
    let mut conn = pool.acquire().await.unwrap();
    let source = |project, generation, base: &'static str| Source {
        project,
        repository: request.repository_id,
        binding_generation: generation,
        base,
    };
    let base: &'static str = request.base.hex.clone().leak();
    let (project, generation) = (request.project_id, request.binding_generation);
    let exact = source(project, generation, base);
    assert_eq!(
        in_flight(&mut conn, &exact, same.operation_id)
            .await
            .unwrap(),
        Some(request.operation_id)
    );
    for (other, label) in [
        (
            source(project, generation, "c".repeat(40).leak()),
            "distinct source revision",
        ),
        (source(project, generation + 1, base), "changed binding"),
        (
            source(Uuid::new_v4(), generation, base),
            "unrelated project",
        ),
    ] {
        let found = in_flight(&mut conn, &other, same.operation_id).await;
        assert_eq!(found.unwrap(), None, "{label}");
    }
    let itself = in_flight(&mut conn, &exact, request.operation_id).await;
    assert_eq!(itself.unwrap(), None);
    // A finished or crashed owner holds no lock: the source is no longer in flight.
    owner.rollback().await.unwrap();
    let found = in_flight(&mut conn, &exact, same.operation_id).await;
    assert_eq!(found.unwrap(), None);
    assert!(matches!(
        source_exports::reserve(&f.state, same.clone()).await,
        Ok(Reservation::Pending(_))
    ));

    let runtime = f.state.source_retention.clone().unwrap();
    let permit = runtime.bulk().try_acquire().unwrap();
    let busy = another(&request);
    assert!(matches!(
        source_exports::reserve(&f.state, busy.clone()).await,
        Err(AppError::SourceObservation(
            aq_role_settings::refusals::SourceFailure::ExportCapacityBusy
        ))
    ));
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM profiled_source_exports WHERE operation_id=$1")
            .bind(busy.operation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows, 0, "no reservation while the export cannot start");
    // An existing reservation still replays under its own identity.
    assert!(matches!(
        source_exports::reserve(&f.state, same).await,
        Ok(Reservation::Pending(_))
    ));
    drop(permit);
}

#[tokio::test]
async fn reconciliation_replays_one_exact_operation_through_disconnects_slow_export_and_crash() {
    let (f, request, dir) = setup().await;
    let pool = f.db.pool().await;
    roomy(&pool).await;
    let peer = Peer::start(dir.path(), &request.logical_identity);
    let operations: Vec<Request> = (0..3).map(|_| another(&request)).collect();
    for r in &operations {
        source_exports::reserve(&f.state, r.clone()).await.unwrap();
    }
    let charged = stored(&pool, &operations[0]).await.1;
    let state = &f.state;

    // Disconnect before Git accepted: nothing is journaled and nothing released.
    let before = &operations[0];
    peer.script(before.operation_id, Script::DropBeforeAccept);
    let kept = reconcile(state, before).await;
    assert_eq!(kept["outcome"], "preserved_export_pending", "{kept}");
    assert_eq!(kept["git"]["status"], "not_journaled");
    assert_eq!(stored(&pool, before).await, ("pending".into(), charged));
    assert_eq!(peer.performed(before.operation_id), 0);
    let done = reconcile(state, before).await;
    assert_eq!(done["outcome"], "verified", "{done}");
    assert_eq!(peer.performed(before.operation_id), 1);

    // Disconnect after Git accepted: the replay returns the journaled export.
    let after = &operations[1];
    peer.script(after.operation_id, Script::DropAfterAccept);
    let kept = reconcile(state, after).await;
    assert_eq!(kept["outcome"], "preserved_export_pending", "{kept}");
    assert_eq!(stored(&pool, after).await.0, "pending");
    let view = show(state, after).await;
    let listed_after = listed(&view, after);
    assert_eq!(listed_after["git"]["status"], "complete", "{view}");
    assert_eq!(listed_after["action"], "reconcile");
    let done = reconcile(state, after).await;
    assert_eq!(done["outcome"], "verified", "{done}");
    assert_eq!(peer.performed(after.operation_id), 1, "no second export");
    assert_eq!(peer.exports_requested(after.operation_id), 2);

    // A slow export: a concurrent reconciler and a producer of the same source
    // leave it alone and reserve nothing.
    let slow = &operations[2];
    peer.script(slow.operation_id, Script::Hold);
    let first = tokio::spawn({
        let (state, path) = (state.clone(), reconcile_path(slow));
        async move { owner(&state, "POST", &path).await }
    });
    peer.entered.acquire().await.unwrap().forget();
    let concurrent = reconcile(state, slow).await;
    assert_eq!(
        concurrent["outcome"], "preserved_live_owner",
        "{concurrent}"
    );
    let view = show(state, slow).await;
    let listed_slow = listed(&view, slow);
    assert_eq!(listed_slow["live_owner"], true, "{view}");
    assert_eq!(listed_slow["action"], "wait_for_live_owner");
    let producer = another(&request);
    assert!(
        source_exports::reserve(state, producer.clone())
            .await
            .is_err()
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM profiled_source_exports WHERE operation_id=$1")
            .bind(producer.operation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows, 0);

    // The reconciler crashes mid-export: its owner lock goes with its transaction.
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    peer.resume.add_permits(1);
    let done = loop {
        let outcome = reconcile(state, slow).await;
        if outcome["outcome"] != "preserved_live_owner" {
            break outcome;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert_eq!(done["outcome"], "verified", "{done}");
    assert_eq!(peer.performed(slow.operation_id), 1, "no second export");

    let states: Vec<(String, i64)> = sqlx::query_as(
        "SELECT state,count(*) FROM profiled_source_exports WHERE operation_id=ANY($1) GROUP BY state",
    )
    .bind(operations.iter().map(|r| r.operation_id).collect::<Vec<_>>())
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(states, vec![("verified".into(), 3)]);
}

#[tokio::test]
async fn unobservable_uncertain_changed_binding_and_linked_operations_are_preserved() {
    let (f, request, dir) = setup().await;
    let pool = f.db.pool().await;
    roomy(&pool).await;
    let state = &f.state;
    source_exports::reserve(state, request.clone())
        .await
        .unwrap();
    let charged = stored(&pool, &request).await.1;

    // Git cannot be reached: nothing is dispatched or released.
    let kept = reconcile(state, &request).await;
    assert_eq!(
        (&kept["outcome"], &kept["git"]["status"]),
        (&json!("preserved"), &json!("unavailable")),
        "{kept}"
    );
    assert_eq!(
        listed(&show(state, &request).await, &request)["action"],
        "observe_git"
    );

    let peer = Peer::start(dir.path(), &request.logical_identity);
    for (script, status, action) in [
        (Script::Indeterminate, "pending", "preserve_uncertain"),
        (
            Script::BindingChanged,
            "binding_changed",
            "preserve_binding_changed",
        ),
    ] {
        peer.script(request.operation_id, script);
        let kept = reconcile(state, &request).await;
        assert_eq!(kept["outcome"], "preserved", "{kept}");
        assert_eq!(kept["git"]["status"], status, "{kept}");
        let view = show(state, &request).await;
        assert_eq!(listed(&view, &request)["action"], action, "{view}");
    }
    assert_eq!(peer.exports_requested(request.operation_id), 0);
    assert_eq!(stored(&pool, &request).await, ("pending".into(), charged));

    // The active launch's linked export is never touched.
    let linked = another(&request);
    let Reservation::Pending(token) = source_exports::reserve(state, linked.clone())
        .await
        .unwrap()
    else {
        panic!()
    };
    let fact = synthetic_fact(&token);
    source_exports::finalize(state, &token, &fact)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    source_exports::link_locked(
        state,
        &mut tx,
        &f.profiled.offer.binding.session,
        source_exports::LinkEvidence::new(&token, &fact, &observation(&token, &fact)),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let kept = reconcile(state, &linked).await;
    assert_eq!(
        (&kept["outcome"], &kept["state"]),
        (&json!("preserved_linked"), &json!("verified")),
        "{kept}"
    );
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT holds_task FROM execution_attempts WHERE attempt_id=$1"
        )
        .bind(f.profiled.offer.binding.attempt_id)
        .fetch_one(&pool)
        .await
        .unwrap()
    );
    let unknown = another(&request);
    assert_eq!(owner(state, "POST", &reconcile_path(&unknown)).await.0, 404);
}

// Use the production release transition with its operation and staging locks.
async fn release(state: &aq_server::AppState, request: &Request) {
    let mut tx = source_exports::orphans::own_operation(state, request.operation_id)
        .await
        .unwrap();
    aq_history_caps::source_exports::lock_staging(&mut tx)
        .await
        .unwrap();
    assert!(
        aq_history_caps::source_exports::orphans::release_owned(
            &mut tx,
            request.operation_id,
            request.project_id,
            common::profiled::NOW as i64,
            "test-failed-export",
        )
        .await
        .unwrap()
    );
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn released_failures_do_not_fill_project_quota_or_diagnostics() {
    let (f, request, _dir) = setup().await;
    let pool = f.db.pool().await;
    roomy(&pool).await;
    // Sixteen unreleased 4 MiB metadata reservations exceed the 64 MiB cap.
    // All creation, release and diagnostic times stay fixed: no aging or sleeps.
    for _ in 0..32 {
        let failed = another(&request);
        assert!(matches!(
            source_exports::reserve(&f.state, failed.clone())
                .await
                .unwrap(),
            Reservation::Pending(_)
        ));
        release(&f.state, &failed).await;
        let mut conn = pool.acquire().await.unwrap();
        let usage = aq_history_caps::usage(
            &mut conn,
            aq_history_caps::Kind::SourceExports,
            Some(request.project_id),
            common::profiled::NOW,
        )
        .await
        .unwrap();
        assert_eq!(usage, aq_history_caps::Usage::default());
    }
    let view = show(&f.state, &request).await;
    assert_eq!(view["source_exports"]["rows"], 0);
    assert_eq!(view["source_exports"]["metadata_bytes"], 0);
    assert_eq!(view["source_exports"]["pending_metadata_bytes"], 0);
    assert_eq!(view["settled_operations"].as_array().unwrap().len(), 32);
    assert!(
        view["holds"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["kind"] != "source_exports")
    );
    assert!(matches!(
        source_exports::reserve(&f.state, request).await.unwrap(),
        Reservation::Pending(_)
    ));
}

#[tokio::test]
async fn live_and_verified_exports_keep_their_metadata_charges() {
    let (f, request, _dir) = setup().await;
    let pool = f.db.pool().await;
    roomy(&pool).await;
    let verified = another(&request);
    let Reservation::Pending(token) = source_exports::reserve(&f.state, verified.clone())
        .await
        .unwrap()
    else {
        panic!("expected reservation")
    };
    source_exports::finalize(&f.state, &token, &synthetic_fact(&token))
        .await
        .unwrap();
    source_exports::reserve(&f.state, request.clone())
        .await
        .unwrap();
    let expected: i64 = sqlx::query_scalar(
        "SELECT sum(octet_length(request_bytes)+COALESCE(octet_length(verified_bytes),4194304))::BIGINT FROM profiled_source_exports",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let view = show(&f.state, &request).await;
    assert_eq!(view["source_exports"]["rows"], 2);
    assert_eq!(view["source_exports"]["metadata_bytes"], expected);
    let pending_bytes = view["source_exports"]["pending_metadata_bytes"]
        .as_i64()
        .unwrap();
    assert!(pending_bytes > 4_194_304);
    assert!(expected > pending_bytes);
    release(&f.state, &request).await;
    let view = show(&f.state, &request).await;
    assert_eq!(view["source_exports"]["rows"], 1);
    assert_eq!(
        view["source_exports"]["metadata_bytes"],
        expected - pending_bytes
    );
    // Releasing a verified export that never acquired a launch link also frees quota.
    release(&f.state, &verified).await;
    let view = show(&f.state, &request).await;
    assert_eq!(view["source_exports"]["rows"], 0);
    assert_eq!(view["source_exports"]["metadata_bytes"], 0);
}
