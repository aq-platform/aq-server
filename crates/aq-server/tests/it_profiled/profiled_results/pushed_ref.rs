//! Spec 0016 §5.1: a result report names the
//! task branch the node pushed and its commit. The server records it only
//! when central aq-git's `ref.show` has the attempt's task ref at that commit;
//! the ref is the record of the result, so its source is retained.
use super::{Fixture, ProfiledExecutionSpec, ResultReport, context, prepare, results};
use aq_delivery::git_grant::{Pushed, PushedRef};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// A synthetic aq-git that answers `ref.show` with `head` for `task_ref`
/// (and nothing for any other ref), or with the aq-git `error` object while
/// one is set, and counts its calls.
fn ref_show_peer(
    socket: std::path::PathBuf,
    task_ref: String,
    head: Arc<Mutex<Option<String>>>,
    retention: Arc<Mutex<Option<Value>>>,
    generation: Arc<Mutex<Option<u64>>>,
    error: Arc<Mutex<Option<Value>>>,
) -> Arc<Mutex<usize>> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let calls = Arc::new(Mutex::new(0));
    let (listener, counted) = (
        tokio::net::UnixListener::bind(socket).unwrap(),
        calls.clone(),
    );
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = tokio::io::BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let refused = (request["operation"] == "ref.show")
                .then(|| error.lock().unwrap().clone())
                .flatten();
            if let Some(error) = refused {
                *counted.lock().unwrap() += 1;
                let reply = json!({"protocol_version": 1, "request_id": request["request_id"],
                    "ok": false, "error": error});
                let mut bytes = serde_json::to_vec(&reply).unwrap();
                bytes.push(b'\n');
                reader.get_mut().write_all(&bytes).await.unwrap();
                continue;
            }
            let result = if request["operation"] == "retention.inspect" {
                let result = retention
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("expected retention inspection");
                assert_eq!(request["params"]["handle_id"], result["id"]);
                assert_eq!(request["repository_id"], result["repository_id"]);
                assert_eq!(
                    request["expected_binding_generation"],
                    result["binding_generation"]
                );
                result
            } else if request["operation"] == "capabilities" {
                json!({"operations":["capabilities","diff","diff.patch"], "limits":{"diff_patch_bytes":4194304}})
            } else if request["operation"] == "diff.patch" {
                use base64::Engine as _;
                use sha2::Digest as _;
                let patch = b"retained predecessor changes";
                json!({"format":"git_diff_binary_full_index_v1",
                    "base":request["params"]["base"],"target":request["params"]["target"],
                    "size":patch.len(),"sha256":hex::encode(sha2::Sha256::digest(patch)),
                    "patch":{"encoding":"base64","value":base64::engine::general_purpose::STANDARD.encode(patch)}})
            } else {
                assert_eq!(request["operation"], "ref.show");
                *counted.lock().unwrap() += 1;
                let at = head
                    .lock()
                    .unwrap()
                    .clone()
                    .filter(|_| request["params"]["ref"] == task_ref);
                let oid = at.map(|hex| json!({"algorithm": "sha1", "hex": hex}));
                json!({"ref": request["params"]["ref"], "oid": oid})
            };
            let mut reply = json!({"protocol_version": 1, "request_id": request["request_id"], "ok": true, "result": result});
            let current = *generation.lock().unwrap();
            if current.is_some_and(|g| request["expected_binding_generation"] != g) {
                reply = json!({"protocol_version": 1, "request_id": request["request_id"], "ok": false,
                    "error": {"code": "binding_conflict", "message": "Expected current binding generation",
                        "details": {"binding_generation": current}, "retry": "refresh_inputs"}});
            }
            let mut bytes = serde_json::to_vec(&reply).unwrap();
            bytes.push(b'\n');
            reader.get_mut().write_all(&bytes).await.unwrap();
        }
    });
    calls
}

/// A recorded git grant for the report's attempt, and aq-git's `ref.show`
/// answering for its task ref. The report names no bundle receipt.
/// The result request headers that name `pushed`.
pub(crate) fn headers(pushed: &Pushed) -> axum::http::HeaderMap {
    let mut headers = axum::http::HeaderMap::new();
    let mut set = |name: &'static str, value: &str| headers.insert(name, value.parse().unwrap());
    match pushed {
        Pushed::At(at) => {
            set("aq-pushed-ref", &at.reference);
            set("aq-pushed-head", &at.head);
        }
        Pushed::Conflict => {
            set("aq-push-conflict", "true");
        }
    }
    headers
}
pub(crate) struct TaskRef {
    pub task_ref: String,
    /// Where aq-git has the task ref (`None`: absent).
    pub at: Arc<Mutex<Option<String>>>,
    pub calls: Arc<Mutex<usize>>,
    pub retention: Arc<Mutex<Option<Value>>>,
    /// aq-git's binding generation; it refuses any other (`None`: accepts all).
    pub generation: Arc<Mutex<Option<u64>>>,
    /// The aq-git error object `ref.show` answers with while set.
    pub error: Arc<Mutex<Option<Value>>>,
    _directory: tempfile::TempDir,
}
impl TaskRef {
    fn dir(&self) -> &std::path::Path {
        self._directory.path()
    }
}
pub(crate) async fn task_ref(f: &mut Fixture, report: &mut ResultReport) -> TaskRef {
    report.source_receipt_ids.clear();
    let pool = f.db.pool().await;
    let spec: Value =
        sqlx::query_scalar("SELECT execution_spec FROM profiled_launches WHERE attempt_id=$1")
            .bind(report.binding.attempt_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let spec: ProfiledExecutionSpec = serde_json::from_value(spec).unwrap();
    let task_ref = format!("refs/heads/aq/{}", spec.task.task_id);
    sqlx::query("INSERT INTO delivery_git_grants(attempt_id,repository_id,base,task_ref) VALUES($1,$2,$3,$4)")
        .bind(report.binding.attempt_id)
        .bind(spec.source.repository_id)
        .bind(&spec.source.resolved_object.hex)
        .bind(&task_ref)
        .execute(&pool)
        .await
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("git.sock");
    let at = Arc::new(Mutex::new(None));
    let retention = Arc::new(Mutex::new(None));
    let generation = Arc::new(Mutex::new(None));
    let error = Arc::new(Mutex::new(None));
    let calls = ref_show_peer(
        socket.clone(),
        task_ref.clone(),
        at.clone(),
        retention.clone(),
        generation.clone(),
        error.clone(),
    );
    crate::common::set_source_limits(&f.db.pool().await, 1048576, 1048576).await;
    f.state.source_retention = Some(Arc::new(
        aq_server::source_retention::Runtime::new(
            aq_server::source_retention::SourceRetentionConfig {
                keep_per_task: 2,
                max_age: 30 * 86400,
                staging_root: directory.path().join("staging"),
                git_root: directory.path().join("git"),
                git_socket: socket,
                bulk_concurrency: 1,
                incomplete_ttl_secs: 60,
                git_deadline_ms: 30_000,
            },
        )
        .unwrap(),
    ));
    TaskRef {
        task_ref,
        at,
        calls,
        retention,
        generation,
        error,
        _directory: directory,
    }
}

async fn record_count(pool: &sqlx::PgPool, report_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM profiled_result_reports WHERE report_id=$1")
        .bind(report_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn check_closed_grant(pool: &sqlx::PgPool, attempt: Uuid, node: Uuid) {
    // Once a result names the head, the attempt's grant no longer serves pushes.

    let live = aq_delivery::git_grant::live(pool, attempt, node).await;
    assert_eq!(live.unwrap(), None);
    use aq_delivery::git_grant::{Lookup, lookup};
    assert!(matches!(
        lookup(pool, attempt, node).await.unwrap(),
        Lookup::Granted(_)
    ));
}

#[tokio::test]
async fn a_report_is_recorded_only_when_its_task_ref_is_at_the_reported_head() {
    let (mut f, _, mut report) = prepare(true, true).await;
    report.conclusion = aq_admission::Label::new(
        "Outcome: done; Changes: none; Copied: src/lib.rs; Codex exit 0; Result: completed checks",
    )
    .unwrap();
    let auth = context(&f).await;
    let pool = f.db.pool().await;
    let served = task_ref(&mut f, &mut report).await;
    let (task_ref, at, calls) = (&served.task_ref, &served.at, &served.calls);
    let pushed = "4".repeat(40);
    let name = |reference: &str| {
        Pushed::At(PushedRef {
            reference: reference.to_owned(),
            head: pushed.clone(),
        })
    };

    // Refused: a ref outside aq/ (400), another task's ref, a missing ref, and
    // the task ref at another commit (409); with aq-git silent, 503.
    let elsewhere = format!("refs/heads/aq/{}", Uuid::new_v4());
    for (reference, head, status) in [
        ("refs/heads/main", Some(pushed.clone()), 400),
        (elsewhere.as_str(), Some(pushed.clone()), 409),
        (task_ref.as_str(), None, 409),
        (task_ref.as_str(), Some("5".repeat(40)), 409),
    ] {
        *at.lock().unwrap() = head;
        let named = name(reference);
        let refused = results::record_pushed(&f.state, &auth, &report, &headers(&named)).await;
        let status_of = refused.as_ref().map_err(|e| e.status().as_u16());
        assert_eq!(status_of.err(), Some(status), "{reference}: {refused:?}");
    }
    assert_eq!(record_count(&pool, report.report_id).await, 0);
    assert_eq!(
        *calls.lock().unwrap(),
        2,
        "only the attempt's own task ref is looked up"
    );
    let config = (f.state.source_retention.as_ref().unwrap().config).clone();
    let mut silent = config.clone();
    silent.git_socket = served.dir().join("silent.sock");
    let runtime = aq_server::source_retention::Runtime::new(silent).unwrap();
    let mut unanswered = f.state.clone();
    unanswered.source_retention = Some(Arc::new(runtime));
    let named = name(task_ref);
    let refused = results::record_pushed(&unanswered, &auth, &report, &headers(&named)).await;
    assert_eq!(refused.map_err(|e| e.status().as_u16()).err(), Some(503));

    // Recorded at the reported head, with the ref as the result's source.
    *at.lock().unwrap() = Some(pushed.clone());
    results::record_pushed(&f.state, &auth, &report, &headers(&named))
        .await
        .unwrap();
    assert_eq!(record_count(&pool, report.report_id).await, 1);
    let facts: Value =
        sqlx::query_scalar("SELECT facts FROM delivery_result_facts WHERE report_id=$1")
            .bind(report.report_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let source = json!({"operation_id": report.report_id, "checkpoint": pushed, "changed": true});
    assert_eq!(facts["source"], source);
    // A replay of the recorded report is not asked again, even after the ref moved.
    *at.lock().unwrap() = Some("6".repeat(40));
    results::record_pushed(&f.state, &auth, &report, &headers(&named))
        .await
        .unwrap();
    assert_eq!(*calls.lock().unwrap(), 3);
    check_closed_grant(&pool, report.binding.attempt_id, auth.id()).await;
}

/// Live 2026-12-25: approving a Home source branch raised the binding
/// generation while attempts ran, and every retry of their reports was
/// answered 503. Only an unbroken chain of refs-only changes is accepted.
#[tokio::test]
async fn a_report_survives_a_source_approval_but_no_other_binding_change() {
    let (mut f, _, mut report) = prepare(true, true).await;
    let auth = context(&f).await;
    let pool = f.db.pool().await;
    let served = task_ref(&mut f, &mut report).await;
    let launch = async || -> (Uuid, Uuid, i64) {
        sqlx::query_as(
            "SELECT (execution_spec#>>'{source,project_id}')::uuid,
                    (execution_spec#>>'{source,repository_id}')::uuid,
                    (execution_spec#>>'{source,repository_binding_generation}')::bigint
             FROM profiled_launches WHERE attempt_id=$1",
        )
        .bind(report.binding.attempt_id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let (project, repository, launched) = launch().await;
    let head = "4".repeat(40);
    *served.at.lock().unwrap() = Some(head.clone());
    let named = Pushed::At(PushedRef {
        reference: served.task_ref.clone(),
        head,
    });
    let approve = async |generation: i64| {
        sqlx::query(
            "INSERT INTO repository_binding_ref_changes
             (repository_id,generation,project_id,operation_id,recorded_at_ms) VALUES($1,$2,$3,$4,1)",
        )
        .bind(repository)
        .bind(generation)
        .bind(project)
        .bind(Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap();
    };

    // Another change, then a source approval: the approval does not hide it.
    approve(launched + 2).await;
    *served.generation.lock().unwrap() = Some(launched as u64 + 2);
    let refused = results::record_pushed(&f.state, &auth, &report, &headers(&named)).await;
    assert_eq!(refused.map_err(|e| e.status().as_u16()).err(), Some(503));
    assert_eq!(record_count(&pool, report.report_id).await, 0);

    // Every change since the launch only approved sources: the retry is recorded.
    approve(launched + 1).await;
    results::record_pushed(&f.state, &auth, &report, &headers(&named))
        .await
        .unwrap();
    assert_eq!(record_count(&pool, report.report_id).await, 1);
    assert_eq!(
        launch().await.2,
        launched,
        "the launch keeps its generation"
    );
}

/// Live 2026-12-20: a recovered worker reported an attempt whose task had
/// meanwhile completed through another attempt, so the task ref had moved past
/// its head. The 409 held the worker's slot for good. An attempt that no longer
/// holds its task gets a settled receipt that records, checks and delivers
/// nothing; one that still holds it keeps the 409.
#[tokio::test]
async fn a_stale_attempt_with_a_moved_task_ref_is_answered_as_settled() {
    let (mut f, _, mut report) = prepare(true, true).await;
    let auth = context(&f).await;
    let pool = f.db.pool().await;
    let served = task_ref(&mut f, &mut report).await;
    let moved = "5".repeat(40);
    *served.at.lock().unwrap() = Some(moved.clone());
    let named = Pushed::At(PushedRef {
        reference: served.task_ref.clone(),
        head: "4".repeat(40),
    });
    let refused = results::record_pushed(&f.state, &auth, &report, &headers(&named)).await;
    assert_eq!(refused.map_err(|e| e.status().as_u16()).err(), Some(409));
    assert_eq!(*served.calls.lock().unwrap(), 1);

    // Synthetic: the release guard wants an owner-verified release record.
    let hold = async |holds: bool| {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("UPDATE execution_attempts SET holds_task=$2 WHERE attempt_id=$1")
            .bind(report.binding.attempt_id)
            .bind(holds)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    };
    hold(false).await;
    let settled = results::record_pushed(&f.state, &auth, &report, &headers(&named))
        .await
        .unwrap();
    settled.validate_for(&report).unwrap();
    assert_eq!(*served.calls.lock().unwrap(), 1, "the head is not checked");
    assert_eq!(*served.at.lock().unwrap(), Some(moved));
    assert_eq!(record_count(&pool, report.report_id).await, 0);
    let kept: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM delivery_pushed_results WHERE attempt_id=$1)
               +(SELECT count(*) FROM delivery_result_facts WHERE report_id=$2)",
    )
    .bind(report.binding.attempt_id)
    .bind(report.report_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(kept, 0, "nothing is retained or delivered");

    // The settled receipt carries the owner pins a recorded one would, which
    // the worker requires before it archives the attempt.
    hold(true).await;
    *served.at.lock().unwrap() = Some("4".repeat(40));
    let recorded = results::record_pushed(&f.state, &auth, &report, &headers(&named))
        .await
        .unwrap();
    assert_eq!(settled.expected_outcome, recorded.expected_outcome);
    assert_eq!(settled.stopped_receipt, recorded.stopped_receipt);
}

#[tokio::test]
async fn a_no_changes_report_does_not_record_the_prepared_checkout_as_its_head() {
    use aq_admission::Label;
    use aq_playbook_domain::delivery_store::{DeliveryPort, PgDelivery};

    let (mut f, _, mut report) = prepare(true, true).await;
    let auth = context(&f).await;
    let pool = f.db.pool().await;
    let served = task_ref(&mut f, &mut report).await;
    // Preparation can change the node's HEAD, for example by merging main.
    // The agent made no changes even though there is a different commit.
    let head = "4".repeat(40);
    assert_ne!(head, f.profiled.source.base.hex);
    *served.at.lock().unwrap() = Some(head.clone());
    let pushed = Pushed::At(PushedRef {
        reference: served.task_ref.clone(),
        head,
    });
    report.conclusion = Label::new(
        "Outcome: blocked; Changes: none; Copied: none; Codex exit 0; Result: no Git checkout",
    )
    .unwrap();
    for _ in 0..2 {
        results::record_pushed(&f.state, &auth, &report, &headers(&pushed))
            .await
            .unwrap();
    }
    assert_eq!(record_count(&pool, report.report_id).await, 1);
    assert_eq!(*served.calls.lock().unwrap(), 0);
    assert!(
        aq_delivery::git_grant::pushed_of(&pool, report.report_id)
            .await
            .unwrap()
            .is_none()
    );
    let latest = PgDelivery(pool)
        .latest(f.selection.lineage.task_id)
        .await
        .unwrap()
        .unwrap();
    assert!(latest.head.is_empty());
    assert!(!latest.changed);
}

#[tokio::test]
async fn a_push_conflict_is_recorded_only_when_the_task_ref_left_its_lease() {
    use aq_playbook_domain::delivery_store::{DeliveryPort, PgDelivery};
    let (mut f, _, mut report) = prepare(true, true).await;
    let auth = context(&f).await;
    let pool = f.db.pool().await;
    let served = task_ref(&mut f, &mut report).await;
    // The grant's lease is "absent" and aq-git has no such ref: no conflict.
    let refused =
        results::record_pushed(&f.state, &auth, &report, &headers(&Pushed::Conflict)).await;
    assert_eq!(refused.map_err(|e| e.status().as_u16()).err(), Some(409));
    // Another attempt pushed the branch meanwhile: the conflict is a fact.
    *served.at.lock().unwrap() = Some("7".repeat(40));
    results::record_pushed(&f.state, &auth, &report, &headers(&Pushed::Conflict))
        .await
        .unwrap();
    let facts: Value =
        sqlx::query_scalar("SELECT facts FROM delivery_result_facts WHERE report_id=$1")
            .bind(report.report_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(facts["source"], Value::Null, "a conflict retains no source");
    let task: Uuid = served.task_ref["refs/heads/aq/".len()..].parse().unwrap();
    let latest = PgDelivery(pool.clone())
        .latest(task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (latest.outcome.as_str(), latest.head.as_str()),
        ("push_conflict", "")
    );
}

use aq_server::profiled_execution::human_results;

struct SubmittedPush {
    f: Fixture,
    report: ResultReport,
    served: TaskRef,
    pushed: String,
    item: human_results::ResultMetadata,
}
async fn submitted() -> SubmittedPush {
    let (mut f, _, mut report) = prepare(true, true).await;
    let auth = context(&f).await;
    let served = task_ref(&mut f, &mut report).await;
    let pushed = "4".repeat(40);
    *served.at.lock().unwrap() = Some(pushed.clone());
    let named = Pushed::At(PushedRef {
        reference: served.task_ref.clone(),
        head: pushed.clone(),
    });
    results::record_pushed(&f.state, &auth, &report, &headers(&named))
        .await
        .unwrap();
    let project = f.selection.lineage.project_id;
    let page = human_results::read_project(&f.state, project, None, None, None)
        .await
        .unwrap();
    let item = page.items.into_iter().next().unwrap();
    SubmittedPush {
        f,
        report,
        served,
        pushed,
        item,
    }
}

fn work(
    item: &human_results::ResultMetadata,
    recorded: &aq_delivery::result_work::Recorded,
) -> Value {
    use aq_delivery::result_work::{Subject, describe};
    describe(
        &Subject {
            report_id: item.report_id,
            revision: &item.revision,
            attempt_id: item.attempt_id,
            source_repository_id: item.repository_id,
            source_base: item.source_base.hex.as_str(),
            source_receipt_ids: &item.source_receipt_ids,
        },
        recorded,
    )
}

/// A reviewer reads a recorded result's retained work by `report_id`: the
/// pushed head and the grant's base, bound to the exact revision. A changed
/// revision, another project and a report with no retained row are refused or
/// reported as missing, never answered with someone else's work.
#[tokio::test]
async fn a_pushed_result_names_its_retained_head_and_refuses_other_revisions_and_projects() {
    use aq_delivery::result_work::recorded;
    let SubmittedPush {
        f,
        report,
        served,
        pushed,
        item,
    } = submitted().await;
    let project = f.selection.lineage.project_id;
    let pool = f.db.pool().await;
    let item = &item;
    assert_eq!(item.report_id, report.report_id);
    let found = recorded(&pool, item.report_id).await.unwrap();
    let described = work(item, &found);
    assert_eq!(described["state"], "pushed_ref");
    assert_eq!(described["provenance"]["head"], pushed);
    assert_eq!(described["provenance"]["base"], item.source_base.hex);
    assert_eq!(described["provenance"]["ref"], served.task_ref);
    assert_eq!(
        described["provenance"]["repository_id"],
        json!(item.repository_id)
    );
    // The digest binds the revision: another revision cannot reuse it.
    let other = aq_delivery::result_work::provenance_digest(
        &"0".repeat(64),
        item.repository_id,
        aq_delivery::result_work::RetainedRef {
            base: &item.source_base.hex,
            head: &pushed,
            task_ref: &served.task_ref,
        },
    );
    assert_ne!(described["provenance"]["digest"], json!(other));

    // A changed revision of the same report, and another project, are refused.
    let exact = async |project, revision: &str| {
        human_results::read_project(
            &f.state,
            project,
            None,
            None,
            Some((report.report_id, revision)),
        )
        .await
    };
    assert!(exact(project, &item.revision).await.is_ok());
    assert!(exact(project, &"0".repeat(64)).await.is_err());
    assert!(exact(Uuid::new_v4(), &item.revision).await.is_err());
    // A report with no `delivery_pushed_results` row and no receipts has no
    // retained work: it says `missing` and recreates nothing.
    let none = recorded(&pool, Uuid::new_v4()).await.unwrap();
    let missing = work(item, &none);
    assert_eq!(missing["state"], "missing");
    assert!(missing.get("provenance").is_none());
    assert_eq!(missing["patch"]["served"], false);
}

/// A synthetic aq-git that answers `capabilities` and `diff.patch` (aq-git
/// PR 24, `git_diff_binary_full_index_v1`) for any repository and returns the
/// operations it saw. `older` lacks the `diff.patch` capability.
pub(super) fn diff_patch_peer(
    socket: std::path::PathBuf,
    older: bool,
    patch: &'static [u8],
) -> Arc<Mutex<Vec<Value>>> {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (listener, record) = (
        tokio::net::UnixListener::bind(socket).unwrap(),
        seen.clone(),
    );
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = tokio::io::BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            record.lock().unwrap().push(request.clone());
            let result: Result<Value, Value> = match request["operation"].as_str().unwrap() {
                "capabilities" if older => {
                    Ok(json!({"operations": ["capabilities", "diff"], "limits": {}}))
                }
                "capabilities" => Ok(
                    json!({"operations": ["capabilities", "diff", "diff.patch"], "limits": {"diff_patch_bytes": 4194304}}),
                ),
                "diff.patch"
                    if patch.len() as u64 > request["params"]["max_bytes"].as_u64().unwrap() =>
                {
                    Err(
                        json!({"code": "limit_exceeded", "message": "Patch exceeds the byte limit; no partial patch is returned", "details": {"max_bytes": request["params"]["max_bytes"]}}),
                    )
                }
                "diff.patch" => Ok(json!({
                    "format": "git_diff_binary_full_index_v1",
                    "base": request["params"]["base"], "target": request["params"]["target"],
                    "size": patch.len(), "sha256": hex::encode(Sha256::digest(patch)),
                    "patch": {"encoding": "base64", "value": base64::engine::general_purpose::STANDARD.encode(patch)},
                })),
                other => panic!("unexpected aq-git operation {other}"),
            };
            let mut reply = json!({"protocol_version": 1, "request_id": request["request_id"], "ok": result.is_ok()});
            match result {
                Ok(value) => reply["result"] = value,
                Err(error) => reply["error"] = error,
            }
            let mut bytes = serde_json::to_vec(&reply).unwrap();
            bytes.push(b'\n');
            reader.get_mut().write_all(&bytes).await.unwrap();
        }
    });
    seen
}

pub(super) fn runtime_at(
    directory: &std::path::Path,
    socket: std::path::PathBuf,
) -> Arc<aq_server::source_retention::Runtime> {
    Arc::new(
        aq_server::source_retention::Runtime::new(
            aq_server::source_retention::SourceRetentionConfig {
                keep_per_task: 2,
                max_age: 30 * 86400,
                staging_root: directory.join("staging"),
                git_root: directory.join("git"),
                git_socket: socket,
                bulk_concurrency: 1,
                incomplete_ttl_secs: 60,
                git_deadline_ms: 30_000,
            },
        )
        .unwrap(),
    )
}

/// A reviewer of the result's own project reads the exact retained patch
/// between the recorded base and head through aq-git's `diff.patch`, bound to
/// the exact revision. Another project, a changed revision and an unknown
/// report are `NotFound`; a patch over the caller's bound and an aq-git
/// without the capability serve no bytes and say why.
#[tokio::test]
async fn a_reviewer_reads_the_exact_retained_patch_of_its_own_project_only() {
    use aq_server::agent_access::results::read_patch;
    use aq_server::error::AppError;
    const PATCH: &[u8] = b"diff --git a/a b/a\nindex 1111111..2222222 100644\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-x\n+y\n";
    let SubmittedPush {
        mut f,
        report,
        served: _served,
        pushed,
        item,
    } = submitted().await;
    let project = f.selection.lineage.project_id;
    let revision = item.revision.clone();
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("diff.sock");
    let seen = diff_patch_peer(socket.clone(), false, PATCH);
    f.state.source_retention = Some(runtime_at(directory.path(), socket));
    let max = aq_delivery::diff_patch::MAX_PATCH_BYTES;

    let read = read_patch(&f.state, project, report.report_id, &revision, max)
        .await
        .unwrap();
    check_review_patch(&read, &item, &pushed, PATCH);
    {
        let seen = seen.lock().unwrap();
        let query = seen
            .iter()
            .find(|r| r["operation"] == "diff.patch")
            .unwrap();
        assert_eq!(query["repository_id"], json!(item.repository_id));
        assert_eq!(query["params"]["base"]["hex"], item.source_base.hex);
        assert_eq!(query["params"]["target"]["hex"], pushed);
    }

    // Another project, a changed revision and an unknown report: not found,
    // and aq-git is not asked for them.
    let asked = seen.lock().unwrap().len();
    for (project, report_id, revision) in [
        (Uuid::new_v4(), report.report_id, revision.clone()),
        (project, report.report_id, "0".repeat(64)),
        (project, Uuid::new_v4(), revision.clone()),
    ] {
        let refused = read_patch(&f.state, project, report_id, &revision, max).await;
        assert!(matches!(refused, Err(AppError::NotFound(_))), "{refused:?}");
    }
    assert_eq!(seen.lock().unwrap().len(), asked);

    // Over the caller's bound: no bytes, and the bound is named.
    let small = read_patch(&f.state, project, report.report_id, &revision, 8)
        .await
        .unwrap();
    assert_eq!(small["patch"]["served"], false);
    assert_eq!(small["patch"]["reason"], "limit_exceeded");
    assert_eq!(small["patch"]["limit"], 8);
    assert!(small["patch"].get("value").is_none());

    // An older aq-git is reported as unsupported.
    let older = tempfile::tempdir().unwrap();
    let socket = older.path().join("older.sock");
    diff_patch_peer(socket.clone(), true, PATCH);
    f.state.source_retention = Some(runtime_at(older.path(), socket));
    let unsupported = read_patch(&f.state, project, report.report_id, &revision, max)
        .await
        .unwrap();
    assert_eq!(unsupported["patch"]["served"], false);
    assert_eq!(unsupported["patch"]["reason"], "unsupported");
    assert_eq!(unsupported["work"]["state"], "pushed_ref");
}

fn check_review_patch(
    read: &Value,
    item: &human_results::ResultMetadata,
    pushed: &str,
    bytes: &[u8],
) {
    use base64::Engine;
    let patch = &read["patch"];
    assert_eq!(patch["served"], true, "{read}");
    assert_eq!(patch["complete"], true);
    assert_eq!(patch["base"], item.source_base.hex);
    assert_eq!(patch["head"], pushed);
    assert_eq!(patch["size"], bytes.len());
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(patch["value"].as_str().unwrap())
            .unwrap(),
        bytes
    );
    assert_eq!(
        patch["provenance_digest"],
        read["work"]["provenance"]["digest"]
    );
    assert_eq!(read["revision"], item.revision);
}

#[tokio::test]
async fn fresh_unchanged_work_keeps_only_a_verified_original_base() {
    use aq_playbook_domain::delivery_store::{DeliveryPort, PgDelivery};
    let (mut f, _, mut report) = prepare(true, true).await;
    let auth = context(&f).await;
    let pool = f.db.pool().await;
    let served = task_ref(&mut f, &mut report).await;
    report.conclusion = aq_admission::Label::new(
        "Outcome: done; Changes: none; Copied: none; Antigravity exit 0; Result: workspace verified",
    ).unwrap();
    let base = f.profiled.source.base.hex.clone();
    let pushed = Pushed::At(PushedRef {
        reference: served.task_ref.clone(),
        head: base.clone(),
    });
    let send = async || results::record_pushed(&f.state, &auth, &report, &headers(&pushed)).await;
    assert!(send().await.is_err());
    *served.at.lock().unwrap() = Some(base.clone());
    send().await.unwrap();
    send().await.unwrap();
    assert_eq!(*served.calls.lock().unwrap(), 2);
    let latest = PgDelivery(pool)
        .latest(f.selection.lineage.task_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest.head, base);
    assert!(!latest.changed);
}

#[tokio::test]
async fn older_missing_source_requires_an_exact_current_base_and_no_prior_branch() {
    use aq_delivery::{commands::SocketGit, git_grant::recover_unchanged};
    let (mut f, _, mut report) = prepare(true, true).await;
    let auth = context(&f).await;
    let pool = f.db.pool().await;
    let served = task_ref(&mut f, &mut report).await;
    report.conclusion = aq_admission::Label::new(
        "Outcome: done; Changes: none; Copied: none; Antigravity exit 0; Result: verified",
    )
    .unwrap();
    results::record(&f.state, &auth, &report).await.unwrap();
    let git = SocketGit::new(served.dir().join("git.sock"));
    let mut tx = pool.begin().await.unwrap();
    let base = f.profiled.source.base.hex.clone();
    *served.at.lock().unwrap() = Some("4".repeat(40));
    assert!(recover_unchanged(&mut tx, &git, &report).await.is_err());
    *served.at.lock().unwrap() = Some(base.clone());
    sqlx::query("UPDATE delivery_git_grants SET lease=base WHERE attempt_id=$1")
        .bind(report.binding.attempt_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(!recover_unchanged(&mut tx, &git, &report).await.unwrap());
    sqlx::query("UPDATE delivery_git_grants SET lease=NULL WHERE attempt_id=$1")
        .bind(report.binding.attempt_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(recover_unchanged(&mut tx, &git, &report).await.unwrap());
    assert!(!recover_unchanged(&mut tx, &git, &report).await.unwrap());
    let bound = aq_delivery::git_grant::pushed_of(&mut *tx, report.report_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bound.head, base);
    tx.commit().await.unwrap();
    check_missing_head_redispatch(&f, &report, None).await;
}

async fn check_missing_head_redispatch(f: &Fixture, report: &ResultReport, prior: Option<Uuid>) {
    use aq_delivery::retained_publication::{authorize_redispatch, identity};
    let pool = f.db.pool().await;
    let id = report.report_id;
    let (revision, repository): (String, Uuid) = sqlx::query_as(
        "SELECT r.report_digest,g.repository_id FROM profiled_result_reports r
           JOIN delivery_git_grants g USING(attempt_id) WHERE report_id=$1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let retained = identity(
        &mut pool.acquire().await.unwrap(),
        f.selection.lineage.project_id,
        id,
        &revision,
        repository,
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms)
                 VALUES($1,$2,'held','policy',1)",
    )
    .bind(id)
    .bind(retained.task_id)
    .execute(&pool)
    .await
    .unwrap();
    let retry = async |actor| authorize_redispatch(&pool, &retained, Uuid::new_v4(), actor).await;
    // A generic policy decision with no missing-head evidence is protected.
    assert!(retry(f.actor).await.is_err());
    observe_missing_head(f, id).await;
    assert!(retry(Uuid::nil()).await.is_err());
    if let Some(prior) = prior {
        // Recording an exact base must not become a permanent bypass. The
        // explicit redispatch checks prior grants again before clearing a hold.
        for lease in [Some(&f.profiled.source.base.hex), None] {
            sqlx::query("UPDATE delivery_git_grants SET lease=$2 WHERE attempt_id=$1")
                .bind(prior)
                .bind(lease)
                .execute(&pool)
                .await
                .unwrap();
            if lease.is_some() {
                assert!(retry(f.actor).await.is_err());
            }
        }
    }
    let receipt = retry(f.actor).await.unwrap();
    assert_eq!(receipt["state"], "queued");
    assert_eq!(receipt["hold_cleared"], true);
}

async fn observe_missing_head(f: &Fixture, id: Uuid) {
    let pool = f.db.pool().await;
    let ns = Uuid::new_v4();
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest)
        VALUES($1,1,'delivery-test',$1,$2,$3,repeat('a',64),repeat('b',64))")
        .bind(ns).bind(f.selection.lineage.project_id).bind(f.actor).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_grants(grant_id,namespace_id,generation,revision,owner_user_id,scope,expires_at_ms,payload_digest)
        VALUES($1,$1,1,1,$2,'{}',1,repeat('a',64))")
        .bind(ns).bind(f.actor).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_outbox(namespace_id,generation,producer,epoch,event_id,event_digest,sealed_version,key_id,nonce,ciphertext,created_at_ms,status,engine_receipt)
        VALUES($1,1,'aq.host.bridge@1',0,$1,repeat('a',64),1,'test',repeat('a',12)::bytea,repeat('a',16)::bytea,1,'engine_accepted',$2)")
        .bind(ns).bind(json!({"result_ready":{"result_id":id},"runs":["first"]})).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_effects(namespace_id,generation,intent_id,run_id,command_name,request_digest,command_fingerprint,input_digest,grant_id,grant_revision,operation_id,status,receipt,created_at_ms)
        VALUES($1,1,'read','first','work.read',repeat('a',64),repeat('b',64),repeat('c',64),$1,1,$1,'observed',$2,1)")
        .bind(ns).bind(json!({"facts":{"head":"","outcome":"success"}})).execute(&pool).await.unwrap();
}

#[path = "pushed_ref/lapsed.rs"]
mod lapsed;

#[path = "pushed_ref/returned.rs"]
mod returned;

#[path = "pushed_ref/stopped_result.rs"]
mod stopped_result;
